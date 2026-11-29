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
3. **Water** — Sentinel-1 water mask as polygons (or the radar image).

Used for: dashboard display → flood projection (water rising over the DEM from the
current river) → evacuation sites on high ground outside the projected flood.

The evacuation-site detector (`src/evac/`) implements `../docs/DETECTOR_ALGORITHM_SPEC.md` (v2.1):
flood state + depth → HAND risk groups → OSM walk graph + accessibility → demand →
site eligibility → lexicographic siting MILP (HiGHS) → exact min-cost-flow assignment.
Modes: `plan` (no flood map) and `respond` (flood map required).

## Commands

```
cargo run --release -- serve            # API on :8080, cache in data/
cargo run --release -- fetch [--evac]   # build every layer into data/ (overwrites); --evac adds walk net + sites
cargo run --release -- vectors          # rebuild contours/water polygons from cached rasters
cargo run --release -- evacuate --city brno --mode plan --modules-available 200
cargo run --release -- evacuate --mode respond --rise-m 3 --modules-available 50   # synthetic flood
cargo run --release -- evacuate --request req.json --out evac_out   # full request (= POST body)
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
| `GET /api/evacuation/schema` | defaults and example request bodies |
| `GET /api/meta` | bbox, size, sources, latest S1 scene, building count, layer list |
| `GET /api/layers/buildings?bbox=minLon,minLat,maxLon,maxLat` | GeoJSON polygons (`kind`, `name`, `levels`, `height_m`, `ground_m`); max 60k → 413; 503 during first download |
| `GET /api/layers/contours?interval=10` | GeoJSON lines (`elevation_m`, `major` = every 5th); any whole 1–200 m, built on first request |
| `GET /api/layers/water` | GeoJSON polygons (`area_m2`) |
| `GET /api/raster/{terrain.png,water.png,terrain.tif,water_mask.tif,s1_vv.tif}` | image overlays (bounds = meta bbox) / GeoTIFFs |
| `POST /api/refresh?layer=water\|terrain\|buildings\|walk\|sites\|population` | force re-download, returns new meta; rebuilds loaded detector inputs |

Caching: each layer is built once into `data/` and served from disk afterwards
(per-layer locks, so concurrent requests trigger one download). Terrain never
expires. Water is re-fetched only when the catalog (checked every `--check-hours`, 6 h)
shows a newer S1 scene (then the city's detector inputs are rebuilt in the background).
OSM layers come from Overpass in n×n tiles (`osm::tiles_for`: ≤0.065° per tile, max 8×8,
so Prague is 8×8 and a small city fewer) cached in `osm_tiles/` (buildings), `osm_walk/`
and `osm_sites/`, so an interrupted download resumes. Gzip and CORS are on.
API only. The frontend is a separate app that consumes these endpoints.

Evacuation: the first request for a city returns 503 `{status: "preparing", progress}` and
starts building its inputs (all layers + `evac::prepare`); poll `/api/cities` or retry.
Runs are kept in memory only (last 50, lost on restart); at most 2 solve at once.

## Code

- `src/cdse.rs`: CDSE OAuth, Process API (429 retry), Catalog API
- `src/maps.rs`: Process API bodies + evalscripts (DEM, S1 median, water mask/PNG)
- `src/layers.rs`: layer builders, cache dir, `meta.json`
- `src/vector.rs`: GeoTIFF read, contour lines, water polygons (`contour` crate)
- `src/osm.rs`: Overpass footprints, walk network (`WalkWay`), site candidates (`OsmSite`);
  mirror rotation, tile cache
- `src/reliefgrid.rs`: client for the ReliefGrid population service (`RELIEFGRID_URL`)
- `../population-api/` (ReliefGrid): separate Python/FastAPI service, GHSL GHS-POP 2025 (100 m) per grid cell;
  downloads and caches GHSL tiles in `population-api/data/ghsl/`. `GET /api/population/cells`
  is the compact endpoint the Rust API uses; the other endpoints (grid/geojson/map) are for people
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
  add to it. Central Prague box (14.39,50.06,14.45,50.10), plan, 50 modules, defaults:
  62 stations, all stages proven optimal, ~16 s end to end. With the old site rules
  (`plan_min_hand_m: null, min_station_capacity: null`) every building is a candidate:
  ~540 stations and `new_stations` stops at the time limit (gap ~0.4%).
- Site rules: `plan_min_hand_m` (default 5 m, plan only) drops sites whose HAND (10th
  percentile around the site, 1 km² channels, so streams count too) is lower;
  `min_station_capacity` (default 1000 people, both modes, pre-installed sites exempt)
  drops sites whose building + all-modules capacity is smaller. In plan every resident
  is demand, so with few large sites much of the demand ends up `unserved`; respond with
  `synthetic_rise_m` counts only people in or near the flood.
- Speed: accessibility runs one Dijkstra per site on all cores; the two pruning flows run
  in parallel; the min-cost flow uses a CSR arc array and stops each Dijkstra at the sink
  (potentials identical, so flows are bit-identical to the plain version).
- Routing is real (Dijkstra over the OSM walk graph, flood-updated), but `assignments`
  GeoJSON draws a straight district → site line; the street path is not returned yet.
- The OSM-only population estimate looked ~30% high for central Prague (281k in the
  14.39,50.06,14.45,50.10 box); `UNTAGGED_RESIDENTIAL_SHARE` is the main knob.
- Synthetic floods (`synthetic_rise_m`) use HAND to reference water only
  (`CityData::hand_river`), not the 1 km² channel HAND used for risk groups.
- `max_sites_per_district` (default 12, not in the spec) prunes 𝓔 to keep city-wide
  `plan` runs tractable: the 12 fastest sites per district plus every pair used by an
  exact min-cost flow over all pairs (buildings-only and all-modules capacities).
  "k nearest" alone was badly wrong in dense areas (central Prague: 81k vs 4k unserved).
  `PAIRS_PRUNED` reports it; `null` disables it.

## Data notes / gotchas

- **Why OSM for buildings:** Sentinel-1/2 and the S1 mosaics are 10–20 m pixels. They
  show built-up blocks, not single buildings. OSM in Prague is ~1 m and near-complete.
  Copernicus options at 10 m: Urban Atlas Building Height, GHSL. They are useful for
  population estimates, but they don't give footprints.
- Water = per-pixel **median** of all S1 IW scenes in the last `--days` (30), Lee 5×5,
  `VV < −16.5 dB` and `VH < −23 dB`. A single scene leaves gaps in the river in central
  Prague, where bridges and embankments raise backscatter to −15…−18 dB. Airport runways
  are false positives. Looser thresholds flag grass and fields as water.
- An explicit `demInstance: "COPERNICUS_30"` returns 403 on this account; omit it.
- Contours must be traced in pixel space and mapped to lon/lat afterwards. A negative
  `y_step` in the builder flips ring winding, and most water polygons get lost as "holes".
- Overpass mirrors often return 502/504; the first full download takes 30–60 min.
  `OVERPASS_URLS=url1,url2` replaces the mirror list (e.g. a self-hosted instance).

## Next steps

Census population → `districts`; GFM observed flood extent / exclusion mask / likelihood
→ `flood`; surveyed site capacities → `sites`; production dashboard.

## CDSE access

- Token: `POST https://identity.dataspace.copernicus.eu/auth/realms/CDSE/protocol/openid-connect/token`
  (`grant_type=client_credentials`)
- Process API: `POST https://sh.dataspace.copernicus.eu/api/v1/process`
- Credentials live in `.env` (`CDSE_CLIENT_ID`, `CDSE_CLIENT_SECRET`); never commit or hardcode them.
