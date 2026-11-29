//! Stage C (`plan`): Height Above Nearest Drainage and river banks, used to put
//! candidate sites into risk groups g_j = (HAND band, bank) (spec §5).
//! Static per city, so it is computed once and cached with the other inputs.

use std::{cmp::Ordering, collections::BinaryHeap};

use super::grid::{label_components, GridSpec, NEIGHBOURS8};

pub struct Hand {
    /// Metres above the channel cell the D8 path drains to; NaN on no-data.
    pub hand: Vec<f32>,
    /// Land component after removing channels (dilated 1 cell) and reference water.
    pub bank: Vec<u32>,
    /// D8 flow accumulation, m² of the grid draining through each cell.
    pub drained_m2: Vec<f32>,
}

#[derive(PartialEq)]
struct Low(f64, usize);
impl Eq for Low {}
impl Ord for Low {
    fn cmp(&self, o: &Self) -> Ordering {
        // BinaryHeap is a max-heap: invert for lowest-first.
        o.0.total_cmp(&self.0).then(o.1.cmp(&self.1))
    }
}
impl PartialOrd for Low {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// Small increment that makes every filled flat drain (priority-flood + ε).
const EPS: f64 = 1e-4;

pub fn compute(g: &GridSpec, dem: &[f32], reference_water: &[bool], channel_area_m2: f64) -> Hand {
    let n = g.len();
    let z = |i: usize| dem[i] as f64;
    let valid = |i: usize| dem[i].is_finite();

    // Priority-flood: outlets are valid cells on the grid edge or next to no-data.
    let mut filled = vec![f64::NAN; n];
    let mut seen = vec![false; n];
    let mut heap = BinaryHeap::new();
    for i in (0..n).filter(|&i| valid(i)) {
        let edge = NEIGHBOURS8.iter().any(|&(dr, dc)| g.offset(i, dr, dc).is_none_or(|k| !valid(k)));
        if edge {
            seen[i] = true;
            filled[i] = z(i);
            heap.push(Low(z(i), i));
        }
    }
    let mut order = Vec::with_capacity(n); // ascending filled elevation
    while let Some(Low(f, c)) = heap.pop() {
        order.push(c);
        for (dr, dc) in NEIGHBOURS8 {
            let Some(k) = g.offset(c, dr, dc) else { continue };
            if seen[k] || !valid(k) {
                continue;
            }
            seen[k] = true;
            filled[k] = z(k).max(f + EPS);
            heap.push(Low(filled[k], k));
        }
    }

    // D8 steepest descent on the filled surface; None = drains off the grid.
    let down: Vec<Option<usize>> = (0..n)
        .map(|i| {
            if !valid(i) {
                return None;
            }
            let mut best: Option<(f64, usize)> = None;
            for (dr, dc) in NEIGHBOURS8 {
                let Some(k) = g.offset(i, dr, dc) else { continue };
                if !valid(k) || filled[k] >= filled[i] {
                    continue;
                }
                let slope = (filled[i] - filled[k]) / ((dr * dr + dc * dc) as f64).sqrt();
                if best.is_none_or(|(s, _)| slope > s) {
                    best = Some((slope, k));
                }
            }
            best.map(|(_, k)| k)
        })
        .collect();

    // Flow accumulation (cells), upstream first.
    let mut acc = vec![1u32; n];
    for &c in order.iter().rev() {
        if let Some(d) = down[c] {
            acc[d] += acc[c];
        }
    }
    let min_cells = (channel_area_m2 / (g.cell * g.cell)).ceil() as u32;
    let channel: Vec<bool> = (0..n).map(|i| valid(i) && (acc[i] >= min_cells || reference_water[i])).collect();

    // HAND along the D8 path, downstream first.
    let mut drain = vec![f64::NAN; n];
    for &c in &order {
        drain[c] = if channel[c] { z(c) } else { down[c].map_or(z(c), |d| drain[d]) };
    }
    let hand = (0..n)
        .map(|i| if valid(i) { (z(i) - drain[i]).max(0.0) as f32 } else { f32::NAN })
        .collect();

    // Banks: land minus channels dilated by one cell and reference water.
    let mut blocked: Vec<bool> = (0..n).map(|i| !valid(i) || reference_water[i]).collect();
    for i in (0..n).filter(|&i| channel[i]) {
        blocked[i] = true;
        for (dr, dc) in NEIGHBOURS8 {
            if let Some(k) = g.offset(i, dr, dc) {
                blocked[k] = true;
            }
        }
    }
    let (bank, _) = label_components(g, |i| !blocked[i]);
    let drained_m2 = acc.iter().map(|&a| (a as f64 * g.cell * g.cell) as f32).collect();
    Hand { hand, bank, drained_m2 }
}

/// Index of the HAND band for bin edges `bands` (e.g. [2, 5, 10] → 0..=3).
pub fn band(hand: f64, bands: &[f64]) -> u32 {
    bands.iter().filter(|&&b| hand >= b).count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valley_hand() {
        // V-shaped valley draining south: z = 100 + |col − 10| + 0.1·(rows − row).
        let g = GridSpec::synthetic(21, 40, 20.0);
        let dem: Vec<f32> =
            (0..g.len()).map(|i| { let (r, c) = g.rc(i); 100.0 + (c as f32 - 10.0).abs() + 0.1 * (40 - r) as f32 }).collect();
        let water = vec![false; g.len()];
        let h = compute(&g, &dem, &water, 30.0 * 400.0); // channel: ≥ 30 cells (only the valley floor)
        let i = 30 * g.w + 10;
        assert!(h.hand[i] < 0.01);
        assert!((h.hand[30 * g.w + 15] - 5.0).abs() < 0.6, "{}", h.hand[30 * g.w + 15]);
        // Both slopes are separate banks.
        assert_ne!(h.bank[30 * g.w + 2], h.bank[30 * g.w + 18]);
    }
}
