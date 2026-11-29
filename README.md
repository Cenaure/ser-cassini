# S.E.R. — Flood response maps

Built at the **Cassini Hackathon #12** (Prague, 27–29 Nov 2026).

S.E.R. takes Copernicus satellite data, open map data and live river gauges for a city. It predicts which
parts of the city a river flood will reach. It then picks evacuation sites on high ground and sends every
resident to one of them along real streets. The default city is Prague. Twelve presets cover Czech and
Central European cities, and any custom box up to 0.6° per side also works.

![Evacuation plan for a predicted flood in Prague](docs/screenshots/evacuation.png)

## What it does

### 1. Builds the base layers for a city

For a chosen city the API downloads and caches:

- **Terrain:** the Copernicus DEM (30 m), served as a shaded image, a GeoTIFF and contour lines at any interval.
- **Water:** OSM water areas with exact outlines, plus the water Sentinel-1 radar sees outside them. The radar
  layer is the median of every S1 scene from the last 30 days.
- **Buildings:** about 260k OSM footprints in Prague, each with its ground elevation from the DEM.
- **Walk network, rivers and site candidates** from OpenStreetMap.
- **Population:** GHSL residents per 100 m cell (2025 estimate).

The *City & data* panel shows which layers are cached. Downloads only start when someone presses Prepare,
because the Copernicus quota is limited.

![City & data panel](docs/screenshots/city-data.png)

Left: the Copernicus DEM (green = low, red = high; the Vltava valley runs through the middle). Right: the
Sentinel-1 backscatter with detected water in blue. The blue patch on the left is the airport runways, a known
false positive.

![Copernicus DEM and Sentinel-1 water for Prague](docs/screenshots/inputs-terrain-water.png)

### 2. Shows where people can go: the site catalogue

The **Sites** view lists every building that can serve as an evacuation station. A site must be at least
5 m above the nearest river or stream, hold at least 1,000 people (building plus deployable modules) and be near
a street. In Prague 431 of 7,638 OSM candidates pass. Colour shows height above the river; size shows capacity.

![Evacuation site catalogue](docs/screenshots/sites.png)

### 3. Predicts the flood from live river gauges

The **Flood projection** view reads the latest water levels from ČHMÚ (Czech) and PEGELONLINE (German)
gauges. It spreads them along the OSM rivers and floods the terrain, in one of five scenarios:

| Scenario | River stage comes from |
|---|---|
| **Now** | the latest gauge reading |
| **Trend** | the latest reading plus its 30-minute trend, extrapolated |
| **Forecast** | the official ČHMÚ forecast |
| **Rain** | rain over each gauge's catchment (past 3 days + Open-Meteo forecast, plus an optional what-if storm) → runoff → discharge → stage through the gauge's rating curve |
| **Custom** | a stage you set per gauge, e.g. a replay of the August 2002 flood |

A *what-if* slider adds metres on top of any scenario.

![Rain scenario: 120 mm extra storm in 48 h](docs/screenshots/rain-scenario.png)

Time-varying scenarios play as an animation over the horizon. The dock shows rain per step, the stage curve
of the main gauge and the flooded area. The results panel lists each gauge with its predicted stage and flood
degree.

![Animated rain-driven flood prediction](docs/screenshots/prediction.png)

**Zones** shows the whole horizon as a risk envelope (V5):

- **red:** connected flood. Water rising from the river over corrected terrain.
- **orange:** potential flood. Low enough above the drainage network (HAND) but not connected to the river.
- **gray:** unknown, e.g. near a river with no gauge.
- Uncoloured land is a *candidate* zone, not certified safe.

![V5 risk zones in central Prague](docs/screenshots/zones.png)

### 4. Plans the evacuation

*Compute evacuation* runs the detector on the predicted map:

1. Residents of flooded and at-risk cells need to move.
2. Streets are routed on the OSM walk graph. Flooded tunnels and river bridges are closed.
3. Sites touching a risk zone are dropped. Every remaining site needs a dry street route out of the city.
4. A lexicographic MILP (HiGHS) opens stations and assigns deployable modules (shelter units) to them.
   Its priorities, in order: as few people unserved as possible, as few late, then shortest walks.
5. An exact min-cost flow sends each district to a station. The map draws the street route.

The results panel reports how many people must move, how many are served, how many arrive in time, the mean
walk, and why anyone is left out (no room, no safe site within walking reach, no street).

In the screenshot at the top (rain scenario, 400 modules), 140,593 people must move. 99.7% are served, in 236
new stations, with a mean walk of 18.6 min.

## Data sources

| Data | Source | Used for |
|---|---|---|
| Elevation, 30 m | **Copernicus DEM** (CDSE Process API) | terrain, contours, building ground height, HAND, flood fill |
| Radar backscatter, 20 m | **Copernicus Sentinel-1** GRD IW (CDSE), 30-day median, Lee 5×5, VV < −16.5 dB and VH < −23 dB | reference river water, water layer |
| Population, 100 m | **GHSL GHS-POP 2025** (JRC / Copernicus), served by our ReliefGrid service | who needs to move |
| Bare-earth terrain, 30 m | **GEDTM30** v1.2 (OpenGeoHub) | flood prediction terrain |
| Buildings, streets, rivers, water areas, site candidates | **OpenStreetMap** (Geofabrik extracts, Overpass as a fallback) | footprints, walk graph, river lines, station candidates |
| River stages, forecasts, flood degrees, rating curves | **ČHMÚ** open data (Czech Hydrometeorological Institute), **PEGELONLINE** (German waterways) | live flood prediction |
| Hourly rain and snow, past + forecast | **Open-Meteo** | rainfall scenario |
| Basemap | Esri tiles | dashboard background only |

## Architecture

```
satellite-receiver/dashboard   Angular + Leaflet dashboard (:4200)
            │  /api
            ▼
central-api                    Rust (axum): layers, flood prediction, evacuation detector (:8080)
            │                  CDSE · Geofabrik/Overpass · ČHMÚ · PEGELONLINE · Open-Meteo
            ▼
population-api (ReliefGrid)    Python/FastAPI: GHSL population per grid cell (:8000)
```

- [`central-api/`](central-api/): every layer is built once into `central-api/data/` and served from disk.
  Flood prediction lives in `src/predict/`, the evacuation detector in `src/evac/`.
- [`population-api/`](population-api/): downloads and caches GHSL tiles and returns residents per cell.
- [`satellite-receiver/dashboard/`](satellite-receiver/dashboard/): the dashboard shown above.
- [`docs/`](docs/): algorithm specs for the evacuation detector (v2.1) and the flood predictor (V4/V5).

## Running it

You need CDSE credentials (a free Copernicus Data Space account). Copy `.env.example` to `.env` and fill in
`CDSE_CLIENT_ID` and `CDSE_CLIENT_SECRET`.

```bash
docker compose up --build                  # central-api on :8080, population-api on :8000

cd satellite-receiver/dashboard
npm install && npm start                   # dashboard on http://localhost:4200
```

Without Docker, run `cargo run --release -- serve` in `central-api/`. The build needs clang, cmake and a C++
compiler for the HiGHS solver.

Open the dashboard, pick a city and press **Prepare**. The first build of a city downloads the DEM, the
Sentinel-1 scenes and the OSM extract, which can take a while; after that everything is served from the cache.

The API also works without the dashboard:

```bash
curl 'localhost:8080/api/meta'                                    # bbox, sources, latest S1 scene
curl 'localhost:8080/api/layers/contours?interval=10' > contours.geojson
curl 'localhost:8080/api/prediction/gauges?city=prague'           # live gauges

cd central-api
cargo run --release -- predict --request scenarios/prague_2002.json --out pred_2002   # replay 2002
cargo run --release -- evacuate --mode respond --rise-m 3 --modules-available 50
```

See [`CLAUDE.md`](CLAUDE.md) for the full endpoint list and the CLI.

## Limitations

The models are screening tools. They are not validated against observed floods.

- **Static flood model.** The prediction is a terrain fill conditioned on the river stage. It has no flow
  velocity or arrival time.
- **Uncalibrated rain model.** Reservoirs, snowmelt and routing between gauges are not modelled.
- **No vertical datum conversion.** Gauge datums (Bpv, DHHN2016) and the terrain datum (EGM2008) are not converted
  into each other.
- **Estimated site capacities.** They come from OSM building sizes and must be checked on site.
- **Known radar false positives.** Sentinel-1 flags airport runways and some smooth surfaces as water.

Every API response lists its own data gaps and assumptions.
