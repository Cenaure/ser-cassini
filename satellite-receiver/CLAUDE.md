# satellite-receiver — flood response dashboard

Frontend for the Flood Maps project (Cassini Hackathon #12). It shows the evacuation points
that `../central-api` computes for a city, and replays a flood projection (river + N m).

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
- `map/flood-map.ts` — Leaflet map: Esri basemaps, city box, flood-state PNG, districts,
  assignment lines, stations, unavailable sites, S1 water (canvas renderer: runs have thousands of features)
- `panels/city-panel.ts` (left: city, data readiness, prepare, parameters, run history),
  `panels/results-panel.ts` (right: summary + stations), `panels/flood-bar.ts` (rise slider + replay)
- `src/styles.css` — all styling (global, the theme from the prototype)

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

## Not done yet

- 3D view (the prototype's MapLibre terrain + extruded buildings + water). Its approach: MapLibre GL,
  terrarium DEM tiles, OpenFreeMap positron vector buildings re-extruded with flood colours.
  Could use `/api/layers/buildings?bbox=` (has `ground_m`, `height_m`) instead of vector tiles.
- Street routes for assignments (the API draws straight district → site lines).
- Batch "compute rises 1…N m" for a full projection series. It's left out for now because each run is a MILP solve
  of up to ~2 min, and the server solves at most 2 at once.
