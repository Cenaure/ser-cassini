//! Stage I: JSON report, GeoJSON layers, metrics and the flood-state raster (spec §12).
//! No cost fields anywhere.

use serde_json::{json, Value};

use super::{
    assumptions,
    config::{Mode, SiteStatus},
    flood::State,
    milp, network, Run,
};

pub struct Output {
    pub json: Value,
    /// Flood-state raster as RGBA PNG over the city bbox (EPSG:4326).
    pub png: Vec<u8>,
}

const LIMITATIONS: [&str; 6] = [
    "The flood map is a snapshot; water keeps moving after acquisition.",
    "SAR misses some water in dense urban areas and under vegetation.",
    "Depth comes from a surface model (DSM) and is approximate.",
    "Walking speed is uniform; mobility-impaired people need more time.",
    "Risk groups and all thresholds are unvalidated heuristics.",
    "No guarantee of route or site safety: verify every site on the ground.",
];

/// Ratio or null when the denominator is zero.
fn ratio(a: f64, b: f64) -> Value {
    if b > 0.0 { json!((a / b * 10_000.0).round() / 10_000.0) } else { Value::Null }
}

fn r1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn ll(p: [f64; 2]) -> [f64; 2] {
    [(p[0] * 1e6).round() / 1e6, (p[1] * 1e6).round() / 1e6]
}

/// Street polyline (UTM) per assignment, one Dijkstra per site with assignments,
/// sites spread over all cores.
fn street_paths(r: &Run, assignments: &[(usize, usize, f64, Option<u32>, bool, u8, bool)]) -> Vec<Option<Vec<[f64; 2]>>> {
    let mut by_site: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
    for (k, a) in assignments.iter().enumerate() {
        if r.site_snap[a.1].is_some() && r.district_snap[a.0].is_some() {
            by_site.entry(a.1).or_default().push(k);
        }
    }
    let jobs: Vec<(usize, Vec<usize>)> = by_site.into_iter().collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(jobs.len().max(1));
    let t_max = r.req.config.reach_s();
    let mut out = vec![None; assignments.len()];
    let done: Vec<Vec<(usize, Option<Vec<[f64; 2]>>)>> = std::thread::scope(|sc| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                sc.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let w = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some((j, ks)) = jobs.get(w) else { break done };
                        let to: Vec<u32> = ks.iter().map(|&k| r.district_snap[assignments[k].0].unwrap().node).collect();
                        let paths = network::routes(&r.city.net, &r.edges, r.site_snap[*j].unwrap(), &to, t_max);
                        done.extend(ks.iter().copied().zip(paths));
                    }
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    for (k, p) in done.into_iter().flatten() {
        out[k] = p;
    }
    out
}

fn feature(geom: Value, props: Value) -> Value {
    json!({ "type": "Feature", "geometry": geom, "properties": props })
}

fn collection(features: Vec<Value>) -> Value {
    json!({ "type": "FeatureCollection", "features": features })
}

pub fn build(r: &Run) -> Output {
    let cfg = &r.req.config;
    let g = &r.city.grid;
    let p = &r.problem;
    let sol = r.milp.solution.as_ref();
    let n_sites = r.sites.len();

    // People per MILP pair: exact flow when available, else rounded y.
    let pair_people: Vec<f64> = match (&r.flow, sol) {
        (Some(f), _) => f.flow.iter().map(|&v| v as f64).collect(),
        (None, Some(s)) => s.y.iter().map(|v| v.round()).collect(),
        _ => vec![],
    };
    let mut load = vec![0.0; n_sites];
    let mut d_served = vec![0.0; r.districts.len()];
    let mut d_late = vec![0.0; r.districts.len()];
    let mut assignments = Vec::new();
    let mut within_t0 = 0.0;
    let mut walk_total = 0.0;
    let mut flagged = 0.0;
    let mut by_fallback = 0.0;
    let mut d_has_pair = vec![false; r.districts.len()];
    for (k, pr) in p.pairs.iter().enumerate() {
        d_has_pair[r.prob_districts[pr.i]] = true;
        let people = pair_people.get(k).copied().unwrap_or(0.0);
        if people <= 0.0 {
            continue;
        }
        let i = r.prob_districts[pr.i];
        let late = pr.t > p.t0;
        load[pr.j] += people;
        d_served[i] += people;
        walk_total += people * pr.t as f64;
        if late {
            d_late[i] += people;
        } else {
            within_t0 += people;
        }
        if r.pair_flags[k] != 0 {
            flagged += people;
        }
        if pr.fallback {
            by_fallback += people;
        }
        assignments.push((i, pr.j, people, Some(pr.t), late, r.pair_flags[k], pr.fallback));
    }
    for &(i, j, people) in &r.fixed {
        load[j] += people;
        d_served[i] += people;
        within_t0 += people;
        assignments.push((i, j, people, None, false, 0, false));
    }

    let open = |j: usize| sol.is_some_and(|s| s.x[j]);
    let modules = |j: usize| sol.map_or(0, |s| s.m[j]);
    let kept = |j: usize| r.eligible[j] && r.pre_modules[j].is_some();
    let capacity = |j: usize| r.sites[j].base + r.sites[j].q * modules(j) as f64;

    // ---------- stations ----------
    let mut stations = Vec::new();
    let mut station_features = Vec::new();
    let (mut total_cap, mut new_stations, mut new_modules, mut peak) = (0.0, 0, 0u32, 0.0f64);
    for j in (0..n_sites).filter(|&j| open(j)) {
        let s = &r.sites[j];
        let geo = &r.site_geo[j];
        let st = &r.site_status[j];
        let cap = capacity(j);
        let is_new = !kept(j);
        let m_new = modules(j) - if kept(j) { r.pre_modules[j].unwrap_or(0).min(modules(j)) } else { 0 };
        total_cap += cap;
        new_stations += is_new as u32;
        new_modules += m_new;
        if cap > 0.0 {
            peak = peak.max(load[j] / cap);
        }
        let mut flags = Vec::new();
        if s.suitable.is_none() {
            flags.push("NEEDS_SITE_CHECK");
        }
        if st.status == SiteStatus::DryByData && cfg.mode == Mode::Respond {
            flags.push("PROVISIONAL");
        }
        if r.fallback_site[j] {
            flags.push("BELOW_MIN_CAPACITY");
        }
        let props = json!({
            "id": s.id, "name": s.name, "kind": s.kind, "source": s.source,
            "status": st.status, "provisional": st.status == SiteStatus::DryByData,
            "new": is_new, "base_capacity": s.base, "module_capacity": s.q,
            "modules_total": modules(j), "modules_new": m_new, "max_modules": s.max_modules,
            "capacity": cap, "assigned": load[j], "utilisation": ratio(load[j], cap),
            "risk_group": geo.group_label, "hand_m": geo.hand_m.map(r1),
            "ground_elevation_m": geo.ground_m.map(r1), "freeboard_m": st.freeboard_m.map(r1),
            "flags": flags, "lon": ll(s.lonlat)[0], "lat": ll(s.lonlat)[1],
        });
        station_features.push(feature(json!({ "type": "Point", "coordinates": ll(s.lonlat) }), props.clone()));
        stations.push(props);
    }

    // ---------- unavailable sites ----------
    let mut unavailable = Vec::new();
    let mut unavailable_features = Vec::new();
    for j in 0..n_sites {
        let st = &r.site_status[j];
        if r.eligible[j] {
            continue;
        }
        let s = &r.sites[j];
        let reason = if !cfg.usable_statuses.contains(&st.status) {
            st.reason.clone().unwrap_or_else(|| format!("{:?}", st.status))
        } else {
            r.ineligible[j].clone().unwrap_or_else(|| "not eligible".into())
        };
        let props = json!({
            "id": s.id, "name": s.name, "kind": s.kind, "status": st.status, "reason": reason,
            "was_preinstalled": r.pre_modules[j].is_some(), "freeboard_m": st.freeboard_m.map(r1),
            "conflict": st.conflict, "lon": ll(s.lonlat)[0], "lat": ll(s.lonlat)[1],
        });
        unavailable_features.push(feature(json!({ "type": "Point", "coordinates": ll(s.lonlat) }), props.clone()));
        unavailable.push(props);
    }

    // ---------- districts ----------
    let mut redundancy_by_district = vec![None; r.districts.len()];
    if let Some(s) = sol {
        for (k, info) in s.redundancy.iter().enumerate() {
            redundancy_by_district[r.prob_districts[k]] = *info;
        }
    }
    let n1_by_district: Vec<Option<f64>> = {
        let mut v = vec![None; r.districts.len()];
        if let Some(s) = sol {
            for (k, x) in s.r.iter().enumerate() {
                v[r.prob_districts[k]] = x.map(r1);
            }
        }
        v
    };
    let (mut red_deficit, mut struct_deficit) = (0u32, 0u32);
    // Unserved people by cause: no street to start from, no eligible site within
    // walking reach (fallback limit included), or every reachable site full.
    let mut unserved_by = [0.0f64; 3];
    let mut districts = Vec::new();
    let mut district_features = Vec::new();
    for (i, d) in r.districts.iter().enumerate() {
        let lonlat = ll(g.to_lonlat(d.xy));
        let red = redundancy_by_district[i];
        if let Some(x) = red {
            red_deficit += x.deficit;
            struct_deficit += x.structural_deficit;
        }
        let no_network = d.demand > 0.0 && r.district_snap[i].is_none();
        let unserved = (d.demand - d_served[i]).max(0.0);
        let reason = (unserved > 0.0).then(|| {
            let k = if no_network { 0 } else if !d_has_pair[i] { 1 } else { 2 };
            unserved_by[k] += unserved;
            ["NO_NETWORK", "NO_SITE_IN_REACH", "CAPACITY"][k]
        });
        let props = json!({
            "id": d.id, "population": d.population, "demand": d.demand, "served": d_served[i],
            "late": d_late[i], "unserved": unserved, "unserved_reason": reason, "rescue": d.rescue,
            "coverage": ratio(d_served[i], d.demand),
            "timely_coverage": ratio(d_served[i] - d_late[i], d.demand),
            "redundancy": red, "n1_shortfall": n1_by_district[i],
            "flags": if no_network { vec!["NO_NETWORK"] } else { vec![] },
            "snap_m": r.district_snap[i].map(|s| r1(s.dist_m)),
            "lon": lonlat[0], "lat": lonlat[1],
        });
        district_features.push(feature(json!({ "type": "Point", "coordinates": lonlat }), props.clone()));
        districts.push(props);
    }

    // ---------- assignments ----------
    let mut assignment_rows = Vec::new();
    let mut assignment_features = Vec::new();
    let paths = street_paths(r, &assignments);
    for (&(i, j, people, t, late, flags, fallback), path) in assignments.iter().zip(paths) {
        let a = ll(g.to_lonlat(r.districts[i].xy));
        let b = ll(r.sites[j].lonlat);
        // District → its street node → streets → site's node → site; a straight
        // line only when no route is known (a site kept from an earlier run that
        // is out of reach now).
        let line: Vec<[f64; 2]> = match path {
            Some(p) => std::iter::once(a).chain(p.into_iter().map(|q| ll(g.to_lonlat(q)))).chain([b]).collect(),
            None => vec![a, b],
        };
        let props = json!({
            "district": r.districts[i].id, "site": r.sites[j].id, "people": people,
            "walk_s": t, "late": late, "route_flags": network::flag_names(flags), "fallback": fallback,
            "fixed_from_previous_run": t.is_none(),
        });
        assignment_features.push(feature(json!({ "type": "LineString", "coordinates": line }), props.clone()));
        assignment_rows.push(props);
    }

    // ---------- summary ----------
    let demand: f64 = r.districts.iter().map(|d| d.demand).sum();
    let served: f64 = load.iter().sum();
    let rescue: f64 = r.districts.iter().map(|d| d.rescue).sum();
    let reserve: f64 = (0..n_sites).filter(|&j| open(j)).map(|j| capacity(j) - load[j]).sum();
    let paired: f64 = pair_people.iter().sum();
    let summary = json!({
        "walking_demand": demand,
        "served": served,
        "unserved": (demand - served).max(0.0),
        "unserved_by_reason": {
            "no_network": unserved_by[0], "no_site_in_reach": unserved_by[1], "capacity": unserved_by[2],
        },
        "served_by_fallback": by_fallback,
        "served_within_t0": within_t0,
        "rescue_demand": rescue,
        "stations_open": stations.len(),
        "stations_new": new_stations,
        "modules_new": new_modules,
        "modules_left": cfg.modules_available.map(|m| m as i64 - new_modules as i64),
        "total_capacity": total_cap,
        "reserve": reserve,
        "coverage": ratio(served, demand),
        "timely_coverage": ratio(within_t0, demand),
        "peak_utilisation": if stations.is_empty() { Value::Null } else { json!((peak * 1e4).round() / 1e4) },
        "mean_walk_s": ratio(walk_total, paired),
        "redundancy_deficit": red_deficit,
        "structural_deficit": struct_deficit,
        "people_on_flagged_routes": flagged,
        "districts": r.districts.len(),
        "districts_without_network": districts.iter().filter(|d| !d["flags"].as_array().unwrap().is_empty()).count(),
        "candidate_sites": n_sites,
        "eligible_sites": r.eligible.iter().filter(|&&e| e).count(),
        "accessible_pairs": p.pairs.len(),
        "network": r.edge_stats,
    });

    // ---------- flood raster stats ----------
    let mut counts = [0usize; 6];
    for s in &r.state {
        counts[*s as usize] += 1;
    }
    let cell_km2 = g.cell * g.cell / 1e6;
    let area = |s: State| (counts[s as usize] as f64 * cell_km2 * 100.0).round() / 100.0;
    let flood_stats = json!({
        "area_km2": {
            "permanent_water": area(State::PermanentWater), "flooded": area(State::Flooded),
            "flooded_inferred": area(State::FloodedInferred), "at_risk": area(State::AtRisk),
            "unknown": area(State::Unknown), "dry": area(State::Dry),
        },
        "water_bodies": r.flood.as_ref().map(|f| f.components),
        "water_bodies_without_wse": r.flood.as_ref().map(|f| f.components_without_wse),
        "inferred_cells": r.flood.as_ref().map(|f| f.inferred_cells),
        "max_depth_m": r.flood.as_ref().map(|f| f.depth.iter().copied().filter(|d| d.is_finite()).fold(0f32, f32::max)),
    });

    // Say what it would take to place the rest.
    let mut warnings = r.warnings.0.clone();
    let mut warn = |code: &str, msg: String| warnings.push(json!({ "code": code, "message": msg }));
    if unserved_by[2] > 0.5 {
        let q = (0..n_sites).filter(|&j| r.eligible[j]).map(|j| r.sites[j].q).fold(0.0, f64::max);
        let more = if q > 0.0 { format!("; at least {} more modules", (unserved_by[2] / q).ceil()) } else { String::new() };
        let stock = if cfg.modules_available.is_some_and(|m| new_modules >= m) { "module stock used up" } else { "reachable sites full" };
        warn("UNSERVED_CAPACITY", format!("{:.0} people can reach a safe site but find no room ({stock}{more})", unserved_by[2]));
    }
    if unserved_by[1] > 0.5 {
        warn(
            "UNSERVED_OUT_OF_REACH",
            format!(
                "{:.0} people have no safe site within a {} min walk: they need transport",
                unserved_by[1],
                cfg.reach_s() / 60
            ),
        );
    }
    if unserved_by[0] > 0.5 {
        warn("UNSERVED_NO_NETWORK", format!("{:.0} people have no walkable street within {} m", unserved_by[0], cfg.snap_m));
    }
    if by_fallback > 0.5 {
        warn(
            "FALLBACK_USED",
            format!(
                "{by_fallback:.0} people walk longer than {} min or go to a site below min_station_capacity: the regular rules leave no room for them",
                cfg.t_max_s / 60
            ),
        );
    }

    let status = match r.milp.status {
        milp::Status::Optimal => "OPTIMAL",
        milp::Status::Feasible => "FEASIBLE",
        milp::Status::Partial => "PARTIAL",
        milp::Status::Infeasible => "INFEASIBLE",
    };
    let meta = &r.city.meta;
    let population = if r.req.districts.is_some() { assumptions::PopulationSource::Table } else { r.city.population_source };
    let flood_in = r.req.flood.as_ref();
    let json = json!({
        "status": status,
        "mode": cfg.mode,
        "variant": cfg.variant,
        "stages": r.milp.stages,
        "seconds": r1(r.seconds),
        "provenance": {
            "flood_map": r.flood_source,
            "flood_map_time": flood_in.and_then(|f| f.acquired.clone()),
            "dem": meta.get("terrain"),
            "reference_water": meta.get("water"),
            "buildings": meta.get("buildings"),
            "osm_walk_network": meta.get("walk_network"),
            "osm_sites": meta.get("sites"),
            "population": population.describe(),
            "population_data": meta.get("population").filter(|_| population == assumptions::PopulationSource::Ghsl),
            "crs": format!("EPSG:{}", g.utm.epsg()),
            "grid_m": g.cell,
        },
        "warnings": warnings,
        "prediction": r.prediction.map(|(p, ex)| json!({
            "model_version": p.manifest["model_version"],
            "exclusion_policy": p.manifest["exclusion_policy"],
            "scenario_type": p.manifest["scenario_type"],
            "reference_time": p.manifest["reference_time"],
            "vertical_datum_verified": false,
            "forecast_skill_validated": false,
            "terrain": p.manifest["terrain"]["dataset"],
            "areas_km2": p.manifest["areas_km2"],
            "gauges": p.gauges.iter().filter(|g| g.usable).map(|g| json!({
                "station_id": g.station_id, "name": g.name, "river": g.river, "stage_m": g.stage_m, "peak_h_m": g.peak_h_m,
            })).collect::<Vec<_>>(),
            "excluded_candidates": ex,
            "exclusion_note": "counts overlap (a site can hit several causes); access counts only sites not already excluded by a hazard; no fallback to V4 if the plan is infeasible",
        })),
        "data_gaps": assumptions::data_gaps(population, flood_in.is_some_and(|f| f.extent.is_some())),
        "limitations": LIMITATIONS,
        "summary": summary,
        "flood": flood_stats,
        "stations": stations,
        "assignments": assignment_rows,
        "districts": districts,
        "unavailable_sites": unavailable,
        "geojson": {
            "stations": collection(station_features),
            "assignments": collection(assignment_features),
            "districts": collection(district_features),
            "unavailable_sites": collection(unavailable_features),
        },
        "flood_raster": {
            "bounds": r.city.bbox,
            "legend": if r.prediction.is_some() {
                json!({
                    "PERMANENT_WATER": "#1f4e9c", "HIGH_RISK_V4": "#d7301f", "POTENTIAL_FLOOD_HAND": "#fd8d3c",
                    "UNKNOWN": "#9a9a9a", "CANDIDATE": "transparent",
                })
            } else {
                json!({
                    "PERMANENT_WATER": "#1f4e9c", "FLOODED": "#2f8cff", "FLOODED_INFERRED": "#7fd3ff",
                    "AT_RISK": "#ff9d2f", "UNKNOWN": "#9a9a9a", "DRY": "transparent",
                })
            },
        },
        "config": cfg,
    });
    Output { json, png: render_png(r) }
}

/// Flood-state raster resampled back to lon/lat for map overlays.
fn render_png(r: &Run) -> Vec<u8> {
    let g = &r.city.grid;
    let (w, h) = r.city.png_size;
    let [x0, y0, x1, y1] = r.city.bbox;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for row in 0..h {
        let lat = y1 - (row as f64 + 0.5) / h as f64 * (y1 - y0);
        for col in 0..w {
            let lon = x0 + (col as f64 + 0.5) / w as f64 * (x1 - x0);
            let Some(i) = g.cell_of(g.to_utm(lon, lat)) else { continue };
            let c: [u8; 4] = match r.state[i] {
                State::Dry => continue,
                State::PermanentWater => [0x1f, 0x4e, 0x9c, 200],
                // Predicted zones: red V4, orange HAND-only.
                State::Flooded if r.prediction.is_some() => [0xd7, 0x30, 0x1f, 190],
                State::AtRisk if r.prediction.is_some() => [0xfd, 0x8d, 0x3c, 160],
                State::Flooded => [0x2f, 0x8c, 0xff, 200],
                State::FloodedInferred => [0x7f, 0xd3, 0xff, 200],
                State::AtRisk => [0xff, 0x9d, 0x2f, 150],
                State::Unknown => [0x9a, 0x9a, 0x9a, 120],
            };
            let k = ((row * w + col) * 4) as usize;
            rgba[k..k + 4].copy_from_slice(&c);
        }
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    if let Ok(mut wr) = enc.write_header() {
        let _ = wr.write_image_data(&rgba);
    }
    out
}
