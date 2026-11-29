//! Stage D: OSM walk graph, flood update of edges and accessibility
//! (sparse travel-time table T_ij ≤ T_max with route flags, spec §6).

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    sync::atomic::{AtomicUsize, Ordering},
};

use super::{
    config::{BridgePolicy, Config, UnknownPolicy},
    flood::State,
    grid::GridSpec,
};
use crate::osm::WalkWay;

pub const FLAG_BRIDGE_OVER_FLOOD: u8 = 1;
pub const FLAG_UNVERIFIED: u8 = 2;
pub const FLAG_AT_RISK: u8 = 4;

pub fn flag_names(f: u8) -> Vec<&'static str> {
    let mut v = Vec::new();
    if f & FLAG_BRIDGE_OVER_FLOOD != 0 {
        v.push("BRIDGE_OVER_FLOOD");
    }
    if f & FLAG_UNVERIFIED != 0 {
        v.push("UNVERIFIED");
    }
    if f & FLAG_AT_RISK != 0 {
        v.push("AT_RISK");
    }
    v
}

pub struct Edge {
    pub a: u32,
    pub b: u32,
    pub len_m: f64,
    /// Polyline a → b in UTM, endpoints included.
    pub geom: Vec<[f64; 2]>,
    pub bridge: bool,
    pub underground: bool,
}

/// Junction-to-junction graph (degree-2 OSM nodes are folded into edge geometry,
/// so ⌈ℓ/v⌉ rounding happens once per street segment, not per OSM node).
pub struct WalkNet {
    pub xy: Vec<[f64; 2]>,
    pub edges: Vec<Edge>,
    pub adj: Vec<Vec<u32>>,
    buckets: HashMap<(i64, i64), Vec<u32>>,
    bucket_m: f64,
}

impl WalkNet {
    pub fn build(ways: &[WalkWay], g: &GridSpec) -> Self {
        // A node is a junction if it ends a way or is used more than once.
        let mut uses: HashMap<i64, u32> = HashMap::new();
        for w in ways {
            for (k, id) in w.nodes.iter().enumerate() {
                let end = k == 0 || k + 1 == w.nodes.len();
                *uses.entry(*id).or_default() += if end { 2 } else { 1 };
            }
        }
        let mut index: HashMap<i64, u32> = HashMap::new();
        let mut xy = Vec::new();
        let mut edges = Vec::new();
        for w in ways {
            let pts: Vec<[f64; 2]> = w.pts.iter().map(|p| g.to_utm(p[0], p[1])).collect();
            let mut node = |id: i64, p: [f64; 2]| {
                *index.entry(id).or_insert_with(|| {
                    xy.push(p);
                    (xy.len() - 1) as u32
                })
            };
            let mut start = 0;
            for k in 1..w.nodes.len() {
                if uses[&w.nodes[k]] < 2 && k + 1 < w.nodes.len() {
                    continue;
                }
                let geom = pts[start..=k].to_vec();
                let len_m: f64 = geom.windows(2).map(|s| dist(s[0], s[1])).sum();
                let (a, b) = (node(w.nodes[start], pts[start]), node(w.nodes[k], pts[k]));
                if a != b {
                    edges.push(Edge { a, b, len_m, geom, bridge: w.bridge, underground: w.underground });
                }
                start = k;
            }
        }
        let mut adj = vec![Vec::new(); xy.len()];
        for (k, e) in edges.iter().enumerate() {
            adj[e.a as usize].push(k as u32);
            adj[e.b as usize].push(k as u32);
        }
        let bucket_m = 250.0;
        let mut buckets: HashMap<(i64, i64), Vec<u32>> = HashMap::new();
        for (i, p) in xy.iter().enumerate() {
            buckets.entry(bucket(*p, bucket_m)).or_default().push(i as u32);
        }
        Self { xy, edges, adj, buckets, bucket_m }
    }

    /// Nodes within `r` metres of `p`, nearest first.
    pub fn near(&self, p: [f64; 2], r: f64) -> Vec<(u32, f64)> {
        let (bx, by) = bucket(p, self.bucket_m);
        let k = (r / self.bucket_m).ceil() as i64;
        let mut out = Vec::new();
        for dx in -k..=k {
            for dy in -k..=k {
                for &n in self.buckets.get(&(bx + dx, by + dy)).into_iter().flatten() {
                    let d = dist(p, self.xy[n as usize]);
                    if d <= r {
                        out.push((n, d));
                    }
                }
            }
        }
        out.sort_by(|a, b| a.1.total_cmp(&b.1));
        out
    }
}

/// Connected component of every node over the open edges (label = a root node)
/// and the size of each node's component.
pub fn live_components(net: &WalkNet, edges: &[EdgeState]) -> (Vec<u32>, Vec<u32>) {
    let n = net.xy.len();
    let mut parent: Vec<u32> = (0..n as u32).collect();
    fn find(p: &mut [u32], mut a: u32) -> u32 {
        while p[a as usize] != a {
            p[a as usize] = p[p[a as usize] as usize];
            a = p[a as usize];
        }
        a
    }
    for (e, st) in net.edges.iter().zip(edges) {
        if st.open {
            let (a, b) = (find(&mut parent, e.a), find(&mut parent, e.b));
            if a != b {
                parent[a as usize] = b;
            }
        }
    }
    let label: Vec<u32> = (0..n as u32).map(|a| find(&mut parent, a)).collect();
    let mut size = vec![0u32; n];
    for &l in &label {
        size[l as usize] += 1;
    }
    let size = label.iter().map(|&l| size[l as usize]).collect();
    (label, size)
}

fn bucket(p: [f64; 2], m: f64) -> (i64, i64) {
    ((p[0] / m).floor() as i64, (p[1] / m).floor() as i64)
}

pub fn dist(a: [f64; 2], b: [f64; 2]) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// Points every `step` metres along a polyline, endpoints included.
pub fn sample(geom: &[[f64; 2]], step: f64) -> Vec<[f64; 2]> {
    let mut out = vec![geom[0]];
    for s in geom.windows(2) {
        let l = dist(s[0], s[1]);
        let n = (l / step).ceil().max(1.0) as usize;
        for k in 1..=n {
            let t = k as f64 / n as f64;
            out.push([s[0][0] + t * (s[1][0] - s[0][0]), s[0][1] + t * (s[1][1] - s[0][1])]);
        }
    }
    out
}

/// Per-request edge state after the flood update.
#[derive(Clone, Copy)]
pub struct EdgeState {
    pub open: bool,
    /// Walking time a → b and b → a, seconds.
    pub w_ab: u32,
    pub w_ba: u32,
    pub flags: u8,
}

/// Layers the flood update reads, per grid cell. None in `plan`.
pub struct FloodLayers<'a> {
    pub state: &'a [State],
    pub depth: &'a [f32],
    /// Within `tunnel_buffer_m` of a FLOODED* cell.
    pub near_flood_tunnel: &'a [bool],
}

/// Tobler hiking function normalised to 1 on the flat.
fn tobler_factor(slope: f64) -> f64 {
    (-3.5 * 0.05f64).exp() / (-3.5 * (slope + 0.05).abs()).exp()
}

#[derive(Default, Debug, Clone, Copy, serde::Serialize)]
pub struct EdgeStats {
    pub edges: usize,
    pub removed: usize,
    pub bridges_over_flood: usize,
    /// Bridges closed by `bridge: block_water`.
    pub bridges_closed: usize,
    pub unverified: usize,
    pub at_risk: usize,
}

pub fn update_edges(
    net: &WalkNet,
    g: &GridSpec,
    dem: &[f32],
    river: &[bool],
    flood: Option<&FloodLayers>,
    cfg: &Config,
) -> (Vec<EdgeState>, EdgeStats) {
    let v = cfg.walk_speed_mps;
    let mut stats = EdgeStats { edges: net.edges.len(), ..Default::default() };
    let states = net
        .edges
        .iter()
        .map(|e| {
            let (mut f_ab, mut f_ba) = (1.0, 1.0);
            if cfg.slope_speed {
                let z = |p: [f64; 2]| g.cell_of(p).map(|i| dem[i] as f64).filter(|z| z.is_finite());
                if let (Some(za), Some(zb)) = (z(e.geom[0]), z(*e.geom.last().unwrap())) {
                    if e.len_m > 1.0 {
                        let s = (zb - za) / e.len_m;
                        (f_ab, f_ba) = (tobler_factor(s), tobler_factor(-s));
                    }
                }
            }
            let mut open = true;
            let mut flags = 0u8;
            let mut factor = 1.0;
            let cells = || -> Vec<usize> { sample(&e.geom, cfg.edge_sample_m).into_iter().filter_map(|p| g.cell_of(p)).collect() };
            if e.bridge && cfg.bridge == BridgePolicy::BlockWater {
                let over_flood = |i: usize| flood.is_some_and(|fl| fl.state[i].is_flood());
                if cells().into_iter().any(|i| river[i] || over_flood(i)) {
                    open = false;
                    stats.bridges_closed += 1;
                }
            }
            if let (true, Some(fl)) = (open, flood) {
                let cells = cells();
                let any = |f: &dyn Fn(usize) -> bool| cells.iter().any(|&i| f(i));
                if e.underground {
                    open = !any(&|i| fl.near_flood_tunnel[i]);
                } else if e.bridge {
                    if any(&|i| fl.state[i].is_flood()) {
                        flags |= FLAG_BRIDGE_OVER_FLOOD;
                        open = cfg.bridge != BridgePolicy::Block;
                    }
                } else {
                    let wading = cfg.wading_depth_m;
                    let too_deep = |i: usize| {
                        fl.state[i].is_water() && (wading <= 0.0 || !fl.depth[i].is_finite() || fl.depth[i] as f64 > wading)
                    };
                    if any(&too_deep) {
                        open = false;
                    } else {
                        if any(&|i| fl.state[i] == State::Unknown) {
                            flags |= FLAG_UNVERIFIED;
                            match cfg.unknown_edges {
                                UnknownPolicy::Penalize => factor *= cfg.unknown_penalty,
                                UnknownPolicy::Block => open = false,
                                UnknownPolicy::Allow => {}
                            }
                        }
                        if any(&|i| fl.state[i] == State::AtRisk) {
                            flags |= FLAG_AT_RISK;
                            factor *= 1.0 + cfg.at_risk_penalty;
                        }
                    }
                }
            }
            if !open {
                stats.removed += 1;
            }
            if flags & FLAG_BRIDGE_OVER_FLOOD != 0 {
                stats.bridges_over_flood += 1;
            }
            if flags & FLAG_UNVERIFIED != 0 {
                stats.unverified += 1;
            }
            if flags & FLAG_AT_RISK != 0 {
                stats.at_risk += 1;
            }
            let w = |f: f64| (e.len_m * f * factor / v).ceil() as u32;
            EdgeState { open, w_ab: w(f_ab), w_ba: w(f_ba), flags }
        })
        .collect();
    (states, stats)
}

/// A snapped location: graph node and access time a = snap distance / v.
#[derive(Clone, Copy, Debug)]
pub struct Snap {
    pub node: u32,
    pub dist_m: f64,
    pub access_s: f64,
}

/// One accessible (district, site) pair.
#[derive(Clone, Copy, Debug)]
pub struct Access {
    pub i: usize,
    pub j: usize,
    pub t: u32,
    pub flags: u8,
}

/// Dijkstra from every site with cutoff T_max; T_ij = a_i + d + a_j (rounded up).
/// The graph is walked from the site outwards, so an edge u → v costs the time to
/// walk v → u (people walk towards the site). Sites run in parallel; the result is
/// in site order as if run one after another.
pub fn accessibility(
    net: &WalkNet,
    edges: &[EdgeState],
    districts: &[Option<Snap>],
    sites: &[Option<Snap>],
    t_max: u32,
) -> Vec<Access> {
    let n = net.xy.len();
    let mut at_node: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, s) in districts.iter().enumerate() {
        if let Some(s) = s {
            at_node[s.node as usize].push(i);
        }
    }
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(sites.len().max(1));
    let mut per_site: Vec<Vec<Access>> = vec![Vec::new(); sites.len()];
    let parts: Vec<Vec<(usize, Vec<Access>)>> = std::thread::scope(|sc| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                sc.spawn(|| {
                    let mut dist = vec![u32::MAX; n];
                    let mut flags = vec![0u8; n];
                    let mut touched = Vec::new();
                    let mut heap = BinaryHeap::new();
                    let mut done = Vec::new();
                    loop {
                        let j = next.fetch_add(1, Ordering::Relaxed);
                        if j >= sites.len() {
                            break done;
                        }
                        let Some(s) = sites[j] else { continue };
                        for &k in &touched {
                            dist[k] = u32::MAX;
                            flags[k] = 0;
                        }
                        touched.clear();
                        let mut out = Vec::new();
                        let a_j = s.access_s;
                        let cutoff = (t_max as f64 - a_j).max(0.0) as u32;
                        heap.clear();
                        dist[s.node as usize] = 0;
                        touched.push(s.node as usize);
                        heap.push(Reverse((0u32, s.node)));
                        while let Some(Reverse((d, u))) = heap.pop() {
                            if d > dist[u as usize] {
                                continue;
                            }
                            for &i in &at_node[u as usize] {
                                let a_i = districts[i].unwrap().access_s;
                                let t = (a_i + d as f64 + a_j).ceil();
                                if t <= t_max as f64 {
                                    out.push(Access { i, j, t: t as u32, flags: flags[u as usize] });
                                }
                            }
                            for &k in &net.adj[u as usize] {
                                let (e, st) = (&net.edges[k as usize], edges[k as usize]);
                                if !st.open {
                                    continue;
                                }
                                // Walking v → u: if u is e.a, people walk b → a.
                                let (v, w) = if e.a == u { (e.b, st.w_ba) } else { (e.a, st.w_ab) };
                                let nd = d.saturating_add(w);
                                if nd <= cutoff && nd < dist[v as usize] {
                                    if dist[v as usize] == u32::MAX {
                                        touched.push(v as usize);
                                    }
                                    dist[v as usize] = nd;
                                    flags[v as usize] = flags[u as usize] | st.flags;
                                    heap.push(Reverse((nd, v)));
                                }
                            }
                        }
                        done.push((j, out));
                    }
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    for (j, out) in parts.into_iter().flatten() {
        per_site[j] = out;
    }
    per_site.concat()
}

/// Street path from each district node to the site, as in `accessibility`
/// (same edge weights and cutoff), for drawing. `to[k]` is a district's snap
/// node; returns the UTM polyline district node → site node per target, or None
/// if the site is out of reach. Ties may pick another path of equal walking time.
pub fn routes(net: &WalkNet, edges: &[EdgeState], site: Snap, to: &[u32], t_max: u32) -> Vec<Option<Vec<[f64; 2]>>> {
    let n = net.xy.len();
    let mut dist = vec![u32::MAX; n];
    // Edge used to reach each node from the site side.
    let mut via = vec![u32::MAX; n];
    let cutoff = (t_max as f64 - site.access_s).max(0.0) as u32;
    let mut heap = BinaryHeap::new();
    dist[site.node as usize] = 0;
    heap.push(Reverse((0u32, site.node)));
    while let Some(Reverse((d, u))) = heap.pop() {
        if d > dist[u as usize] {
            continue;
        }
        for &k in &net.adj[u as usize] {
            let (e, st) = (&net.edges[k as usize], edges[k as usize]);
            if !st.open {
                continue;
            }
            let (v, w) = if e.a == u { (e.b, st.w_ba) } else { (e.a, st.w_ab) };
            let nd = d.saturating_add(w);
            if nd <= cutoff && nd < dist[v as usize] {
                dist[v as usize] = nd;
                via[v as usize] = k;
                heap.push(Reverse((nd, v)));
            }
        }
    }
    to.iter()
        .map(|&start| {
            if dist[start as usize] == u32::MAX {
                return None;
            }
            let mut path = vec![net.xy[start as usize]];
            let mut u = start;
            while u != site.node {
                let e = &net.edges[via[u as usize] as usize];
                // Edge geometry runs a → b; walk it from u towards the site.
                if e.a == u {
                    path.extend(e.geom.iter().skip(1));
                    u = e.b;
                } else {
                    path.extend(e.geom.iter().rev().skip(1));
                    u = e.a;
                }
            }
            Some(path)
        })
        .collect()
}

/// Nodes with a hazard-free street route to the edge of the modelled domain (a
/// supply route from outside): BFS over open edges none of whose sample points
/// lie in a `blocked` cell, from nodes within `edge_m` of the grid's lon/lat bbox.
pub fn hazard_free_access(
    net: &WalkNet,
    edges: &[EdgeState],
    g: &GridSpec,
    bbox: [f64; 4],
    edge_m: f64,
    sample_m: f64,
    blocked: impl Fn(usize) -> bool,
) -> Vec<bool> {
    let safe: Vec<bool> = net
        .edges
        .iter()
        .zip(edges)
        .map(|(e, s)| s.open && sample(&e.geom, sample_m).into_iter().all(|p| g.cell_of(p).is_some_and(|i| !blocked(i))))
        .collect();
    let mut reach = vec![false; net.xy.len()];
    let mut stack = Vec::new();
    for (n, &xy) in net.xy.iter().enumerate() {
        let [lon, lat] = g.to_lonlat(xy);
        let m_lat = 111_000.0;
        let m_lon = m_lat * lat.to_radians().cos();
        let d = ((lon - bbox[0]) * m_lon).min((bbox[2] - lon) * m_lon).min((lat - bbox[1]) * m_lat).min((bbox[3] - lat) * m_lat);
        if d <= edge_m && net.adj[n].iter().any(|&e| safe[e as usize]) {
            reach[n] = true;
            stack.push(n);
        }
    }
    while let Some(n) = stack.pop() {
        for &e in &net.adj[n] {
            if !safe[e as usize] {
                continue;
            }
            let ed = &net.edges[e as usize];
            let m = if ed.a as usize == n { ed.b } else { ed.a } as usize;
            if !reach[m] {
                reach[m] = true;
                stack.push(m);
            }
        }
    }
    reach
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evac::grid::GridSpec;

    /// A straight street of three 100 m edges along a grid row at y = 110.
    fn line() -> (WalkNet, GridSpec) {
        let g = GridSpec::synthetic(30, 10, 20.0);
        let mk = |x0: f64, x1: f64, bridge: bool, underground: bool| Edge {
            a: (x0 / 100.0) as u32,
            b: (x1 / 100.0) as u32,
            len_m: x1 - x0,
            geom: vec![[x0 + 50.0, 110.0], [x1 + 50.0, 110.0]],
            bridge,
            underground,
        };
        let edges = vec![mk(0.0, 100.0, false, false), mk(100.0, 200.0, true, false), mk(200.0, 300.0, false, false)];
        let xy = vec![[50.0, 110.0], [150.0, 110.0], [250.0, 110.0], [350.0, 110.0]];
        let mut adj = vec![Vec::new(); 4];
        for (k, e) in edges.iter().enumerate() {
            adj[e.a as usize].push(k as u32);
            adj[e.b as usize].push(k as u32);
        }
        (WalkNet { xy, edges, adj, buckets: HashMap::new(), bucket_m: 250.0 }, g)
    }

    fn run(states: Vec<State>, underground_first: bool) -> (Vec<EdgeState>, Vec<Access>) {
        let (mut net, g) = line();
        net.edges[0].underground = underground_first;
        let depth = vec![f32::NAN; g.len()];
        let near: Vec<bool> = {
            // cells within 50 m of a FLOODED* cell
            (0..g.len())
                .map(|i| (0..g.len()).any(|k| states[k].is_flood() && dist(g.center(i), g.center(k)) <= 50.0))
                .collect()
        };
        let fl = FloodLayers { state: &states, depth: &depth, near_flood_tunnel: &near };
        // Spec behaviour for bridges (T-tests); block_water is tested separately.
        let cfg = Config { bridge: BridgePolicy::AllowFlagged, ..Config::default() };
        let dem = vec![100.0; g.len()];
        let water = vec![false; g.len()];
        let (es, _) = update_edges(&net, &g, &dem, &water, Some(&fl), &cfg);
        let snap = |n: u32| Some(Snap { node: n, dist_m: 0.0, access_s: 0.0 });
        let acc = accessibility(&net, &es, &[snap(0)], &[snap(3)], 1800);
        (es, acc)
    }

    fn cell(g: &GridSpec, x: f64, y: f64) -> usize {
        g.cell_of([x, y]).unwrap()
    }

    #[test]
    fn dry_network() {
        let (es, acc) = run(vec![State::Dry; 300], false);
        assert!(es.iter().all(|e| e.open));
        assert_eq!(acc.len(), 1);
        assert_eq!(acc[0].t, 3 * 80); // 300 m at 1.25 m/s
    }

    #[test]
    fn flooded_edge_removed_bridge_flagged() {
        let (_, g) = line();
        let mut st = vec![State::Dry; g.len()];
        st[cell(&g, 290.0, 110.0)] = State::Flooded; // under the last street edge
        st[cell(&g, 190.0, 110.0)] = State::Flooded; // under the bridge
        let (es, acc) = run(st, false);
        assert!(!es[2].open);
        assert!(es[1].open && es[1].flags & FLAG_BRIDGE_OVER_FLOOD != 0);
        assert!(acc.is_empty());
    }

    #[test]
    fn tunnel_near_flood_removed() {
        let (_, g) = line();
        let mut st = vec![State::Dry; g.len()];
        st[cell(&g, 90.0, 150.0)] = State::Flooded; // 40 m beside the first (tunnel) edge
        let (es, _) = run(st.clone(), true);
        assert!(!es[0].open);
        let (es, _) = run(st, false); // same edge as a street: not touched
        assert!(es[0].open);
    }

    #[test]
    fn unknown_penalised_and_flagged() {
        let (_, g) = line();
        let mut st = vec![State::Dry; g.len()];
        st[cell(&g, 290.0, 110.0)] = State::Unknown;
        let (es, acc) = run(st, false);
        assert_eq!(es[2].w_ab, 120); // 80 s × 1.5
        assert_eq!(acc[0].t, 80 + 80 + 120);
        assert_ne!(acc[0].flags & FLAG_UNVERIFIED, 0);
    }

    #[test]
    fn route_follows_streets() {
        let (es, _) = run(vec![State::Dry; 300], false);
        let (net, _) = line();
        let site = Snap { node: 3, dist_m: 0.0, access_s: 0.0 };
        let r = routes(&net, &es, site, &[0, 3], 1800);
        assert_eq!(r[0].as_deref(), Some(&[[50.0, 110.0], [150.0, 110.0], [250.0, 110.0], [350.0, 110.0]][..]));
        assert_eq!(r[1].as_deref(), Some(&[[350.0, 110.0]][..]));
        assert!(routes(&net, &es, site, &[0], 100)[0].is_none()); // 240 s > cutoff
    }

    #[test]
    fn bridge_over_river_closed_by_default() {
        let (net, g) = line();
        let dem = vec![100.0; g.len()];
        let mut water = vec![false; g.len()];
        water[cell(&g, 190.0, 110.0)] = true; // river under the bridge (edge 1)
        let (es, stats) = update_edges(&net, &g, &dem, &water, None, &Config::default());
        assert!(es[0].open && !es[1].open && es[2].open);
        assert_eq!(stats.bridges_closed, 1);
        let cfg = Config { bridge: BridgePolicy::AllowFlagged, ..Config::default() };
        let (es, _) = update_edges(&net, &g, &dem, &water, None, &cfg);
        assert!(es[1].open);
    }
}
