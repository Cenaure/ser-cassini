"""Write out/event.json (dashboard contract) and out/report.md."""
from __future__ import annotations

import json
import re
from pathlib import Path

import numpy as np
from rasterio.features import shapes
from shapely.geometry import MultiPolygon, mapping, shape
from shapely.ops import unary_union

from .data import Grid, project, to_wgs
from .fetch import FETCH_LOG
from .landcover import CLC_TO_CLASS, N_RANGES, WORLDCOVER_LABELS, WORLDCOVER_TO_CLASS


def inundation_geojson(grid: Grid, inund: dict, step: dict) -> tuple[dict, float]:
    mask = np.zeros(grid.shape, "uint8")
    w = step["wet_idx"]
    mask[inund["rows"][w], inund["cols"][w]] = 1
    area_km2 = float(mask.sum() * grid.cell_area / 1e6)
    if not mask.any():
        return {"type": "MultiPolygon", "coordinates": []}, 0.0
    polys = [shape(g) for g, v in shapes(mask, mask=mask.astype(bool), transform=grid.transform) if v == 1]
    geom = unary_union(polys).simplify(grid.cell_area ** 0.5 / 2, preserve_topology=True)
    g = mapping(project(geom, to_wgs))
    if g["type"] == "Polygon":
        g = {"type": "MultiPolygon", "coordinates": [g["coordinates"]]}

    def rnd(o):
        return [rnd(x) for x in o] if isinstance(o, (list, tuple)) and o and isinstance(o[0], (list, tuple)) \
            else [round(o[0], 5), round(o[1], 5)]
    return {"type": "MultiPolygon", "coordinates": rnd(g["coordinates"])}, area_km2


def build_event(ctx: dict) -> dict:
    s, dam, vol, peak, inund, val = ctx["sensor"], ctx["dam"], ctx["volume"], ctx["peak"], ctx["inund"], ctx["validation"]
    steps = []
    for st in inund["steps"]:
        geom, area = inundation_geojson(ctx["grid"], inund, st)
        steps.append({"minutes": st["minutes"], "inundation": geom, "area_km2": round(area, 3)})
    settlements = [{k: v for k, v in x.items() if not k.startswith("_")} for x in ctx["exposure"]["settlements"]]
    if val["status"] == "ok":
        vtxt = (f"Sentinel-1 {val['scene_day']} (Sept 2024 flood), Otsu {val['threshold_db']:.1f} dB: "
                f"hit rate {val['hit_rate']:.2f}, false alarm ratio {val['false_alarm_ratio']:.2f}, "
                f"CSI {val['csi']:.2f} at equivalent HAND stage {val['equivalent_hand_stage_m']:.2f} m")
    else:
        vtxt = f"NOT RUN — {val['reason']}"
    au = ctx["arrival_uncertainty"]
    return {
        "event": {"dam_name": dam["dam_name"], "breach_detected_utc": s["breach_detected_utc"],
                  "sensor_id": ctx["series"]["sensor_id"], "level_before_m": s["level_before_m"],
                  "level_now_m": s["level_now_m"], "rate_m_per_min": s["rate_m_per_min"],
                  "transport": ctx["series"]["transport"],
                  "readings": [r["level_m"] for r in ctx["series"]["readings"]]},
        "dam": {"lat": dam["lat"], "lon": dam["lon"]},
        "timesteps": steps,
        "settlements": settlements,
        "dispatch": ctx["dispatch"]["dispatch"],
        "buildings": ctx["exposure"]["buildings"],
        "confidence": {
            "dem": "Copernicus DEM GLO-30 (surface model; product spec: absolute vertical accuracy < 4 m LE90). "
                   "Reservoir bed reconstructed from bank slopes — the DEM sees the water surface, not the bed.",
            "hydraulics": (f"HAND level-pool routing along {ctx['path']['dist_m'][-1] / 1000:.1f} km of D8 path; "
                           f"Manning normal depth with {ctx['landcover_short']} n; Froehlich (1995) Qp = {peak['Qp_m3s']:.0f} m³/s; "
                           f"released {vol['released_m3'] / 1e6:.2f} hm³; max volume residual {inund['max_residual']:.1e}"),
            "arrival_error": (f"Manning n min–max: front reaches path end at T+{au['lo']:.0f}–{au['hi']:.0f} min "
                              f"(central T+{au['mid']:.0f}, {au['minus_pct']:+.0f}%/{au['plus_pct']:+.0f}%)"),
            "validation": vtxt,
        },
        "dispatch_formula": ctx["dispatch"]["formula"],
    }


def write_event(event: dict, out_dir: Path) -> Path:
    out_dir.mkdir(parents=True, exist_ok=True)
    p = out_dir / "event.json"
    p.write_text(json.dumps(event, ensure_ascii=False, separators=(",", ":")))
    return p


def write_dashboard(event: dict, template: Path, out_dir: Path) -> Path:
    """Copy of the dashboard with its DATA object replaced by this event (the only change it needs)."""
    html = template.read_text(encoding="utf-8")
    new, n = re.subn(r"const DATA = \{.*?\n\};\n", lambda m: "const DATA = " + json.dumps(event, ensure_ascii=False) + ";\n",
                     html, count=1, flags=re.S)
    if n != 1:
        raise ValueError(f"Could not find the DATA block in {template}")
    p = out_dir / "dashboard.html"
    p.write_text(new, encoding="utf-8")
    return p


def write_report(ctx: dict, event: dict, out_dir: Path) -> Path:
    s, dam, vol, peak, inund, val = ctx["sensor"], ctx["dam"], ctx["volume"], ctx["peak"], ctx["inund"], ctx["validation"]
    seen, src_rows = set(), []
    for f in FETCH_LOG:
        key = (f["dataset"], f["url"])
        if key in seen:
            continue
        seen.add(key)
        src_rows.append(f"| {f['dataset']} | {f['url'][:160]} | {f['bytes']:,} | {f['fetched_utc']} | {'cache' if f.get('cached') else 'network'} |")
    reaches = ctx["travel"]["reaches"]
    n_rows = "\n".join(
        f"| {cls} | {lo} | {hi} | {(lo + hi) / 2:.4f} | "
        f"{', '.join(f'{c} {WORLDCOVER_LABELS[c]}' for c, k in WORLDCOVER_TO_CLASS.items() if k == cls) or '—'} | "
        f"{', '.join(str(c) for c, k in CLC_TO_CLASS.items() if k == cls) or '—'} |"
        for cls, (lo, hi) in N_RANGES.items())
    steps_tbl = "\n".join(f"| {st['minutes']} | {st['released_m3'] / 1e6:.3f} | {st['stored_m3'] / 1e6:.3f} | "
                          f"{st['transit_m3'] / 1e6:.3f} | {st['k']:.3f} | {st['residual']:.1e} | "
                          f"{e['area_km2']:.2f} | {ctx['exposure']['pop_steps'][i]:.0f} |"
                          for i, (st, e) in enumerate(zip(inund["steps"], event["timesteps"])))
    if val["status"] == "ok":
        vblock = (f"Scene day **{val['scene_day']}**, Otsu threshold **{val['threshold_db']:.2f} dB** (VV sigma0), "
                  f"comparison zone {val['zone_km2']:.1f} km², observed water {val['observed_water_km2']:.2f} km², "
                  f"equivalent HAND stage {val['equivalent_hand_stage_m']:.2f} m.\n\n"
                  f"| hits | misses | false alarms | hit rate | false alarm ratio | CSI |\n|---|---|---|---|---|---|\n"
                  f"| {val['hits']} | {val['misses']} | {val['false_alarms']} | {val['hit_rate']:.3f} | "
                  f"{val['false_alarm_ratio']:.3f} | {val['csi']:.3f} |\n\n"
                  f"Scenes considered: {', '.join(val['scenes_found'])}")
    else:
        vblock = f"**VALIDATION NOT RUN.** {val['reason']}" + (
            f"\n\nScenes found in the catalogue: {', '.join(val['scenes_found'])}" if val.get("scenes_found") else "")
    au = ctx["arrival_uncertainty"]
    md = f"""# Dam-break inundation forecast — {dam['dam_name']}

Generated {ctx['generated_utc']} · grid {ctx['grid'].shape[1]}×{ctx['grid'].shape[0]} cells at 30 m, EPSG:32633 ·
horizon {ctx['args'].duration_min} min, output every {ctx['args'].timestep_min} min.

## The only simulated input
The reservoir level series from `mock_sensor_series()` is **synthetic** ({len(ctx['series']['readings'])} readings,
1 per minute, sensor `{ctx['series']['sensor_id']}`). It is anchored to the DEM reservoir surface ({vol['z_ws_dem_m']:.2f} m);
its shape, timing and size of drop are invented. Every other number below comes from downloaded data or from the published
relations named in the assumptions.

Breach detected {s['breach_detected_utc']} · level {s['level_before_m']} → {s['level_now_m']} m · rate {s['rate_m_per_min']} m/min ·
drop over {s['drop_minutes']} min · noise σ {s['noise_sigma_m']} m.

## Data sources
| Dataset | URL | Bytes | Acquired (UTC) | |
|---|---|---|---|---|
{chr(10).join(src_rows)}

## Dam and reservoir (OpenStreetMap)
Input coordinates {ctx['args'].dam_lat}, {ctx['args'].dam_lon} → OSM dam **{dam['dam_name']}** ({dam['dam_osm']}) at
**{dam['lat']}, {dam['lon']}** ({dam['distance_from_input_m']} m away). Reservoir {dam['reservoir_name']} ({dam['reservoir_osm']}).

## Reservoir volume (step 4)
| Quantity | Value |
|---|---|
| Surface area (OSM polygon on DEM grid) | {vol['surface_area_m2'] / 1e6:.3f} km² |
| Water surface in DEM / from sensor | {vol['z_ws_dem_m']:.2f} m / {vol['z_ws_sensor_m']:.2f} m |
| Dam toe (lowest DEM cell, first km below dam) | {vol['z_toe_m']:.2f} m |
| Maximum depth (surface − toe) | {vol['h_max_m']:.1f} m |
| Median bank slope (150 m ring) | {vol['bank_slope']:.3f} |
| **Volume below pre-breach surface** | **{vol['volume_m3'] / 1e6:.3f} hm³** (mean depth {vol['mean_depth_m']:.1f} m) |
| Released (× breach fraction {vol['breach_fraction']}) | {vol['released_m3'] / 1e6:.3f} hm³ |
| Sensor cross-check: drop {vol['sensor_drop_m']:.2f} m × area | {vol['sensor_volume_m3'] / 1e6:.3f} hm³ |
| Disagreement (sensor − released) / released | {100 * vol['disagreement']:+.0f}% |

The sensor only sees the first {s['drop_minutes']} minutes of drawdown, so it measures volume released *so far*; a large
negative disagreement is expected early in the event and shrinks as later readings arrive.

## Hydraulics (steps 5–7)
Flow path {ctx['path']['dist_m'][-1] / 1000:.1f} km (D8 on the priority-flood-filled DEM), {len(reaches)} reaches of
{ctx['args'].reach_m:.0f} m. Peak discharge (Froehlich 1995) **{peak['Qp_m3s']:.0f} m³/s**, breach formation time
(Froehlich 2008) **{peak['tf_s'] / 60:.1f} min**. Manning velocity {min(r['v_ms'] for r in reaches):.2f}–{max(r['v_ms'] for r in reaches):.2f} m/s;
normal depth {min(r['h_normal_m'] for r in reaches):.1f}–{max(r['h_normal_m'] for r in reaches):.1f} m; front reaches the
path end at T+{reaches[-1]['exit_min']:.0f} min.

Arrival uncertainty from the Manning n range: T+{au['lo']:.0f} (n min) … T+{au['hi']:.0f} (n max) min at the path end.

### Volume conservation
Maximum relative residual |released − stored − in transit| / released over all {len(inund['times'])} internal
steps: **{inund['max_residual']:.2e}**.

| T+min | released hm³ | stored hm³ | in transit hm³ | k | residual | area km² | population at risk |
|---|---|---|---|---|---|---|---|
{steps_tbl}

## Validation (step 8)
{vblock}

The comparison measures whether the HAND terrain model places water where Sentinel-1 saw it during a real flood
(spatial skill at an area-matched stage). It does not validate the dam-break magnitude itself.

## Exposure (step 9)
{len(event['buildings'])} buildings flood within the horizon; {len(event['settlements'])} settlements affected.

| Settlement | Pop. at risk (GHSL) | Arrival | Max depth | Hospitals | Care homes | Schools | Shops | Buildings |
|---|---|---|---|---|---|---|---|---|
""" + "\n".join(f"| {x['name']} | {x['population']:,} | T+{x['arrival_minutes']} | {x['max_depth_m']} m | {x['hospitals']} | "
                f"{x['care_homes']} | {x['schools']} | {x['shops']} | {x['buildings_flooded']} |" for x in event["settlements"]) + f"""

## Dispatch ranking (step 10)
`{ctx['dispatch']['formula']}` — W_FAC and T0_MIN are policy weights set on the command line
(`--w-facility`, `--t0-min`), not derived from data. Team rules: evacuation always; medical if a hospital or care
home floods; rescue if the Defra/EA FD2320 hazard rating d·(v+0.5)+DF exceeds 2.0 ("danger for all"). Staging point:
nearest cell at least {ctx['args'].staging_buffer_m:.0f} m from any cell that floods within the horizon.
`act_before_minutes` = water arrival in that settlement.

## Assumptions
0. The DEM is a surface model (canopy, bridges). OSM river centrelines are burned into it at the running minimum
   of the DEM along their flow direction before priority-flood filling ({ctx['burned_cells']} cells lowered). HAND in
   forest is still measured to the canopy top, so forested floodplain floods later than it would in reality.
1. Reservoir bed = shore distance × median bank slope, capped at the depth at the dam (DEM is a surface model).
2. Released volume = reconstructed volume × breach fraction ({ctx['args'].breach_fraction}); full-height breach, Hw = maximum depth.
3. Peak outflow Froehlich (1995) Qp = 0.607·V^0.295·H^1.24; formation time Froehlich (2008) tf = 63.2·√(V/(g·H²));
   triangular outflow hydrograph with the released volume.
4. Wave front moves at the Manning velocity of the peak discharge at normal depth (no attenuation of the front) —
   conservative, gives early arrivals.
5. Cross-sections from HAND: A(h) = Σ(h−HAND)·a/L, wetted perimeter from the sloped cell areas, n = mean over wetted cells.
6. Bed slope: least-squares fit of the stream-burned, filled channel profile along the path over {ctx['args'].slope_window_m:.0f} m, widened until downhill.
7. Level-pool: stage in each reached reach = k(t)·normal depth, k ≤ 1 solved so stored volume = released volume.
   Volume that does not fit behind the front is reported as in transit.
8. Manning n: land-cover class → HEC-RAS 2D manual range; central value = midpoint. Land cover used:
   {ctx['landcover_source']}.
   **Deviation from the specification:** the specification asks for Corine Land Cover. The EEA servers that host it
   (land/image.discomap.eea.europa.eu, land.copernicus.eu) did not respond from this network, so ESA WorldCover 2021
   (10 m, ESA / Copernicus programme) is used by default. Corine can be used with `--clc-file` (official CLC2018
   GeoTIFF) or `--landcover clc`. WorldCover has one tree class and one built-up class, so its n ranges are wider.

| Land-cover class | n min | n max | n used | ESA WorldCover classes | Corine codes (with --clc-file) |
|---|---|---|---|---|---|
{n_rows}

9. Population: GHS-POP 2020 (100 m) resampled as density (mass-preserving check ratio {ctx['pop_ratio']:.3f}).
10. Building kind from OSM tags, POIs inside footprints and facility areas; "other" marks non-residential buildings
    without a facility tag (an extension of the dashboard's kind list). Care home = amenity=social_facility or nursing_home.
11. Settlement = nearest OSM place (city/town/village) to each flooded cell.

## Not modelled
Bridges and culverts (not in the DEM), backwater from tributaries, momentum and supercritical flow, debris, levee failure,
groundwater, rain. Depth is per 30 m cell: building-level depths are per block, not per building.
"""
    p = out_dir / "report.md"
    p.write_text(md, encoding="utf-8")
    return p
