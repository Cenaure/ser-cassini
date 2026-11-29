# Flood Maps — Cassini Hackathon #12 (Prague, 27–29 Nov 2026)

Rust app that pulls Copernicus satellite data for a city and its surroundings
(default AOI: Prague) and serves it as map layers for flood response.
For hackathon rules, tools and pitch advice use the `cassini-hackathon` skill.

## Layout

```
central-api/      Rust API (flood layers + evacuation detector); cache in central-api/data/
population-api/   ReliefGrid: Python/FastAPI GHSL population service; cache in population-api/data/
docs/             detector spec
docker-compose.yml, .env (shared by both; dotenvy finds it in the parent dir)
```

Paths below (`src/…`, `data/…`) are relative to `central-api/`; run `cargo` there.

## Goal

A combined map for a central dashboard, with three layers:

1. **Buildings** — OSM footprints (≈260k in the AOI), each with DEM ground elevation.
2. **Heights** — contour lines from Copernicus DEM (+ optional colour-shaded terrain).
3. **Water** — OSM water areas (exact outlines) plus the Sentinel-1 water outside them
   (or the radar image).

Used for: dashboard display → flood projection (water rising over the DEM from the
current river) → evacuation sites on high ground outside the projected flood.

Flood **prediction** (`src/predict/`) implements `../docs/DETECTOR_V4_V5_SPEC.md` (safety-first
revision): live gauge water levels (ČHMÚ, PEGELONLINE) → stage profile along OSM rivers →
V4 moderate (connected bathtub on corrected terrain) and HAND → **V5 = V4 ∪ HAND**, the default
exclusion envelope → zones red (V4) / orange (HAND only) / green (candidate, not certified safe) /
gray (unknown). Static and stage-conditioned: no discharge, arrival time or velocity; not validated.

The evacuation-site detector (`src/evac/`) implements `../docs/DETECTOR_ALGORITHM_SPEC.md` (v2.1):
flood state + depth → HAND risk groups → OSM walk graph + accessibility → demand →
site eligibility → lexicographic siting MILP (HiGHS) → exact min-cost-flow assignment.
Modes: `plan` (no flood map) and `respond` (flood map required). The dashboard no longer offers
`plan`: it shows the site catalogue (`GET /api/evacuation/sites`) and only draws routes for
`respond` runs (flood projection). `plan` stays in the API/CLI (spec tests T1/T2).

## Commands

```
cargo run --release -- serve            # API on :8080, cache in data/
cargo run --release -- fetch [--evac]   # build every layer into data/ (overwrites); --evac adds walk net + sites
cargo run --release -- vectors          # rebuild contours/water polygons from cached rasters
cargo run --release -- evacuate --city brno --mode plan --modules-available 200
cargo run --release -- evacuate --mode respond --rise-m 3 --modules-available 50   # synthetic flood
cargo run --release -- evacuate --request req.json --out evac_out   # full request (= POST body)
cargo run --release -- predict --city prague --scenario live_trend --horizon-min 60   # live gauges
cargo run --release -- predict --request scenarios/prague_2002.json --out pred_2002  # offline replay
cargo run --release -- predict --scenario rainfall --horizon-min 4320 --rain-mm 120 --rain-hours 48 --animate  # rain → stage, frames
cargo run --release -- predict --dry-run                # check terrain, rivers, gauges, stages only
cargo run --release -- validate --request … --observed obs.geojson [--observed-aoi …] [--permanent-water …] [--roi …]
cargo run --release -- <cmd> --help     # --city, --bbox, --res, --days, --vv-db, --vh-db, --dir, …
cargo test --release                    # spec acceptance tests (T1–T5, R1–R6, network, sites)
docker compose up --build               # (repo root) central-api on :8080 + population-api on :8000
cargo run --release -- serve --no-prewarm   # skip building the default city at startup (compose uses this)
```

Build needs libclang (HiGHS bindings via bindgen) plus cmake and a C++ compiler:
`sudo pacman -S clang`, or point `LIBCLANG_PATH` at a libclang.so.

Cities: `--city <preset>` (prague, brno, ostrava, plzen, olomouc, usti-nad-labem,
ceske-budejovice, hradec-kralove, bratislava, vienna, dresden, budapest; `src/cities.rs`)
or `--city min_lon,min_lat,max_lon,max_lat` (sides ≤ 0.6°). Prague's cache is `data/`,
every other city's is `data/cities/<slug>/`.

## API (`src/server.rs`)

Every endpoint takes `?city=<slug|bbox>` (default: the AOI given on the command line).

| Endpoint | Returns |
|---|---|
| `GET /api/cities` | presets + per-city readiness (layers present, download progress) |
| `POST /api/prepare?city=` | start downloading/building the detector inputs (202 + progress) |
| `GET /api/evacuation?city=&mode=plan\|respond&modules_available=&rise_m=&aoi=&district_cell_m=` | quick run, waits for the result |
| `POST /api/evacuation?city=&wait=true` | full run; body = `evac::config::Request` (unknown keys → 400). Without `wait` → 202 `{id}`, poll `GET /api/evacuation/{id}` |
| `GET /api/evacuation/{id}/{stations,assignments,districts,unavailable_sites}.geojson`, `…/flood_state.png` | map layers of a finished run (PNG bounds = city bbox) |
| `GET /api/evacuation/sites?city=&aoi=&min_hand_m=&min_station_capacity=` | site catalogue: every candidate the site rules accept (no flood, no solve; `evac::catalogue`), with excluded counts. The dashboard's "Sites" view |
| `GET /api/evacuation/schema` | defaults and example request bodies |
| `GET /api/prediction/gauges?city=` | live gauges (ČHMÚ / PEGELONLINE): latest stage, trend, ČHMÚ forecast, flood levels. No model run, city need not be prepared |
| `POST /api/prediction?city=` | V4/V5 prediction; body = `predict::Request` (scenario `live` \| `live_trend` \| `external_forecast` \| `rainfall` \| `prescribed_stage`, `stages`, `what_if_rise_m`, `rainfall`, `step_min`, `gauges`, `river`, `strict`, `animate`). Returns the manifest, per-gauge stages (+ `series`, `rain`), `timeline` (with `animate`) and `replay_request`. Kept in memory (last 20) |
| `GET /api/prediction/{id}[/frame_{k}.png\|zones.png\|zones.geojson\|context.geojson\|v5_risk.tif\|risk_zones.tif\|stage_m.tif\|depth_proxy_m.tif\|terrain_correction_m.tif]` | a prediction's layers (PNG bounds = city bbox; GeoTIFFs on the UTM grid) |
| `GET /api/meta` | bbox, size, sources, latest S1 scene, building count, layer list |
| `GET /api/layers/buildings?bbox=minLon,minLat,maxLon,maxLat` | GeoJSON polygons (`kind`, `name`, `levels`, `height_m`, `ground_m`); max 60k → 413; 503 during first download |
| `GET /api/layers/contours?interval=10` | GeoJSON lines (`elevation_m`, `major` = every 5th); any whole 1–200 m, built on first request |
| `GET /api/layers/water` | GeoJSON: OSM water areas (`source: "osm"`, `kind`, `name`, `osm_type`/`osm_id`, `area_m2`) + Sentinel-1 water outside them (`source: "sentinel-1"`, `area_m2`) |
| `GET /api/raster/{terrain.png,water.png,terrain.tif,water_mask.tif,s1_vv.tif}` | image overlays (bounds = meta bbox) / GeoTIFFs |
| `POST /api/refresh?layer=water\|water_osm\|terrain\|buildings\|walk\|sites\|population` | force re-download, returns new meta; rebuilds loaded detector inputs |

Caching: each layer is built once into `data/` and served from disk afterwards
(per-layer locks, so concurrent requests trigger one download). Terrain never
expires. Water is re-fetched only when the catalog (checked every `--check-hours`, 6 h)
shows a newer S1 scene (then the city's detector inputs are rebuilt in the background).
OSM layers (buildings, walk, sites, rivers, water areas) come from a Geofabrik extract when one covers
the AOI (`src/pbf.rs`): every preset, and custom bboxes inside a preset or inside central CZ.
One download per region into `data/osm_pbf/` (Czech Republic ≈ 955 MB; Bratislava needs
slovakia + austria + hungary), shared by all its cities and resumed after a broken transfer.
The layers not built yet are extracted in one parallel read (nodes in AOI + 0.05°, then the ways
using them; water also reads multipolygon relations and, in a third pass, the outline nodes beyond
the window) into `osm_tiles/pbf.json`, `osm_walk/pbf.json`, `osm_sites/pbf.json`,
`osm_rivers_raw.json`, `osm_water/pbf.json` in Overpass JSON shape. `OSM_PBF=a.pbf,b.pbf` uses local files,
`OSM_PBF=off` forces Overpass; `OSM_PBF_MAX_AGE_DAYS` (30) renews the extract. Otherwise (or if
the extract fails) Overpass in n×n tiles (`osm::tiles_for`: ≤0.065° per tile, max 8×8)
cached in `osm_tiles/`, `osm_walk/`, `osm_sites/`, so an interrupted download resumes.
Gzip and CORS are on.
API only. The frontend is a separate app that consumes these endpoints.

Evacuation: the first request for a city returns 503 `{status: "preparing", progress}` and
starts building its inputs (all layers + `evac::prepare`); poll `/api/cities` or retry.
Runs are kept in memory only (last 50, lost on restart); at most 2 solve at once.

## Code

- `src/cdse.rs`: CDSE OAuth, Process API (429 retry), Catalog API
- `src/maps.rs`: Process API bodies + evalscripts (DEM, S1 median, water mask/PNG)
- `src/layers.rs`: layer builders, cache dir, `meta.json`
- `src/vector.rs`: GeoTIFF read, contour lines, water polygons (`contour` crate)
- `src/osm.rs`: footprints, walk network (`WalkWay`), site candidates (`OsmSite`), rivers;
  source choice (`osm::Layer`), Overpass mirror rotation, tile cache
- `src/pbf.rs`: Geofabrik regions, extract download, local tag filters (= the Overpass queries)
- `src/reliefgrid.rs`: client for the ReliefGrid population service (`RELIEFGRID_URL`)
- `../population-api/` (ReliefGrid): separate Python/FastAPI service, GHSL GHS-POP 2025 (100 m) per grid cell;
  downloads and caches GHSL tiles in `population-api/data/ghsl/`. `GET /api/population/cells`
  is the compact endpoint the Rust API uses; the other endpoints (grid/geojson/map) are for people
- `src/gauges.rs`: ČHMÚ open data (`meta3.json`: WGS_ELE = gauge zero in Bpv, HA = mean stage,
  SPA1–4 flood degrees; `data/<id>.json`: H every 10 min, H_F forecast) and PEGELONLINE (gauge zero
  m NHN, MW, MHW/HHW, W). Cached 1 day (metadata) / 5 min (readings)
- `src/rainfall.rs`: Open-Meteo hourly rain/snow over a gauge's approximate catchment (disk of its area,
  19 points snapped to 0.05°, all gauges in one request — parallel requests got 429), cached 30 min
- `src/predict/`: flood prediction. `runoff` (rainfall scenario: SCS-CN → Nash cascade → rating curve), `profile` (OSM main stems, 20 m samples, median → isotonic →
  Gaussian, multi-gauge offsets along chainage, k-d tree), `model` (connected flood, V4 correction,
  HAND priority-flood drainage, zones), `stage` (prescribed / live / trend / forecast), `terrain`
  (GEDTM30 GeoTIFF reader), `export` (PNG, GeoTIFF, GeoJSON), `validate` (TP/FP/FN, IoU, recall …)
- `src/server.rs`: axum API, per-city state and evacuation jobs; `src/main.rs`: CLI;
  `src/cities.rs`: presets, custom bboxes, cache dirs
- `src/evac/`: detector. `grid` (UTM working grid, stage A), `flood` (B), `hand` (C),
  `network` (D), `demand` (E), `sites` (F), `milp` (G + lexicographic §10), `flow` (H),
  `output` (I), `config` (request + §13 defaults), `assumptions` (**hard-coded stand-ins**
  for population and site capacities until real data arrives), `utm`

### Detector notes

- Missing data is hard-coded in `src/evac/assumptions.rs` and listed in every response
  under `data_gaps`.
- Population, in priority order: the request's `districts` table; GHSL from ReliefGrid
  (`population_ghsl.json`, fetched once per city when `RELIEFGRID_URL` is set); else
  OSM residential floor area / 40 m². With GHSL, each 100 m cell's residents are spread
  over the 20 m grid cells inside it in proportion to the OSM estimate (`evac::distribute`),
  so GHSL sets the totals and OSM only places them. A failed ReliefGrid fetch is logged
  and falls back to OSM; `provenance.population` in the response says which one ran.
- No Copernicus GFM connection yet: `respond` takes `flood.extent` GeoJSON, or
  `flood.synthetic_rise_m` (river + N m over HAND, flagged `SYNTHETIC_FLOOD`).
- Each MILP stage builds a fresh HiGHS model (locks so far as rows) and passes the previous
  stage's solution as a MIP start. HiGHS 1.16 sometimes mis-evaluates a start after presolve
  and reports a smaller optimum than the solution it returns (spec test T2); `milp.rs` detects
  the mismatch (reported objective ≠ objective of the returned columns) and re-solves cold.
- `build` adds `y_ij ≤ min(P_i, C_j^max)·x_j` per pair. Implied for integer x (no solution
  changes), but it tightens the LP relaxation of the station-count stages a lot.
- Stage H uses vector (lexicographic) costs instead of big-M weights: same optimum, no i64 overflow.
  The flow search recurses, so runs execute on a thread with a 256 MB stack (server and CLI).
- `respond` refuses to run without `config.modules_available` (spec: required). It is the
  only brake on opening sites, since there are no costs.
- The spec's 120 s budget covers the MILP stages only; preparation and the pruning flows
  add to it. Whole Prague, plan, 100 modules, 200 m cells, defaults: 57k people to place,
  82 stations, 41k placed, all stages proven optimal, ~31 s. With `max_new_stations: 40`:
  40 stations place 40.4k, `FEASIBLE` after ~125 s.
- Plan demand (not in the spec): `plan_demand_max_hand_m` (default 5 m) — only residents
  less than that high above the river (`CityData::hand_flood_plain`: HAND to reference water
  + channels ≥ 50 km²) need a place. Prague: 57k of 1.62M (< 7 m: 84k, < 10 m: 127k). HAND to
  1 km² channels would give 251k (street drainage lines count), to S1 water only 19k (misses
  Botič/Rokytka). `null` = every resident (spec; whole Prague then leaves ~1.24M unserved).
- Site rules: `plan_min_hand_m` (default 5 m, plan only) drops sites whose HAND (10th
  percentile around the site, 1 km² channels, so streams count too) is lower;
  `min_station_capacity` (default 1000 people, both modes, pre-installed sites exempt)
  drops sites whose building + all-modules capacity is smaller, and an open site must get
  enough modules to reach it (`milp::Site::min_modules`, C2), so no 50-person tent stations.
  Remaining unserved in Prague are outskirts (Zbraslav, Radotín, Klecany…) with no large
  high building within T_max on their bank.
- Speed: accessibility runs one Dijkstra per site on all cores; the two pruning flows run
  in parallel; the min-cost flow uses a CSR arc array and stops each Dijkstra at the sink
  (potentials identical, so flows are bit-identical to the plain version).
- Routing is real (Dijkstra over the OSM walk graph, flood-updated). `assignments` GeoJSON
  is the street route district → snap node → streets → site (`network::routes`, re-run per
  open site in `output.rs`); straight only for a pair kept from an earlier run that is now
  out of reach.
- Bridges: default `bridge: "block_water"` (not in the spec, which has `allow_flagged`)
  closes every bridge over the river, in both modes. "River" = S1 reference water plus DEM
  channels draining ≥ 50 km² inside the grid, dilated 1 cell (`CityData::river`). The S1
  mask alone misses the Vltava under bridges (bright decks; 2 of 48 central bridges hit),
  the D8 flow lines don't. Prague: 213 bridge edges closed (all Vltava crossings, plus
  Botič/Rokytka ones, incl. the high Nusle Bridge). Central box, plan, 10 modules, 100 m
  cells: unserved 14.7k → 22.8k vs `allow_flagged`. `summary.network.bridges_closed`.
- The OSM-only population estimate looked ~30% high for central Prague (281k in the
  14.39,50.06,14.45,50.10 box); `UNTAGGED_RESIDENTIAL_SHARE` is the main knob.
- Synthetic floods (`synthetic_rise_m`) use HAND to reference water only
  (`CityData::hand_river`), not the 1 km² channel HAND used for risk groups.
- `max_sites_per_district` (default 12, not in the spec) prunes 𝓔 to keep city-wide
  `plan` runs tractable: the 12 fastest sites per district plus every pair used by an
  exact min-cost flow over all pairs (buildings-only and all-modules capacities).
  "k nearest" alone was badly wrong in dense areas (central Prague: 81k vs 4k unserved).
  `PAIRS_PRUNED` reports it; `null` disables it.

### Prediction notes

- One gauge on one river reproduces the legacy scripts exactly (single anchor, constant rise);
  several gauges on a river interpolate the offset along chainage (generic mode, not in the
  archived tests). HAND threshold = peakH[outlet] + 0.5 (= legacy `ref + rise + 0.5`).
- Gauges snap to the OSM river with the same name (≤ 500 m); a gauge on a stream that is not
  `waterway=river` in OSM is not used (`RIVER_NOT_FOUND`). Coverage K excludes cells nearer to an
  ungauged river than to a gauged one, within 1000 m (Prague: Labe, Jizera in the NE corner).
- Terrain: `gedtm30.tif` in the city cache (or `GEDTM30_PATH`), else the Copernicus DEM with
  `TERRAIN_SUBSTITUTE`. Clip one with GDAL (COG, only the window is read):
  `gdal_translate -projwin <w> <n> <e> <s> -co COMPRESS=DEFLATE /vsicurl/https://s3.opengeohub.org/global/dtm/v1.2/gedtm_rf_m_30m_s_20060101_20151231_go_epsg.4326.3855_v1.2.tif data/gedtm30.tif`.
  The v1.2 COG is Float32 **metres** but tagged scale 0.1: `Base::build` checks units against the
  Copernicus DEM and ignores a scale that would make them wrong (manifest note). Prague has a clip.
- Vertical datums (Bpv, DHHN2016 vs EGM2008) are not converted: `VERTICAL_DATUM_UNVERIFIED`;
  `strict: true` refuses to run (and refuses a non-GEDTM30 terrain).
- Respond coverage (not in the spec): order Unserved → **Fallback** → Late → … Districts that a max-flow over
  the regular pairs (T ≤ t_max, sites ≥ min_station_capacity, every site at its most modules) leaves short
  also get fallback pairs: walks up to `fallback_t_max_s` (default 3600) and sites ruled out only by
  `min_station_capacity` (`fallback_small_sites`, default true; flag `BELOW_MIN_CAPACITY`). Hazard rules are
  never relaxed. Stage H puts fallback first in its cost vector. Every district with unserved people gets
  `unserved_reason` (`NO_NETWORK` / `NO_SITE_IN_REACH` / `CAPACITY`), summed in `summary.unserved_by_reason`,
  with `UNSERVED_*` warnings (capacity: lower bound on the extra modules needed).
- Snapping: a site snaps to a node in a live network piece of ≥ 200 nodes, a district to a node whose
  piece holds an eligible site (nearest live node otherwise). The nearest node was often a fragment cut off
  by closed tunnels/bridges: Prague 2002, 400 modules, unserved 2.9k → 0.6k.
- Evacuation with `flood.prediction` is **pre-event**: residents of red cells are walking demand (not rescue),
  and streets in red stay open (flagged AT_RISK; tunnels near red and river bridges stay closed). Prague 2002
  replay, whole city: 107.8k to move; 50 modules → 3.2k unserved (2.7k capacity), 400 modules → 0.6k
  (Radotín/Lahovice at the ungauged Berounka: no safe site within 60 min), ~135 s.
- Evacuation with `flood.prediction`: red → FLOODED (WSE = stage + 0.5, V4 depth proxy), orange →
  AT_RISK, gray → UNKNOWN; sites touching orange or any unknown cell are unavailable regardless of
  config; a site also needs a street route to the domain edge avoiding every zone but green
  (`network::hazard_free_access`, A_j). `prediction.excluded_candidates` counts the causes.
  The dashboard sends the prediction's `replay_request` (prescribed stages) so the run uses the map shown.
- Prague 2002 replay (`scenarios/prague_2002.json`, Chuchle 7.82 m, GEDTM30 v1.2): V4 additional
  5.4 km² in the legacy ROI (legacy 6.0 km² on an older GEDTM30 clip and native grid); Kampa and
  Karlín church red, Old Town Square orange (V5 over-predicts there), Karlín theatre missed
  (GEDTM30 v1.2 puts it at 200 m). Prediction ~3–6 s per request after the first (base build ~10 s).

- Rainfall scenario (not in the spec, uncalibrated): ČHMÚ meta3 gives the catchment area (`PLO_STA`) and
  stage/discharge pairs (DRY, HA/QA, SPA1–4 H/Q) + live Q. Catchment rain (past `antecedent_hours` + forecast,
  × `scale`, + `extra_mm` over `extra_hours`) → SCS-CN excess (`curve_number` 75) → Nash UH (n 3,
  k = 0.54·A^0.37 h: ~2 days to peak at Prague) → ΔQ since now added to the observed Q → stage via the rating,
  piecewise linear in √Q (Chuchle pairs give 7.9 m at the 2002 peak of 5160 m³/s; real 7.82 m). Catchment centre:
  one radius upstream towards the same-stream gauge at RICKM ≈ own + 1.3 r. Reservoirs, snowmelt, routing ignored;
  flags NO_CATCHMENT / NO_RATING / NO_RAIN_DATA / SNOW / RATING_EXTRAPOLATED. PEGELONLINE gauges have no
  catchment → latest reading. Zbraslav (weir pool, HA 9.75 m) extrapolates badly beyond its SPA4 2160 m³/s.
  Prague, 120 mm in 48 h, CN 80: Chuchle 0.43 → 8.15 m at +72 h.
- Animation (`animate: true`): every scenario gets a stage series on now + k·step (`step_min`, auto ≤ 24 frames,
  max 48; trend linear, forecast = ČHMÚ H_F, rainfall = runoff; prescribed = 8-step ramp from the latest/mean
  stage). `model::prepare` (terrain correction, HAND outlets) is shared, `model::flood_at` runs per frame (4
  threads); each frame is a depth PNG (`frame_{k}.png`, bounds = city bbox) + areas. Zones use the series maximum.
  Prague: +~2 s for 25 frames, ~180 KB per frame.

## Data notes / gotchas

- **Why OSM for buildings:** Sentinel-1/2 and the S1 mosaics are 10–20 m pixels. They
  show built-up blocks, not single buildings. OSM in Prague is ~1 m and near-complete.
  Copernicus options at 10 m: Urban Atlas Building Height, GHSL. They are useful for
  population estimates, but they don't give footprints.
- The water layer shows OSM water areas (`water_osm.json`: `natural=water`, `waterway=riverbank|dock`,
  `landuse=reservoir|basin`, multipolygons joined and clipped to the AOI) and S1 water only outside
  them (+2 px). The S1 mask alone is useless as an outline in central Prague: at 20 m the Vltava
  between the bridges comes out as a string of blobs. Prague: 1907 OSM areas (Vltava ≈ 6.6 km²),
  83 S1 polygons left, the largest the airport runways. The detector and predictor still use the
  S1 mask (`water_mask.tif`) as reference water.
- S1 water = per-pixel **median** of all S1 IW scenes in the last `--days` (30), Lee 5×5,
  `VV < −16.5 dB` and `VH < −23 dB`. A single scene leaves gaps in the river in central
  Prague, where bridges and embankments raise backscatter to −15…−18 dB. Airport runways
  are false positives. Looser thresholds flag grass and fields as water.
- An explicit `demInstance: "COPERNICUS_30"` returns 403 on this account; omit it.
- Contours must be traced in pixel space and mapped to lon/lat afterwards. A negative
  `y_step` in the builder flips ring winding, and most water polygons get lost as "holes".
- Overpass mirrors often return 502/504 (Nov 2026: overpass-api.de refused connections, kumi
  dead, only mail.ru answered); Prague over Overpass took hours, hence the PBF path.
  `OVERPASS_URLS=url1,url2` replaces the mirror list (e.g. a self-hosted instance).

## Next steps

Prediction: vertical datum transformations (Bpv/DHHN → EGM2008), gauges on OSM streams, observed
flood polygons for `validate` (Copernicus EMS), PEGELONLINE forecasts. Census population → `districts`; GFM observed flood extent / exclusion mask / likelihood
→ `flood`; surveyed site capacities → `sites`; production dashboard.

## CDSE access

- Token: `POST https://identity.dataspace.copernicus.eu/auth/realms/CDSE/protocol/openid-connect/token`
  (`grant_type=client_credentials`)
- Process API: `POST https://sh.dataspace.copernicus.eu/api/v1/process`
- Credentials live in `.env` (`CDSE_CLIENT_ID`, `CDSE_CLIENT_SECRET`); never commit or hardcode them.
