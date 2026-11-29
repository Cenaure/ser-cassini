//! Stage H: exact integer people → site assignment for fixed capacities,
//! by min-cost max-flow (spec §11).
//!
//! The spec folds the tiers {reserve, late} and walking time into one i64 cost
//! with big-M weights and falls back to sequential LPs on overflow. Here the cost
//! is the vector (fallback, tier₁, tier₂, walk) compared lexicographically: an ordered
//! group, so shortest paths with potentials work unchanged, the optimum is the
//! same as with exact weights, and no weight can overflow.

use std::{cmp::Reverse, collections::BinaryHeap};

use super::milp::{Objective, Problem, Solution};

type Cost = [i64; 4];
const ZERO: Cost = [0; 4];
const INF: Cost = [i64::MAX; 4];

fn add(a: Cost, b: Cost) -> Cost {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3]]
}
fn sub(a: Cost, b: Cost) -> Cost {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2], a[3] - b[3]]
}

struct Arc {
    to: u32,
    /// Index of the paired arc in the other direction.
    rev: u32,
    cap: i64,
    cost: Cost,
}

/// Arcs are stored per tail node in one contiguous array (CSR), in the order they
/// were added, so the shortest-path and push loops scan memory sequentially.
struct Net {
    n: usize,
    edges: Vec<(u32, u32, i64, Cost)>,
    arcs: Vec<Arc>,
    /// arcs[start[u]..start[u + 1]] leave u.
    start: Vec<usize>,
    /// Edge → its forward arc.
    pos: Vec<usize>,
}

impl Net {
    fn new(n: usize) -> Self {
        Self { n, edges: Vec::new(), arcs: Vec::new(), start: Vec::new(), pos: Vec::new() }
    }

    fn add(&mut self, a: usize, b: usize, cap: i64, cost: Cost) -> usize {
        self.edges.push((a as u32, b as u32, cap, cost));
        self.edges.len() - 1
    }

    fn finalize(&mut self) {
        let mut start = vec![0usize; self.n + 1];
        for &(a, b, ..) in &self.edges {
            start[a as usize + 1] += 1;
            start[b as usize + 1] += 1;
        }
        for u in 0..self.n {
            start[u + 1] += start[u];
        }
        let mut cur = start.clone();
        let mut arcs: Vec<Arc> = (0..2 * self.edges.len()).map(|_| Arc { to: 0, rev: 0, cap: 0, cost: ZERO }).collect();
        self.pos = Vec::with_capacity(self.edges.len());
        for &(a, b, cap, cost) in &self.edges {
            let (fa, ra) = (cur[a as usize], cur[b as usize]);
            cur[a as usize] += 1;
            cur[b as usize] += 1;
            arcs[fa] = Arc { to: b, rev: ra as u32, cap, cost };
            arcs[ra] = Arc { to: a, rev: fa as u32, cap: 0, cost: sub(ZERO, cost) };
            self.pos.push(fa);
        }
        self.arcs = arcs;
        self.start = start;
    }

    fn flow(&self, e: usize) -> i64 {
        self.arcs[self.arcs[self.pos[e]].rev as usize].cap
    }

    /// Primal-dual min-cost max-flow: Dijkstra on reduced costs, then push along
    /// all zero-reduced-cost paths before the next Dijkstra.
    fn min_cost_max_flow(&mut self, s: usize, t: usize) {
        self.finalize();
        let n = self.n;
        let mut pot = vec![ZERO; n];
        let mut dist = vec![INF; n];
        let mut seen = vec![false; n];
        let mut next = vec![0usize; n];
        let mut heap = BinaryHeap::new();
        loop {
            dist.fill(INF);
            dist[s] = ZERO;
            heap.clear();
            heap.push(Reverse((ZERO, s as u32)));
            while let Some(Reverse((d, u))) = heap.pop() {
                let u = u as usize;
                if d > dist[u] {
                    continue;
                }
                // Nodes not settled yet are at least dist[t] away, which is all
                // the potential update below uses for them: stop at t.
                if u == t {
                    break;
                }
                let pu = add(d, pot[u]);
                for a in &self.arcs[self.start[u]..self.start[u + 1]] {
                    if a.cap <= 0 {
                        continue;
                    }
                    let to = a.to as usize;
                    let nd = sub(add(a.cost, pu), pot[to]);
                    if nd < dist[to] {
                        dist[to] = nd;
                        heap.push(Reverse((nd, a.to)));
                    }
                }
            }
            if dist[t] == INF {
                return;
            }
            for v in 0..n {
                pot[v] = add(pot[v], if dist[v] < dist[t] { dist[v] } else { dist[t] });
            }
            loop {
                seen.fill(false);
                next.copy_from_slice(&self.start[..n]);
                let pushed = self.push(s, t, i64::MAX, &pot, &mut seen, &mut next);
                if pushed == 0 {
                    break;
                }
            }
        }
    }

    fn push(&mut self, u: usize, t: usize, limit: i64, pot: &[Cost], seen: &mut [bool], next: &mut [usize]) -> i64 {
        if u == t {
            return limit;
        }
        seen[u] = true;
        let mut left = limit;
        let end = self.start[u + 1];
        while next[u] < end && left > 0 {
            let k = next[u];
            let (to, cap, cost) = (self.arcs[k].to as usize, self.arcs[k].cap, self.arcs[k].cost);
            if cap > 0 && !seen[to] && sub(add(cost, pot[u]), pot[to]) == ZERO {
                let d = self.push(to, t, left.min(cap), pot, seen, next);
                if d > 0 {
                    self.arcs[k].cap -= d;
                    let r = self.arcs[k].rev as usize;
                    self.arcs[r].cap += d;
                    left -= d;
                    continue;
                }
            }
            next[u] += 1;
        }
        limit - left
    }
}

pub struct FlowInput<'a> {
    pub demand: &'a [i64],
    /// Open capacity C_j minus people fixed there by an earlier run.
    pub capacity: &'a [i64],
    /// ⌊ρC_j⌋ minus fixed load, when the reserve tier is active.
    pub reserve_free: Option<&'a [i64]>,
    pub pairs: &'a [(usize, usize, u32)],
    pub t0: u32,
    /// Priority of the reserve tier relative to late (true = reserve first).
    pub reserve_before_late: bool,
    /// Fallback pairs (same order as `pairs`), avoided before every other tier.
    pub fallback: Option<&'a [bool]>,
}

#[derive(Debug, Clone)]
pub struct FlowResult {
    /// People per pair, same order as `pairs`.
    pub flow: Vec<i64>,
    pub unserved: i64,
    /// People on fallback pairs.
    pub fallback: i64,
    pub reserve: i64,
    pub late: i64,
    pub walk: i64,
}

pub fn assign(inp: &FlowInput) -> FlowResult {
    let (ni, nj) = (inp.demand.len(), inp.capacity.len());
    let (s, t) = (ni + nj, ni + nj + 1);
    let mut net = Net::new(ni + nj + 2);
    let tier = |reserve: i64, late: i64| if inp.reserve_before_late { [0, reserve, late, 0] } else { [0, late, reserve, 0] };
    for (i, &d) in inp.demand.iter().enumerate() {
        net.add(s, i, d.max(0), ZERO);
    }
    let pair_arcs: Vec<usize> = inp
        .pairs
        .iter()
        .enumerate()
        .map(|(k, &(i, j, tt))| {
            let mut c = tier(0, (tt > inp.t0) as i64);
            c[0] = inp.fallback.is_some_and(|f| f[k]) as i64;
            c[3] = tt as i64;
            net.add(i, ni + j, inp.demand[i].max(0), c)
        })
        .collect();
    let mut reserve_arcs = Vec::new();
    for j in 0..nj {
        let cap = inp.capacity[j].max(0);
        match inp.reserve_free {
            Some(free) => {
                let a = free[j].clamp(0, cap);
                net.add(ni + j, t, a, ZERO);
                reserve_arcs.push(net.add(ni + j, t, cap - a, tier(1, 0)));
            }
            None => {
                net.add(ni + j, t, cap, ZERO);
            }
        }
    }
    net.min_cost_max_flow(s, t);

    let flow: Vec<i64> = pair_arcs.iter().map(|&k| net.flow(k)).collect();
    let served: i64 = flow.iter().sum();
    let late = inp.pairs.iter().zip(&flow).filter(|(p, _)| p.2 > inp.t0).map(|(_, f)| f).sum();
    let walk = inp.pairs.iter().zip(&flow).map(|(p, f)| p.2 as i64 * f).sum();
    FlowResult {
        unserved: inp.demand.iter().map(|d| d.max(&0)).sum::<i64>() - served,
        fallback: inp.fallback.map_or(0, |f| f.iter().zip(&flow).filter(|p| *p.0).map(|p| p.1).sum()),
        reserve: reserve_arcs.iter().map(|&k| net.flow(k)).sum(),
        late,
        walk,
        flow,
    }
}

/// Flow for the MILP's chosen sites (capacities from x, m).
pub fn assign_for(p: &Problem, sol: &Solution) -> FlowResult {
    let demand: Vec<i64> = p.demand.iter().map(|d| d.round() as i64).collect();
    let cap: Vec<f64> = p
        .sites
        .iter()
        .enumerate()
        .map(|(j, s)| if sol.x[j] { s.base + s.q * sol.m[j] as f64 } else { 0.0 })
        .collect();
    let capacity: Vec<i64> =
        cap.iter().zip(&p.sites).map(|(c, s)| (c.floor() - s.fixed_load).max(0.0) as i64).collect();
    let reserve = p.order.iter().position(|&o| o == Objective::Reserve);
    let late = p.order.iter().position(|&o| o == Objective::Late);
    let free: Option<Vec<i64>> = reserve.map(|_| {
        cap.iter().zip(&p.sites).map(|(c, s)| ((p.rho * c).floor() - s.fixed_load).max(0.0) as i64).collect()
    });
    let pairs: Vec<(usize, usize, u32)> = p.pairs.iter().map(|pr| (pr.i, pr.j, pr.t)).collect();
    let fallback: Vec<bool> = p.pairs.iter().map(|pr| pr.fallback).collect();
    assign(&FlowInput {
        demand: &demand,
        capacity: &capacity,
        reserve_free: free.as_deref(),
        pairs: &pairs,
        t0: p.t0,
        reserve_before_late: match (reserve, late) {
            (Some(r), Some(l)) => r < l,
            _ => true,
        },
        fallback: fallback.iter().any(|&f| f).then_some(&fallback[..]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_short_then_spills() {
        let r = assign(&FlowInput {
            demand: &[10, 5],
            capacity: &[8, 100],
            reserve_free: None,
            pairs: &[(0, 0, 100), (0, 1, 500), (1, 0, 50), (1, 1, 2000)],
            t0: 900,
            reserve_before_late: true,
            fallback: None,
        });
        assert_eq!(r.unserved, 0);
        assert_eq!(r.late, 0);
        // District 1 is closer to site 0 than district 0 would gain by using it.
        assert_eq!(r.flow, vec![3, 7, 5, 0]);
        assert_eq!(r.walk, 3 * 100 + 7 * 500 + 5 * 50);
    }

    /// A fallback pair is used only for people no regular pair can take, even when
    /// it is shorter.
    #[test]
    fn fallback_only_for_the_rest() {
        let r = assign(&FlowInput {
            demand: &[10],
            capacity: &[6, 100],
            reserve_free: None,
            pairs: &[(0, 0, 100), (0, 1, 50)],
            t0: 900,
            reserve_before_late: true,
            fallback: Some(&[false, true]),
        });
        assert_eq!((r.unserved, r.fallback), (0, 4));
        assert_eq!(r.flow, vec![6, 4]);
    }

    #[test]
    fn empty() {
        let r = assign(&FlowInput { demand: &[], capacity: &[], reserve_free: None, pairs: &[], t0: 900, reserve_before_late: true, fallback: None });
        assert_eq!(r.unserved, 0);
    }
}
