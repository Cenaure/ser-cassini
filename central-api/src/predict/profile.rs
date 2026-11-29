//! River geometry and the longitudinal stage profile (spec §4.2).
//!
//! OSM ways are chained into main stems per river name and oriented downstream →
//! upstream. Each stem is sampled every 20 m; the 20th percentile of the terrain
//! within 75 m, median-filtered, made monotone (isotonic) and Gaussian-smoothed
//! gives an upstream elevation proxy. Gauges anchor it: the stage at a sample is
//! the proxy plus an offset that is interpolated along chainage between gauges
//! (one gauge = the legacy `H_g + u_smooth − u_smooth[gauge]`).

use std::collections::HashMap;

use crate::{evac::grid::GridSpec, osm::RiverWay};

use super::model::Params;

/// One oriented centerline in UTM metres, downstream → upstream.
#[derive(Clone, Debug)]
pub struct River {
    pub name: Option<String>,
    pub line: Vec<[f64; 2]>,
}

impl River {
    pub fn length_m(&self) -> f64 {
        self.line.windows(2).map(|w| dist(w[0], w[1])).sum()
    }
}

pub fn dist(a: [f64; 2], b: [f64; 2]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// Stems shorter than this are dropped (bits of a river clipped by the bbox).
const MIN_STEM_M: f64 = 1000.0;

/// Main stems of every named river (unnamed ways form one group): the longest
/// downstream path through the group's ways, then again over what is left, until
/// only short pieces remain (side arms, bits clipped by the bbox).
pub fn main_stems(ways: &[RiverWay], g: &GridSpec) -> Vec<River> {
    let mut groups: HashMap<Option<String>, Vec<&RiverWay>> = HashMap::new();
    for w in ways {
        groups.entry(w.name.clone()).or_default().push(w);
    }
    let mut keys: Vec<_> = groups.keys().cloned().collect();
    keys.sort();
    let mut out = Vec::new();
    for name in keys {
        let mut left: Vec<Vec<[f64; 2]>> =
            groups[&name].iter().map(|w| w.pts.iter().map(|p| g.to_utm(p[0], p[1])).collect()).collect();
        loop {
            let Some((path, len)) = longest_path(&left) else { break };
            if len < MIN_STEM_M {
                break;
            }
            let mut line: Vec<[f64; 2]> = Vec::new();
            for &k in &path {
                let pts = &left[k];
                let skip = usize::from(line.last().is_some_and(|l| dist(*l, pts[0]) < 0.5));
                line.extend_from_slice(&pts[skip..]);
            }
            line.reverse(); // OSM draws rivers downstream; the profile runs upstream.
            out.push(River { name: name.clone(), line });
            let used: std::collections::HashSet<usize> = path.into_iter().collect();
            left = left.into_iter().enumerate().filter(|(k, _)| !used.contains(k)).map(|(_, w)| w).collect();
        }
    }
    out
}

/// Longest chain of ways where each starts where the previous ends (flow
/// direction). Returns the way indices and the chain length.
fn longest_path(ways: &[Vec<[f64; 2]>]) -> Option<(Vec<usize>, f64)> {
    if ways.is_empty() {
        return None;
    }
    let key = |p: [f64; 2]| ((p[0] * 2.0).round() as i64, (p[1] * 2.0).round() as i64); // 0.5 m
    let mut starting: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (k, w) in ways.iter().enumerate() {
        starting.entry(key(w[0])).or_default().push(k);
    }
    let len: Vec<f64> = ways.iter().map(|w| w.windows(2).map(|s| dist(s[0], s[1])).sum()).collect();
    // best[k] = longest chain starting with way k; cycles (bad data) are cut.
    let mut best: Vec<Option<(f64, Option<usize>)>> = vec![None; ways.len()];
    let mut on_stack = vec![false; ways.len()];
    fn visit(
        k: usize,
        ways: &[Vec<[f64; 2]>],
        len: &[f64],
        starting: &HashMap<(i64, i64), Vec<usize>>,
        key: &dyn Fn([f64; 2]) -> (i64, i64),
        best: &mut Vec<Option<(f64, Option<usize>)>>,
        on_stack: &mut Vec<bool>,
    ) -> f64 {
        if let Some((l, _)) = best[k] {
            return l;
        }
        on_stack[k] = true;
        let mut b = (len[k], None);
        for &n in starting.get(&key(*ways[k].last().unwrap())).into_iter().flatten() {
            if on_stack[n] {
                continue;
            }
            let l = len[k] + visit(n, ways, len, starting, key, best, on_stack);
            if l > b.0 {
                b = (l, Some(n));
            }
        }
        on_stack[k] = false;
        best[k] = Some(b);
        b.0
    }
    let mut top = (0.0, 0);
    for k in 0..ways.len() {
        let l = visit(k, ways, &len, &starting, &key, &mut best, &mut on_stack);
        if l > top.0 {
            top = (l, k);
        }
    }
    let mut path = vec![top.1];
    while let Some((_, Some(n))) = best[*path.last().unwrap()] {
        if path.contains(&n) {
            break;
        }
        path.push(n);
    }
    Some((path, top.0))
}

/// Points every `step` m along the line from its start (numpy `arange(0, L, step)`),
/// with their chainage.
pub fn resample(line: &[[f64; 2]], step: f64) -> Vec<([f64; 2], f64)> {
    let mut cum = vec![0.0];
    for w in line.windows(2) {
        cum.push(cum.last().unwrap() + dist(w[0], w[1]));
    }
    let total = *cum.last().unwrap();
    let mut out = Vec::new();
    let mut seg = 0;
    let mut s = 0.0;
    while s < total {
        while seg + 1 < cum.len() - 1 && cum[seg + 1] < s {
            seg += 1;
        }
        let (a, b) = (line[seg], line[seg + 1]);
        let l = cum[seg + 1] - cum[seg];
        let t = if l > 0.0 { (s - cum[seg]) / l } else { 0.0 };
        out.push(([a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])], s));
        s += step;
    }
    out
}

/// numpy `quantile` with linear interpolation.
pub fn quantile(v: &mut [f64], q: f64) -> f64 {
    v.sort_unstable_by(f64::total_cmp);
    let pos = q * (v.len() - 1) as f64;
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    v[lo] + (v[hi] - v[lo]) * (pos - lo as f64)
}

/// scipy `median_filter(size, mode='nearest')` in 1-D.
pub fn median_filter(v: &[f64], size: usize) -> Vec<f64> {
    let half = (size / 2) as i64;
    let n = v.len() as i64;
    let mut win = Vec::with_capacity(size);
    (0..n)
        .map(|i| {
            win.clear();
            win.extend((i - half..=i + half).map(|k| v[k.clamp(0, n - 1) as usize]));
            win.sort_unstable_by(f64::total_cmp);
            win[win.len() / 2]
        })
        .collect()
}

/// Isotonic (non-decreasing) least-squares fit, pool adjacent violators.
pub fn isotonic_increasing(v: &[f64]) -> Vec<f64> {
    let mut blocks: Vec<(f64, usize)> = Vec::new(); // (mean, count)
    for &x in v {
        blocks.push((x, 1));
        while blocks.len() > 1 && blocks[blocks.len() - 2].0 > blocks[blocks.len() - 1].0 {
            let (m2, c2) = blocks.pop().unwrap();
            let (m1, c1) = blocks.pop().unwrap();
            blocks.push(((m1 * c1 as f64 + m2 * c2 as f64) / (c1 + c2) as f64, c1 + c2));
        }
    }
    blocks.into_iter().flat_map(|(m, c)| std::iter::repeat_n(m, c)).collect()
}

/// scipy `gaussian_filter1d(sigma, mode='nearest')` (truncate 4).
pub fn gaussian_filter(v: &[f64], sigma: f64) -> Vec<f64> {
    let r = (4.0 * sigma + 0.5) as i64;
    let w: Vec<f64> = (-r..=r).map(|x| (-0.5 * (x as f64 / sigma).powi(2)).exp()).collect();
    let sum: f64 = w.iter().sum();
    let n = v.len() as i64;
    (0..n)
        .map(|i| (-r..=r).zip(&w).map(|(k, wk)| v[(i + k).clamp(0, n - 1) as usize] * wk).sum::<f64>() / sum)
        .collect()
}

/// A river sampled for the profile: only samples with valid terrain within the radius.
pub struct Profile {
    pub river: usize,
    pub pts: Vec<[f64; 2]>,
    pub chainage_m: Vec<f64>,
    /// Smoothed monotone upstream elevation proxy.
    pub u_smooth: Vec<f64>,
    /// Grid cell of each sample's river seed.
    pub seeds: Vec<usize>,
}

pub fn profile(river_idx: usize, river: &River, g: &GridSpec, z: &[f32], p: &Params) -> Option<Profile> {
    let r = p.profile_search_radius_m;
    let (mut pts, mut chain, mut u, mut seeds) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut vals = Vec::new();
    for (pt, s) in resample(&river.line, p.profile_step_m) {
        vals.clear();
        let mut seed: Option<(f64, usize)> = None;
        for i in g.cells_in_box([pt[0] - r, pt[1] - r], [pt[0] + r, pt[1] + r]) {
            let d2 = (g.center(i)[0] - pt[0]).powi(2) + (g.center(i)[1] - pt[1]).powi(2);
            if d2 > r * r || !z[i].is_finite() {
                continue;
            }
            vals.push(z[i] as f64);
            let cost = z[i] as f64 + p.profile_seed_distance_penalty * d2;
            if seed.is_none_or(|(c, _)| cost < c) {
                seed = Some((cost, i));
            }
        }
        let Some((_, si)) = seed else { continue };
        u.push(quantile(&mut vals, p.profile_percentile / 100.0));
        pts.push(pt);
        chain.push(s);
        seeds.push(si);
    }
    if pts.len() < 2 {
        return None;
    }
    let med = median_filter(&u, p.profile_median_window_samples);
    let u_smooth = gaussian_filter(&isotonic_increasing(&med), p.profile_gaussian_sigma_samples);
    Some(Profile { river: river_idx, pts, chainage_m: chain, u_smooth, seeds })
}

/// Absolute water level at a gauge, anchored to sample `k` of a profile.
#[derive(Clone, Copy, Debug)]
pub struct Anchor {
    pub sample: usize,
    pub base_h: f64,
    pub peak_h: f64,
}

/// Baseline and scenario stage per sample: proxy + offset, the offset linear in
/// chainage between anchors and constant beyond the outermost ones.
pub fn stages(p: &Profile, anchors: &[Anchor]) -> (Vec<f64>, Vec<f64>) {
    let mut a: Vec<Anchor> = anchors.to_vec();
    a.sort_by(|x, y| p.chainage_m[x.sample].total_cmp(&p.chainage_m[y.sample]));
    let off = |k: usize, h: fn(&Anchor) -> f64| -> f64 {
        let s = p.chainage_m[k];
        let o = |x: &Anchor| h(x) - p.u_smooth[x.sample];
        let first = &a[0];
        let last = a.last().unwrap();
        if s <= p.chainage_m[first.sample] {
            return o(first);
        }
        if s >= p.chainage_m[last.sample] {
            return o(last);
        }
        let j = a.windows(2).position(|w| s <= p.chainage_m[w[1].sample]).unwrap();
        let (l, r) = (&a[j], &a[j + 1]);
        let (sl, sr) = (p.chainage_m[l.sample], p.chainage_m[r.sample]);
        let t = if sr > sl { (s - sl) / (sr - sl) } else { 0.0 };
        o(l) + t * (o(r) - o(l))
    };
    (0..p.pts.len())
        .map(|k| (p.u_smooth[k] + off(k, |x| x.base_h), p.u_smooth[k] + off(k, |x| x.peak_h)))
        .unzip()
}

/// Static 2-D k-d tree for nearest-sample queries (scipy `cKDTree.query`).
pub struct KdTree {
    pts: Vec<([f64; 2], u32)>,
}

impl KdTree {
    pub fn new(points: &[[f64; 2]]) -> Self {
        let mut pts: Vec<([f64; 2], u32)> = points.iter().enumerate().map(|(i, &p)| (p, i as u32)).collect();
        fn build(s: &mut [([f64; 2], u32)], axis: usize) {
            if s.len() <= 1 {
                return;
            }
            let mid = s.len() / 2;
            s.select_nth_unstable_by(mid, |a, b| a.0[axis].total_cmp(&b.0[axis]));
            let (l, r) = s.split_at_mut(mid);
            build(l, 1 - axis);
            build(&mut r[1..], 1 - axis);
        }
        build(&mut pts, 0);
        Self { pts }
    }

    pub fn is_empty(&self) -> bool {
        self.pts.is_empty()
    }

    /// (distance, point index) of the nearest point.
    pub fn nearest(&self, q: [f64; 2]) -> Option<(f64, u32)> {
        fn go(s: &[([f64; 2], u32)], axis: usize, q: [f64; 2], best: &mut (f64, u32)) {
            if s.is_empty() {
                return;
            }
            let mid = s.len() / 2;
            let (p, i) = s[mid];
            let d2 = (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2);
            if d2 < best.0 || (d2 == best.0 && i < best.1) {
                *best = (d2, i);
            }
            let diff = q[axis] - p[axis];
            let (near, far) = if diff < 0.0 { (&s[..mid], &s[mid + 1..]) } else { (&s[mid + 1..], &s[..mid]) };
            go(near, 1 - axis, q, best);
            if diff * diff <= best.0 {
                go(far, 1 - axis, q, best);
            }
        }
        if self.pts.is_empty() {
            return None;
        }
        let mut best = (f64::INFINITY, u32::MAX);
        go(&self.pts, 0, q, &mut best);
        Some((best.0.sqrt(), best.1))
    }
}

/// Nearest sample of every grid cell, on all cores: (distance m, sample index).
pub fn nearest_all(g: &GridSpec, tree: &KdTree) -> Vec<(f32, u32)> {
    let n = g.len();
    let mut out = vec![(f32::INFINITY, u32::MAX); n];
    if tree.is_empty() {
        return out;
    }
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let chunk = n.div_ceil(threads);
    std::thread::scope(|s| {
        for (t, part) in out.chunks_mut(chunk).enumerate() {
            s.spawn(move || {
                for (k, o) in part.iter_mut().enumerate() {
                    let (d, i) = tree.nearest(g.center(t * chunk + k)).unwrap();
                    *o = (d as f32, i);
                }
            });
        }
    });
    out
}

/// Cells a polyline passes through (rasterio `all_touched=True` for a line):
/// grid traversal of every segment.
pub fn rasterize_line(g: &GridSpec, line: &[[f64; 2]], mask: &mut [bool]) {
    let cell = |p: [f64; 2]| ((p[0] - g.x0) / g.cell, (g.y0 - p[1]) / g.cell); // (col, row) fractional
    for w in line.windows(2) {
        let (a, b) = (cell(w[0]), cell(w[1]));
        let (mut c, mut r) = (a.0.floor() as i64, a.1.floor() as i64);
        let (c1, r1) = (b.0.floor() as i64, b.1.floor() as i64);
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let (sx, sy) = (dx.signum() as i64, dy.signum() as i64);
        let t_delta = |d: f64| if d != 0.0 { 1.0 / d.abs() } else { f64::INFINITY };
        let first = |p: f64, d: f64| {
            if d > 0.0 {
                (p.floor() + 1.0 - p) / d
            } else if d < 0.0 {
                (p - p.floor()) / -d
            } else {
                f64::INFINITY
            }
        };
        let (mut tx, mut ty) = (first(a.0, dx), first(a.1, dy));
        let (dtx, dty) = (t_delta(dx), t_delta(dy));
        let mut mark = |c: i64, r: i64| {
            if c >= 0 && r >= 0 && (c as usize) < g.w && (r as usize) < g.h {
                mask[r as usize * g.w + c as usize] = true;
            }
        };
        mark(c, r);
        let steps = (c1 - c).abs() + (r1 - r).abs();
        for _ in 0..steps {
            if tx < ty {
                c += sx;
                tx += dtx;
            } else {
                r += sy;
                ty += dty;
            }
            mark(c, r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_match_scipy() {
        // isotonic_regression([3, 1, 2, 5, 4]) = [2, 2, 2, 4.5, 4.5]
        assert_eq!(isotonic_increasing(&[3.0, 1.0, 2.0, 5.0, 4.0]), vec![2.0, 2.0, 2.0, 4.5, 4.5]);
        // median_filter([1, 9, 2, 8, 3], size=3, mode='nearest') = [1, 2, 8, 3, 3]
        assert_eq!(median_filter(&[1.0, 9.0, 2.0, 8.0, 3.0], 3), vec![1.0, 2.0, 8.0, 3.0, 3.0]);
        // Gaussian of a constant is the constant; of a step it is monotone.
        let g = gaussian_filter(&[5.0; 40], 12.0);
        assert!(g.iter().all(|v| (v - 5.0).abs() < 1e-9));
        let step: Vec<f64> = (0..100).map(|i| if i < 50 { 0.0 } else { 1.0 }).collect();
        let s = gaussian_filter(&step, 3.0);
        assert!(s.windows(2).all(|w| w[1] >= w[0] - 1e-12) && (s[49] - 0.5).abs() < 0.1);
        // numpy.quantile([1, 2, 3, 4], 0.2) = 1.6
        assert!((quantile(&mut [4.0, 1.0, 3.0, 2.0], 0.2) - 1.6).abs() < 1e-12);
    }

    #[test]
    fn resample_every_20m() {
        let s = resample(&[[0.0, 0.0], [50.0, 0.0], [50.0, 30.0]], 20.0);
        let ch: Vec<f64> = s.iter().map(|x| x.1).collect();
        assert_eq!(ch, vec![0.0, 20.0, 40.0, 60.0]);
        assert_eq!(s[3].0, [50.0, 10.0]);
    }

    #[test]
    fn one_gauge_is_the_legacy_profile_and_two_interpolate() {
        let p = Profile {
            river: 0,
            pts: vec![[0.0, 0.0]; 5],
            chainage_m: vec![0.0, 20.0, 40.0, 60.0, 80.0],
            u_smooth: vec![100.0, 100.5, 101.0, 101.5, 102.0],
            seeds: vec![0; 5],
        };
        let (b, k) = stages(&p, &[Anchor { sample: 2, base_h: 102.0, peak_h: 110.0 }]);
        assert_eq!(b, vec![101.0, 101.5, 102.0, 102.5, 103.0]);
        assert_eq!(k, vec![109.0, 109.5, 110.0, 110.5, 111.0]);
        // Offsets 1 m at s=0 and 3 m at s=80: linear in chainage between.
        let (_, k) = stages(&p, &[Anchor { sample: 0, base_h: 0.0, peak_h: 101.0 }, Anchor { sample: 4, base_h: 0.0, peak_h: 105.0 }]);
        assert!((k[2] - (101.0 + 2.0)).abs() < 1e-9);
    }

    #[test]
    fn kdtree_nearest_is_exact() {
        let pts: Vec<[f64; 2]> = (0..500).map(|i| [((i * 37) % 101) as f64 * 3.1, ((i * 53) % 97) as f64 * 2.7]).collect();
        let t = KdTree::new(&pts);
        for q in [[0.0, 0.0], [150.3, 77.7], [400.0, -20.0], [33.3, 260.0]] {
            let brute = pts.iter().map(|p| dist(*p, q)).fold(f64::INFINITY, f64::min);
            assert!((t.nearest(q).unwrap().0 - brute).abs() < 1e-9);
        }
    }

    #[test]
    fn line_touches_every_crossed_cell() {
        let g = GridSpec::synthetic(10, 10, 20.0);
        let mut m = vec![false; g.len()];
        // Diagonal from (col 0.5, row 0.5) to (col 3.5, row 2.5) in cell units.
        rasterize_line(&g, &[[10.0, 190.0], [70.0, 150.0]], &mut m);
        let hit: Vec<(usize, usize)> = (0..g.len()).filter(|&i| m[i]).map(|i| g.rc(i)).collect();
        assert!(hit.contains(&(0, 0)) && hit.contains(&(2, 3)));
        // 4-connected chain: steps = |Δc| + |Δr| + 1 cells.
        assert_eq!(hit.len(), 6);
    }

    #[test]
    fn stems_chain_ways_and_point_upstream() {
        let g = GridSpec::for_bbox([14.0, 50.0, 14.2, 50.1], 20.0);
        let way = |id, pts: Vec<[f64; 2]>| RiverWay { id, name: Some("R".into()), pts };
        // Flow west → east in two ways, plus a short side arm.
        let ways = vec![
            way(1, vec![[14.02, 50.05], [14.08, 50.05]]),
            way(2, vec![[14.08, 50.05], [14.15, 50.05]]),
            way(3, vec![[14.10, 50.05], [14.101, 50.051]]),
        ];
        let s = main_stems(&ways, &g);
        assert_eq!(s.len(), 1);
        let l = &s[0].line;
        // Downstream (east) first.
        assert!(g.to_lonlat(l[0])[0] > 14.14 && g.to_lonlat(*l.last().unwrap())[0] < 14.03);
    }
}
