# Dam-break forecast pipeline

Computes a dam-break inundation forecast from real European data and writes `out/event.json` (read by
`../dam_breach_dashboard.html`), `out/report.md`, `out/run.log`, and `out/dashboard.html` (a copy of the dashboard
with this event in it).

**Hard rule:** every number except the reservoir-level readings comes from downloaded data. If a required dataset
cannot be fetched, the run stops with `STOPPED — required real data unavailable` and writes no event. The level series
from `mock_sensor_series()` in `dambreak/hydro.py` is the only simulated input.

## Setup (Python 3.11)

```bash
uv venv --python 3.11 .venv && VIRTUAL_ENV=.venv uv pip install -r requirements.txt
.venv/bin/python run_pipeline.py                     # Les Království Dam, 40 km downstream, 180 min
.venv/bin/python run_pipeline.py --help              # all options
.venv/bin/python -m pytest -q tests                  # offline unit tests on synthetic terrain
```

Downloads are cached in `cache/`; a rerun only fetches what is missing. Delete a file there to refetch it.

## Data sources and access

| Step | Dataset | Access |
|---|---|---|
| 0, 2c | OpenStreetMap via Overpass (dam, reservoir, buildings, facilities, places) | public; three mirrors are tried, with exponential backoff |
| 1 | Copernicus DEM GLO-30, `copernicus-dem-30m` AWS open data | public |
| 2 | Corine Land Cover 2018, EEA ImageServer `Land/CLC_accounting_layer_2018` | public. If the EEA servers are unreachable, download the official CLC2018 100 m GeoTIFF from land.copernicus.eu (free EEA login) and pass `--clc-file path.tif` |
| 2b | GHSL GHS-POP E2020 100 m (JRC) | public |
| 8 | Sentinel-1 GRD, Copernicus Data Space Ecosystem | catalogue public; pixels need a free CDSE OAuth client: `export CDSE_CLIENT_ID=… CDSE_CLIENT_SECRET=…` (dataspace.copernicus.eu → User settings → OAuth clients). Without it, validation is reported as **NOT RUN** with the reason |

## Steps (each a separate function)

| # | Function | File |
|---|---|---|
| 0 | `step0_resolve_dam` | `dambreak/data.py` |
| 1 | `step1_fetch_dem` | `dambreak/data.py` |
| 2 | `step2_fetch_landcover`, `step2b_fetch_population`, `step2c_fetch_osm` | `dambreak/data.py` |
| — | `mock_sensor_series` (the only simulated input), `detect_breach` | `dambreak/hydro.py` |
| 3 | `step3_condition_dem` (priority-flood, D8, accumulation; pysheds) | `dambreak/hydro.py` |
| 4 | `step4_reservoir_volume` | `dambreak/hydro.py` |
| 5 | `step5_trace_flow_path`, `compute_hand` | `dambreak/hydro.py` |
| 6 | `step6_wave_travel` (Manning) | `dambreak/hydro.py` |
| 7 | `step7_inundation` (HAND level-pool, volume conservation) | `dambreak/hydro.py` |
| 8 | `step8_validate` (Sentinel-1, Otsu, contingency table) | `dambreak/hydro.py`, `dambreak/s1.py` |
| 9 | `step9_exposure` | `dambreak/exposure.py` |
| 10 | `step10_dispatch` (formula written into the output) | `dambreak/exposure.py` |

Every assumption, with its source, is listed in `out/report.md`.
