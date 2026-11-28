//! Stage A: the working raster. All layers share one north-up UTM grid; the
//! lon/lat rasters from the layer cache are resampled onto it (DEM bilinear,
//! categorical layers nearest-neighbour, spec §3).

use super::utm::Utm;
use crate::vector;

#[derive(Clone, Debug)]
pub struct GridSpec {
    pub utm: Utm,
    /// Left and top edge of the grid, UTM metres.
    pub x0: f64,
    pub y0: f64,
    pub cell: f64,
    pub w: usize,
    pub h: usize,
}

pub const NEIGHBOURS4: [(i64, i64); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];
pub const NEIGHBOURS8: [(i64, i64); 8] =
    [(-1, -1), (-1, 0), (-1, 1), (0, -1), (0, 1), (1, -1), (1, 0), (1, 1)];

impl GridSpec {
    /// Grid covering a lon/lat bbox in the UTM zone of its centroid.
    pub fn for_bbox(bbox: [f64; 4], cell: f64) -> Self {
        let utm = Utm::for_lonlat((bbox[0] + bbox[2]) / 2.0, (bbox[1] + bbox[3]) / 2.0);
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        // Sample the bbox edges: in UTM they are slightly curved.
        for k in 0..=20 {
            let t = k as f64 / 20.0;
            let lon = bbox[0] + t * (bbox[2] - bbox[0]);
            let lat = bbox[1] + t * (bbox[3] - bbox[1]);
            for [lo, la] in [[lon, bbox[1]], [lon, bbox[3]], [bbox[0], lat], [bbox[2], lat]] {
                let [x, y] = utm.forward(lo, la);
                (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
            }
        }
        let x0 = (x0 / cell).floor() * cell;
        let y1 = (y1 / cell).ceil() * cell;
        let w = ((x1 - x0) / cell).ceil() as usize;
        let h = ((y1 - y0) / cell).ceil() as usize;
        Self { utm, x0, y0: y1, cell, w, h }
    }

    /// A bare grid for tests: origin (0, h·cell), no geographic meaning.
    #[cfg(test)]
    pub fn synthetic(w: usize, h: usize, cell: f64) -> Self {
        Self { utm: Utm::for_lonlat(15.0, 50.0), x0: 0.0, y0: h as f64 * cell, cell, w, h }
    }

    pub fn len(&self) -> usize {
        self.w * self.h
    }

    pub fn rc(&self, i: usize) -> (usize, usize) {
        (i / self.w, i % self.w)
    }

    pub fn center(&self, i: usize) -> [f64; 2] {
        let (r, c) = self.rc(i);
        [self.x0 + (c as f64 + 0.5) * self.cell, self.y0 - (r as f64 + 0.5) * self.cell]
    }

    pub fn cell_of(&self, p: [f64; 2]) -> Option<usize> {
        let c = ((p[0] - self.x0) / self.cell).floor();
        let r = ((self.y0 - p[1]) / self.cell).floor();
        (c >= 0.0 && r >= 0.0 && (c as usize) < self.w && (r as usize) < self.h)
            .then(|| r as usize * self.w + c as usize)
    }

    /// Neighbour of cell `i` at offset (dr, dc), if inside the grid.
    #[inline]
    pub fn offset(&self, i: usize, dr: i64, dc: i64) -> Option<usize> {
        let (r, c) = self.rc(i);
        let (r, c) = (r as i64 + dr, c as i64 + dc);
        (r >= 0 && c >= 0 && r < self.h as i64 && c < self.w as i64)
            .then(|| r as usize * self.w + c as usize)
    }

    pub fn to_utm(&self, lon: f64, lat: f64) -> [f64; 2] {
        self.utm.forward(lon, lat)
    }

    pub fn to_lonlat(&self, p: [f64; 2]) -> [f64; 2] {
        self.utm.inverse(p[0], p[1])
    }

    /// Cells whose centres lie within `r` metres of point `p` (clipped to the grid).
    pub fn cells_in_box(&self, min: [f64; 2], max: [f64; 2]) -> impl Iterator<Item = usize> + '_ {
        let c0 = (((min[0] - self.x0) / self.cell).floor().max(0.0)) as usize;
        let c1 = (((max[0] - self.x0) / self.cell).ceil().max(0.0) as usize).min(self.w);
        let r0 = (((self.y0 - max[1]) / self.cell).floor().max(0.0)) as usize;
        let r1 = (((self.y0 - min[1]) / self.cell).ceil().max(0.0) as usize).min(self.h);
        (r0..r1).flat_map(move |r| (c0..c1).map(move |c| r * self.w + c))
    }
}

/// Fractional pixel position of a lon/lat inside a lon/lat raster covering `bbox`.
fn src_pos(src: &vector::Grid, bbox: [f64; 4], lon: f64, lat: f64) -> (f64, f64) {
    let u = (lon - bbox[0]) / (bbox[2] - bbox[0]) * src.width as f64;
    let v = (bbox[3] - lat) / (bbox[3] - bbox[1]) * src.height as f64;
    (u, v)
}

/// DEM onto the UTM grid, bilinear; NaN where any contributing pixel is no-data.
pub fn resample_bilinear(src: &vector::Grid, bbox: [f64; 4], g: &GridSpec) -> Vec<f32> {
    (0..g.len())
        .map(|i| {
            let [lon, lat] = g.to_lonlat(g.center(i));
            let (u, v) = src_pos(src, bbox, lon, lat);
            let (u, v) = (u - 0.5, v - 0.5);
            if u < -0.5 || v < -0.5 || u > src.width as f64 - 0.5 || v > src.height as f64 - 0.5 {
                return f32::NAN;
            }
            let (u, v) = (u.clamp(0.0, (src.width - 1) as f64), v.clamp(0.0, (src.height - 1) as f64));
            let (c0, r0) = (u.floor() as usize, v.floor() as usize);
            let (c1, r1) = ((c0 + 1).min(src.width - 1), (r0 + 1).min(src.height - 1));
            let (fu, fv) = (u - c0 as f64, v - r0 as f64);
            let at = |r: usize, c: usize| src.values[r * src.width + c];
            let z = at(r0, c0) * (1.0 - fu) * (1.0 - fv)
                + at(r0, c1) * fu * (1.0 - fv)
                + at(r1, c0) * (1.0 - fu) * fv
                + at(r1, c1) * fu * fv;
            if z.is_finite() { z as f32 } else { f32::NAN }
        })
        .collect()
}

/// Categorical lon/lat raster onto the UTM grid, nearest neighbour; `nodata` outside.
pub fn resample_nearest(src: &vector::Grid, bbox: [f64; 4], g: &GridSpec, nodata: u8) -> Vec<u8> {
    (0..g.len())
        .map(|i| {
            let [lon, lat] = g.to_lonlat(g.center(i));
            let (u, v) = src_pos(src, bbox, lon, lat);
            if u < 0.0 || v < 0.0 || u >= src.width as f64 || v >= src.height as f64 {
                return nodata;
            }
            let x = src.values[v as usize * src.width + u as usize];
            if x.is_finite() { x as u8 } else { nodata }
        })
        .collect()
}

/// Even-odd point-in-polygon for a ring (closed or open).
pub fn point_in_ring(p: [f64; 2], ring: &[[f64; 2]]) -> bool {
    let mut inside = false;
    let n = ring.len();
    let mut j = n.wrapping_sub(1);
    for i in 0..n {
        let (a, b) = (ring[i], ring[j]);
        if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) + a[0] {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Distance from p to segment ab.
pub fn seg_dist(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let l2 = dx * dx + dy * dy;
    let t = if l2 > 0.0 { (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
    ((p[0] - a[0] - t * dx).powi(2) + (p[1] - a[1] - t * dy).powi(2)).sqrt()
}

/// Distance from p to a polygon (0 inside).
pub fn ring_dist(p: [f64; 2], ring: &[[f64; 2]]) -> f64 {
    if point_in_ring(p, ring) {
        return 0.0;
    }
    let n = ring.len();
    (0..n).map(|i| seg_dist(p, ring[i], ring[(i + 1) % n])).fold(f64::MAX, f64::min)
}

pub fn ring_area(ring: &[[f64; 2]]) -> f64 {
    let n = ring.len();
    (0..n)
        .map(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % n]);
            a[0] * b[1] - b[0] * a[1]
        })
        .sum::<f64>()
        .abs()
        / 2.0
}

pub fn ring_bbox(ring: &[[f64; 2]]) -> ([f64; 2], [f64; 2]) {
    ring.iter().fold(([f64::MAX; 2], [f64::MIN; 2]), |(lo, hi), p| {
        ([lo[0].min(p[0]), lo[1].min(p[1])], [hi[0].max(p[0]), hi[1].max(p[1])])
    })
}

/// Burn polygons (outer ring + holes, UTM) into a mask by cell centre.
pub fn rasterize(g: &GridSpec, polygons: &[Vec<Vec<[f64; 2]>>], mask: &mut [bool]) {
    for poly in polygons {
        let Some(outer) = poly.first() else { continue };
        let (lo, hi) = ring_bbox(outer);
        for i in g.cells_in_box(lo, hi) {
            let p = g.center(i);
            if point_in_ring(p, outer) && !poly[1..].iter().any(|h| point_in_ring(p, h)) {
                mask[i] = true;
            }
        }
    }
}

/// 8-connected component labels of `member` cells; u32::MAX elsewhere.
pub fn label_components(g: &GridSpec, member: impl Fn(usize) -> bool) -> (Vec<u32>, usize) {
    let mut label = vec![u32::MAX; g.len()];
    let mut next = 0u32;
    let mut stack = Vec::new();
    for s in 0..g.len() {
        if label[s] != u32::MAX || !member(s) {
            continue;
        }
        label[s] = next;
        stack.push(s);
        while let Some(c) = stack.pop() {
            for (dr, dc) in NEIGHBOURS8 {
                if let Some(n) = g.offset(c, dr, dc) {
                    if label[n] == u32::MAX && member(n) {
                        label[n] = next;
                        stack.push(n);
                    }
                }
            }
        }
        next += 1;
    }
    (label, next as usize)
}

/// Multi-source nearest-seed propagation over 8-neighbours ("vector propagation"):
/// every reached cell records the seed whose centre is closest to it in straight
/// line (Euclidean), among seeds that can reach it through cells where `pass` holds.
/// Stops at `max_dist` metres. Returns the seed cell index per cell (u32::MAX = none).
pub fn nearest_seed(
    g: &GridSpec,
    seeds: impl IntoIterator<Item = usize>,
    max_dist: f64,
    pass: impl Fn(usize, usize) -> bool,
) -> Vec<u32> {
    use std::{cmp::Reverse, collections::BinaryHeap};
    let max2 = (max_dist / g.cell).powi(2);
    let mut src = vec![u32::MAX; g.len()];
    let mut best = vec![u64::MAX; g.len()];
    let mut heap = BinaryHeap::new();
    for s in seeds {
        best[s] = 0;
        src[s] = s as u32;
        heap.push(Reverse((0u64, s)));
    }
    let d2 = |a: usize, b: usize| {
        let ((ra, ca), (rb, cb)) = (g.rc(a), g.rc(b));
        let (dr, dc) = (ra as i64 - rb as i64, ca as i64 - cb as i64);
        (dr * dr + dc * dc) as u64
    };
    while let Some(Reverse((d, c))) = heap.pop() {
        if d > best[c] {
            continue;
        }
        let s = src[c] as usize;
        for (dr, dc) in NEIGHBOURS8 {
            let Some(n) = g.offset(c, dr, dc) else { continue };
            let nd = d2(n, s);
            if nd < best[n] && (nd as f64) <= max2 && pass(n, s) {
                best[n] = nd;
                src[n] = s as u32;
                heap.push(Reverse((nd, n)));
            }
        }
    }
    src
}
