//! V4 / V5 inundation screening on the working grid (DETECTOR V4/V5 spec §5–6).
//! Fixed parameters; the numerics follow the archived reference scripts
//! (`detector_v4_gedtm30.py`, `detector_v5.py`) so a single-gauge run reproduces them.

use std::{cmp::Ordering, collections::BinaryHeap, collections::VecDeque};

use serde::Serialize;

use crate::evac::grid::{GridSpec, NEIGHBOURS4, NEIGHBOURS8};

/// The frozen V4 moderate / V5 parameters (spec §5.1). Never tuned per city.
#[derive(Clone, Debug, Serialize)]
pub struct Params {
    pub model: &'static str,
    pub profile_step_m: f64,
    pub profile_search_radius_m: f64,
    pub profile_percentile: f64,
    pub profile_seed_distance_penalty: f64,
    pub profile_median_window_samples: usize,
    pub profile_gaussian_sigma_samples: f64,
    pub connectivity: u8,
    pub terrain_filter_window_cells: usize,
    pub terrain_filter_percentile: f64,
    pub terrain_residual_tolerance_m: f64,
    pub terrain_lowering_cap_m: f64,
    pub terrain_correction_corridor_m: f64,
    pub stage_margin_m: f64,
    pub hand_channel_lowering_m: f64,
    pub hand_corridor_m: f64,
}

pub const PARAMS: Params = Params {
    model: "v4_moderate",
    profile_step_m: 20.0,
    profile_search_radius_m: 75.0,
    profile_percentile: 20.0,
    profile_seed_distance_penalty: 0.00015,
    profile_median_window_samples: 15,
    profile_gaussian_sigma_samples: 12.0,
    connectivity: 4,
    terrain_filter_window_cells: 5,
    terrain_filter_percentile: 25.0,
    terrain_residual_tolerance_m: 1.0,
    terrain_lowering_cap_m: 8.0,
    terrain_correction_corridor_m: 1000.0,
    stage_margin_m: 0.5,
    hand_channel_lowering_m: 0.1,
    hand_corridor_m: 3000.0,
};

/// Cells connected (4-neighbour) to a seed through cells with `terrain ≤ stage`.
/// An isolated depression behind higher ground stays dry.
pub fn connected_flood(g: &GridSpec, stage: &[f32], terrain: &[f32], seeds: &[bool], valid: &[bool]) -> Vec<bool> {
    let n = g.len();
    let eligible = |i: usize| valid[i] && terrain[i] <= stage[i];
    let mut out = vec![false; n];
    let mut queue: VecDeque<usize> = (0..n).filter(|&i| seeds[i] && eligible(i)).collect();
    for &i in &queue {
        out[i] = true;
    }
    while let Some(c) = queue.pop_front() {
        for (dr, dc) in NEIGHBOURS4 {
            if let Some(k) = g.offset(c, dr, dc) {
                if !out[k] && eligible(k) {
                    out[k] = true;
                    queue.push_back(k);
                }
            }
        }
    }
    out
}

/// Local percentile in a `size`×`size` window, edges replicated (scipy
/// `percentile_filter(mode='nearest')`), no-data skipped. Rank as scipy:
/// ⌊n·p/100⌋ of the sorted window, so a complete window matches the legacy filter.
pub fn percentile_filter(g: &GridSpec, z: &[f32], size: usize, percentile: f64) -> Vec<f32> {
    let half = (size / 2) as i64;
    let (w, h) = (g.w as i64, g.h as i64);
    let mut out = vec![f32::NAN; g.len()];
    let mut win: Vec<f32> = Vec::with_capacity(size * size);
    for (i, o) in out.iter_mut().enumerate() {
        if !z[i].is_finite() {
            continue;
        }
        let (r, c) = g.rc(i);
        win.clear();
        for dr in -half..=half {
            let rr = (r as i64 + dr).clamp(0, h - 1) as usize;
            for dc in -half..=half {
                let cc = (c as i64 + dc).clamp(0, w - 1) as usize;
                let v = z[rr * g.w + cc];
                if v.is_finite() {
                    win.push(v);
                }
            }
        }
        let rank = ((win.len() as f64 * percentile / 100.0) as usize).min(win.len() - 1);
        let (_, v, _) = win.select_nth_unstable_by(rank, f32::total_cmp);
        *o = *v;
    }
    out
}

/// V4 moderate terrain lowering: min(cap, max(0, z − q − tol)) inside the river
/// corridor, 0 elsewhere and on no-data. A sensitivity scenario for urban height
/// artefacts, not a reconstruction of the ground.
pub fn terrain_correction(z: &[f32], q: &[f32], dist_m: &[f32], p: &Params) -> Vec<f32> {
    z.iter()
        .zip(q)
        .zip(dist_m)
        .map(|((&z, &q), &d)| {
            if z.is_finite() && q.is_finite() && (d as f64) <= p.terrain_correction_corridor_m {
                ((z - q) as f64 - p.terrain_residual_tolerance_m).clamp(0.0, p.terrain_lowering_cap_m) as f32
            } else {
                0.0
            }
        })
        .collect()
}

#[derive(PartialEq)]
struct Low(f64, usize);
impl Eq for Low {}
impl Ord for Low {
    fn cmp(&self, o: &Self) -> Ordering {
        // Min-heap on (value, index), the tuple order of Python's heapq.
        o.0.total_cmp(&self.0).then(o.1.cmp(&self.1))
    }
}
impl PartialOrd for Low {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// Stream outlet of every cell (spec §6 steps 3–4, `drainage` in detector_v5.py):
/// priority-flood from stream cells and the outer grid edge on `cond`, then D8
/// steepest strict descent on the filled surface (metric step length), else the
/// priority-flood parent. Cells draining to the grid edge get `None`.
pub fn drainage_outlets(g: &GridSpec, cond: &[f32], stream: &[bool]) -> Vec<Option<u32>> {
    let n = g.len();
    let valid = |i: usize| cond[i].is_finite();
    let mut filled = vec![f64::INFINITY; n];
    let mut parent = vec![u32::MAX; n];
    let mut out: Vec<Option<u32>> = vec![None; n];
    let mut seen = vec![false; n];
    let mut heap = BinaryHeap::new();
    for i in 0..n {
        let (r, c) = g.rc(i);
        let edge = r == 0 || c == 0 || r == g.h - 1 || c == g.w - 1;
        if valid(i) && (stream[i] || edge) {
            filled[i] = cond[i] as f64;
            seen[i] = true;
            if stream[i] {
                out[i] = Some(i as u32);
            }
            heap.push(Low(cond[i] as f64, i));
        }
    }
    let mut order = Vec::with_capacity(n);
    while let Some(Low(v, c)) = heap.pop() {
        order.push(c);
        for (dr, dc) in NEIGHBOURS8 {
            let Some(k) = g.offset(c, dr, dc) else { continue };
            if seen[k] || !valid(k) {
                continue;
            }
            seen[k] = true;
            filled[k] = v.max(cond[k] as f64);
            parent[k] = c as u32;
            heap.push(Low(filled[k], k));
        }
    }
    // Each target (strictly lower neighbour or parent) was popped earlier, so its
    // outlet is final: the propagation is acyclic.
    for &i in &order {
        if stream[i] || parent[i] == u32::MAX {
            continue;
        }
        let mut best = parent[i] as usize;
        let mut slope = 0.0;
        for (dr, dc) in NEIGHBOURS8 {
            let Some(k) = g.offset(i, dr, dc) else { continue };
            if !valid(k) {
                continue;
            }
            let d = g.cell * ((dr * dr + dc * dc) as f64).sqrt();
            let s = (filled[i] - filled[k]) / d;
            if s > slope {
                slope = s;
                best = k;
            }
        }
        out[i] = out[best];
    }
    out
}

/// Everything one scenario produces, on the working grid.
pub struct Masks {
    pub valid: Vec<bool>,
    /// Connected baseline water proxy B (raw terrain, baseline stage).
    pub baseline: Vec<bool>,
    /// Raw-terrain peak, no correction or margin (diagnostic).
    pub raw_peak: Vec<bool>,
    pub v4: Vec<bool>,
    pub hand: Vec<bool>,
    pub v5: Vec<bool>,
    pub correction_m: Vec<f32>,
    /// max(0, stage + margin − corrected terrain) inside V4; NaN elsewhere. A scenario proxy.
    pub depth_m: Vec<f32>,
}

/// Inputs of one run: terrain and the stage surfaces from the gauged river profile.
pub struct ModelInput<'a> {
    pub z: &'a [f32],
    /// Precomputed `percentile_filter(z, 5, 25)` (depends on the terrain only).
    pub q: &'a [f32],
    pub base_h: &'a [f32],
    pub peak_h: &'a [f32],
    /// Distance to the nearest sample of a gauged river, m.
    pub dist_m: &'a [f32],
    pub seeds: &'a [bool],
    /// Rasterised gauged centerlines (all touched).
    pub centerline: &'a [bool],
}

/// The stage-independent part of a run: terrain correction and HAND drainage depend
/// only on the terrain and the baseline stage, so the frames of an animation share it.
pub struct Static {
    pub valid: Vec<bool>,
    pub baseline: Vec<bool>,
    pub correction_m: Vec<f32>,
    pub z_corr: Vec<f32>,
    pub stream: Vec<bool>,
    pub outlet: Vec<Option<u32>>,
}

/// Flood at one scenario stage on top of [`Static`].
pub struct Flood {
    pub v4: Vec<bool>,
    pub hand: Vec<bool>,
    pub depth_m: Vec<f32>,
}

pub fn prepare(g: &GridSpec, inp: &ModelInput, p: &Params) -> Static {
    let n = g.len();
    let valid: Vec<bool> = inp.z.iter().map(|v| v.is_finite()).collect();
    let baseline = connected_flood(g, inp.base_h, inp.z, inp.seeds, &valid);
    let correction_m = terrain_correction(inp.z, inp.q, inp.dist_m, p);
    let z_corr: Vec<f32> = inp.z.iter().zip(&correction_m).map(|(z, c)| z - c).collect();
    // HAND on the original terrain; only the stream cells are lowered.
    let stream: Vec<bool> = (0..n).map(|i| valid[i] && (inp.centerline[i] || inp.seeds[i])).collect();
    let lower = p.hand_channel_lowering_m as f32;
    let cond: Vec<f32> = (0..n)
        .map(|i| if stream[i] { inp.z[i].min(inp.base_h[i] - lower) } else { inp.z[i] })
        .collect();
    let outlet = drainage_outlets(g, &cond, &stream);
    Static { valid, baseline, correction_m, z_corr, stream, outlet }
}

/// V4 and HAND for the stage surface `peak_h` (without margin).
pub fn flood_at(g: &GridSpec, st: &Static, inp: &ModelInput, peak_h: &[f32], p: &Params) -> Flood {
    let n = g.len();
    let margin = p.stage_margin_m as f32;
    let stage: Vec<f32> = peak_h.iter().map(|h| h + margin).collect();
    let v4 = connected_flood(g, &stage, &st.z_corr, inp.seeds, &st.valid);
    // Threshold peakH[outlet] + margin = ref + rise + margin with ref = baseH[outlet]
    // (identical to the legacy median rise when one gauge sets a constant rise).
    let hand: Vec<bool> = (0..n)
        .map(|i| {
            st.stream[i]
                || (st.valid[i]
                    && (inp.dist_m[i] as f64) <= p.hand_corridor_m
                    && st.outlet[i].is_some_and(|o| {
                        let t = peak_h[o as usize] + margin;
                        inp.base_h[o as usize].is_finite() && t.is_finite() && inp.z[i] <= t
                    }))
        })
        .collect();
    let depth_m = (0..n)
        .map(|i| if v4[i] { (stage[i] - st.z_corr[i]).max(0.0) } else { f32::NAN })
        .collect();
    Flood { v4, hand, depth_m }
}

#[cfg(test)]
pub fn run(g: &GridSpec, inp: &ModelInput, p: &Params) -> Masks {
    let st = prepare(g, inp, p);
    run_with(g, st, inp, p)
}

pub fn run_with(g: &GridSpec, st: Static, inp: &ModelInput, p: &Params) -> Masks {
    let raw_peak = connected_flood(g, inp.peak_h, inp.z, inp.seeds, &st.valid);
    let Flood { v4, hand, depth_m } = flood_at(g, &st, inp, inp.peak_h, p);
    let v5: Vec<bool> = v4.iter().zip(&hand).map(|(a, b)| *a || *b).collect();
    Masks { valid: st.valid, baseline: st.baseline, raw_peak, v4, hand, v5, correction_m: st.correction_m, depth_m }
}

/// Mutually exclusive placement zones (spec §7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Zone {
    /// ~K: not reliably modelled. Review required.
    Unknown = 0,
    /// K ∧ V4.
    HighRisk = 1,
    /// K ∧ V5 ∧ ¬V4 (HAND only).
    PotentialFlood = 2,
    /// K ∧ ¬V5. Eligible for further checks only, not certified safe.
    Candidate = 3,
}

pub fn zones(m: &Masks, covered: &[bool]) -> Vec<Zone> {
    (0..m.valid.len())
        .map(|i| match (covered[i], m.v4[i], m.v5[i]) {
            (false, _, _) => Zone::Unknown,
            (true, true, _) => Zone::HighRisk,
            (true, false, true) => Zone::PotentialFlood,
            (true, false, false) => Zone::Candidate,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(w: usize, h: usize) -> GridSpec {
        GridSpec::synthetic(w, h, 20.0)
    }

    #[test]
    fn isolated_basin_behind_ridge_stays_dry() {
        // Cols: 0 river (seed), 1–2 low, 3 ridge, 4–5 low basin.
        let g = grid(6, 3);
        let z: Vec<f32> = (0..g.len()).map(|i| [100.0, 101.0, 101.0, 110.0, 100.0, 100.0][g.rc(i).1]).collect();
        let seeds: Vec<bool> = (0..g.len()).map(|i| g.rc(i).1 == 0).collect();
        let valid = vec![true; g.len()];
        let f = connected_flood(&g, &vec![105.0; g.len()], &z, &seeds, &valid);
        for i in 0..g.len() {
            assert_eq!(f[i], g.rc(i).1 < 3, "cell {:?}", g.rc(i));
        }
    }

    #[test]
    fn diagonal_only_path_is_not_connected() {
        // Seed at (0,0); only (1,1) is low, touching the seed diagonally.
        let g = grid(3, 3);
        let mut z = vec![120.0f32; g.len()];
        z[0] = 100.0;
        z[4] = 100.0;
        let mut seeds = vec![false; g.len()];
        seeds[0] = true;
        let f = connected_flood(&g, &vec![105.0; g.len()], &z, &seeds, &vec![true; g.len()]);
        assert!(f[0] && !f[4]);
    }

    #[test]
    fn larger_stage_is_superset() {
        let g = grid(20, 20);
        let z: Vec<f32> = (0..g.len()).map(|i| { let (r, c) = g.rc(i); 100.0 + ((r * 7 + c * 13) % 11) as f32 }).collect();
        let seeds: Vec<bool> = (0..g.len()).map(|i| g.rc(i).1 == 0).collect();
        let valid = vec![true; g.len()];
        let a = connected_flood(&g, &vec![104.0; g.len()], &z, &seeds, &valid);
        let b = connected_flood(&g, &vec![106.0; g.len()], &z, &seeds, &valid);
        assert!(a.iter().zip(&b).all(|(a, b)| !a || *b));
        assert!(b.iter().filter(|&&x| x).count() > a.iter().filter(|&&x| x).count());
    }

    #[test]
    fn percentile_matches_scipy_rank() {
        // 5×5 window of 0..25: scipy percentile_filter(…, 25, size=5) gives rank 6 → 6.
        let g = grid(5, 5);
        let z: Vec<f32> = (0..25).map(|v| v as f32).collect();
        let q = percentile_filter(&g, &z, 5, 25.0);
        assert_eq!(q[12], 6.0);
        // No-data is skipped, not treated as a value.
        let mut z2 = z.clone();
        z2[0] = f32::NAN;
        z2[1] = f32::NAN;
        let q2 = percentile_filter(&g, &z2, 5, 25.0);
        assert!(q2[12].is_finite() && q2[0].is_nan());
    }

    #[test]
    fn correction_capped_and_only_in_corridor() {
        let z = vec![150.0, 150.0, 104.0, f32::NAN];
        let q = vec![100.0, 100.0, 100.0, 100.0];
        let d = vec![500.0, 1500.0, 500.0, 0.0];
        let c = terrain_correction(&z, &q, &d, &PARAMS);
        assert_eq!(c, vec![8.0, 0.0, 3.0, 0.0]);
    }

    /// V-valley draining south to a stream in col 5, plus a closed outer catchment.
    fn valley() -> (GridSpec, Vec<f32>, Vec<bool>) {
        let g = grid(11, 12);
        let z: Vec<f32> = (0..g.len())
            .map(|i| { let (r, c) = g.rc(i); 100.0 + (c as f32 - 5.0).abs() + 0.05 * r as f32 })
            .collect();
        let stream: Vec<bool> = (0..g.len()).map(|i| g.rc(i).1 == 5).collect();
        (g, z, stream)
    }

    #[test]
    fn hand_outlets_resolve_to_stream_cells() {
        let (g, z, stream) = valley();
        let out = drainage_outlets(&g, &z, &stream);
        let i = 6 * g.w + 3; // two cells west of the stream
        let o = out[i].expect("drains to the stream") as usize;
        assert!(stream[o]);
        // Grid-edge cells that are not streams stay unassigned only if they drain off-grid.
        assert_eq!(out[6 * g.w + 5], Some((6 * g.w + 5) as u32));
    }

    #[test]
    fn boundary_catchment_unassigned_and_nodata_not_traversed() {
        let (g, mut z, stream) = valley();
        // Wall of no-data at col 8: east of it cannot drain to the stream.
        for r in 0..g.h {
            z[r * g.w + 8] = f32::NAN;
        }
        let out = drainage_outlets(&g, &z, &stream);
        assert_eq!(out[6 * g.w + 9], None);
        assert_eq!(out[6 * g.w + 8], None);
    }

    #[test]
    fn flats_terminate() {
        let g = grid(8, 8);
        let z = vec![100.0f32; g.len()];
        let mut stream = vec![false; g.len()];
        stream[3 * g.w + 3] = true;
        let out = drainage_outlets(&g, &z, &stream);
        assert!(out.iter().all(|o| o.is_none_or(|o| stream[o as usize])));
    }

    #[test]
    fn v5_superset_and_zones_exclusive() {
        let (g, z, stream) = valley();
        let base = vec![100.5f32; g.len()];
        let peak = vec![102.0f32; g.len()];
        let q = percentile_filter(&g, &z, 5, 25.0);
        let dist: Vec<f32> = (0..g.len()).map(|i| (g.rc(i).1 as f32 - 5.0).abs() * 20.0).collect();
        let m = run(&g, &ModelInput { z: &z, q: &q, base_h: &base, peak_h: &peak, dist_m: &dist, seeds: &stream, centerline: &stream }, &PARAMS);
        assert!(m.v4.iter().zip(&m.v5).all(|(a, b)| !a || *b));
        assert!(m.hand.iter().zip(&m.v5).all(|(a, b)| !a || *b));
        let covered: Vec<bool> = (0..g.len()).map(|i| g.rc(i).0 != 0).collect();
        let zs = zones(&m, &covered);
        for i in 0..g.len() {
            let want = if !covered[i] { Zone::Unknown } else if m.v4[i] { Zone::HighRisk } else if m.v5[i] { Zone::PotentialFlood } else { Zone::Candidate };
            assert_eq!(zs[i], want);
        }
        // Margin applied once: stage 102 + 0.5 floods |c − 5| ≤ 2 (z ≤ 102.5 minus the slope term).
        assert!(m.v4[6 * g.w + 3] && !m.v4[6 * g.w + 2]);
    }
}
