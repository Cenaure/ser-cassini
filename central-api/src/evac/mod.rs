//! Evacuation-site detector (DETECTOR_ALGORITHM_SPEC v2.1).
//!
//! `prepare` loads a city's cached layers once (DEM, Sentinel-1 water, OSM
//! buildings / walk network / site candidates) onto the UTM working grid and
//! derives the static layers (HAND, banks, population: GHSL from ReliefGrid when
//! cached, else the OSM estimate). `run` executes one
//! request: flood state → network update → demand → sites → MILP → flow → output.

pub mod assumptions;
pub mod config;
pub mod demand;
pub mod flood;
pub mod flow;
pub mod grid;
pub mod hand;
pub mod milp;
pub mod network;
mod output;
pub mod sites;
pub mod utm;

use std::{collections::HashMap, fs, time::Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use self::{
    config::{Mode, Request, Variant},
    flood::State,
    grid::GridSpec,
    milp::Objective,
    network::{Snap, WalkNet},
};
use crate::{layers, osm, reliefgrid, vector};

pub use output::Output;

/// Static inputs of one city, built once.
pub struct CityData {
    pub bbox: [f64; 4],
    pub grid: GridSpec,
    pub dem: Vec<f32>,
    pub reference_water: Vec<bool>,
    /// Sentinel-1 no-data cells.
    pub nodata: Vec<bool>,
    pub hand: hand::Hand,
    /// HAND relative to the river only (reference water), for synthetic floods.
    pub hand_river: Vec<f32>,
    /// Land components separated by reference water.
    pub land: Vec<u32>,
    /// Estimated residents per cell.
    pub population: Vec<f32>,
    pub population_source: assumptions::PopulationSource,
    pub net: WalkNet,
    pub osm_sites: Vec<osm::OsmSite>,
    pub meta: Value,
    /// Lon/lat raster size for the flood-state PNG.
    pub png_size: (u32, u32),
}

/// Layer files the detector reads from the city cache.
pub const FILES: [&str; 5] = ["terrain_dem.tif", "water_mask.tif", "buildings.json", "walk_ways.json", "sites_osm.json"];

pub fn prepare(cfg: &layers::Config) -> Result<CityData> {
    let t = Instant::now();
    for f in FILES {
        if !cfg.path(f).exists() {
            bail!("missing layer {f}; build the city's layers first");
        }
    }
    let bbox = cfg.bbox;
    let g = GridSpec::for_bbox(bbox, cfg.res);
    let dem_ll = vector::Grid::read(&cfg.path("terrain_dem.tif"))?;
    let water_ll = vector::Grid::read(&cfg.path("water_mask.tif"))?;
    let dem = grid::resample_bilinear(&dem_ll, bbox, &g);
    let water = grid::resample_nearest(&water_ll, bbox, &g, 255);
    let reference_water: Vec<bool> = water.iter().map(|&w| w == 1).collect();
    let nodata: Vec<bool> = water.iter().map(|&w| w == 255).collect();
    println!("  evac: grid {}×{} @ {} m (EPSG:{})", g.w, g.h, g.cell, g.utm.epsg());

    let defaults = config::Config::default();
    let hand = hand::compute(&g, &dem, &reference_water, defaults.channel_area_km2 * 1e6);
    let hand_river = hand::compute(&g, &dem, &reference_water, f64::INFINITY).hand;
    let (land, _) = grid::label_components(&g, |i| !reference_water[i]);

    let buildings: Vec<osm::Building> = serde_json::from_slice(&fs::read(cfg.path("buildings.json"))?)?;
    let mut population = vec![0f32; g.len()];
    for b in &buildings {
        let ring: Vec<[f64; 2]> = b.ring.iter().map(|p| g.to_utm(p[0], p[1])).collect();
        let people = assumptions::residents(b, grid::ring_area(&ring));
        if people <= 0.0 {
            continue;
        }
        let n = ring.len() as f64;
        let c = ring.iter().fold([0.0, 0.0], |a, p| [a[0] + p[0] / n, a[1] + p[1] / n]);
        if let Some(i) = g.cell_of(c) {
            population[i] += people as f32;
        }
    }
    let total: f64 = population.iter().map(|&p| p as f64).sum();
    println!("  evac: estimated population {total:.0} from {} buildings", buildings.len());
    let mut population_source = assumptions::PopulationSource::OsmEstimate;
    if cfg.path("population_ghsl.json").exists() {
        let ghsl: reliefgrid::Cells = serde_json::from_slice(&fs::read(cfg.path("population_ghsl.json"))?)?;
        population = distribute(&g, &ghsl.cells, ghsl.cell_size, &population, &reference_water);
        population_source = assumptions::PopulationSource::Ghsl;
        let total: f64 = population.iter().map(|&p| p as f64).sum();
        println!("  evac: population {total:.0} from {} (OSM buildings as weights)", ghsl.dataset);
    }

    let ways: Vec<osm::WalkWay> = serde_json::from_slice(&fs::read(cfg.path("walk_ways.json"))?)?;
    let net = WalkNet::build(&ways, &g);
    println!("  evac: walk graph {} nodes, {} edges", net.xy.len(), net.edges.len());
    let osm_sites: Vec<osm::OsmSite> = serde_json::from_slice(&fs::read(cfg.path("sites_osm.json"))?)?;
    let aoi = cfg.aoi();
    println!("  evac: city prepared in {:.1}s", t.elapsed().as_secs_f64());
    Ok(CityData {
        bbox,
        grid: g,
        dem,
        reference_water,
        nodata,
        hand,
        hand_river,
        land,
        population,
        population_source,
        net,
        osm_sites,
        meta: layers::read_meta(cfg),
        png_size: (aoi.width, aoi.height),
    })
}

/// Spreads each GHSL cell's residents over the working-grid cells whose centres
/// fall inside it: in proportion to `weight` (the OSM estimate), evenly over land
/// where OSM has no dwellings, all on the centre cell if no centre falls inside.
fn distribute(g: &GridSpec, cells: &[[f64; 3]], cell_m: f64, weight: &[f32], water: &[bool]) -> Vec<f32> {
    let mut out = vec![0f32; g.len()];
    let half = cell_m / 2.0;
    // First (inclusive) and last (exclusive) grid index whose centre is in [a, b).
    let span = |a: f64, b: f64, n: usize| {
        let k = |v: f64| (v / g.cell - 0.5).ceil().clamp(0.0, n as f64) as usize;
        k(a)..k(b)
    };
    let mut members = Vec::new();
    for &[lon, lat, people] in cells {
        let [x, y] = g.to_utm(lon, lat);
        members.clear();
        for r in span(g.y0 - y - half, g.y0 - y + half, g.h) {
            members.extend(span(x - half - g.x0, x + half - g.x0, g.w).map(|c| r * g.w + c));
        }
        let osm: f64 = members.iter().map(|&i| weight[i] as f64).sum();
        let land = members.iter().filter(|&&i| !water[i]).count();
        if osm > 0.0 {
            for &i in &members {
                out[i] += (people * weight[i] as f64 / osm) as f32;
            }
        } else if land > 0 {
            for &i in members.iter().filter(|&&i| !water[i]) {
                out[i] += (people / land as f64) as f32;
            }
        } else if !members.is_empty() {
            for &i in &members {
                out[i] += (people / members.len() as f64) as f32;
            }
        } else if let Some(i) = g.cell_of([x, y]) {
            out[i] += people as f32;
        }
    }
    out
}

/// (Multi)Polygons from GeoJSON (Geometry, Feature or FeatureCollection) → UTM rings.
fn polygons(v: &Value, g: &GridSpec) -> Result<Vec<Vec<Vec<[f64; 2]>>>> {
    fn ring(r: &Value, g: &GridSpec) -> Result<Vec<[f64; 2]>> {
        r.as_array()
            .context("ring must be an array")?
            .iter()
            .map(|p| {
                let lon = p[0].as_f64().context("coordinate")?;
                let lat = p[1].as_f64().context("coordinate")?;
                Ok(g.to_utm(lon, lat))
            })
            .collect()
    }
    fn poly(c: &Value, g: &GridSpec) -> Result<Vec<Vec<[f64; 2]>>> {
        c.as_array().context("polygon must be an array of rings")?.iter().map(|r| ring(r, g)).collect()
    }
    fn walk(v: &Value, g: &GridSpec, out: &mut Vec<Vec<Vec<[f64; 2]>>>) -> Result<()> {
        match v["type"].as_str() {
            Some("FeatureCollection") => {
                for f in v["features"].as_array().context("features")? {
                    walk(f, g, out)?;
                }
            }
            Some("Feature") => walk(&v["geometry"], g, out)?,
            Some("Polygon") => out.push(poly(&v["coordinates"], g)?),
            Some("MultiPolygon") => {
                for p in v["coordinates"].as_array().context("coordinates")? {
                    out.push(poly(p, g)?);
                }
            }
            Some("GeometryCollection") => {
                for x in v["geometries"].as_array().context("geometries")? {
                    walk(x, g, out)?;
                }
            }
            other => bail!("flood GeoJSON: unsupported type {other:?} (need Polygon/MultiPolygon)"),
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(v, g, &mut out)?;
    Ok(out)
}

pub(crate) struct Warn(Vec<Value>);

impl Warn {
    pub fn add(&mut self, code: &str, msg: impl Into<String>) {
        self.0.push(json!({ "code": code, "message": msg.into() }));
    }
}

/// Everything stage I needs.
pub(crate) struct Run<'a> {
    pub city: &'a CityData,
    pub req: &'a Request,
    pub state: Vec<State>,
    pub flood: Option<flood::FloodResult>,
    pub flood_source: Option<String>,
    pub districts: Vec<demand::District>,
    pub district_snap: Vec<Option<Snap>>,
    pub sites: Vec<sites::Site>,
    pub site_geo: Vec<sites::SiteGeo>,
    pub site_status: Vec<sites::StatusResult>,
    pub eligible: Vec<bool>,
    pub ineligible: Vec<Option<String>>,
    pub pre_modules: Vec<Option<u32>>,
    pub problem: milp::Problem,
    /// MILP district index → index into `districts`.
    pub prob_districts: Vec<usize>,
    pub pair_flags: Vec<u8>,
    /// (district, site, people) kept from an earlier run.
    pub fixed: Vec<(usize, usize, f64)>,
    pub milp: milp::MilpResult,
    pub flow: Option<flow::FlowResult>,
    pub edge_stats: network::EdgeStats,
    pub warnings: Warn,
    pub seconds: f64,
}

pub fn run(city: &CityData, req: &Request) -> Result<Output> {
    let start = Instant::now();
    req.validate()?;
    let cfg = &req.config;
    let g = &city.grid;
    let mut warnings = Warn(Vec::new());
    let n = g.len();
    if cfg.mode == Mode::Respond && cfg.modules_available.is_none() {
        bail!("config.modules_available is required in respond (stock of new modules; 0 if none)");
    }

    // ---------- B: flood state ----------
    let mut flood_source = None;
    let (state, flood_res) = match cfg.mode {
        Mode::Plan => {
            let inp = flood::FloodInput { dem: &city.dem, reference_water: &city.reference_water, flooded: None, unknown: &city.nodata };
            (flood::base_states(g, &inp), None)
        }
        Mode::Respond => {
            let f = req.flood.as_ref().context("respond needs `flood` (extent GeoJSON or synthetic_rise_m)")?;
            let mut flooded = vec![false; n];
            if let Some(ext) = &f.extent {
                grid::rasterize(g, &polygons(ext, g)?, &mut flooded);
                flood_source = Some(f.source.clone().unwrap_or_else(|| "flood extent from request".into()));
            } else if let Some(rise) = f.synthetic_rise_m {
                for i in 0..n {
                    flooded[i] = !city.reference_water[i] && city.hand_river[i].is_finite() && (city.hand_river[i] as f64) <= rise;
                }
                flood_source = Some(format!("SYNTHETIC: river +{rise} m over HAND (not an observation)"));
                warnings.add("SYNTHETIC_FLOOD", format!("flood extent is a what-if (+{rise} m above the river), not a satellite observation"));
            } else {
                bail!("respond needs flood.extent (GeoJSON) or flood.synthetic_rise_m");
            }
            let mut unknown = city.nodata.clone();
            if let Some(ex) = &f.exclusion {
                grid::rasterize(g, &polygons(ex, g)?, &mut unknown);
            } else {
                warnings.add("NO_EXCLUSION_MASK", "no SAR exclusion mask: no cells excluded");
            }
            warnings.add("NO_LIKELIHOOD", "no flood likelihood layer: confidence is null");
            match f.acquired.as_deref().map(chrono::DateTime::parse_from_rfc3339) {
                Some(Ok(t)) => {
                    let age_h = (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_minutes() as f64 / 60.0;
                    if age_h > cfg.max_map_age_h {
                        warnings.add("STALE_FLOOD_MAP", format!("flood map is {age_h:.1} h old (max {} h)", cfg.max_map_age_h));
                    }
                }
                Some(Err(e)) => bail!("flood.acquired: {e}"),
                None if f.synthetic_rise_m.is_none() => warnings.add("FLOOD_TIME_UNKNOWN", "flood.acquired not given"),
                None => {}
            }
            let params = flood::FloodParams {
                gamma: cfg.gamma,
                min_boundary_cells: cfg.min_boundary_cells,
                smooth_window: cfg.smooth_window,
                max_depth_m: cfg.max_depth_m,
                infer_unknown: cfg.infer_unknown,
                infer_epsilon_m: cfg.infer_epsilon_m,
                at_risk_dh_m: cfg.at_risk_dh_m,
                at_risk_distance_m: cfg.at_risk_distance_m,
            };
            let inp = flood::FloodInput { dem: &city.dem, reference_water: &city.reference_water, flooded: Some(&flooded), unknown: &unknown };
            let r = flood::classify(g, &inp, &params);
            if !r.state.iter().any(|s| s.is_flood()) {
                warnings.add("NO_FLOOD_IN_AOI", "the flood extent does not cover any land cell of the city grid");
            }
            if r.state.iter().all(|s| s.is_water()) {
                warnings.add("FLOOD_COVERS_AOI", "the whole grid is water");
            }
            if r.components_without_wse > 0 {
                warnings.add("DEPTH_QUALITY_NONE", format!("{} water bodies have too few shore cells for a WSE", r.components_without_wse));
            }
            (r.state.clone(), Some(r))
        }
    };

    // Distance to, and WSE of, the nearest FLOODED* cell.
    let (dist_to_flood, nearest_wse, near_tunnel) = if let Some(fr) = &flood_res {
        let frontier = flood::flood_frontier(g, &state);
        let radius = cfg.at_risk_distance_m.max(cfg.demand_buffer_m).max(cfg.tunnel_buffer_m);
        let src = grid::nearest_seed(g, frontier, radius, |_, _| true);
        let mut d = vec![f32::INFINITY; n];
        let mut w = vec![f32::NAN; n];
        for i in 0..n {
            if state[i].is_flood() {
                d[i] = 0.0;
                w[i] = fr.wse[i];
            } else if src[i] != u32::MAX {
                let s = src[i] as usize;
                d[i] = network::dist(g.center(i), g.center(s)) as f32;
                if (d[i] as f64) <= cfg.at_risk_distance_m {
                    w[i] = fr.wse[s];
                }
            }
        }
        let t: Vec<bool> = d.iter().map(|&x| (x as f64) <= cfg.tunnel_buffer_m).collect();
        (Some(d), Some(w), Some(t))
    } else {
        (None, None, None)
    };

    // ---------- D: network flood update ----------
    let layers = match (&flood_res, &near_tunnel) {
        (Some(fr), Some(t)) => Some(network::FloodLayers { state: &state, depth: &fr.depth, near_flood_tunnel: t }),
        _ => None,
    };
    let (edges, edge_stats) = network::update_edges(&city.net, g, &city.dem, layers.as_ref(), cfg);
    let mut live_degree = vec![0u32; city.net.xy.len()];
    for (e, s) in city.net.edges.iter().zip(&edges) {
        if s.open {
            live_degree[e.a as usize] += 1;
            live_degree[e.b as usize] += 1;
        }
    }

    // ---------- E: districts and demand ----------
    let aoi = req.aoi.unwrap_or(city.bbox);
    let in_aoi = |xy: [f64; 2], margin_m: f64| {
        let [lon, lat] = g.to_lonlat(xy);
        let dlat = margin_m / 111_000.0;
        let dlon = dlat / lat.to_radians().cos();
        lon >= aoi[0] - dlon && lon <= aoi[2] + dlon && lat >= aoi[1] - dlat && lat <= aoi[3] + dlat
    };
    let fc = dist_to_flood.as_ref().map(|d| demand::FloodContext { state: &state, dist_to_flood: d });
    let mut districts = match &req.districts {
        Some(rows) => demand::from_table(rows, g, &city.land, fc.as_ref(), cfg),
        None => demand::from_raster(g, &city.population, &city.land, fc.as_ref(), cfg),
    };
    districts.retain(|d| in_aoi(d.xy, 0.0) && (d.demand > 0.0 || d.rescue > 0.0));
    if districts.is_empty() {
        warnings.add("NO_DEMAND", "no population with walking demand in the AOI");
    }

    // Snap to the nearest live node in the same land component, without crossing water.
    let crosses_water = |a: [f64; 2], b: [f64; 2]| {
        network::sample(&[a, b], cfg.edge_sample_m).into_iter().any(|p| g.cell_of(p).is_some_and(|i| state[i].is_water()))
    };
    let snap = |xy: [f64; 2], comp: u32| -> Option<Snap> {
        city.net.near(xy, cfg.snap_m).into_iter().find_map(|(node, d)| {
            let p = city.net.xy[node as usize];
            let node_comp = g.cell_of(p).map_or(u32::MAX, |i| city.land[i]);
            let ok = live_degree[node as usize] > 0 && (comp == u32::MAX || node_comp == comp) && !crosses_water(xy, p);
            ok.then(|| Snap { node, dist_m: d, access_s: d / cfg.walk_speed_mps })
        })
    };
    let district_snap: Vec<Option<Snap>> = districts.iter().map(|d| snap(d.xy, d.comp)).collect();

    // ---------- F: sites ----------
    let reach_m = cfg.t_max_s as f64 * cfg.walk_speed_mps;
    let mut site_list: Vec<sites::Site> = city.osm_sites.iter().filter_map(|s| sites::Site::from_osm(s, g)).collect();
    site_list.extend(req.sites.iter().map(|r| sites::Site::from_row(r, g)));
    let pre: HashMap<&str, u32> = req.preinstalled.iter().map(|p| (p.site.as_str(), p.modules)).collect();
    site_list.retain(|s| in_aoi(s.xy, reach_m) || pre.contains_key(s.id.as_str()));
    if site_list.is_empty() {
        warnings.add("NO_CANDIDATES", "no candidate sites in the AOI");
    }
    let site_geo: Vec<sites::SiteGeo> = site_list.iter().map(|s| sites::geo(s, g, &city.dem, &city.hand, cfg)).collect();
    let sf = nearest_wse.as_ref().map(|w| sites::SiteFlood { state: &state, nearest_wse: w });
    let site_status: Vec<sites::StatusResult> = site_list
        .iter()
        .zip(&site_geo)
        .map(|(s, geo)| sites::status(geo, s, g, req.site_status.get(&s.id).copied(), sf.as_ref(), cfg))
        .collect();
    // Why a usable-status site is not a candidate (None = eligible).
    let ineligible: Vec<Option<String>> = site_list
        .iter()
        .zip(&site_geo)
        .map(|(s, geo)| {
            if !s.suitable.unwrap_or(cfg.assume_osm_sites_suitable) {
                return Some("not suitable".into());
            }
            if let (Mode::Plan, Some(min)) = (cfg.mode, cfg.plan_min_hand_m) {
                if !geo.hand_m.is_some_and(|h| h >= min) {
                    let h = geo.hand_m.map_or("unknown".into(), |h| format!("{h:.1} m"));
                    return Some(format!("height above river {h} < plan_min_hand_m {min} m"));
                }
            }
            if let Some(min) = cfg.min_station_capacity {
                let cap = s.base + s.q * s.max_modules as f64;
                if cap < min && !pre.contains_key(s.id.as_str()) {
                    return Some(format!("capacity {cap:.0} < min_station_capacity {min:.0}"));
                }
            }
            None
        })
        .collect();
    let eligible: Vec<bool> = ineligible
        .iter()
        .zip(&site_status)
        .map(|(why, st)| why.is_none() && cfg.usable_statuses.contains(&st.status))
        .collect();
    for (s, st) in site_list.iter().zip(&site_status) {
        if st.conflict {
            warnings.add(
                "MANUAL_STATUS_CONFLICT",
                format!("site {} reported operational but data says: {}", s.id, st.reason.clone().unwrap_or_default()),
            );
        }
    }
    for p in &req.preinstalled {
        if !site_list.iter().any(|s| s.id == p.site) {
            warnings.add("UNKNOWN_PREINSTALLED_SITE", format!("preinstalled site {} is not a known candidate", p.site));
        }
    }
    if !eligible.iter().any(|&e| e) {
        warnings.add("NO_ELIGIBLE_SITE", "no candidate site is eligible");
    }
    let pre_modules: Vec<Option<u32>> = site_list.iter().map(|s| pre.get(s.id.as_str()).copied()).collect();
    let site_snap: Vec<Option<Snap>> = site_list
        .iter()
        .zip(&eligible)
        .map(|(s, &e)| if e { snap(s.xy, g.cell_of(s.xy).map_or(u32::MAX, |i| city.land[i])) } else { None })
        .collect();
    let unsnapped = site_snap.iter().zip(&eligible).filter(|(s, e)| **e && s.is_none()).count();
    if unsnapped > 0 {
        warnings.add("SITES_OFF_NETWORK", format!("{unsnapped} eligible sites have no walkable node within {} m", cfg.snap_m));
    }

    // ---------- D: accessibility ----------
    let mut access = network::accessibility(&city.net, &edges, &district_snap, &site_snap, cfg.t_max_s);
    if let Some(k) = cfg.max_sites_per_district {
        // Keep the k fastest pairs plus every pair an exact flow over all pairs uses.
        // Capacity is tight in dense areas and people must spread to sites further
        // away, which "k nearest" alone cuts off. Two capacity scenarios: buildings
        // only (modules may be scarce) and every module installed.
        let demand: Vec<i64> = districts.iter().map(|d| d.demand as i64).collect();
        let all: Vec<(usize, usize, u32)> = access.iter().map(|a| (a.i, a.j, a.t)).collect();
        let mut used = vec![false; all.len()];
        // The two flows are independent: run them side by side (the push recurses,
        // hence the stack size of the evacuation thread).
        let flows: Vec<flow::FlowResult> = std::thread::scope(|sc| {
            let jobs: Vec<_> = [false, true]
                .into_iter()
                .map(|with_modules| {
                    let capacity: Vec<i64> = site_list
                        .iter()
                        .enumerate()
                        .map(|(j, s)| {
                            let m = if with_modules { s.max_modules.max(pre_modules[j].unwrap_or(0)) } else { pre_modules[j].unwrap_or(0) };
                            if eligible[j] { (s.base + s.q * m as f64) as i64 } else { 0 }
                        })
                        .collect();
                    let (demand, all) = (&demand, &all);
                    std::thread::Builder::new()
                        .stack_size(256 << 20)
                        .spawn_scoped(sc, move || {
                            flow::assign(&flow::FlowInput {
                                demand,
                                capacity: &capacity,
                                reserve_free: None,
                                pairs: all,
                                t0: cfg.t0_s,
                                reserve_before_late: true,
                            })
                        })
                        .expect("spawn flow thread")
                })
                .collect();
            jobs.into_iter().map(|j| j.join().expect("flow thread panicked")).collect()
        });
        for f in flows {
            for (u, x) in used.iter_mut().zip(f.flow) {
                *u |= x > 0;
            }
        }
        let mut by_d: HashMap<usize, Vec<(network::Access, bool)>> = HashMap::new();
        for (a, u) in access.drain(..).zip(used) {
            by_d.entry(a.i).or_default().push((a, u));
        }
        for (_, mut v) in by_d {
            v.sort_by_key(|(a, _)| (a.t, a.j));
            access.extend(v.into_iter().enumerate().filter(|(r, (_, used))| *r < k || *used).map(|(_, (a, _))| a));
        }
        access.sort_by_key(|a| (a.i, a.j));
        let dropped = all.len() - access.len();
        if dropped > 0 {
            warnings.add(
                "PAIRS_PRUNED",
                format!(
                    "kept the {k} fastest sites per district plus pairs used by the full-capacity flow \
                     ({dropped} of {} pairs dropped; config.max_sites_per_district = null keeps all)",
                    all.len()
                ),
            );
        }
    }

    // ---------- G: MILP ----------
    // People placed by an earlier run stay where they are if the site is still eligible.
    let mut fixed = Vec::new();
    let mut fixed_by_district = vec![0.0; districts.len()];
    let mut fixed_by_site = vec![0.0; site_list.len()];
    for fa in &req.fixed_assignments {
        let i = districts.iter().position(|d| d.id == fa.district);
        let j = site_list.iter().position(|s| s.id == fa.site);
        let (Some(i), Some(j)) = (i, j) else { continue };
        if eligible[j] {
            let take = fa.people.min(districts[i].demand - fixed_by_district[i]).max(0.0).round();
            fixed_by_district[i] += take;
            fixed_by_site[j] += take;
            fixed.push((i, j, take));
        }
    }
    let prob_districts: Vec<usize> = (0..districts.len()).filter(|&i| districts[i].demand - fixed_by_district[i] > 0.0).collect();
    let pidx: HashMap<usize, usize> = prob_districts.iter().enumerate().map(|(k, &i)| (i, k)).collect();
    let pairs: Vec<(milp::Pair, u8)> =
        access.iter().filter_map(|a| pidx.get(&a.i).map(|&k| (milp::Pair { i: k, j: a.j, t: a.t }, a.flags))).collect();
    let salvage: u32 = if cfg.salvage_lost_modules {
        (0..site_list.len()).filter(|&j| !eligible[j]).filter_map(|j| pre_modules[j]).sum()
    } else {
        0
    };
    if cfg.mode == Mode::Plan && cfg.modules_available.is_none() {
        warnings.add("NO_MODULE_LIMIT", "modules_available not set: the plan may open as many modules as fit");
    }
    let mut problem = milp::Problem {
        demand: prob_districts.iter().map(|&i| districts[i].demand - fixed_by_district[i]).collect(),
        sites: site_list
            .iter()
            .enumerate()
            .map(|(j, s)| milp::Site {
                base: s.base,
                q: s.q,
                max_modules: s.max_modules,
                eligible: eligible[j],
                group: site_geo[j].group,
                pre_modules: pre_modules[j],
                fixed_load: fixed_by_site[j],
            })
            .collect(),
        pairs: pairs.iter().map(|p| p.0).collect(),
        t0: cfg.t0_s,
        rho: cfg.rho(),
        redundancy: (cfg.mode == Mode::Plan || cfg.redundancy_in_respond).then_some((cfg.redundancy_groups, cfg.kappa)),
        modules_available: cfg.modules_available.map(|m| m + salvage),
        max_new_stations: cfg.max_new_stations,
        order: cfg.order(),
        targets: None,
        time_limit_s: cfg.timeout_s,
    };
    let mut milp_res = if cfg.variant == Variant::ResourceFirst {
        let t = &cfg.targets;
        let mut rf = problem.clone();
        rf.targets = Some(milp::Targets {
            max_unserved: t.max_unserved,
            alpha: t.alpha,
            max_redundancy: t.max_redundancy,
            max_reserve: t.max_reserve,
            beta: t.beta,
        });
        let r = milp::solve(&rf);
        if r.status == milp::Status::Infeasible || r.solution.is_none() {
            warnings.add("TARGETS_INFEASIBLE", "resource-first targets cannot be met; returning the service-first solution");
            problem.order = config::Config { variant: Variant::ServiceFirst, ..cfg.clone() }.order();
            milp::solve(&problem)
        } else {
            problem = rf;
            r
        }
    } else {
        milp::solve(&problem)
    };
    if milp_res.status == milp::Status::Feasible {
        warnings.add("NOT_PROVEN_OPTIMAL", "time limit reached in at least one stage; values are the best found");
    }
    if milp_res.solution.is_none() {
        milp_res.status = milp::Status::Partial;
    }

    // ---------- H: exact assignment ----------
    let flow_res = milp_res.solution.as_ref().map(|sol| flow::assign_for(&problem, sol));
    if let (Some(f), milp::Status::Optimal) = (&flow_res, milp_res.status) {
        let value = |o: Objective| milp_res.stages.iter().find(|s| s.objective == o).and_then(|s| s.value);
        for (o, fv) in [(Objective::Unserved, f.unserved), (Objective::Reserve, f.reserve), (Objective::Late, f.late), (Objective::Walk, f.walk)] {
            if let Some(mv) = value(o) {
                // 0.5 as in the spec, plus what the 1e-6 relative locks of earlier
                // stages let the continuous y shift (up to T_max per person for walk).
                let slack: f64 = milp_res.stages.iter().filter_map(|s| s.value).map(|v| 1e-6 * v.abs().max(1.0)).sum();
                let tol = 0.5 + if o == Objective::Walk { slack * cfg.t_max_s as f64 } else { slack };
                if (mv - fv as f64).abs() > tol {
                    warnings.add("FLOW_MILP_MISMATCH", format!("{o:?}: MILP {mv} vs flow {fv} (bug)"));
                }
            }
        }
    }

    let run = Run {
        city,
        req,
        state,
        flood: flood_res,
        flood_source,
        districts,
        district_snap,
        sites: site_list,
        site_geo,
        site_status,
        eligible,
        ineligible,
        pre_modules,
        problem,
        prob_districts,
        pair_flags: pairs.iter().map(|p| p.1).collect(),
        fixed,
        milp: milp_res,
        flow: flow_res,
        edge_stats,
        warnings,
        seconds: start.elapsed().as_secs_f64(),
    };
    Ok(output::build(&run))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 100 m GHSL cell over 20 m grid cells covers 5×5 of them.
    #[test]
    fn ghsl_cell_spread_by_osm_weight_then_land() {
        let g = GridSpec::for_bbox([14.40, 50.07, 14.41, 50.08], 20.0);
        let ll = g.to_lonlat([g.x0 + 110.0, g.y0 - 110.0]);
        let cell = [[ll[0], ll[1], 100.0]];
        let idx = |r: usize, c: usize| r * g.w + c;

        let mut weight = vec![0f32; g.len()];
        weight[idx(3, 3)] = 3.0;
        weight[idx(7, 7)] = 1.0;
        weight[idx(9, 9)] = 50.0; // outside the cell
        let water = vec![false; g.len()];
        let p = distribute(&g, &cell, 100.0, &weight, &water);
        assert!((p[idx(3, 3)] - 75.0).abs() < 1e-3);
        assert!((p[idx(7, 7)] - 25.0).abs() < 1e-3);
        assert_eq!(p[idx(9, 9)], 0.0);

        let mut water = vec![false; g.len()];
        water[idx(5, 5)] = true;
        let p = distribute(&g, &cell, 100.0, &vec![0f32; g.len()], &water);
        assert_eq!(p[idx(5, 5)], 0.0);
        assert!((p[idx(3, 4)] - 100.0 / 24.0).abs() < 1e-3);
        assert_eq!(p.iter().filter(|&&v| v > 0.0).count(), 24);
        assert!((p.iter().sum::<f32>() - 100.0).abs() < 1e-3);
    }
}
