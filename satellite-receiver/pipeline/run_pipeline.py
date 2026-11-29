#!/usr/bin/env python3
"""
Dam-break inundation forecast from real European data → out/event.json (dashboard) + out/report.md.

HARD RULE: every number except the water-level sensor readings comes from downloaded data.
If a required dataset cannot be fetched the run stops with DataUnavailable. Validation (step 8) is the one
step allowed to "not run", and then the output says so explicitly.

    python run_pipeline.py                      # Les Království Dam, 40 km downstream
    python run_pipeline.py --dam-lat 50.42 --dam-lon 15.79 --breach-fraction 0.6 --duration-min 180
"""
from __future__ import annotations

import argparse
import datetime as dt
import logging
import sys
from pathlib import Path

import numpy as np
from rasterio.features import rasterize

from dambreak import data, exposure, hydro, output
from dambreak.fetch import DataUnavailable

HERE = Path(__file__).resolve().parent
log = logging.getLogger("dambreak")


def parse_args(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    # Default: Les Království Dam on the Elbe, verified 2026-11-28 in OSM as way 89140563 "Přehrada Les Království"
    # (centre 50.4579 N, 15.7681 E). The pipeline re-resolves the dam in OSM on every run and prints what it used.
    p.add_argument("--dam-lat", type=float, default=50.4579, help="approximate dam latitude; the matching OSM dam is used")
    p.add_argument("--dam-lon", type=float, default=15.7681, help="approximate dam longitude")
    p.add_argument("--dam-name", default="Království", help="name fragment to pick the right OSM dam ('' = nearest)")
    p.add_argument("--bbox", type=float, nargs=4, metavar=("MINLON", "MINLAT", "MAXLON", "MAXLAT"),
                   help="analysis grid; default: square around the dam large enough for --downstream-km")
    p.add_argument("--downstream-km", type=float, default=40.0)
    p.add_argument("--breach-fraction", type=float, default=0.6)
    p.add_argument("--duration-min", type=int, default=180)
    p.add_argument("--timestep-min", type=int, default=10)
    p.add_argument("--reach-m", type=float, default=500.0, help="reach length for the rating curves")
    p.add_argument("--slope-window-m", type=float, default=2000.0)
    p.add_argument("--valley-buffer-km", type=float, default=3.0, help="lateral AOI for OSM / validation around the path")
    p.add_argument("--landcover", choices=["worldcover", "clc"], default="worldcover",
                   help="land cover for Manning's n: ESA WorldCover 2021 (default) or Corine Land Cover 2018 (EEA service)")
    p.add_argument("--clc-file", help="official CLC2018 GeoTIFF from land.copernicus.eu (implies Corine)")
    p.add_argument("--w-facility", type=float, default=100.0, help="dispatch weight of one vulnerable facility, in people")
    p.add_argument("--t0-min", type=float, default=10.0, help="dispatch time offset (avoids division by ~0)")
    p.add_argument("--staging-buffer-m", type=float, default=90.0)
    p.add_argument("--dashboard", default=str(HERE.parent / "dam_breach_dashboard.html"),
                   help="dashboard template; a copy with this event is written to out/dashboard.html ('' to skip)")
    p.add_argument("--out", default=str(HERE / "out"))
    return p.parse_args(argv)


def default_bbox(lat, lon, km):
    dlat = km / 111.2
    dlon = km / (111.2 * np.cos(np.radians(lat)))
    return (lon - dlon, lat - dlat, lon + dlon, lat + dlat)


def run(args) -> dict:
    out_dir = Path(args.out)
    ctx = {"args": args, "generated_utc": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds")}

    # STEP 0 — dam and reservoir (verified against OSM, printed)
    dam = data.step0_resolve_dam(args.dam_lat, args.dam_lon, name_hint=args.dam_name or None)
    print(f"Dam used: {dam['dam_name']} ({dam['dam_osm']}) at {dam['lat']}, {dam['lon']} "
          f"— {dam['distance_from_input_m']} m from the input coordinates")
    ctx["dam"] = dam

    # STEP 1 — DEM
    bbox = tuple(args.bbox) if args.bbox else default_bbox(dam["lat"], dam["lon"], args.downstream_km + 5)
    dem, grid, _ = data.step1_fetch_dem(bbox)
    ctx["grid"] = grid

    # Sensor: THE ONLY SIMULATED INPUT, anchored to the DEM reservoir surface, then decoded like an uplink message
    res_mask = rasterize([(dam["reservoir_utm"], 1)], out_shape=grid.shape, transform=grid.transform, dtype="uint8").astype(bool)
    series = hydro.mock_sensor_series(float(np.median(dem[res_mask])))
    sensor = hydro.detect_breach(series)
    ctx.update(series=series, sensor=sensor)

    # STEP 3 — DEM conditioning; STEP 5 — flow path; HAND
    rivers = data.step2d_fetch_waterways(bbox)
    cond = hydro.step3_condition_dem(dem, grid, rivers)
    path = hydro.step5_trace_flow_path(cond, grid, dam["dam_line_utm"], sensor["level_before_m"], args.downstream_km)
    hand = hydro.compute_hand(cond, path, grid)
    ctx.update(path=path, burned_cells=cond["burned_cells"])

    # STEP 4 — reservoir volume
    vol = hydro.step4_reservoir_volume(dem, grid, dam["reservoir_utm"], dam["dam_line_utm"], path["rc"], sensor,
                                       args.breach_fraction)
    ctx["volume"] = vol

    # STEP 2 — land cover, population, OSM over the valley AOI
    px, py = grid.xy(path["rc"][:, 0], path["rc"][:, 1])
    from shapely.geometry import LineString
    valley = LineString(np.c_[px, py]).buffer(args.valley_buffer_km * 1000)
    aoi = data.transform_bounds(data.UTM, data.WGS84, *valley.bounds, densify_pts=21)
    lc, lc_source = data.step2_fetch_landcover(grid, args.landcover, args.clc_file)
    pop, _, pop_ratio = data.step2b_fetch_population(grid)
    osm = data.step2c_fetch_osm(aoi)
    ctx.update(landcover_source=lc_source, pop_ratio=pop_ratio,
               landcover_short="Corine" if (args.clc_file or args.landcover == "clc") else "ESA WorldCover")

    # STEP 6 — Manning travel (central n, plus min / max n for the arrival uncertainty)
    peak = hydro.froehlich_peak(vol["released_m3"], vol["h_max_m"])
    zbed = np.asarray(cond["filled"])[path["rc"][:, 0], path["rc"][:, 1]]      # burned + filled channel profile
    travel = {w: hydro.step6_wave_travel(path, hand, dem, hydro.manning_n(lc, w), grid, peak["Qp_m3s"],
                                         args.reach_m, args.slope_window_m, z_path=zbed) for w in ("mid", "min", "max")}
    t_mid = travel["mid"]
    v_cell = np.full(grid.shape, np.nan)
    ok = t_mid["cell_reach"] >= 0
    v_cell[ok] = np.array([r["v_ms"] for r in t_mid["reaches"]])[t_mid["cell_reach"][ok]]
    t_mid["cell_velocity"] = v_cell
    lo, mid, hi = (travel[w]["reaches"][-1]["exit_min"] for w in ("min", "mid", "max"))
    ctx.update(peak=peak, travel=t_mid, arrival_uncertainty={
        "lo": lo, "mid": mid, "hi": hi, "minus_pct": 100 * (lo - mid) / mid, "plus_pct": 100 * (hi - mid) / mid})

    # STEP 7 — inundation
    exclude = rasterize([(dam["reservoir_utm"].buffer(60), 1)], out_shape=grid.shape, transform=grid.transform,
                        dtype="uint8").astype(bool)
    inund = hydro.step7_inundation(hand, t_mid, grid, vol["released_m3"], peak["Qp_m3s"], peak["tf_s"],
                                   args.duration_min, args.timestep_min, exclude)
    ctx["inund"] = inund

    # STEP 8 — validation on the valley window (never stops the run; reports 'not run' explicitly)
    win = _window(grid, valley.bounds)
    sub = data.Grid(grid.transform * data.Affine.translation(win[1].start, win[0].start),
                    (win[0].stop - win[0].start, win[1].stop - win[1].start))
    max_stage = max(r["h_normal_m"] for r in t_mid["reaches"])
    zone = np.isfinite(hand["hand"]) & (hand["hand"] <= max_stage)
    val = hydro.step8_validate({"hand": hand["hand"][win]}, sub, zone[win], exclude[win], aoi)
    ctx["validation"] = val

    # STEP 9 — exposure; STEP 10 — dispatch
    ctx["exposure"] = exposure.step9_exposure(grid, inund, pop, osm, t_mid)
    ctx["dispatch"] = exposure.step10_dispatch(grid, ctx["exposure"], args.w_facility, args.t0_min, args.staging_buffer_m)

    event = output.build_event(ctx)
    ev = output.write_event(event, out_dir)
    rp = output.write_report(ctx, event, out_dir)
    print(f"Wrote {ev} and {rp}")
    if args.dashboard and Path(args.dashboard).exists():
        print(f"Wrote {output.write_dashboard(event, Path(args.dashboard), out_dir)}")
    print("Validation:", event["confidence"]["validation"])
    return ctx


def _window(grid, b):
    r0, c0 = grid.rowcol(b[0], b[3])
    r1, c1 = grid.rowcol(b[2], b[1])
    r0, c0 = max(0, int(r0)), max(0, int(c0))
    r1, c1 = min(grid.shape[0], int(r1) + 1), min(grid.shape[1], int(c1) + 1)
    return (slice(r0, r1), slice(c0, c1))


def main(argv=None):
    args = parse_args(argv)
    Path(args.out).mkdir(parents=True, exist_ok=True)
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)-7s %(name)s: %(message)s",
                        handlers=[logging.StreamHandler(), logging.FileHandler(Path(args.out) / "run.log", mode="w")])
    try:
        run(args)
    except DataUnavailable as e:
        log.error("STOPPED — required real data unavailable. No output was written.\n  %s", e)
        for stale in ("event.json", "report.md", "dashboard.html"):
            (Path(args.out) / stale).unlink(missing_ok=True)       # never leave an output from an older run
        sys.exit(2)


if __name__ == "__main__":
    main()
