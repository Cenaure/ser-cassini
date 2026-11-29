# DETECTOR — Global River Flood Inundation Model

## Implementation prompt for an AI coding agent (V4 / V5 — safety-first revision)

### 1. Mission

Implement a reusable, deterministic Python geospatial service that estimates riverine inundation from water-level observations, a river network and GEDTM30 terrain. Integrate the resulting risk masks into DETECTOR's rescue-station location optimizer. Inspect the existing repository, preserve its architecture, and avoid unrelated modifications. Deliver executable code, tests, configuration, documented APIs and reproducible validation, not a conceptual essay.

Use **V5 = V4 moderate ∪ HAND** as the mandatory default conservative risk-screening model for rescue-station placement. Retain V4 moderate as a separate connected-inundation estimate and diagnostic layer. The project prioritizes minimizing missed inundation over minimizing unnecessary exclusions: a false negative may expose a rescue station or its access routes to flooding, while a false positive may remove a usable candidate. V5 is a superset of V4 for identical inputs and valid coverage, so its recall cannot be lower under identical evaluation conditions. The Meißen experiment found that V5 worsened spatial precision without improving recall in the original evaluation ROI; the choice of V5 is therefore a safety-policy decision, not a claim of greater extent accuracy or calibrated probability. Neither version is operationally validated. No machine-learning training is required.

The implemented V4/V5 prototypes are static inundation models conditioned on a specified river stage. They do not predict flood discharge, elapsed travel time, arrival time or water velocity. The earlier physics-based weir/Manning model is a separate future extension, not what produced the historical results in this specification.

### 2. Data sources and input contract

Use one global elevation dataset: **GEDTM30**, nominal 1 arc-second (~30 m north–south at midlatitudes), bare-earth approximation derived from satellite data. Do not require a separate national DTM for each city. Do not substitute SRTM, a color terrain image or Copernicus DSM without explicit approval.

- Dataset: `GEDTM30` (record provider/product version and license). Candidate acquisition service: `https://portal.opentopography.org/API/globaldem`; consult the current provider documentation before enabling API access. Permit cached local GeoTIFF uploads as the offline path. Store credentials outside source code. Do not assume a public data license automatically permits commercial use of a hosted API.
- River geometry: GeoJSON polygons/lines, ideally obtained from OpenStreetMap or an independently maintained hydrographic source. This is not a second elevation dataset. Historical prototypes used approximate hand-traced centerlines; automated OSM retrieval is a required engineering improvement, not a feature already validated by those experiments. Include upstream/downstream context and tributaries where relevant.
- Gauge input: timestamped water levels in meters, station ID, coordinates, gauge-zero elevation and vertical datum; optional multiple stations per reach. The only required live physical measurement is water level. Rainfall, air temperature, humidity, sound, light, air pressure and river discharge are not required for this static stage-conditioned MVP.
- Evaluation only: observed flood polygons/masks, observation timestamp, mapped area of interest (AOI), permanent water polygons, and invalid/unobserved areas. Historical flood observations must never be used by the prediction path.

Input files / API fields:

| Field | Type / units | Required semantics |
|---|---|---|
| `terrain` | GeoTIFF | ground elevation, CRS, affine transform, nodata, scale/offset, vertical datum |
| `river_network` | GeoJSON | oriented centerlines; optional channel polygons, reach IDs and connectivity |
| `gauges` | JSON / CSV | station/reach ID, lon/lat, gauge-zero elevation and datum |
| `measurements` | JSON / CSV | UTC timestamps, relative gauge stage or absolute surface elevation in m, quality flag |
| `aoi` | GeoJSON / bbox | output/evaluation extent; run on a larger buffered domain |
| `scenario` | JSON | explicit absolute stage or forecast origin/horizon; named configuration |
| `observations` | optional GeoPackage/GeoJSON/shapefile/raster | evaluation only, with date, mapped domain, ordinary water and validity masks |

Use WGS84 GeoJSON longitude/latitude ordering. Example input: `{"station_id":"g1","reach_id":"r1","longitude":14.3968736,"latitude":50.0274827,"gauge_zero_m":186.51,"vertical_datum":"Bpv","timestamp":"2002-08-14T12:00:00Z","stage_m":7.82}`. Coordinates and gauge values correspond to the archived Prague scenario; timestamp is illustrative, not verified historical peak timing.

### 3. Raster ingestion and geodesy

1. Read the relevant window via Rasterio. Validate georeferencing, finite elevation, nodata and dataset identity. Apply elevation scale/offset exactly once. Native GEDTM30 encoding and exported GeoTIFF encoding can differ: the two actual uploaded clips are Float32 in meters with scale=1, offset=0, EPSG:4326, 3600 columns × 7200 rows, nodata approximately 3.4028235e38. Do not divide these exports by 10. For other encodings, obey metadata and verify units against product documentation.
2. Maintain the native raster grid for legacy reproduction. An arc-second cell is not a 30 × 30 m square: at Prague the prototype used approximately dx=19.9 m and dy=30.9 m. Compute physical distances from CRS/geodesic calculations, never from degrees. Historical area calculations used WGS84 geodesic cell areas per latitude row. For new generic runs, either preserve the grid with metric distances and geodesic areas or use a suitable local projected CRS. Document reprojection and resampling; categorical masks use nearest neighbor.
3. Harmonize DEM and gauge vertical datums before comparing heights. GEDTM30 documentation identifies EGM2008; historical Czech gauge elevations use Bpv and German records may use other datums. Verify the actual metadata and available transformations. A horizontal EPSG code alone does not establish a vertical datum. Use a valid vertical transformation/grid, with provenance; otherwise refuse strict mode or explicitly mark an exploratory run `vertical_datum_unverified`. Do not invent an offset or infer it from observed floods. The archived experiments did NOT reconcile vertical datums.
4. Buffer the AOI beyond the 1 km / 3 km model influence distances and include relevant upstream/downstream channel segments. Flag edge effects and missing reach data; crop results only after running the model. Never interpret nodata, outside-domain, or unmapped areas as safe.

### 4. River stage and spatial profile

#### 4.1 Water level

For relative gauge readings, `H_g(t) = gauge_zero_m + stage_m(t)`, after vertical-datum conversion. For absolute water surface readings, use the value directly. The historical tests prescribe the observed peak level as a scenario input, not a forecast made before the flood. Do not claim real-time forecast skill from those tests.

For live mode (new functionality), fit a deterministic trend to recent timestamped measurements, e.g. least squares over the last 30 minutes. Use `H_forecast_g(t) = H_g(now) + r*t` with `t` in seconds and `r` in m/s. Expose a separate rising-only safety scenario using `max(0,r)`. Make horizon configurable (example 60 minutes), flag insufficient/stale/poor quality measurements, and support explicit externally supplied forecasts. Never extrapolate indefinitely or call the margin a calibrated confidence interval. Apply the V4/V5 stage margin only once.

#### 4.2 Exact legacy longitudinal profile reconstruction

For reproduction of the existing tests, use the archived centerline, oriented downstream → upstream. In a metric projection, resample it every 20 m along cumulative chainage `s`. At each sample `k`:

- collect valid original terrain values within 75 m;
- `u[k] = quantile(values, 0.20)`;
- select a seed cell minimizing `z_cell + 0.00015 * distance_m**2` within that neighborhood;
- drop samples with no valid cells.

Build a smooth monotonically nondecreasing upstream elevation proxy:

```python
u_med = median_filter(u, size=15, mode="nearest")
u_mono = isotonic_regression(u_med, increasing=True).x
u_smooth = gaussian_filter1d(u_mono, sigma=12, mode="nearest")
```

Find the sample nearest to the gauge in metric coordinates. Set `relative[k] = u_smooth[k] - u_smooth[gauge_sample]`. For each raster cell assign the nearest sampled river point using a metric KD-tree; record `distance_m` and the sample index. Let:

```
baseH[i] = H_g_baseline + relative[nearest[i]]
peakH[i] = H_g_scenario + relative[nearest[i]]
rise = H_g_scenario - H_g_baseline
```

This is a stage proxy, not a solved hydraulic profile. The monotonic assumption is only a single-reach approximation and can be wrong around dams, backwater, confluences and rapidly varying flows. Do not extend it blindly across disconnected river networks. In generic mode prefer multiple gauge anchors, interpolate along connected reach chainage (not Euclidean distance across meanders), validate station snapping, and flag unanchored reaches. Do not tune the stage profile against historical flood boundaries. River polygons and better gauge profiles are recommended improvements; keep them separate from exact legacy reproduction.

### 5. Connected Bathtub baseline and V4

Define `z` as the original terrain height matrix, `valid` as finite valid terrain cells, and `seed` as the river seed mask. The prototype uses 4-neighbor connectivity (north, south, east, west). Implement:

```python
def connected_flood(stage, terrain, seeds, valid):
    eligible = valid & (terrain <= stage)
    return scipy.ndimage.binary_propagation(
        seeds & eligible,
        structure=scipy.ndimage.generate_binary_structure(2, 1),
        mask=eligible,
    )
```

A low cell is flooded only if it is connected to an eligible seed through eligible cells. An isolated depression is not automatically flooded. Keep the original raw-terrain baseline fixed across scenarios:

```
B = connected_flood(baseH, z, seed, valid)
F_raw = connected_flood(peakH, z, seed, valid)
```

`B` is a modeled ordinary-water proxy, not verified permanent water. Prefer actual water polygons for the downstream land mask and validation.

#### 5.1 Fixed V4 moderate correction

Let `q[i] = local 25th percentile of z in a 5 × 5 cell neighborhood`. In the prototype, `scipy.ndimage.percentile_filter(z, 25, size=5, mode='nearest')` was used. Implement a nodata-aware equivalent for production; retain legacy behavior for exact replay of complete rasters. Never let a nodata sentinel influence percentiles.

```
correction[i] = min(8.0, max(0.0, z[i] - q[i] - 1.0))
                if valid[i] and distance_m[i] <= 1000 else 0
z_corr[i] = z[i] - correction[i]
F_v4 = connected_flood(peakH + 0.5, z_corr, seed, valid)
A_v4 = F_v4 & ~B
```

The correction is a hypothetical sensitivity scenario for residual urban height artifacts, not a verified reconstruction of terrain. Preserve `z`, `z_corr`, and the correction map. Do not remove known dams or verified barriers in an improved production scenario. Never label this correction physically calibrated or statistically guaranteed. It may erase real high ground. For historical replay use the original formula unchanged; introduce barrier handling in a separately versioned variant.

Fixed parameters (meters unless noted):

```json
{
  "model": "v4_moderate",
  "profile_step_m": 20,
  "profile_search_radius_m": 75,
  "profile_percentile": 20,
  "profile_seed_distance_penalty": 0.00015,
  "profile_median_window_samples": 15,
  "profile_gaussian_sigma_samples": 12,
  "connectivity": 4,
  "terrain_filter_window_cells": 5,
  "terrain_filter_percentile": 25,
  "terrain_residual_tolerance_m": 1.0,
  "terrain_lowering_cap_m": 8.0,
  "terrain_correction_corridor_m": 1000.0,
  "stage_margin_m": 0.5,
  "hand_channel_lowering_m": 0.1,
  "hand_corridor_m": 3000.0
}
```

The earlier strong V4 sensitivity variant uses window=7, cap=12 m, margin=1 m; it is not the selected V4 moderate configuration. Do not confuse the union of all 30 Prague sensitivity runs with V5. The 30 initial experiments used windows 0/3/5/7, caps 4/8/12 for nonzero windows, cap 0 for raw terrain, and stage margins 0/0.5/1 m. Do not repeat this parameter search in new-city inference.

### 6. HAND screening and V5 risk envelope

HAND = Height Above Nearest Drainage. The archived V5 is a simplified drainage-routing screening method, not a fully calibrated HAND rating-curve model. It uses the original terrain and the same stage profile as V4. Implement the existing logic before attempting improvements.

1. Rasterize the river centerline using `all_touched=True`, OR with the seed mask, AND with `valid`, producing `stream`.
2. Copy `z` into `cond`. Only on stream cells set `cond = minimum(z, baseH - 0.1)`. Do not use the lowered V4 terrain for this step.
3. Run a priority-flood traversal on `cond` using a min-heap. Initialize all valid stream cells and valid outer-domain boundary cells with their original conditioned elevations. Mark stream cells with their own flattened index as drainage outlet; boundary-only cells have outlet `-1`. Explore all eight neighbors. Set a newly visited neighbor's filled elevation to `max(current_filled_elevation, neighbor_conditioned_elevation)`, set its parent to the current cell, and push it onto the heap. Record pop order.
4. In pop order, skip stream cells and cells without a parent. For each other cell choose its steepest strictly descending D8 neighbor using the filled elevation and metric step length `sqrt((dr*dy)**2 + (dc*dx)**2)`; if none exists, follow its priority-flood parent. Propagate the chosen neighbor's stream outlet index (or -1). Verify that outlet propagation is acyclic and deterministic. Cells draining to an outer boundary rather than a stream remain unassigned.
5. Assign `ref[i] = baseH[outlet[i]]` for cells with a stream outlet; otherwise NaN.
6. Use original elevations for the threshold, not the filled or channel-conditioned elevations. The legacy code uses `rise = median(peakH - baseH)` over the domain (the historical per-city difference is constant).

```python
hand = valid & isfinite(ref) & (z <= ref + rise + 0.5) & (distance_m <= 3000)
hand |= stream
F_v5 = F_v4 | hand
A_v5 = F_v5 & ~B
```

A HAND-positive cell need not have an open inundation path to the stream at the specified water level. Therefore V5 is an inclusive **potential-risk envelope**, not a more physically accurate extent map. The union cannot reduce false positives or increase precision when all added cells are false positives. Do not silently use HAND as a replacement for V4. Expose V4, HAND-only and V5 union separately; allow an end user to inspect their disagreement. Do not add a new numerical coefficient or city-specific tuning to the frozen legacy scenario.

### 7. Outputs and optimizer integration

Return the same georeferenced raster grid as the computation domain, cropped or separately masked to the requested AOI. Include a validity mask and keep unknown separate from 0/false. Export GeoTIFF and optional vectorized GeoJSON (WGS84, valid polygons, preserved holes). Export the following legacy five-band raster layout as a compatibility format:

| Band | Name | Semantics |
|---|---|---|
| 1 | V4 peak | stage-conditioned inundation with V4 correction |
| 2 | HAND screening | separate HAND mask |
| 3 | V5 risk union | band 1 OR band 2 |
| 4 | baseline water proxy | raw connected baseline B |
| 5 | valid | valid terrain cells |

Use a separate NoData/coverage convention and band descriptions; never treat invalid cells as dry. Additionally expose `raw_peak`, `v4_additional`, `v5_additional`, `terrain_correction_m`, `stage_m`, and `hand_only = F_v5 & ~F_v4` if requested. Where reliable permanent-water geometry exists, provide `flood_on_land = predicted_peak & ~permanent_water`; distinguish it from the `~B` proxy. A static approximate depth can be computed as `max(0, stage - terrain_used)` inside a connected flood mask; label it as a scenario proxy, not a measured depth. Do not compute a HAND depth from V4's water surface or report discharge/arrival time from either static model.

Compute areas with per-cell geodesic areas or a suitable metric projected grid. Store the configuration, model version, input hashes, DEM dataset/encoding, gauge datum and conversion, timestamps, profile method, domain/ROI, assumptions and warnings in a JSON manifest. Example response structure (numbers intentionally omitted):

```json
{
  "model_version": "v5",
  "exclusion_policy": "v5_union_strict",
  "scenario_type": "prescribed_stage",
  "vertical_datum_verified": false,
  "forecast_skill_validated": false,
  "outputs": {
    "extent": "v4_peak.tif",
    "exclusion_mask": "v5_risk_union.tif",
    "risk_zones": "risk_zones.tif",
    "additional_inundation": "v4_additional.tif",
    "risk_envelope": "v5_risk_union.tif",
    "validity": "valid.tif"
  },
  "metrics": {},
  "warnings": ["Experimental screening; not a certified safety assessment"]
}
```

#### 7.1 Mandatory safety-first zoning and optimizer integration

Compute both versions for every operational screening run; do not make HAND optional for the default placement workflow. Preserve the existing numerical algorithms and parameters. Define `K` as the reliable modeled coverage (valid terrain AND adequate reach/stage inputs AND no unresolved quality flags that invalidate the local scenario). A valid terrain pixel alone does not establish reliable coverage. Keep the following mutually exclusive zone labels:

| Code | Zone | Definition | Placement policy |
|---|---|---|---|
| 1 | High-risk zone (red) | `K & F_v4` | Exclude |
| 2 | Potential flood zone (orange) | `K & F_v5 & ~F_v4` | Exclude |
| 3 | Candidate zone (green) | `K & ~F_v5` | Eligible for further checks only |
| 0 | Unknown (gray) | `~K` | Exclude from automatic placement; review required |

These categories express model agreement, not calibrated risk probabilities. The green zone is NOT certified safe. Export the zone raster and optional polygons alongside the existing five-band compatibility raster. In addition, exclude permanent water where independently mapped, even if not already included in V5; do not subtract ordinary water from the operational exclusion mask merely because it is removed during evaluation.

Transform candidate footprints and road geometries into the mask CRS. For each candidate `j`, set `R_j = 1` if its full footprint intersects either red or orange, or permanent water; set `U_j = 1` if any required footprint coverage is unknown or outside the modeled domain. Remove road edges intersecting excluded or unknown areas from the usable road graph, then test reachability using remaining paths. Set `A_j = 1` only if a required access route exists and passes all configured accessibility checks. Impose hard binary constraints:

```
x_j <= 1 - R_j
x_j <= 1 - U_j
x_j <= A_j
```

Apply the same exclusions to any required site access footprint. If route information is unavailable, mark access unverified and do not automatically approve the site. Use the existing facility-location objective and capacity/coverage constraints on the remaining eligible candidates. Return candidate IDs, geographic coordinates, exclusion reasons, and the number excluded by V4, HAND-only, unknown coverage, permanent water, and access constraints (report overlap or use explicit exclusive counting). If the optimizer is infeasible, return the infeasibility and missing coverage/capacity; do not silently fall back to V4 or relax the hazard exclusion. Any alternative scenario using V4 alone is for diagnostics, not the default deployment recommendation. Actual deployment requires authoritative flood guidance and independent review.

### 8. Historical spatial validation (mandatory)

Use independently observed inundation boundaries. Prefer original Copernicus EMS vector data over rendered maps. Preserve the observed acquisition time and simulate the same time using historical gauge time series if available. An observed peak stage and an earlier/later satellite image are not equivalent. Validate peak-vs-observation only as a clearly labeled exploratory comparison when matched-time data are absent.

For each event, define the evaluation region as the intersection of requested ROI, observed AOI, valid model extent and reliably observed coverage. Use the same region for both models. Exclude the **same independent permanent-water mask** from observed and predicted water for the primary flood-on-land evaluation. Report total water separately if needed. Do not use model baseline water to alter observed ground truth unless explicitly reporting a proxy-only sensitivity result.

For vector validation: reproject both geometries to a common suitable metric CRS (EPSG:32633 was used in Meißen); repair invalid polygons; union duplicates; clip; subtract reference water; then compute actual geometric intersection and difference areas. For raster validation: use one common grid, nearest-neighbor categorical reprojection, shared validity and fixed cell area weights. Do not align maps by maximizing their overlap, resize them to match flood shape, or optimize the evaluation mask to increase a score. If using a scanned map, georeference by independent landmarks/coordinate grid, exclude ambiguous regions, report positional and classification uncertainty, and label results approximate.

Definitions for land-only masks `P` (prediction) and `O` (observation):

```
TP = area(P ∩ O)
FP = area(P \\ O)
FN = area(O \\ P)
IoU       = TP / (TP + FP + FN)
Recall    = TP / (TP + FN)
Precision = TP / (TP + FP)
FNR       = FN / (TP + FN)
AreaRatio = (TP + FP) / (TP + FN)
Overestimation = AreaRatio - 1
```

Multiply fractions by 100 for percentage display; report AreaRatio as a multiplier (e.g. 2.0x). Overestimation is the signed net area difference relative to observed area, not the false-positive area fraction. Report missed and extra areas separately. Recall/FNR are the primary safety metrics; IoU, Precision and AreaRatio are secondary measures of useful discrimination and unnecessary exclusions. Compare V4 and V5 on identical coverage and report per-event recall, worst-event recall, and downstream candidate/route availability rather than relying on a pooled average. If a denominator is zero, return null with a reason; do not silently report 100%. Report km² of all three area components, predicted and observed area, evaluation area, timestamps, and quality warnings. For visual comparisons, produce three aligned panels at the same extent and scale: observed, predicted, and overlap. Green=TP, red=FN, blue=FP, permanent water separately neutral, unknown masked. Build from real geometries/rasters, never via image generation.

### 9. Archived benchmark results and evidence quality

These are previously computed experimental results, not accuracy guarantees or acceptance thresholds. Reproduce the archived scenarios, then independently rerun strict tests. Do not average incompatible metrics as one global accuracy percentage. The Prague 2002 event informed V4 parameter selection; it is not an independent holdout. Several cities share the same Elbe 2013 flood and Copernicus acquisition; geographic transfer is not independent event validation.

| Case | V4 IoU | V5 IoU | V4 recall | V5 recall | Reference / caveat |
|---|---:|---:|---:|---:|---|
| Prague 2002 | 69.53% | 70.41% | 72.56% | 73.73% | Historical image registration, includes river |
| Dresden 2013 | 51.60% | 51.58% | 95.31% | 95.84% | Historical local image, interpretable coverage only, includes river |
| Usti nad Labem 2013 | 21.97% | 21.75% | 99.85% | 99.85% | Color-extracted Copernicus map, includes water |
| Litomerice 2013 | 43.84% | 43.75% | 99.98% | 99.98% | Same map, different ROI, includes water |
| Lovosice 2013 | 49.78% | 49.39% | 99.91% | 99.91% | Same map; neighboring gauge; includes water |
| Libochovany / Prackovice 2013 | 46.96% | 46.92% | 99.98% | 99.98% | Same map; neighboring gauge; includes water |
| Meissen 2013, original test ROI | 58.97% | 36.17% | 99.10% | 99.10% | Original Copernicus vectors, common permanent water excluded |
| Meissen 2013, full mapped AOI within model validity | 58.63% | 40.80% | 98.25% | 98.52% | Original vectors; larger domain; land only |

Additional V5 IoU after excluding the *modeled* baseline-water proxy in PDF-map tests: Usti 7.47%, Litomerice 39.85%, Lovosice 39.50%, Libochovany 8.47%. These are proxy-only scores, not equivalent to independent land-only vector validation. Including permanent water can substantially inflate apparent recall.

#### 9.1 Reproducible Meißen benchmark

Reference archive: `EMSR044_07MEISSEN_DELINEATION_OVERVIEW_v1_vector.zip`. In the supplied archive, use `Crisis_event_A.shp` features with `intrpdesc == 'Flooded Area'`, `AreaOfInterest.shp` features with `type == 0`, and `Hydrology_A_LAF.shp` as the common reference water polygons. Verify schema and CRS before using each layer; all three were EPSG:32633 in this archive. Prediction is polygonized from the frozen V5 five-band raster (V4 band 1, V5 band 3, validity band 5), transformed from WGS84 to UTM 33N. Clip to ROI `[13.42, 51.13, 13.54, 51.205]` (west, south, east, north), observed AOI and model-valid geometry. The computation domain was `[13.36, 51.10, 13.58, 51.24]`. Gauge coordinate `(13.47547, 51.16441)`; assumed gauge zero 94.82 m, baseline 2.10 m, peak 10.07 m; absolute baseline 96.92 m, peak 104.89 m, rise 7.97 m. Vertical datum unverified and peak stage not necessarily acquisition-time stage. Preserve these values for historical replay; do not embed them as global defaults.

| Area / score | V4 | V5 |
|---|---:|---:|
| Observed flood on land (km²) | 2.4210 | 2.4210 |
| Predicted flood on land (km²) | 4.0462 | 6.6120 |
| Intersection (km²) | 2.3991 | 2.3991 |
| Missed (km²) | 0.0219 | 0.0219 |
| Extra (km²) | 1.6470 | 4.2128 |
| IoU | 58.9747% | 36.1651% |
| Recall | 99.0956% | 99.0956% |
| Precision | 59.2938% | 36.2849% |

Interpretation: V5 added about 2.566 km² of false positives without recovering additional observed area inside the original ROI. The conservative V5 envelope is selected as the default exclusion layer despite the additional false positives, because the project prioritizes avoiding missed exposure. This case does not demonstrate improved recall in the original ROI. Report the operational cost in excluded candidates and routes, and investigate low-recall cases (especially Prague 2002) without tuning on independent holdout observations.

### 10. Implementation tasks for the coding agent

1. Inspect the repository; identify data acquisition, prediction, optimizer, API and frontend interfaces. Preserve existing contracts where possible. Do not run network downloads in unit tests. Use Python 3, NumPy, SciPy (with `isotonic_regression`), Rasterio, PyProj, Shapely, Fiona or GeoPandas, Numba for priority-flood performance, and Matplotlib for scientific overlays. Pin tested dependency versions.
2. Extract reusable modules from the reference scripts. Suggested separation: `terrain_provider.py`, `river_network.py`, `stage_profile.py`, `connected_flood.py`, `terrain_sensitivity.py`, `hand.py`, `pipeline.py`, `validation.py`, `export.py`. Avoid executing source fragments with `exec`, hard-coded city names, absolute filesystem paths, manually fixed cell dimensions or historical observation inputs in inference code. Preserve a named legacy replay mode where necessary to reproduce the experiments.
3. Implement data validation and acquisition caching. Verify units and vertical datum before strict inference. Implement the generic river geometry and multi-gauge profile interface, but do not claim these improvements were used in the archived tests.
4. Implement V4 and V5 exactly as specified, with V5 as the default for placement screening and V4 as a diagnostic output. Provide a CLI for `predict` and `validate`, independent of frontend/network access. Example interface (adapt flags to repository conventions): `python -m detector.flood predict --terrain terrain.tif --river river.geojson --gauges gauges.json --scenario scenario.json --aoi aoi.geojson --model v5 --output output/`. Provide a separate `validate` command taking model output, observed polygons, observed AOI, and permanent water. Log progress and errors. Add a dry-run configuration check.
5. Provide small synthetic test rasters with known answers; implement all tests below. Run the Meißen replay when the required supplied artifacts are available. If a result differs, report the reason and compare mask checksums; do not change parameters to match the reference scores. Report unavailable inputs and incomplete checks.
6. Deliver runnable code, dependency lock/requirements, README, example config and inputs, unit/integration test results, output schema, validation maps and machine-readable metrics. Keep fixed parameters identical for new-city validation. No automatic city-specific fitting.

### 11. Acceptance tests

- Raster decoding: Float32 meter input with scale 1 must not be scaled again; an encoded integer raster with scale 0.1 is decoded once; nodata and malformed CRS rejected or marked unknown.
- Units: a degree grid must not be treated as a metric square grid; areas/distances checked against geodesic or projected reference.
- Vertical datum mismatch: strict mode rejects unresolved conversion; exploratory mode exposes warning in manifest.
- Connected bathtub: an isolated low basin behind an intact ridge is not flooded; a connected eligible path is flooded; a diagonal-only path is not connected under 4-neighbor rule.
- Correction: values lowered by no more than 8 m, unchanged outside 1 km, invalid cells not changed; raw input remains immutable. Margin 0.5 m applied once.
- Fixed baseline: same B for raw, V4 and V5 comparisons; larger stage on unchanged terrain yields a superset for fixed seeds and domain.
- HAND: valid stream labels resolve correctly; a disconnected outer-boundary catchment remains unassigned; flats terminate without cycles; D8 physical distances correct; no-data not traversable; HAND corridor and stream override match the specified legacy behavior.
- Union: `F_v4 ⊆ F_v5`, HAND-only cells exported; V5 does not claim smaller area than V4 for the same valid domain.
- Validation: perfect, disjoint, partial and empty mask cases; known TP/FP/FN with exact fractions; both masks clipped to identical AOI and common permanent water removed; no observation input during inference.
- Reproducibility: same inputs/config produce same masks; city coordinates and gauge values only in external scenario inputs; new city works without parameter fitting; all output geometries georeferenced correctly.
- Safety integration: V5 is the default exclusion mask; every V4 or HAND-only intersecting candidate is excluded; unknown coverage and permanent water are excluded from automatic placement; road/site intersections checked on full geometries; inaccessible or unverified sites are not approved; all zone labels are mutually exclusive and exhaustive; infeasibility never triggers a silent V4 fallback. Preserve uncertainty and candidate coordinates in downstream output.
- Safety metrics: on identical evaluation masks V5 recall must be at least V4 recall when recall is defined. Report per-event Recall, FNR, IoU, Precision, AreaRatio, and missed/extra area. Verify an exactly 100% recall / 50% IoU example yields a 2.0x area ratio. Do not treat historical benchmark values as certified safety criteria.

### 12. Future work — separate from V4/V5

Prioritize observation-time stage matching, vertical datum correction, independent channel polygons, tributary reach connectivity, and accurate land-only evaluation. Evaluate on independent river basins and separate flood events, with matched-time observations, including dry locations. Select model parameters only on a documented calibration set, freeze them, and report a holdout trade-off. Prioritize reducing false negatives and improving worst-event recall; among alternatives meeting the predeclared recall objective, prefer higher IoU and lower unnecessary exclusion while retaining feasible rescue-station coverage. Recall alone can be made arbitrarily high by flooding everything; report candidate and route availability as safeguards against trivial predictions. Do not assert any target recall is a certified safety threshold.

If a later implementation requires volume, timing, or velocity, implement a separately versioned mass-conserving 2D diffusion-wave or hydraulic solver. The previous DETECTOR physical-model prompt describes an overtopping approximation `q = C * L * max(0,H-B)**1.5`, Manning flow, and finite-volume water exchange. It requires riverbank crest elevations, stage time series, cell areas, roughness and stability-controlled time integration. This is not part of V4 or V5 and has not produced the benchmark metrics above. Validate against independent dynamic observations before exposing those outputs.

### 13. Reference artifacts supplied with this specification

Use the accompanying `DETECTOR_reference_code.zip` for reproducibility and implementation context. The archived scripts are experimental research scripts, not a production-ready reusable package. The ZIP includes the original V4 Prague script, V5 routing implementation, city-specific experiment scripts and validation scripts, historical metrics, and small support files. Large terrain and observation inputs are not bundled; provide the original uploaded GeoTIFF clips and historical observations separately with their original filenames. Historical replay scripts may require these files and other generated intermediates. Rebuild intermediates as documented by each script or report the missing dependency; do not silently substitute synthetic real-world data.

**End of implementation prompt.**
