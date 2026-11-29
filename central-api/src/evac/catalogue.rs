//! Evacuation spots of a city, without a flood or a solve: every candidate site the
//! site rules accept (high enough above the river, large enough, near a street),
//! for the dashboard's "Sites" view. Who goes where comes from `respond` runs.

use serde_json::{json, Value};

use super::{config::Config, sites, CityData};

/// Usable evacuation spots in `aoi` (default: the city box), with counts of the
/// excluded candidates. `hand_m` is the height above the nearest stream (as in the site rule).
/// Whether a site stays dry at a given rise is not estimated here: `respond`
/// decides it from the flood edge (nearby ponds rise too), so ask a run.
pub fn catalogue(city: &CityData, cfg: &Config, aoi: Option<[f64; 4]>) -> Value {
    let g = &city.grid;
    let aoi = aoi.unwrap_or(city.bbox);
    let inside = |p: [f64; 2]| p[0] >= aoi[0] && p[0] <= aoi[2] && p[1] >= aoi[1] && p[1] <= aoi[3];
    let mut out = Vec::new();
    let (mut candidates, mut low, mut small, mut unsuitable, mut off_network) = (0, 0, 0, 0, 0);
    for s in city.osm_sites.iter().filter_map(|s| sites::Site::from_osm(s, g)).filter(|s| inside(s.lonlat)) {
        candidates += 1;
        let geo = sites::geo(&s, g, &city.dem, &city.hand, cfg);
        if let Some(why) = sites::rule_out(&s, &geo, cfg, false, true) {
            match why.split_whitespace().next() {
                Some("height") => low += 1,
                Some("capacity") => small += 1,
                _ => unsuitable += 1,
            }
            continue;
        }
        let comp = g.cell_of(s.xy).map_or(u32::MAX, |i| city.land[i]);
        let street = city.net.near(s.xy, cfg.snap_m).into_iter().any(|(node, _)| {
            let p = city.net.xy[node as usize];
            !city.net.adj[node as usize].is_empty() && (comp == u32::MAX || g.cell_of(p).map_or(u32::MAX, |i| city.land[i]) == comp)
        });
        if !street {
            off_network += 1;
            continue;
        }
        let r1 = |x: f64| (x * 10.0).round() / 10.0;
        out.push(json!({
            "id": s.id, "name": s.name, "kind": s.kind,
            "lon": s.lonlat[0], "lat": s.lonlat[1],
            "base_capacity": s.base.floor(), "module_capacity": s.q, "max_modules": s.max_modules,
            "capacity": (s.base + s.q * s.max_modules as f64).floor(),
            "ground_m": geo.ground_m.map(r1), "hand_m": geo.hand_m.map(r1),
        }));
    }
    let total: f64 = out.iter().map(|s| s["capacity"].as_f64().unwrap_or(0.0)).sum();
    let buildings: f64 = out.iter().map(|s| s["base_capacity"].as_f64().unwrap_or(0.0)).sum();
    json!({
        "aoi": aoi,
        "rules": {
            "plan_min_hand_m": cfg.plan_min_hand_m,
            "min_station_capacity": cfg.min_station_capacity,
            "freeboard_m": cfg.freeboard_m,
            "snap_m": cfg.snap_m,
        },
        "summary": {
            "candidates": candidates, "sites": out.len(),
            "capacity": total, "capacity_without_modules": buildings,
            "excluded": { "low": low, "small": small, "unsuitable": unsuitable, "off_network": off_network },
        },
        "sites": out,
    })
}
