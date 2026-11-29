//! Stage E: districts and walking demand (spec §6 "Districts" and "Demand").

use std::collections::HashMap;

use super::{
    config::{Config, DemandRule, DistrictRow, Mode},
    flood::State,
    grid::GridSpec,
};

pub struct District {
    pub id: String,
    pub xy: [f64; 2],
    /// Land component (split by reference water); u32::MAX on water.
    pub comp: u32,
    pub population: f64,
    /// People in FLOODED / FLOODED_INFERRED cells: reported, not routed.
    pub rescue: f64,
    /// P_i (walking demand, whole people).
    pub demand: f64,
}

/// Flood context for `respond`.
pub struct FloodContext<'a> {
    pub state: &'a [State],
    /// Metres to the nearest FLOODED* cell (∞ beyond the search radius).
    pub dist_to_flood: &'a [f32],
    /// Predicted flood (not in the spec): the water has not arrived yet, so
    /// residents of FLOODED* cells walk out instead of waiting for rescue.
    pub pre_event: bool,
}

/// Which share of a cell's residents walks: (rescue, walking). In `plan`, only
/// residents below `plan_demand_max_hand_m` above the river (`hand`; no data
/// counts as low) walk.
fn split(cfg: &Config, flood: Option<&FloodContext>, hand: &[f32], i: Option<usize>, pop: f64) -> (f64, f64) {
    if cfg.mode == Mode::Plan {
        let low = match (cfg.plan_demand_max_hand_m, i) {
            (Some(max), Some(i)) => !(hand[i] as f64 >= max),
            _ => true,
        };
        return (0.0, if low { pop } else { 0.0 });
    }
    let Some(f) = flood else { return (0.0, pop) };
    let Some(i) = i else { return (0.0, 0.0) };
    if f.state[i].is_flood() {
        return if f.pre_event { (0.0, pop) } else { (pop, 0.0) };
    }
    let exposed = f.state[i] == State::AtRisk || f.dist_to_flood[i] as f64 <= cfg.demand_buffer_m;
    match cfg.demand {
        DemandRule::AllResidents => (0.0, pop),
        DemandRule::Buffer if exposed => (0.0, pop),
        DemandRule::Buffer => (0.0, 0.0),
    }
}

/// Population raster aggregated to `district_cell_m` blocks, split by land component.
pub fn from_raster(
    g: &GridSpec,
    pop: &[f32],
    comp: &[u32],
    flood: Option<&FloodContext>,
    hand: &[f32],
    cfg: &Config,
) -> Vec<District> {
    let b = (cfg.district_cell_m / g.cell).round().max(1.0) as usize;
    struct Acc {
        pop: f64,
        rescue: f64,
        walk: f64,
        sx: f64,
        sy: f64,
    }
    let mut acc: HashMap<(usize, usize, u32), Acc> = HashMap::new();
    for i in 0..g.len() {
        let p = pop[i] as f64;
        if p <= 0.0 {
            continue;
        }
        let (r, c) = g.rc(i);
        let (rescue, walk) = split(cfg, flood, hand, Some(i), p);
        let [x, y] = g.center(i);
        let a = acc.entry((r / b, c / b, comp[i])).or_insert(Acc { pop: 0.0, rescue: 0.0, walk: 0.0, sx: 0.0, sy: 0.0 });
        a.pop += p;
        a.rescue += rescue;
        a.walk += walk;
        a.sx += x * p;
        a.sy += y * p;
    }
    let mut out: Vec<District> = acc
        .into_iter()
        .map(|((br, bc, k), a)| District {
            id: if k == u32::MAX { format!("d{br}_{bc}_w") } else { format!("d{br}_{bc}_{k}") },
            xy: [a.sx / a.pop, a.sy / a.pop],
            comp: k,
            population: a.pop.round(),
            rescue: a.rescue.round(),
            demand: (cfg.need_share * a.walk).round(),
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// District table: each row uses the state of its point.
pub fn from_table(
    rows: &[DistrictRow],
    g: &GridSpec,
    comp: &[u32],
    flood: Option<&FloodContext>,
    hand: &[f32],
    cfg: &Config,
) -> Vec<District> {
    rows.iter()
        .map(|r| {
            let xy = g.to_utm(r.lon, r.lat);
            let cell = g.cell_of(xy);
            let (rescue, walk) = split(cfg, flood, hand, cell, r.population);
            District {
                id: r.id.clone(),
                xy,
                comp: cell.map_or(u32::MAX, |i| comp[i]),
                population: r.population,
                rescue: rescue.round(),
                demand: (cfg.need_share * walk).round(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evac::grid::label_components;

    #[test]
    fn river_splits_district_and_keeps_population() {
        // One 200 m block (10×10 cells) with a river down column 5.
        let g = GridSpec::synthetic(10, 10, 20.0);
        let water: Vec<bool> = (0..g.len()).map(|i| g.rc(i).1 == 5).collect();
        let (comp, n) = label_components(&g, |i| !water[i]);
        assert_eq!(n, 2);
        let pop: Vec<f32> = (0..g.len()).map(|i| if water[i] { 0.0 } else { 1.5 }).collect();
        let d = from_raster(&g, &pop, &comp, None, &vec![0.0; g.len()], &Config { mode: Mode::Plan, ..Default::default() });
        assert_eq!(d.len(), 2);
        assert_eq!(d.iter().map(|x| x.population).sum::<f64>(), 135.0);
    }

    #[test]
    fn flooded_district_is_rescue() {
        let g = GridSpec::synthetic(10, 10, 20.0);
        let comp = vec![0; g.len()];
        let mut state = vec![State::Dry; g.len()];
        state[55] = State::Flooded;
        let dist: Vec<f32> = (0..g.len()).map(|i| if i == 55 { 0.0 } else { 100.0 }).collect();
        let fc = FloodContext { state: &state, dist_to_flood: &dist, pre_event: false };
        let [lon, lat] = g.to_lonlat(g.center(55));
        let rows = [DistrictRow { id: "a".into(), lon, lat, population: 40.0 }];
        let d = from_table(&rows, &g, &comp, Some(&fc), &vec![0.0; g.len()], &Config::default());
        assert_eq!((d[0].rescue, d[0].demand), (40.0, 0.0));
        // A predicted flood has not arrived: the same residents walk.
        let fc = FloodContext { pre_event: true, ..fc };
        let d = from_table(&rows, &g, &comp, Some(&fc), &vec![0.0; g.len()], &Config::default());
        assert_eq!((d[0].rescue, d[0].demand), (0.0, 40.0));
    }

    #[test]
    fn plan_demand_only_below_hand_cut() {
        let g = GridSpec::synthetic(10, 10, 20.0);
        let comp = vec![0; g.len()];
        let pop = vec![1.0f32; g.len()];
        // Columns 0–4 lie 2 m above the river, 5–9 lie 8 m above it.
        let hand: Vec<f32> = (0..g.len()).map(|i| if g.rc(i).1 < 5 { 2.0 } else { 8.0 }).collect();
        let cfg = Config { mode: Mode::Plan, ..Default::default() };
        let d = from_raster(&g, &pop, &comp, None, &hand, &cfg);
        assert_eq!(d.iter().map(|x| x.population).sum::<f64>(), 100.0);
        assert_eq!(d.iter().map(|x| x.demand).sum::<f64>(), 50.0);
        let all = Config { plan_demand_max_hand_m: None, ..cfg };
        assert_eq!(from_raster(&g, &pop, &comp, None, &hand, &all).iter().map(|x| x.demand).sum::<f64>(), 100.0);
    }
}
