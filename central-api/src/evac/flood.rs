//! Stage B (`respond`): per-cell flood state, water surface elevation (WSE) and
//! depth indicator, SAR blind-spot inference and the static AT_RISK margin (spec §4).

use serde::Serialize;

use super::grid::{label_components, nearest_seed, GridSpec, NEIGHBOURS4, NEIGHBOURS8};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[repr(u8)]
pub enum State {
    Dry = 0,
    PermanentWater = 1,
    Flooded = 2,
    Unknown = 3,
    FloodedInferred = 4,
    AtRisk = 5,
}

impl State {
    /// FLOODED* in the spec: observed or inferred flood.
    pub fn is_flood(self) -> bool {
        matches!(self, State::Flooded | State::FloodedInferred)
    }

    pub fn is_water(self) -> bool {
        matches!(self, State::Flooded | State::FloodedInferred | State::PermanentWater)
    }
}

pub struct FloodParams {
    pub gamma: f64,
    pub min_boundary_cells: usize,
    pub smooth_window: usize,
    pub max_depth_m: f64,
    pub infer_unknown: bool,
    pub infer_epsilon_m: f64,
    pub at_risk_dh_m: f64,
    pub at_risk_distance_m: f64,
}

/// Per-cell inputs, already on the working grid.
pub struct FloodInput<'a> {
    pub dem: &'a [f32],
    /// Reference (permanent) water.
    pub reference_water: &'a [bool],
    /// Observed flood extent; None in `plan`.
    pub flooded: Option<&'a [bool]>,
    /// SAR exclusion mask or no-data.
    pub unknown: &'a [bool],
}

pub struct FloodResult {
    pub state: Vec<State>,
    /// Water surface elevation, NaN where unknown or not water.
    pub wse: Vec<f32>,
    /// min(max_depth, max(0, WSE − z)), NaN where WSE is unknown.
    pub depth: Vec<f32>,
    pub components: usize,
    /// Water components without enough boundary cells (`depth_quality = none`).
    pub components_without_wse: usize,
    pub inferred_cells: usize,
}

/// Initial states by precedence PERMANENT_WATER > FLOODED > UNKNOWN > DRY.
pub fn base_states(g: &GridSpec, inp: &FloodInput) -> Vec<State> {
    (0..g.len())
        .map(|i| {
            if inp.reference_water[i] {
                State::PermanentWater
            } else if inp.flooded.is_some_and(|f| f[i]) {
                State::Flooded
            } else if inp.unknown[i] || !inp.dem[i].is_finite() {
                State::Unknown
            } else {
                State::Dry
            }
        })
        .collect()
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_unstable_by(f64::total_cmp);
    let m = v.len() / 2;
    if v.len() % 2 == 1 { v[m] } else { (v[m - 1] + v[m]) / 2.0 }
}

pub fn classify(g: &GridSpec, inp: &FloodInput, p: &FloodParams) -> FloodResult {
    let n = g.len();
    let mut state = base_states(g, inp);
    let z = |i: usize| inp.dem[i] as f64;

    // 1. Components of W = FLOODED ∪ PERMANENT_WATER.
    let (comp, ncomp) = label_components(g, |i| state[i].is_water());

    // 2. Boundary cells: a 4-neighbour is DRY (UNKNOWN does not count).
    let mut boundary: Vec<Vec<usize>> = vec![Vec::new(); ncomp];
    for i in 0..n {
        if comp[i] == u32::MAX || !z(i).is_finite() {
            continue;
        }
        let touches_dry = NEIGHBOURS4
            .iter()
            .any(|&(dr, dc)| g.offset(i, dr, dc).is_some_and(|k| state[k] == State::Dry));
        if touches_dry {
            boundary[comp[i] as usize].push(i);
        }
    }

    // 3. Drop shore outliers (buildings in the DSM): z > median + γ·1.4826·MAD.
    let mut seeds = Vec::new();
    let mut without_wse = 0;
    for cells in &boundary {
        let mut zs: Vec<f64> = cells.iter().map(|&i| z(i)).collect();
        if zs.is_empty() {
            without_wse += 1;
            continue;
        }
        let med = median(&mut zs);
        let mut dev: Vec<f64> = zs.iter().map(|v| (v - med).abs()).collect();
        let mad = median(&mut dev);
        let limit = med + p.gamma * 1.4826 * mad;
        let kept: Vec<usize> = cells.iter().copied().filter(|&i| z(i) <= limit).collect();
        if kept.len() < p.min_boundary_cells {
            without_wse += 1;
        } else {
            seeds.extend(kept);
        }
    }

    // 4. WSE = elevation of the nearest kept boundary cell of the same component,
    //    then a focal median over the window, inside the component.
    let src = nearest_seed(g, seeds, f64::INFINITY, |c, s| comp[c] == comp[s]);
    let raw: Vec<f32> =
        (0..n).map(|i| if src[i] == u32::MAX { f32::NAN } else { inp.dem[src[i] as usize] }).collect();
    let half = (p.smooth_window / 2) as i64;
    let mut wse = vec![f32::NAN; n];
    let mut window = Vec::with_capacity(p.smooth_window * p.smooth_window);
    for i in 0..n {
        if !raw[i].is_finite() {
            continue;
        }
        window.clear();
        for dr in -half..=half {
            for dc in -half..=half {
                if let Some(k) = g.offset(i, dr, dc) {
                    if comp[k] == comp[i] && raw[k].is_finite() {
                        window.push(raw[k] as f64);
                    }
                }
            }
        }
        wse[i] = median(&mut window) as f32;
    }

    // SAR blind spot: grow from FLOODED cells with a WSE into low UNKNOWN cells.
    let mut inferred_cells = 0;
    if p.infer_unknown && inp.flooded.is_some() {
        let mut stack: Vec<usize> =
            (0..n).filter(|&i| state[i] == State::Flooded && wse[i].is_finite()).collect();
        while let Some(c) = stack.pop() {
            for (dr, dc) in NEIGHBOURS8 {
                let Some(k) = g.offset(c, dr, dc) else { continue };
                if state[k] == State::Unknown && z(k).is_finite() && z(k) <= wse[c] as f64 + p.infer_epsilon_m {
                    state[k] = State::FloodedInferred;
                    wse[k] = wse[c];
                    inferred_cells += 1;
                    stack.push(k);
                }
            }
        }
    }

    // 5. Depth indicator.
    let depth: Vec<f32> = (0..n)
        .map(|i| {
            if state[i].is_water() && wse[i].is_finite() && z(i).is_finite() {
                (wse[i] as f64 - z(i)).clamp(0.0, p.max_depth_m) as f32
            } else {
                f32::NAN
            }
        })
        .collect();

    // Safety margin: land within Δh above the WSE of the nearest flood, up to the distance cap.
    if inp.flooded.is_some() {
        let frontier = (0..n).filter(|&i| {
            state[i].is_flood()
                && wse[i].is_finite()
                && NEIGHBOURS8.iter().any(|&(dr, dc)| {
                    g.offset(i, dr, dc).is_some_and(|k| matches!(state[k], State::Dry | State::Unknown))
                })
        });
        let st = state.clone();
        let reach = nearest_seed(g, frontier.collect::<Vec<_>>(), p.at_risk_distance_m, |c, s| {
            matches!(st[c], State::Dry | State::Unknown)
                && z(c).is_finite()
                && z(c) <= wse[s] as f64 + p.at_risk_dh_m
        });
        for i in 0..n {
            if reach[i] != u32::MAX && state[i] == State::Dry {
                state[i] = State::AtRisk;
            }
        }
    }

    FloodResult { state, wse, depth, components: ncomp, components_without_wse: without_wse, inferred_cells }
}

/// Seeds for "distance to flood" queries: FLOODED* cells next to anything else.
pub fn flood_frontier(g: &GridSpec, state: &[State]) -> Vec<usize> {
    (0..g.len())
        .filter(|&i| {
            state[i].is_flood()
                && NEIGHBOURS8.iter().any(|&(dr, dc)| g.offset(i, dr, dc).is_some_and(|k| !state[k].is_flood()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> FloodParams {
        FloodParams {
            gamma: 3.0,
            min_boundary_cells: 5,
            smooth_window: 7,
            max_depth_m: 10.0,
            infer_unknown: true,
            infer_epsilon_m: 0.0,
            at_risk_dh_m: 1.0,
            at_risk_distance_m: 1000.0,
        }
    }

    /// 8 rows × 12 cols, z = 100 + |col − 5|, cols 3–7 flooded.
    fn r2() -> (GridSpec, Vec<f32>, Vec<bool>) {
        let g = GridSpec::synthetic(12, 8, 20.0);
        let dem = (0..g.len()).map(|i| 100.0 + (g.rc(i).1 as f32 - 5.0).abs()).collect();
        let flooded = (0..g.len()).map(|i| (3..=7).contains(&g.rc(i).1)).collect();
        (g, dem, flooded)
    }

    fn run(g: &GridSpec, dem: &[f32], flooded: &[bool], unknown: &[bool]) -> FloodResult {
        let water = vec![false; g.len()];
        let inp = FloodInput { dem, reference_water: &water, flooded: Some(flooded), unknown };
        classify(g, &inp, &params())
    }

    fn at(g: &GridSpec, r: usize, c: usize) -> usize {
        r * g.w + c
    }

    #[test]
    fn r1_flat() {
        let g = GridSpec::synthetic(10, 10, 20.0);
        let dem = vec![100.0; g.len()];
        let flooded: Vec<bool> = (0..g.len()).map(|i| (3..7).contains(&g.rc(i).0) && (3..7).contains(&g.rc(i).1)).collect();
        let r = run(&g, &dem, &flooded, &vec![false; g.len()]);
        let i = at(&g, 5, 5);
        assert_eq!(r.wse[i], 100.0);
        assert_eq!(r.depth[i], 0.0);
    }

    #[test]
    fn r2_valley() {
        let (g, dem, flooded) = r2();
        let r = run(&g, &dem, &flooded, &vec![false; g.len()]);
        for row in 0..8 {
            for col in 3..=7 {
                assert_eq!(r.wse[at(&g, row, col)], 102.0);
            }
        }
        assert_eq!(r.depth[at(&g, 4, 4)], 1.0);
        assert_eq!(r.depth[at(&g, 4, 5)], 2.0);
    }

    #[test]
    fn r3_blind_spot() {
        let (g, mut dem, flooded) = r2();
        let mut unknown = vec![false; g.len()];
        for row in 0..8 {
            unknown[at(&g, row, 2)] = true;
            dem[at(&g, row, 2)] = if row < 4 { 101.5 } else { 102.5 };
        }
        let r = run(&g, &dem, &flooded, &unknown);
        assert_eq!(r.state[at(&g, 1, 2)], State::FloodedInferred);
        assert_eq!(r.wse[at(&g, 1, 2)], 102.0);
        assert_eq!(r.state[at(&g, 6, 2)], State::Unknown);
    }

    #[test]
    fn r4_at_risk() {
        let (g, dem, flooded) = r2();
        let r = run(&g, &dem, &flooded, &vec![false; g.len()]);
        assert_eq!(r.state[at(&g, 3, 8)], State::AtRisk);
        assert_eq!(r.state[at(&g, 3, 9)], State::Dry);
    }

    #[test]
    fn r5_outlier() {
        let (g, mut dem, flooded) = r2();
        dem[at(&g, 4, 7)] = 130.0;
        let r = run(&g, &dem, &flooded, &vec![false; g.len()]);
        assert_eq!(r.wse[at(&g, 4, 5)], 102.0);
        assert_eq!(r.wse[at(&g, 0, 3)], 102.0);
    }

    #[test]
    fn r6_too_few_boundary_cells() {
        let g = GridSpec::synthetic(10, 10, 20.0);
        let dem = vec![100.0; g.len()];
        let mut flooded = vec![false; g.len()];
        flooded[at(&g, 5, 5)] = true;
        flooded[at(&g, 5, 6)] = true;
        let mut unknown = vec![false; g.len()];
        // Surround with UNKNOWN except one side so only 1–2 boundary cells exist.
        for (r, c) in [(4, 5), (4, 6), (6, 5), (6, 6), (5, 4)] {
            unknown[at(&g, r, c)] = true;
        }
        let r = run(&g, &dem, &flooded, &unknown);
        assert!(r.wse[at(&g, 5, 5)].is_nan());
        assert_eq!(r.components_without_wse, 1);
        assert!(r.state[at(&g, 5, 5)].is_water());
    }
}
