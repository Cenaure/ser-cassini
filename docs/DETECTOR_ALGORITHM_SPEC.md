# Detector — Evacuation Spot Placement Spec v2.1

Implementation language: **Rust**. CONFIG = configurable value (default given). DECISION = ask the human, do not invent.

## 0. Goal

Inputs: Copernicus flood map + Copernicus DEM, OSM walk network, population, candidate sites. Output: which sites to open, modules per site, and people→site assignments.

Modes (one shared model):
- `plan` — before a flood, no flood map; choose sites freely.
- `respond` — flood map required; keep surviving pre-installed sites, open new dry sites with modules in stock, reassign people. Works without a prior plan.

Non-goals: flood simulation/forecast, monetary costs, vehicle routing. Results need on-site verification.

## 1. Inputs

Copernicus (GFM, Sentinel-1, ~20 m): Observed Flood Extent (**mandatory** in `respond`), Reference Water Mask, Exclusion Mask (SAR blind areas), Likelihood 0–100, acquisition time. Copernicus DEM GLO-30/EEA-10.
- Missing reference water → DEM water-body mask, else OSM water. Missing exclusion mask → none excluded + warning. Missing likelihood → confidence null.
- DEM is a **DSM** (includes buildings/trees). Never use DEM over a building footprint as ground. Only relative heights are used; all rasters must share one vertical datum.

Other required: AOI polygon, OSM walk network (with fetch time), population (district table or population raster), candidate sites, `modules_available` (required in `respond`). Optional: previous plan output, manual station status. Missing population or candidates → stop with error.

## 2. Pipeline

A harmonise rasters → B flood state + depth (`respond`) → C risk groups (`plan`) → D walk graph + accessibility (flood-updated in `respond`) → E demand → F site eligibility → G siting MILP (lexicographic) → H exact integer assignment (min-cost max-flow) → I outputs. Stages exchange data through defined structures; the optimizer does no routing or raster work.

## 3. A — Rasters

Working CRS: UTM zone of AOI centroid. Grid resolution 20 m (CONFIG). Categorical layers and likelihood: nearest-neighbour; DEM: bilinear. Nodata → `UNKNOWN`.

## 4. B — Flood state and depth (`respond`)

**States** (precedence): `PERMANENT_WATER` (reference water) > `FLOODED` (flood extent) > `UNKNOWN` (exclusion/nodata) > `DRY`. Derived later: `FLOODED_INFERRED`, `AT_RISK`. Likelihood stored as confidence only; flooded cells are never passable.

**Water surface (WSE) and depth.** W = FLOODED ∪ PERMANENT_WATER.
1. Label 8-connected components of W.
2. Boundary cells: cells of a component with a 4-neighbour in `DRY` (not `UNKNOWN`).
3. Outliers (shore buildings): drop boundary cells with z > median + γ·1.4826·MAD, γ = 3. If < 5 boundary cells remain → WSE null, `depth_quality = none`.
4. WSE of each component cell = elevation of nearest remaining boundary cell (Euclidean), then focal median over a 7×7 window within the component.
5. D = min(10, max(0, WSE − z)). Depth is an indicator only.

**SAR blind spot.** Region-grow (8-neighbour BFS) from FLOODED cells with known WSE into `UNKNOWN` cells with z ≤ WSE + ε (ε = 0) → `FLOODED_INFERRED`, inheriting WSE. CONFIG on/off (default on). Treated as FLOODED, reported separately.

**Safety margin.** BFS from flooded cells through non-water cells with z ≤ WSE_src + Δh (Δh = 1.0 m) within 1000 m → `AT_RISK`. Static buffer, not a simulation.

## 5. C — Risk groups (`plan`)

HAND (height above nearest drainage) from DEM: fill pits/depressions, resolve flats, D8 flow direction, accumulation; channels = accumulation area ≥ 1 km² ∪ reference water.
- Band: site HAND (ground ring, §7) binned at [2, 5, 10] m.
- Bank: 8-connected land components after removing channels (dilated 1 cell) and reference water; bridges ignored.
- g_j = (band, bank). Heuristic, needs client validation (DECISION).
- Optional: in `plan`, S_j = 0 if HAND < `plan_min_hand_m` (default off).

## 6. D/E — Network, accessibility, demand

**Graph.** OSM walk network (bidirectional), metric CRS. w_e = ⌈ℓ_e / v⌉ s, v = 1.25 m/s. Optional slope speed (Tobler, normalised to flat = 1). Keep tags bridge, tunnel, layer, covered.

**Districts.** From table (P_i, coords) or population raster aggregated to 200 m cells, split by land components separated by water; population preserved. Snap to nearest node in the same land component within 250 m; access time = snap distance / v. Unsnappable → `NO_NETWORK`, all unserved.

**Flood update.** Sample each edge every 10 m incl. endpoints.

| Edge | Rule | Result |
|---|---|---|
| tunnel/covered/layer < 0 | any FLOODED* within 50 m | removed |
| bridge | water under deck ignored | kept; if over FLOODED* → flag `BRIDGE_OVER_FLOOD` (CONFIG: allow_flagged / block) |
| other | any FLOODED, FLOODED_INFERRED, PERMANENT_WATER with D > wading depth (default 0 → any water) | removed |
| other | any UNKNOWN | CONFIG penalize (w ×1.5, default) / block / allow; flag `UNVERIFIED` |
| other | any AT_RISK | kept (penalty 0), flag `AT_RISK` |

Wading depth > 0 is a DECISION.

**Accessibility.** Per eligible site, Dijkstra from its node with cutoff T_max. T_ij = a_i + dist + a_j (integer s). Keep only T_ij ≤ T_max as a sparse table with route flags (union along shortest path).
𝓔 = {(i,j): T_ij ≤ T_max}, 𝓐 = {(i,j): T_ij ≤ T_0}.

**Demand.**
- `plan`: P_i = population × need_share (default 1.0).
- `respond`: P_i^rescue = population in FLOODED/FLOODED_INFERRED cells (reported, not routed). P'_i = need_share × population in cells that are AT_RISK or within 250 m of flood. CONFIG alternative: all residents. Never relocate population without evidence. With district table only, use the state of the district's point.

## 7. F — Sites

Candidates from table and/or OSM (schools, halls, community/public buildings; pitches, parks, grass). Per site: B_j base capacity, q_j module capacity, M_j max modules (usable area / module footprint if unknown), S_j suitability (unknown → 0 + flag `NEEDS_SITE_CHECK`). New open site B_j = 0; non-expandable M_j = 0. Require B_j + q_jM_j > 0.

**Ground elevation** z_j^g = 10th percentile of DEM in ring (footprint ⊕ 30 m) \ footprint; footprint = building polygon or point ⊕ 30 m.

**Status in `respond`** (region Ω = footprint ⊕ 50 m; first match wins):
1. manual unavailable → `UNAVAILABLE`
2. any FLOODED/FLOODED_INFERRED/PERMANENT_WATER in Ω → `UNAVAILABLE`
3. any AT_RISK in Ω → `UNAVAILABLE` (CONFIG)
4. z_j^g − WSE of nearest flood (within 1000 m) < 1.0 m freeboard → `UNAVAILABLE`
5. manual operational → `OPERATIONAL` (flag override)
6. UNKNOWN share in Ω > 0.5 → `UNKNOWN`
7. else `DRY_BY_DATA` (labelled PROVISIONAL — verify on site)

e_j = S_j · [status ∈ {OPERATIONAL, DRY_BY_DATA}] (CONFIG list). Manual operational never overrides a data `UNAVAILABLE`; report the conflict. `UNKNOWN` never shown as safe. In `plan`, e_j = S_j. Flood map older than 12 h → warning `STALE_FLOOD_MAP`.

## 8. Notation

I districts, J sites, G groups. P_i demand. B_j, q_j, M_j, e_j, g_j. x⁰_j, m⁰_j pre-installed (0 if none); 𝒦 = {j: x⁰_j = 1, e_j = 1}. T_0 = 900 s, T_max = 1800 s. ρ utilisation target (plan 0.8, respond 1.0). R = 2 required groups, κ = 0.25 backup capacity share. M^avail new modules, N^new_max optional new-station limit.

## 9. G — Siting MILP

**Variables:** x_j ∈ {0,1}; m_j ∈ ℤ≥0 (total modules); y_ij ≥ 0 continuous, only on 𝓔; u_i ≥ 0; v_j ∈ ℤ≥0; z_ij ∈ {0,1} on 𝓐; b_ig ∈ {0,1}; d_i ∈ ℤ≥0; r_i ≥ 0 (optional).
y may be continuous: for fixed (x, m) the assignment is a network flow with integral optimum; stage H recomputes exact integers.

C_j = B_j x_j + q_j m_j, Q_j = Σ_i y_ij, l_i = Σ_{j:(i,j)∈𝓔∖𝓐} y_ij.

**Constraints**
- C1 eligibility: x_j ≤ e_j
- C2 modules: m_j ≤ M_j x_j; m_j ≥ x_j if B_j = 0
- C3 keep survivors: x_j = 1, m_j ≥ m⁰_j for j ∈ 𝒦. Lost stations' modules return to stock only if `salvage_lost_modules` (default false).
- C4 conservation: Σ_j y_ij + u_i = P_i
- C5 capacity (hard): Q_j ≤ C_j
- C6 accessibility: no y outside 𝓔
- C7 utilisation (soft): Q_j ≤ ρ C_j + v_j (v_j integer ⇒ v_j = max(0, Q_j − ⌊ρC_j⌋))
- C8 redundancy (`plan`; off in `respond` by default):
  z_ij ≤ x_j, κ P_i z_ij ≤ C_j for (i,j) ∈ 𝓐;
  b_ig ≤ Σ_{j:(i,j)∈𝓐, g_j=g} z_ij;
  Σ_g b_ig + d_i ≥ R_i, R_i = min(R, |G_i|), G_i = groups with an eligible site in 𝓐 having B_j + q_jM_j ≥ κP_i.
  Structural deficit R − R_i is reported, not optimised. Recompute b for reporting.
- C9 N−1 (optional, default off): Σ_{j:(i,j)∈𝓐, j≠k} C_j + r_i ≥ P_i for all i, k with (i,k) ∈ 𝓐; if 𝓐_i empty report r_i = P_i. Diagnostic: ignores competition between districts.
- C10 resources (if configured): Σ_j m_j − Σ_{𝒦} m⁰_j ≤ M^avail; Σ_{j∉𝒦} x_j ≤ N^new_max.

No monetary costs anywhere.

**Objectives**
Z_unserved = Σu_i · Z_reserve = Σv_j · Z_late = Σl_i · Z_redundancy = Σd_i · Z_n1 = Σr_i · Z_new_stations = Σ_{j∉𝒦} x_j · Z_new_modules = Σm_j − Σ_{𝒦} m⁰_j · Z_walk = Σ T_ij y_ij (person·s).

Lexicographic, order CONFIG:
- `plan`: unserved → reserve → late → redundancy → (n1) → new_stations → new_modules → walk
- `respond`: unserved → late → new_stations → new_modules → walk (ρ = 1, reserve omitted)

Reserve precedes late in `plan` so busy stations are not planned at 100 %. Without costs, resource limits are the only brake: `modules_available` required in `respond`, recommended in `plan`.

**Resource-first variant (CONFIG):** constrain Σu ≤ U_max (0), Σ(P−u−l) ≥ αΣP (α = 0.95), optional Σd ≤ D_max, Σv ≤ V_max, optional per-district u_i ≤ (1−β)P_i; then lexmin(new_stations, new_modules, walk). Infeasible → report `TARGETS_INFEASIBLE` and return the service-first solution. Never relax silently. Targets are DECISIONs.

## 10. Lexicographic procedure

For each objective in order: minimise it (warm-start from previous solution); read solution; lock it with Z_k ≤ z* (round for integer objectives: reserve, redundancy, new_stations, new_modules; else z* + 1e-6·max(1,|z*|)); continue.
- Time limit with a feasible solution: lock incumbent value, mark stage "not proven", continue.
- No solution: return last incumbent, status PARTIAL.
- One global time budget (120 s) across stages. Report per-stage value and proof status. Status OPTIMAL only if every stage proven.

## 11. H — Integer assignment (min-cost max-flow)

Fixed capacities C_j of open sites. Network: source → district i (cap P_i, cost 0) → site j for (i,j) ∈ 𝓔 (cap P_i, cost c_ij) → sink.
- Site → sink: if reserve active, two arcs: cap ⌊ρC_j⌋ cost 0, cap C_j − ⌊ρC_j⌋ cost W_reserve; else one arc cap C_j cost 0.
- c_ij = T_ij + W_late · [T_ij > T_0].
- Weights (N = ΣP): take the y-dependent tiers {reserve, late} in priority order; start bound = T_max·N; from lowest priority upward set W_t = bound + 1, bound += W_t·N. Require bound < 2⁶² (i64), else fall back to sequential LPs.
- Maximise flow first (= unserved), then minimise cost. Source supply +N, sink −N.
- Flow values for unserved, reserve, late, walk MUST equal MILP values within 0.5; mismatch = bug.
- Re-run with a newer snapshot: people already at a still-eligible site are fixed (subtract from capacity and demand).

## 12. Outputs

JSON + GeoJSON (stations, assignments) + flood-state raster. Contents:
- status, per-stage objective values and proof; provenance (flood map time, DEM version, OSM time), warnings
- summary: walking demand, served, unserved, served within T_0, rescue demand, stations open/new, modules new/left, total capacity, reserve
- stations: id, status, provisional flag, new flag, base capacity, modules total/new, capacity, assigned, utilisation, risk group, ground elevation, freeboard, coordinates
- assignments: district, site, people, walking time, late flag, route flags
- districts: demand, served, late, unserved, rescue, redundancy and structural deficit
- unavailable sites with reason

No cost fields.

**Metrics** (aggregate and per district; zero denominators → null): coverage 1 − Σu/ΣP; timely coverage Σ(P−u−l)/ΣP; stations open/new; modules new/left; installed capacity ΣC; reserve Σ(C−Q) (total spare ≠ reachable spare); peak utilisation max Q/C; mean walk Z_walk/Σy; redundancy deficit and structural deficit; rescue demand; people on flagged routes.

## 13. Config defaults

mode respond · variant service_first · priority_order mode default · grid 20 m · T_0 900 s · T_max 1800 s · speed 1.25 m/s · slope speed off · ρ plan 0.8 / respond 1.0 · R 2 · κ 0.25 · redundancy in respond off · N−1 off · modules_available none · max_new_stations none · salvage off · targets {U_max 0, α 0.95} · γ 3 · min boundary cells 5 · smooth window 7 · max depth 10 m · infer unknown on, ε 0 · Δh 1.0 m · at-risk distance 1000 m · channel 1 km² · HAND bands [2,5,10] · plan_min_hand off · district cell 200 m · snap 250 m · need_share 1.0 · demand buffer, 250 m · edge sample 10 m · wading 0 m · tunnel buffer 50 m · bridge allow_flagged · unknown penalize ×1.5 · at-risk penalty 0 · site radius 30 m · ring 30 m · site buffer 50 m · freeboard 1.0 m · unknown share 0.5 · at-risk sites unusable · usable statuses OPERATIONAL, DRY_BY_DATA · max map age 12 h · timeout 120 s.

All defaults are provisional, not validated standards. Validate ranges and units; unknown keys → error.

## 14. Acceptance tests

**Optimisation** (exact values). P = {1:500, 2:800, 3:300}. Sites (B, q, M, group): 1 (300,100,3,1), 2 (500,100,2,2), 3 (0,100,8,3). T: (1,1)300 (1,2)720 (1,3)1080 (2,1)850 (2,2)240 (3,2)480 (3,3)180. T_0 900, T_max 1800, R 2, κ 0.25.

| Test | Setup | Expected values | Sites (modules/capacity/load) |
|---|---|---|---|
| T1 | plan, ρ 0.8, no module limit | unserved 0, reserve 0, late 260, redundancy 0, new_st 3, new_mod 12, walk 745 200 | 1: 3/600/480 · 2: 2/700/560 · 3: 7/700/560 |
| T2 | plan, ρ 0.8, modules 6 | unserved 200, reserve 280, late 0, redundancy 0, new_st 3, new_mod 6, walk 342 000 | 1: 1/400/400 · 2: 2/700/700 · 3: 3/300/300 |
| T3 | respond from T1, site 2 flooded, 0 modules | unserved 300, late 400, new_st 0, new_mod 0, walk 941 000 | 1: 3/600/600 · 3: 7/700/700 |
| T4 | T3 with 10 modules | unserved 200, late 500, new_st 0, new_mod 1, walk 1 104 000 | 1: 3/600/600 · 3: 8/800/800 |
| T5 | T4 + new site 4 (0,100,5,2), (2,4) 600, (1,4) 1500 | unserved 0, late 200, new_st 1, new_mod 5, walk 915 000 | 1: 3/600/600 · 3: 7/700/500 · 4: 5/500/500 |

Assignments may differ between equal optima; values may not. Flow must match MILP.

**Flood rasters** (synthetic):
- R1 flat z = 100, flood patch → WSE 100, depth 0.
- R2 z = 100 + |col − 5|, cols 3–7 flooded, 8 rows → WSE 102; depth col 4 = 1, col 5 = 2.
- R3 R2 + col 2 UNKNOWN: z = 101.5 → FLOODED_INFERRED; z = 102.5 → stays UNKNOWN.
- R4 R2, Δh 1 → col 8 (103) AT_RISK, col 9 (104) DRY.
- R5 R2 + one boundary cell 130 → dropped, WSE 102.
- R6 component with < 5 boundary cells → WSE null, still impassable.

**Network / sites:** edge over flooded cell removed and T recomputed; bridge over flood kept + flagged; tunnel 30 m from flood removed; edge through UNKNOWN ×1.5 + flagged; district split by river → two districts, population preserved; district in flooded cell → rescue; site with flood 40 m away → UNAVAILABLE; site 0.5 m above WSE → UNAVAILABLE; mostly-UNKNOWN site → UNKNOWN; manual operational vs flooded → UNAVAILABLE + conflict; building ground from ring, not roof.

**Robustness:** empty population/candidates, no eligible site, all unreachable, flood covers AOI, missing optional layers, timeout (incumbent, not OPTIMAL), i64 overflow guard → no crash, no division by zero.

**Integration:** real AOI + archived GFM event end-to-end; every assignment checked for capacity, T_max, conservation.

## 15. Order of work

Config/input validation + A → B (R tests) → graph, accessibility, flood update → demand → sites/eligibility → MILP + lexicographic (T tests) → flow + consistency → HAND/groups → outputs, metrics, CLI (`plan`, `respond`), integration.

## 16. Limitations (show to users)

Flood map is a snapshot. SAR misses some urban/vegetated water. Depth from DSM is approximate. Uniform walking speed. Risk groups and thresholds are unvalidated heuristics. No guarantee of route or site safety.
