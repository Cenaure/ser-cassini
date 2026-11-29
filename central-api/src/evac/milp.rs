//! Stage G: siting MILP solved lexicographically with HiGHS (spec §9–§10).
//! Pure optimisation: it sees districts, sites and a sparse travel-time table,
//! never rasters or the network.

use std::{collections::BTreeMap, time::Instant};

use highs::{Col, HighsModelStatus, HighsSolutionStatus, RowProblem, Sense};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Objective {
    Unserved,
    /// People on fallback pairs (walk beyond T_max or to a site below the minimum
    /// station capacity; not in the spec).
    Fallback,
    Reserve,
    Late,
    Redundancy,
    N1,
    NewStations,
    NewModules,
    Walk,
}

impl Objective {
    /// Objectives that only take integer values: their locks are rounded.
    fn integer(self) -> bool {
        matches!(self, Objective::Reserve | Objective::Redundancy | Objective::NewStations | Objective::NewModules)
    }
}

#[derive(Clone, Debug)]
pub struct Site {
    /// B_j: capacity without modules.
    pub base: f64,
    /// q_j: people per module.
    pub q: f64,
    /// M_j.
    pub max_modules: u32,
    /// e_j.
    pub eligible: bool,
    /// g_j.
    pub group: Option<u64>,
    /// m⁰_j when the site was pre-installed (x⁰_j = 1).
    pub pre_modules: Option<u32>,
    /// People already placed here by an earlier run (subtracted from capacity).
    pub fixed_load: f64,
    /// Modules an open site needs to reach the minimum station capacity
    /// (not in the spec; 0 = none). Pre-installed sites keep m⁰_j instead.
    pub min_modules: u32,
}

impl Site {
    fn kept(&self) -> bool {
        self.eligible && self.pre_modules.is_some()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Pair {
    pub i: usize,
    pub j: usize,
    /// T_ij, seconds.
    pub t: u32,
    /// Fallback pair: only for districts the regular pairs cannot serve.
    pub fallback: bool,
}

#[derive(Clone, Debug)]
pub struct Targets {
    pub max_unserved: f64,
    pub alpha: f64,
    pub max_redundancy: Option<f64>,
    pub max_reserve: Option<f64>,
    pub beta: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Problem {
    /// P_i.
    pub demand: Vec<f64>,
    pub sites: Vec<Site>,
    /// 𝓔 (only pairs with T_ij ≤ T_max).
    pub pairs: Vec<Pair>,
    pub t0: u32,
    /// ρ; C7 is built only when `order` contains Reserve.
    pub rho: f64,
    /// (R, κ); C8 is built only when Some and `order` contains Redundancy.
    pub redundancy: Option<(u32, f64)>,
    /// C9 is built only when `order` contains N1.
    pub modules_available: Option<u32>,
    pub max_new_stations: Option<u32>,
    pub order: Vec<Objective>,
    /// Resource-first variant; None = service-first.
    pub targets: Option<Targets>,
    pub time_limit_s: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Status {
    /// Every stage proven optimal.
    Optimal,
    /// Every stage has a solution, at least one hit the time limit.
    Feasible,
    /// A stage found no solution; the last incumbent is returned.
    Partial,
    Infeasible,
}

#[derive(Clone, Debug, Serialize)]
pub struct StageReport {
    pub objective: Objective,
    pub value: Option<f64>,
    pub proven: bool,
    /// HiGHS's relative MIP gap when the stage stopped (0 if proven; None if unknown).
    pub gap: Option<f64>,
    pub seconds: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Solution {
    pub x: Vec<bool>,
    pub m: Vec<u32>,
    pub y: Vec<f64>,
    /// Per district: (R_i, groups covered, d_i).
    pub redundancy: Vec<Option<RedundancyInfo>>,
    pub r: Vec<Option<f64>>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct RedundancyInfo {
    pub required: u32,
    pub covered: u32,
    pub deficit: u32,
    pub structural_deficit: u32,
}

#[derive(Debug)]
pub struct MilpResult {
    pub status: Status,
    pub stages: Vec<StageReport>,
    pub solution: Option<Solution>,
}

struct Vars {
    x: Vec<Col>,
    m: Vec<Col>,
    y: Vec<Col>,
    u: Vec<Col>,
    v: Vec<Option<Col>>,
    d: Vec<Option<Col>>,
    r: Vec<Option<Col>>,
    /// R_i and R per district for reporting.
    req: Vec<(u32, u32)>,
}

/// C_j as (column, coefficient) terms, optionally scaled.
fn capacity(vars: &Vars, s: &Site, j: usize, scale: f64) -> [(Col, f64); 2] {
    [(vars.x[j], s.base * scale), (vars.m[j], s.q * scale)]
}

/// A_i: indices into `pairs` with T_ij ≤ T_0, per district.
fn within_t0(p: &Problem) -> Vec<Vec<usize>> {
    let mut a = vec![Vec::new(); p.demand.len()];
    for (k, pr) in p.pairs.iter().enumerate() {
        if pr.t <= p.t0 {
            a[pr.i].push(k);
        }
    }
    a
}

fn build(p: &Problem) -> (RowProblem, Vars) {
    let mut pb = RowProblem::default();
    let n_i = p.demand.len();
    let uses = |o: Objective| p.order.contains(&o);

    // Sites. C1 (x ≤ e) and C3 (keep survivors) as bounds.
    let mut x = Vec::new();
    let mut m = Vec::new();
    for s in &p.sites {
        let (lo, hi) = if s.kept() { (1.0, 1.0) } else if s.eligible { (0.0, 1.0) } else { (0.0, 0.0) };
        x.push(pb.add_integer_column(0.0, lo..=hi));
        let mmax = if s.eligible { s.max_modules.max(s.pre_modules.unwrap_or(0)) as f64 } else { 0.0 };
        let mmin = if s.kept() { s.pre_modules.unwrap_or(0) as f64 } else { 0.0 };
        m.push(pb.add_integer_column(0.0, mmin..=mmax));
    }
    let y: Vec<Col> = p.pairs.iter().map(|pr| pb.add_column(0.0, 0.0..=p.demand[pr.i])).collect();
    let u: Vec<Col> = p.demand.iter().map(|&d| pb.add_column(0.0, 0.0..=d)).collect();
    let v: Vec<Option<Col>> = p
        .sites
        .iter()
        .map(|s| (uses(Objective::Reserve) && s.eligible).then(|| pb.add_integer_column(0.0, 0.0..)))
        .collect();
    let mut vars = Vars { x, m, y, u, v, d: vec![None; n_i], r: vec![None; n_i], req: vec![(0, 0); n_i] };

    let mut by_site: Vec<Vec<usize>> = vec![Vec::new(); p.sites.len()];
    let mut by_district: Vec<Vec<usize>> = vec![Vec::new(); n_i];
    for (k, pr) in p.pairs.iter().enumerate() {
        by_site[pr.j].push(k);
        by_district[pr.i].push(k);
    }

    for (j, s) in p.sites.iter().enumerate() {
        // C2: m_j ≤ M_j x_j; m_j ≥ x_j when B_j = 0 (≥ min_modules · x_j if larger).
        let mmax = s.max_modules.max(s.pre_modules.unwrap_or(0)) as f64;
        pb.add_row(..=0.0, [(vars.m[j], 1.0), (vars.x[j], -mmax)]);
        let mmin = s.min_modules.max((s.base <= 0.0) as u32) as f64;
        if mmin > 0.0 {
            pb.add_row(0.0.., [(vars.m[j], 1.0), (vars.x[j], -mmin)]);
        }
        // C5: Q_j + fixed ≤ C_j.
        let q: Vec<(Col, f64)> = by_site[j].iter().map(|&k| (vars.y[k], 1.0)).collect();
        let row = q.iter().copied().chain(capacity(&vars, s, j, -1.0));
        pb.add_row(..=-s.fixed_load, row);
        // C7: Q_j + fixed ≤ ρ C_j + v_j.
        if let Some(vj) = vars.v[j] {
            let row = q.iter().copied().chain(capacity(&vars, s, j, -p.rho)).chain([(vj, -1.0)]);
            pb.add_row(..=-s.fixed_load, row);
        }
    }
    // y_ij ≤ min(P_i, max C_j) x_j: implied by C2 + C5 for integer x, so the
    // optimum is unchanged, but without it the LP relaxation can open a site by a
    // fraction just large enough for its load, which makes the station-count
    // stages very slow to prove.
    for (k, pr) in p.pairs.iter().enumerate() {
        let s = &p.sites[pr.j];
        if !s.eligible {
            continue;
        }
        let cmax = s.base + s.q * s.max_modules.max(s.pre_modules.unwrap_or(0)) as f64;
        let ub = p.demand[pr.i].min(cmax);
        pb.add_row(..=0.0, [(vars.y[k], 1.0), (vars.x[pr.j], -ub)]);
    }
    // C4: Σ_j y_ij + u_i = P_i.
    for i in 0..n_i {
        let row = by_district[i].iter().map(|&k| (vars.y[k], 1.0)).chain([(vars.u[i], 1.0)]);
        pb.add_row(p.demand[i]..=p.demand[i], row);
    }

    let a = within_t0(p);
    // C8 redundancy.
    if let (Some((big_r, kappa)), true) = (p.redundancy, uses(Objective::Redundancy)) {
        for i in 0..n_i {
            let need = kappa * p.demand[i];
            if p.demand[i] <= 0.0 {
                continue;
            }
            // G_i: groups with an eligible site in A_i that could hold κP_i.
            let mut groups: BTreeMap<u64, Vec<Col>> = BTreeMap::new();
            for &k in &a[i] {
                let j = p.pairs[k].j;
                let s = &p.sites[j];
                let Some(g) = s.group else { continue };
                if !s.eligible || s.base + s.q * (s.max_modules.max(s.pre_modules.unwrap_or(0)) as f64) < need {
                    continue;
                }
                let z = pb.add_integer_column(0.0, 0.0..=1.0);
                pb.add_row(..=0.0, [(z, 1.0), (vars.x[j], -1.0)]);
                pb.add_row(..=0.0, [(z, need)].into_iter().chain(capacity(&vars, s, j, -1.0)));
                groups.entry(g).or_default().push(z);
            }
            let req = big_r.min(groups.len() as u32);
            vars.req[i] = (req, big_r);
            if req == 0 {
                continue;
            }
            let mut cover = Vec::new();
            for zs in groups.values() {
                let b = pb.add_integer_column(0.0, 0.0..=1.0);
                pb.add_row(..=0.0, [(b, 1.0)].into_iter().chain(zs.iter().map(|&z| (z, -1.0))));
                cover.push((b, 1.0));
            }
            let d = pb.add_integer_column(0.0, 0.0..=req as f64);
            pb.add_row(req as f64.., cover.into_iter().chain([(d, 1.0)]));
            vars.d[i] = Some(d);
        }
    }
    // C9 N−1 (diagnostic).
    if uses(Objective::N1) {
        for i in 0..n_i {
            if p.demand[i] <= 0.0 {
                continue;
            }
            if a[i].is_empty() {
                vars.r[i] = Some(pb.add_column(0.0, p.demand[i]..=p.demand[i]));
                continue;
            }
            let r = pb.add_column(0.0, 0.0..);
            let sites: Vec<usize> = a[i].iter().map(|&k| p.pairs[k].j).collect();
            for &kk in &sites {
                let row = sites
                    .iter()
                    .filter(|&&j| j != kk)
                    .flat_map(|&j| capacity(&vars, &p.sites[j], j, 1.0))
                    .chain([(r, 1.0)]);
                pb.add_row(p.demand[i].., row);
            }
            vars.r[i] = Some(r);
        }
    }
    // C10 resources.
    let pre: f64 = p.sites.iter().filter(|s| s.kept()).map(|s| s.pre_modules.unwrap_or(0) as f64).sum();
    if let Some(avail) = p.modules_available {
        pb.add_row(..=avail as f64 + pre, vars.m.iter().map(|&c| (c, 1.0)));
    }
    if let Some(max_new) = p.max_new_stations {
        let row = p.sites.iter().zip(&vars.x).filter(|(s, _)| !s.kept()).map(|(_, &c)| (c, 1.0));
        pb.add_row(..=max_new as f64, row);
    }
    // Resource-first targets.
    if let Some(t) = &p.targets {
        pb.add_row(..=t.max_unserved, vars.u.iter().map(|&c| (c, 1.0)));
        let total: f64 = p.demand.iter().sum();
        let late = p.pairs.iter().zip(&vars.y).filter(|(pr, _)| pr.t > p.t0).map(|(_, &c)| (c, 1.0));
        pb.add_row(..=(1.0 - t.alpha) * total, vars.u.iter().map(|&c| (c, 1.0)).chain(late));
        if let Some(dmax) = t.max_redundancy {
            pb.add_row(..=dmax, vars.d.iter().flatten().map(|&c| (c, 1.0)));
        }
        if let Some(vmax) = t.max_reserve {
            pb.add_row(..=vmax, vars.v.iter().flatten().map(|&c| (c, 1.0)));
        }
        if let Some(beta) = t.beta {
            for (i, &c) in vars.u.iter().enumerate() {
                pb.add_row(..=(1.0 - beta) * p.demand[i], [(c, 1.0)]);
            }
        }
    }
    (pb, vars)
}

/// Objective as linear terms; NewModules omits the constant −Σ m⁰ (added in `value`).
fn terms(p: &Problem, vars: &Vars, o: Objective) -> Vec<(Col, f64)> {
    match o {
        Objective::Unserved => vars.u.iter().map(|&c| (c, 1.0)).collect(),
        Objective::Reserve => vars.v.iter().flatten().map(|&c| (c, 1.0)).collect(),
        Objective::Fallback => {
            p.pairs.iter().zip(&vars.y).filter(|(pr, _)| pr.fallback).map(|(_, &c)| (c, 1.0)).collect()
        }
        Objective::Late => {
            p.pairs.iter().zip(&vars.y).filter(|(pr, _)| pr.t > p.t0).map(|(_, &c)| (c, 1.0)).collect()
        }
        Objective::Redundancy => vars.d.iter().flatten().map(|&c| (c, 1.0)).collect(),
        Objective::N1 => vars.r.iter().flatten().map(|&c| (c, 1.0)).collect(),
        Objective::NewStations => {
            p.sites.iter().zip(&vars.x).filter(|(s, _)| !s.kept()).map(|(_, &c)| (c, 1.0)).collect()
        }
        Objective::NewModules => vars.m.iter().map(|&c| (c, 1.0)).collect(),
        Objective::Walk => p.pairs.iter().zip(&vars.y).map(|(pr, &c)| (c, pr.t as f64)).collect(),
    }
}

fn eval(t: &[(Col, f64)], sol: &[f64]) -> f64 {
    t.iter().map(|&(c, w)| w * sol[c.index()]).sum()
}

fn pre_modules(p: &Problem) -> f64 {
    p.sites.iter().filter(|s| s.kept()).map(|s| s.pre_modules.unwrap_or(0) as f64).sum()
}

pub fn solve(p: &Problem) -> MilpResult {
    let start = Instant::now();
    let (_, vars) = build(p);
    let mut incumbent: Option<Vec<f64>> = None;
    let mut stages = Vec::new();
    let mut status = Status::Optimal;
    let mut locks: Vec<(Vec<(Col, f64)>, f64)> = Vec::new();

    for (k, &obj) in p.order.iter().enumerate() {
        let stage_start = Instant::now();
        // A fresh HiGHS instance per stage (same columns, plus the locks so far),
        // started from the previous stage's solution, which satisfies every lock.
        let t = terms(p, &vars, obj);
        let solve_stage = |start_from: Option<&Vec<f64>>| {
            let (mut pb, _) = build(p);
            for (row, lock) in &locks {
                pb.add_row(..=*lock, row.iter().copied());
            }
            let mut model = pb.optimise(Sense::Minimise);
            model.make_quiet();
            for &(c, w) in &t {
                model.change_column_cost(c, w);
            }
            let remaining = (p.time_limit_s - start.elapsed().as_secs_f64()).max(1.0);
            model.set_option("time_limit", remaining);
            if let Some(sol) = start_from {
                model.set_solution(Some(sol), None, None, None);
            }
            model.solve()
        };
        let mut solved = solve_stage(incumbent.as_ref());
        // HiGHS (1.16) can mis-evaluate a MIP start after presolve and report a
        // smaller optimum than the solution it returns (spec test T2). Its reported
        // objective then disagrees with the returned columns: solve again cold.
        if incumbent.is_some() && solved.primal_solution_status() == HighsSolutionStatus::Feasible {
            let v = eval(&t, solved.get_solution().columns());
            if (solved.objective_value() - v).abs() > 1e-6 * v.abs().max(1.0) {
                println!("  evac: {obj:?}: HiGHS mis-evaluated the MIP start, re-solving without it");
                solved = solve_stage(None);
            }
        }
        let ms = solved.status();
        let gap = if ms == HighsModelStatus::Optimal { Some(0.0) } else { Some(solved.mip_gap()).filter(|g| g.is_finite()) };
        let found = (solved.primal_solution_status() == HighsSolutionStatus::Feasible)
            .then(|| solved.get_solution().columns().to_vec());
        let (sol, proven) = match (found, incumbent.as_ref()) {
            (Some(s), Some(old)) if ms != HighsModelStatus::Optimal && eval(&t, old) < eval(&t, &s) => (old.clone(), false),
            (Some(s), _) => (s, ms == HighsModelStatus::Optimal),
            (None, Some(old)) if ms != HighsModelStatus::Infeasible => (old.clone(), false),
            (None, _) => {
                stages.push(StageReport { objective: obj, value: None, proven: false, gap: None, seconds: stage_start.elapsed().as_secs_f64() });
                status = if k == 0 && ms == HighsModelStatus::Infeasible { Status::Infeasible } else { Status::Partial };
                break;
            }
        };
        let raw = eval(&t, &sol);
        if !proven {
            status = Status::Feasible;
        }
        let shown = if obj == Objective::NewModules { raw - pre_modules(p) } else { raw };
        stages.push(StageReport {
            objective: obj,
            value: Some(if obj.integer() { shown.round() } else { shown }),
            proven,
            gap: if proven { Some(0.0) } else { gap },
            seconds: stage_start.elapsed().as_secs_f64(),
        });
        // Lock Z_k ≤ z* before the next stage.
        let lock = if obj.integer() { raw.round() } else { raw + 1e-6 * raw.abs().max(1.0) };
        locks.push((t, lock));
        incumbent = Some(sol);
    }
    // Skipped stages after a failure are still reported.
    for &obj in &p.order[stages.len()..] {
        stages.push(StageReport { objective: obj, value: None, proven: false, gap: None, seconds: 0.0 });
    }
    let solution = incumbent.map(|sol| extract(p, &vars, &sol));
    MilpResult { status, stages, solution }
}

fn extract(p: &Problem, vars: &Vars, sol: &[f64]) -> Solution {
    let val = |c: Col| sol[c.index()];
    let x: Vec<bool> = vars.x.iter().map(|&c| val(c) > 0.5).collect();
    let m: Vec<u32> = vars.m.iter().zip(&x).map(|(&c, &open)| if open { val(c).round() as u32 } else { 0 }).collect();
    let y = vars.y.iter().map(|&c| val(c).max(0.0)).collect();
    let r = vars.r.iter().map(|c| c.map(val)).collect();
    let redundancy = redundancy_report(p, &x, &m, &vars.req);
    Solution { x, m, y, redundancy, r }
}

/// Recompute coverage b_ig from the chosen sites (spec: "recompute b for reporting").
fn redundancy_report(p: &Problem, x: &[bool], m: &[u32], req: &[(u32, u32)]) -> Vec<Option<RedundancyInfo>> {
    let Some((big_r, kappa)) = p.redundancy else { return vec![None; p.demand.len()] };
    if !p.order.contains(&Objective::Redundancy) {
        return vec![None; p.demand.len()];
    }
    let a = within_t0(p);
    (0..p.demand.len())
        .map(|i| {
            if p.demand[i] <= 0.0 {
                return None;
            }
            let mut covered = std::collections::BTreeSet::new();
            for &k in &a[i] {
                let j = p.pairs[k].j;
                let s = &p.sites[j];
                let cap = s.base + s.q * m[j] as f64;
                if x[j] && cap >= kappa * p.demand[i] {
                    if let Some(g) = s.group {
                        covered.insert(g);
                    }
                }
            }
            let (required, _) = req[i];
            let covered = covered.len() as u32;
            Some(RedundancyInfo {
                required,
                covered,
                deficit: required.saturating_sub(covered),
                structural_deficit: big_r - required,
            })
        })
        .collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::evac::flow;

    pub fn base_problem(plan: bool) -> Problem {
        let site = |base: f64, max: u32, g: u64| Site {
            base,
            q: 100.0,
            max_modules: max,
            eligible: true,
            group: Some(g),
            pre_modules: None,
            fixed_load: 0.0,
            min_modules: 0,
        };
        let pairs = [(0, 0, 300), (0, 1, 720), (0, 2, 1080), (1, 0, 850), (1, 1, 240), (2, 1, 480), (2, 2, 180)]
            .into_iter()
            .map(|(i, j, t)| Pair { i, j, t, fallback: false })
            .collect();
        use Objective::*;
        Problem {
            demand: vec![500.0, 800.0, 300.0],
            sites: vec![site(300.0, 3, 1), site(500.0, 2, 2), site(0.0, 8, 3)],
            pairs,
            t0: 900,
            rho: if plan { 0.8 } else { 1.0 },
            redundancy: Some((2, 0.25)),
            modules_available: None,
            max_new_stations: None,
            order: if plan {
                vec![Unserved, Reserve, Late, Redundancy, NewStations, NewModules, Walk]
            } else {
                vec![Unserved, Late, NewStations, NewModules, Walk]
            },
            targets: None,
            time_limit_s: 30.0,
        }
    }

    fn values(r: &MilpResult) -> BTreeMap<Objective, f64> {
        assert_eq!(r.status, Status::Optimal);
        r.stages.iter().map(|s| (s.objective, s.value.unwrap())).collect()
    }

    /// (modules, capacity, load) per open site from the exact flow.
    fn sites(p: &Problem, r: &MilpResult) -> Vec<(usize, u32, i64, i64)> {
        let sol = r.solution.as_ref().unwrap();
        let f = flow::assign_for(p, sol);
        (0..p.sites.len())
            .filter(|&j| sol.x[j])
            .map(|j| {
                let cap = (p.sites[j].base + p.sites[j].q * sol.m[j] as f64) as i64;
                let load: i64 = p.pairs.iter().zip(&f.flow).filter(|(pr, _)| pr.j == j).map(|(_, &v)| v).sum();
                (j + 1, sol.m[j], cap, load)
            })
            .collect()
    }

    fn check(p: &Problem, expect: &[(Objective, f64)], expect_sites: &[(usize, u32, i64, i64)]) {
        let r = solve(p);
        let v = values(&r);
        for &(o, want) in expect {
            assert!((v[&o] - want).abs() < 0.5, "{o:?}: got {} want {want}", v[&o]);
        }
        assert_eq!(sites(p, &r), expect_sites);
        // The exact flow must reproduce the MILP's y-dependent values.
        let f = flow::assign_for(p, r.solution.as_ref().unwrap());
        assert!((f.unserved as f64 - v[&Objective::Unserved]).abs() < 0.5);
        assert!((f.late as f64 - v[&Objective::Late]).abs() < 0.5);
        assert!((f.walk as f64 - v[&Objective::Walk]).abs() < 0.5);
        if let Some(res) = v.get(&Objective::Reserve) {
            assert!((f.reserve as f64 - res).abs() < 0.5);
        }
    }

    use Objective::*;

    #[test]
    fn t1_plan() {
        let p = base_problem(true);
        check(
            &p,
            &[(Unserved, 0.0), (Reserve, 0.0), (Late, 260.0), (Redundancy, 0.0), (NewStations, 3.0), (NewModules, 12.0), (Walk, 745_200.0)],
            &[(1, 3, 600, 480), (2, 2, 700, 560), (3, 7, 700, 560)],
        );
    }

    #[test]
    fn t2_plan_six_modules() {
        let mut p = base_problem(true);
        p.modules_available = Some(6);
        check(
            &p,
            &[(Unserved, 200.0), (Reserve, 280.0), (Late, 0.0), (Redundancy, 0.0), (NewStations, 3.0), (NewModules, 6.0), (Walk, 342_000.0)],
            &[(1, 1, 400, 400), (2, 2, 700, 700), (3, 3, 300, 300)],
        );
    }

    #[test]
    fn open_site_gets_min_modules() {
        let mut p = base_problem(true);
        p.modules_available = Some(6);
        p.sites[2].min_modules = 5;
        let r = solve(&p);
        let sol = r.solution.as_ref().unwrap();
        assert!(!sol.x[2] || sol.m[2] >= 5, "site 3 open with {} modules", sol.m[2]);
        assert!(sol.m.iter().sum::<u32>() <= 6);
    }

    fn respond_from_t1(modules: u32) -> Problem {
        let mut p = base_problem(false);
        p.redundancy = None;
        p.sites[0].pre_modules = Some(3);
        p.sites[1].pre_modules = Some(2);
        p.sites[1].eligible = false; // flooded
        p.sites[2].pre_modules = Some(7);
        p.modules_available = Some(modules);
        p
    }

    #[test]
    fn t3_respond_no_modules() {
        let p = respond_from_t1(0);
        check(
            &p,
            &[(Unserved, 300.0), (Late, 400.0), (NewStations, 0.0), (NewModules, 0.0), (Walk, 941_000.0)],
            &[(1, 3, 600, 600), (3, 7, 700, 700)],
        );
    }

    #[test]
    fn t4_respond_ten_modules() {
        let p = respond_from_t1(10);
        check(
            &p,
            &[(Unserved, 200.0), (Late, 500.0), (NewStations, 0.0), (NewModules, 1.0), (Walk, 1_104_000.0)],
            &[(1, 3, 600, 600), (3, 8, 800, 800)],
        );
    }

    #[test]
    fn t5_respond_new_site() {
        let mut p = respond_from_t1(10);
        p.sites.push(Site { base: 0.0, q: 100.0, max_modules: 5, eligible: true, group: Some(2), pre_modules: None, fixed_load: 0.0, min_modules: 0 });
        p.pairs.push(Pair { i: 1, j: 3, t: 600, fallback: false });
        p.pairs.push(Pair { i: 0, j: 3, t: 1500, fallback: false });
        check(
            &p,
            &[(Unserved, 0.0), (Late, 200.0), (NewStations, 1.0), (NewModules, 5.0), (Walk, 915_000.0)],
            &[(1, 3, 600, 600), (3, 7, 700, 500), (4, 5, 500, 500)],
        );
    }

    #[test]
    fn empty_problem_does_not_crash() {
        let mut p = base_problem(true);
        p.demand.clear();
        p.pairs.clear();
        let r = solve(&p);
        assert_ne!(r.status, Status::Infeasible);
    }
}
