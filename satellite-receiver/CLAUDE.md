# satellite-receiver — flood response dashboard

Frontend for the Flood Maps project (Cassini Hackathon #12). It shows the evacuation points
that `../central-api` computes for a city, predicts river floods from live gauges (V5 zones), and
replays a flood projection (river + N m).

## Layout

```
dashboard/                Angular 22 app (standalone components, signals, zoneless) — the live frontend
dam_breach_dashboard.html original single-file prototype with HARD-CODED demo data (Leaflet 2D +
                          MapLibre 3D). Kept as the design reference; the Angular app copies its theme.
pipeline/                 Python dam-break forecast pipeline that produced the prototype's data (separate, unused by dashboard/)
```

## Commands (in `dashboard/`)

```
npm install
npm start            # ng serve on :4200; proxy.conf.json forwards /api → http://localhost:8080
npm run build        # dist/dashboard/browser
```

The API must be running: `cargo run --release -- serve` in `../central-api`, or `docker compose up` at the repo root.
For a deployed build, serve `dist/` behind the same origin as the API (reverse proxy `/api`),
or provide `API_BASE` (`src/app/api/api.service.ts`) with the API's origin; the API has CORS on.

## Code (`dashboard/src/app/`)

- `api/types.ts` — response shapes from `central-api/src/server.rs` and `src/evac/output.rs`
- `api/api.service.ts` — HTTP calls; counts requests (shown in the footer)
- `state/dashboard.store.ts` — all state and **the request policy** (below)
- `map/flood-map.ts` — Leaflet map: Esri basemaps, city box, S1 water, and per view either the
  site catalogue (Sites) or a run (Flood projection: flood-state PNG, districts, street routes,
  stations, unavailable sites). Canvas renderer: runs have thousands of features
- `app.ts` — shell: full-screen map, floating panels that open on hover of their rail button
  (click pins, Esc closes). Left rail: City & data / Scenario / Runs (`panels/city-panel.ts`, one
  component with a `section` input); right rail: results (`panels/results-panel.ts`); bottom dock in
  Flood projection: `panels/flood-bar.ts` (rise slider + replay / predict + what-if)
- The map pulses with the "S.E.R." mark while a prediction or an evacuation run computes (`flood-map` `busy`)
- `src/styles.css` — all styling (global). Dark theme only: graphite surfaces, warm off-white text, vermilion accent;
  fonts Schibsted Grotesk + Geist Mono (`@fontsource`), icons Phosphor (`@phosphor-icons/web`, `ph ph-*`)

## Request policy (the CDSE / Copernicus quota is limited)

Only `POST /api/prepare` can make the server download Copernicus data (DEM, Sentinel-1). Keep it
that way: no automatic calls to it, to `/api/refresh`, or to layer endpoints for layers the
city status does not list as cached (`/api/layers/water`, `/contours` and `/api/raster/*` build the
layer on first request, which downloads it).

- `/api/cities`: once at startup, on the ↻ button, and every 20 s only while a city is `preparing`
  (paused while the tab is hidden).
- Prepare: explicit button only. It says whether CDSE layers are still missing.
- Evacuation: `POST /api/evacuation?city=` (async) → poll `GET /api/evacuation/{id}` with backoff
  2→10 s (30 s while hidden). Runs are cached by their parameters (`runKey`); the same parameters are
  never submitted twice. Job ids go to localStorage and are re-fetched lazily after a reload
  (the server keeps the last 50 runs in memory; a 404 means re-run).
- Compute is disabled until `evacuation_ready`. A `POST` to an unprepared city makes the server start
  preparing on its own, so the button guards against it.
- The rise slider and Play never start runs; they only show runs already computed.
- The results JSON already carries all GeoJSON; the per-layer `…/stations.geojson` endpoints aren't fetched.
- Flood projection has two flood sources: **Gauge prediction** (default) and **River + N m**.
  Gauges (`GET /api/prediction/gauges`) are fetched once per city when the prediction source is shown
  (↻ reloads; ČHMÚ/PEGELONLINE through the API, no CDSE). `POST /api/prediction` runs only on
  Predict (left panel or ▲ on the bar); the what-if slider only sets the offset. Scenarios: Now,
  Trend (+horizon, rising only), Forecast (ČHMÚ H_F), Rain (catchment rain → runoff → stage; forecast ×,
  extra storm mm in N h, curve number), Custom (per-gauge stages in the right panel).
  Predictions are sent with `animate: true`: a time-varying one plays its `timeline` once on the dock
  (play/pause, frame slider, rain bars + main-gauge stage curve, Zones = the envelope). Frame PNGs are
  preloaded once (counted) and swapped in one Leaflet overlay (`flood-map` `drawFrame`).
  Compute evacuation then sends the prediction's `replay_request` as `flood.prediction`; such runs are
  keyed by a hash of the gauge stages.
- Two views: **Sites** (`GET /api/evacuation/sites`, once per city, only when `evacuation_ready`;
  no solve) and **Flood projection** (`respond` runs). There is no plan view; stored plan runs
  from older sessions are dropped on restore.

## Not done yet

- 3D view (the prototype's MapLibre terrain + extruded buildings + water). Its approach: MapLibre GL,
  terrarium DEM tiles, OpenFreeMap positron vector buildings re-extruded with flood colours.
  Could use `/api/layers/buildings?bbox=` (has `ground_m`, `height_m`) instead of vector tiles.
- Batch "compute rises 1…N m" for a full projection series. It's left out for now because each run is a MILP solve
  of up to ~2 min, and the server solves at most 2 at once.
