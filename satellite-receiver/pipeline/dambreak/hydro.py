"""
Sensor (the ONLY simulated input) and steps 3–8: DEM conditioning, reservoir volume, flow path,
Manning wave travel, HAND level-pool inundation, Sentinel-1 validation.

Published empirical relations used (stated, not tuned):
  * Froehlich (1995), J. Water Resour. Plann. Manage. 121(1): peak breach outflow
        Qp = 0.607 · Vw^0.295 · Hw^1.24          (SI units)
  * Froehlich (2008), J. Hydraul. Eng. 134(12): breach formation time
        tf = 63.2 · sqrt(Vw / (g · Hb²))           (seconds)
  * Manning (1891): v = (1/n) · R^(2/3) · S^(1/2)
  * Manning's n ranges per land-cover class: see landcover.py (HEC-RAS 2D manual table).
"""
from __future__ import annotations

import datetime as dt
import logging
import math

import numpy as np
from scipy import ndimage

from .data import Grid
from .fetch import DataUnavailable

log = logging.getLogger("dambreak.hydro")
G = 9.81


# ============================================================================================
# THE ONLY SIMULATED INPUT
# ============================================================================================
def mock_sensor_series(pre_breach_level_m: float, end_utc: dt.datetime | None = None, *,
                       n_readings: int = 30, interval_s: int = 60, drop_m: float = 2.4,
                       drop_minutes: int = 8, sensor_id: str = "KNS-LK-0417") -> dict:
    """
    !!! THIS IS THE ONLY SIMULATED INPUT IN THE WHOLE PIPELINE !!!
    A synthetic reservoir water-level series as it would arrive over the Kineis satellite uplink:
    a stable level (with ±1 cm sensor noise), then an abrupt drop of `drop_m` over `drop_minutes`.

    `pre_breach_level_m` anchors the series to the reservoir surface elevation measured in the DEM,
    so the mock is physically consistent with the real terrain. Its shape, timing and drop size
    (`drop_m`, `drop_minutes`, noise) are invented. Everything downstream treats this dict exactly
    like a decoded uplink message.
    """
    end_utc = end_utc or dt.datetime.now(dt.timezone.utc).replace(microsecond=0)
    rng = np.random.default_rng(417)
    times = [end_utc - dt.timedelta(seconds=interval_s * (n_readings - 1 - i)) for i in range(n_readings)]
    onset = n_readings - 1 - drop_minutes * 60 // interval_s
    levels = []
    for i in range(n_readings):
        noise = rng.normal(0, 0.01)
        if i <= onset:
            levels.append(pre_breach_level_m + noise)
        else:
            frac = (i - onset) / (n_readings - 1 - onset)
            levels.append(pre_breach_level_m - drop_m * frac ** 1.3 + noise)
    return {"sensor_id": sensor_id, "transport": "kineis-satellite",
            "readings": [{"utc": t.isoformat().replace("+00:00", "Z"), "level_m": round(v, 3)} for t, v in zip(times, levels)]}


def detect_breach(series: dict) -> dict:
    """Breach onset = first reading whose drop exceeds 5 robust standard deviations of the stable-period noise."""
    lv = np.array([r["level_m"] for r in series["readings"]])
    ts = [dt.datetime.fromisoformat(r["utc"].replace("Z", "+00:00")) for r in series["readings"]]
    d = np.diff(lv)
    base = d[: max(5, len(d) // 2)]
    sigma = 1.4826 * np.median(np.abs(base - np.median(base))) or 1e-3
    idx = np.where(d < -5 * sigma)[0]
    if idx.size == 0:
        raise ValueError("No breach signature in the sensor series.")
    i0 = int(idx[0])                     # last stable reading is i0, first falling reading is i0+1
    minutes = (ts[-1] - ts[i0]).total_seconds() / 60
    return {"breach_detected_utc": ts[i0].isoformat().replace("+00:00", "Z"),
            "level_before_m": round(float(np.mean(lv[: i0 + 1])), 2),
            "level_now_m": round(float(lv[-1]), 2),
            "rate_m_per_min": round(float((lv[-1] - lv[i0]) / minutes), 3) if minutes else 0.0,
            "drop_minutes": round(minutes, 1), "noise_sigma_m": round(float(sigma), 4)}


from .landcover import manning_n  # noqa: E402,F401  (re-exported for the pipeline)


# ============================================================================================
# STEP 3 — condition the DEM
# ============================================================================================
def burn_streams(dem: np.ndarray, grid: Grid, lines: list) -> tuple[np.ndarray, int]:
    """
    Copernicus GLO-30 is a surface model: canopy and bridges over narrow rivers read 10–30 m high and act as
    dams for depression filling. Each OSM river line (in flow direction) is sampled every half cell and its cells
    are set to the running minimum of the DEM along the line — so the channel never rises downstream, and
    every value written is a DEM value from further upstream. No burn depth is invented.
    """
    out = dem.copy()
    half = grid.cell_area ** 0.5 / 2
    n_cells = 0
    for ln in lines:
        d = np.arange(0, ln.length + half, half)
        xy = np.array([ln.interpolate(v).coords[0] for v in d])
        r, c = grid.rowcol(xy[:, 0], xy[:, 1])
        ok = (r >= 0) & (r < grid.shape[0]) & (c >= 0) & (c < grid.shape[1])
        r, c, d = r[ok], c[ok], d[ok]
        if r.size < 2:
            continue
        z = dem[r, c]
        if r.size >= 3 and np.polyfit(d, z, 1)[0] > 0:    # drawn against the terrain: follow the DEM instead
            r, c, z = r[::-1], c[::-1], z[::-1]
        run = np.minimum.accumulate(z)
        before = out[r, c].copy()
        np.minimum.at(out, (r, c), run)
        n_cells += int((out[r, c] < before).sum())
    return out, n_cells


def step3_condition_dem(dem: np.ndarray, grid: Grid, river_lines: list | None = None) -> dict:
    """OSM stream burning, priority-flood depression filling, flat resolution, D8 flow direction and accumulation (pysheds)."""
    from pysheds.sview import Raster, ViewFinder
    from pysheds.grid import Grid as PGrid

    burned, n_burn = burn_streams(dem, grid, river_lines) if river_lines else (dem, 0)
    if river_lines:
        log.info("Stream burning: %d cells lowered along OSM rivers (max %.1f m)", n_burn, float(np.max(dem - burned)))
    vf = ViewFinder(affine=grid.transform, shape=grid.shape, crs=_pyproj_crs(grid.crs), nodata=np.nan)
    r = Raster(burned.astype("float64"), viewfinder=vf)
    pg = PGrid.from_raster(r)
    pit = pg.fill_pits(r)
    filled = pg.fill_depressions(pit)                 # priority-flood (Barnes et al. 2014)
    flat = pg.resolve_flats(filled)
    fdir = pg.flowdir(flat)
    acc = pg.accumulation(fdir)
    log.info("DEM conditioned: filled %.0f cells (mean fill %.2f m), max accumulation %.0f cells",
             (filled > r + 1e-6).sum(), float(np.nanmean(np.where(filled > r, filled - r, np.nan))), float(acc.max()))
    return {"pgrid": pg, "dem": Raster(dem.astype("float64"), viewfinder=vf), "burned": r, "filled": filled,
            "flat": flat, "fdir": fdir, "acc": acc, "burned_cells": n_burn}


def _pyproj_crs(crs):
    import pyproj
    return pyproj.Proj(crs)


# ============================================================================================
# STEP 4 — reservoir volume
# ============================================================================================
def step4_reservoir_volume(dem: np.ndarray, grid: Grid, reservoir_utm, dam_line_utm, path_rc: np.ndarray,
                           sensor: dict, breach_fraction: float, shore_ring_m: float = 150.0) -> dict:
    """
    Volume stored below the pre-breach water surface inside the OSM reservoir polygon.

    The DEM is a surface model: over the reservoir it records the water surface, not the bed. The bed is
    therefore reconstructed from the DEM itself: depth grows with distance from the shore at the median
    slope of the DEM banks in a ring around the reservoir, capped at the maximum depth possible at the
    dam (pre-breach surface minus the DEM elevation at the downstream toe of the dam).
    """
    from rasterio.features import rasterize

    inside = rasterize([(reservoir_utm, 1)], out_shape=grid.shape, transform=grid.transform, dtype="uint8").astype(bool)
    if inside.sum() < 10:
        raise DataUnavailable("Reservoir polygon covers fewer than 10 DEM cells.")
    z_ws_dem = float(np.median(dem[ndimage.binary_erosion(inside, iterations=1)]))
    z_ws = float(sensor["level_before_m"])

    ring = rasterize([(reservoir_utm.buffer(shore_ring_m).difference(reservoir_utm), 1)], out_shape=grid.shape,
                     transform=grid.transform, dtype="uint8").astype(bool)
    gy, gx = np.gradient(dem, grid.cell_area ** 0.5)
    bank_slope = float(np.median(np.hypot(gx, gy)[ring]))

    # downstream toe: lowest DEM cell on the first 1 km of the flow path below the dam
    n_toe = max(2, int(1000 / grid.cell_area ** 0.5))
    z_toe = float(np.min(dem[path_rc[:n_toe, 0], path_rc[:n_toe, 1]]))
    h_max = z_ws - z_toe
    if h_max <= 0:
        raise DataUnavailable(f"Pre-breach level {z_ws:.1f} m is not above the dam toe {z_toe:.1f} m.")

    d_shore = ndimage.distance_transform_edt(inside) * grid.cell_area ** 0.5
    depth = np.minimum(h_max, bank_slope * d_shore) + np.maximum(0, z_ws - z_ws_dem)  # + any level above DEM surface
    depth[~inside] = 0
    area = inside.sum() * grid.cell_area
    volume = float(depth.sum() * grid.cell_area)
    released = volume * breach_fraction

    drop = sensor["level_before_m"] - sensor["level_now_m"]
    sensor_vol = drop * area
    disagreement = (sensor_vol - released) / released
    out = {"surface_area_m2": area, "z_ws_dem_m": z_ws_dem, "z_ws_sensor_m": z_ws, "z_toe_m": z_toe,
           "h_max_m": h_max, "bank_slope": bank_slope, "volume_m3": volume, "mean_depth_m": volume / area,
           "breach_fraction": breach_fraction, "released_m3": released,
           "sensor_drop_m": drop, "sensor_volume_m3": sensor_vol, "disagreement": disagreement}
    log.info("Reservoir: area %.3f km², DEM surface %.2f m, toe %.2f m → max depth %.1f m, bank slope %.3f",
             area / 1e6, z_ws_dem, z_toe, h_max, bank_slope)
    log.info("Volume (DEM-reconstructed bed): %.3f hm³; released (×%.2f) = %.3f hm³", volume / 1e6, breach_fraction, released / 1e6)
    log.info("Cross-check: sensor drop %.2f m × area = %.3f hm³ → disagreement %+.0f%% "
             "(the sensor sees only the first %.0f min of drawdown)", drop, sensor_vol / 1e6, 100 * disagreement,
             sensor.get("drop_minutes", float("nan")))
    return out


# ============================================================================================
# STEP 5 — flow path
# ============================================================================================
D8 = {64: (-1, 0), 128: (-1, 1), 1: (0, 1), 2: (1, 1), 4: (1, 0), 8: (1, -1), 16: (0, -1), 32: (-1, -1)}


def step5_trace_flow_path(cond: dict, grid: Grid, dam_line_utm, z_ws: float, max_km: float) -> dict:
    """Steepest-descent (D8) path from the outlet just below the dam, up to `max_km` or the grid edge."""
    from rasterio.features import rasterize

    near = rasterize([(dam_line_utm.buffer(300), 1)], out_shape=grid.shape, transform=grid.transform,
                     dtype="uint8").astype(bool)
    filled, acc, fdir = np.asarray(cond["filled"]), np.asarray(cond["acc"]), np.asarray(cond["fdir"])
    cand = near & (filled < z_ws - 1.0)                  # downstream side of the dam only
    if not cand.any():
        raise DataUnavailable("No DEM cell below the reservoir level within 300 m of the dam line.")
    r, c = np.unravel_index(np.argmax(np.where(cand, acc, -1)), acc.shape)
    path, dist, seen = [(r, c)], [0.0], set()
    while dist[-1] < max_km * 1000:
        d = int(fdir[r, c])
        if d not in D8 or (r, c) in seen:
            break
        seen.add((r, c))
        dr, dc = D8[d]
        r, c = r + dr, c + dc
        if not (0 <= r < grid.shape[0] and 0 <= c < grid.shape[1]) or np.isnan(filled[r, c]):
            break
        path.append((r, c))
        dist.append(dist[-1] + grid.cell_area ** 0.5 * (math.sqrt(2) if dr and dc else 1))
    rc = np.array(path)
    log.info("Flow path: %d cells, %.1f km, from %.1f m to %.1f m", len(rc), dist[-1] / 1000,
             filled[rc[0, 0], rc[0, 1]], filled[rc[-1, 0], rc[-1, 1]])
    if dist[-1] < 0.5 * max_km * 1000:
        log.warning("Flow path ended after %.1f km (grid edge?) — enlarge --bbox for the full %d km.", dist[-1] / 1000, max_km)
    return {"rc": rc, "dist_m": np.array(dist)}


def compute_hand(cond: dict, path: dict, grid: Grid) -> dict:
    """Height Above Nearest Drainage, with the main flow path as the only drainage line."""
    mask = np.zeros(grid.shape, bool)
    mask[path["rc"][:, 0], path["rc"][:, 1]] = True
    pg = cond["pgrid"]
    from pysheds.sview import Raster
    # pysheds returns the flat index of each cell's (topologically) nearest drainage cell
    idx = np.asarray(pg.compute_hand(cond["fdir"], cond["filled"], Raster(mask, viewfinder=cond["fdir"].viewfinder),
                                     return_index=True)).astype(np.int64)
    # HAND = raw DEM height of the cell − conditioned height of its drainage cell (raw heights keep real
    # floodplain depressions as storage; negative values from DEM noise are clipped to 0)
    raw = np.asarray(cond["dem"], float)
    filled = np.asarray(cond["filled"], float).ravel()
    hand = np.full(grid.shape, np.nan)
    ok = idx >= 0
    hand[ok] = np.maximum(0.0, raw[ok] - filled[idx[ok]])
    hand[path["rc"][:, 0], path["rc"][:, 1]] = 0.0      # the channel itself (the DSM may show canopy over it)
    pos = np.full(grid.shape[0] * grid.shape[1], -1, int)
    pos[np.ravel_multi_index((path["rc"][:, 0], path["rc"][:, 1]), grid.shape)] = np.arange(len(path["rc"]))
    valid = np.isfinite(hand) & (idx >= 0)
    path_pos = np.full(grid.shape, -1, int)
    path_pos[valid] = pos[idx[valid]]
    hand[path_pos < 0] = np.nan
    return {"hand": hand, "path_pos": path_pos}


# ============================================================================================
# STEP 6 — Manning wave travel
# ============================================================================================
def froehlich_peak(volume_m3: float, head_m: float) -> dict:
    qp = 0.607 * volume_m3 ** 0.295 * head_m ** 1.24
    tf = 63.2 * math.sqrt(volume_m3 / (G * head_m ** 2))
    return {"Qp_m3s": qp, "tf_s": tf}


def _reach_ids(path: dict, reach_m: float) -> np.ndarray:
    return (path["dist_m"] // reach_m).astype(int)


def step6_wave_travel(path: dict, hand: dict, dem: np.ndarray, n: np.ndarray, grid: Grid, Qp: float,
                      reach_m: float = 500.0, slope_window_m: float = 2000.0, h_max: float = 60.0,
                      z_path: np.ndarray | None = None) -> dict:
    """
    For each ~500 m reach: bed slope S from the DEM along the path, a HAND synthetic rating curve
    (cross-section area A(h), wetted perimeter P(h), hydraulic radius R = A/P, composite n(h)),
    normal depth for the peak discharge, Manning velocity, and cumulative travel time.
    """
    reach_of_pos = _reach_ids(path, reach_m)
    nreach = reach_of_pos.max() + 1
    cell = grid.cell_area ** 0.5
    sl = np.hypot(*np.gradient(dem, cell))
    pp = hand["path_pos"]
    valid = (pp >= 0) & np.isfinite(hand["hand"])
    cell_reach = np.full(grid.shape, -1, int)
    cell_reach[valid] = reach_of_pos[pp[valid]]
    if z_path is None:                                   # bed profile; the pipeline passes the burned+filled DEM
        z_path = dem[path["rc"][:, 0], path["rc"][:, 1]]
    hs = np.arange(0.05, h_max, 0.05)

    out = []
    for i in range(nreach):
        sel = cell_reach == i
        L = float(np.ptp(path["dist_m"][reach_of_pos == i]) + cell)
        hv, nv, sv = hand["hand"][sel], n[sel], sl[sel]
        # bed slope: least-squares fit of the raw DEM along the path; widen the window until it is downhill
        mid = path["dist_m"][reach_of_pos == i].mean()
        win, S = slope_window_m, 0.0
        while S <= 0 and win <= 4 * path["dist_m"][-1]:
            m = np.abs(path["dist_m"] - mid) <= win / 2
            if m.sum() >= 3:
                S = -np.polyfit(path["dist_m"][m], z_path[m], 1)[0]
            win *= 2
        if S <= 0:
            raise DataUnavailable(f"Reach {i}: no downhill bed slope can be fitted from the DEM.")
        # synthetic rating curve on a stage grid
        order = np.argsort(hv)
        hsrt, nsrt = hv[order], nv[order]
        wet = np.sqrt(1 + sv[order] ** 2) * grid.cell_area
        has_n = np.isfinite(nsrt)                       # cells without land cover do not enter the n average
        cs_h, cs_wet, cs_n, cs_cnt = np.cumsum(hsrt), np.cumsum(wet), np.cumsum(np.where(has_n, nsrt, 0)), np.cumsum(has_n)
        k = np.searchsorted(hsrt, hs, side="right")
        ok = k > 0
        A = np.where(ok, (k * hs - np.where(ok, cs_h[np.maximum(k - 1, 0)], 0)) * grid.cell_area / L, 0)
        P = np.where(ok, cs_wet[np.maximum(k - 1, 0)] / L, np.inf)
        cnt = cs_cnt[np.maximum(k - 1, 0)]
        nbar = np.where(ok & (cnt > 0), cs_n[np.maximum(k - 1, 0)] / np.maximum(cnt, 1), np.nan)
        R = np.where(ok, A / P, 0)
        Q = np.where(np.isfinite(nbar), A * R ** (2 / 3) * math.sqrt(S) / np.where(np.isfinite(nbar), nbar, 1), 0)
        above = np.nonzero(Q >= Qp)[0]            # composite n varies with stage, so Q(h) need not be monotone
        if above.size == 0:
            raise DataUnavailable(f"Reach {i}: peak discharge exceeds the rating curve up to {h_max} m stage.")
        j = int(above[0])
        h, Ai, Ri, ni = hs[j], A[j], R[j], nbar[j]
        v = (1 / ni) * Ri ** (2 / 3) * math.sqrt(S)                # Manning
        out.append({"reach": i, "L_m": L, "S": S, "n": ni, "h_normal_m": h, "A_m2": Ai, "R_m": Ri, "v_ms": v})
    t = 0.0
    for r in out:
        r["arrival_min"] = t / 60
        t += r["L_m"] / r["v_ms"]
        r["exit_min"] = t / 60
    log.info("Wave travel: %d reaches, v %.2f–%.2f m/s, front reaches path end at T+%.0f min",
             len(out), min(r["v_ms"] for r in out), max(r["v_ms"] for r in out), out[-1]["exit_min"])
    return {"reaches": out, "cell_reach": cell_reach}


# ============================================================================================
# STEP 7 — HAND level-pool inundation
# ============================================================================================
def release_volume(t_s: np.ndarray, V: float, Qp: float, tf: float) -> np.ndarray:
    """Cumulative outflow of a triangular hydrograph: rise to Qp at tf, linear recession, total volume V."""
    tb = max(2 * V / Qp, tf * 1.000001)
    q = np.where(t_s <= tf, Qp * t_s / tf, np.maximum(0, Qp * (tb - t_s) / (tb - tf)))
    out = np.zeros_like(t_s, dtype=float)
    out[1:] = np.cumsum(0.5 * (q[1:] + q[:-1]) * np.diff(t_s))
    return np.minimum(out, V)


def step7_inundation(hand: dict, travel: dict, grid: Grid, V: float, Qp: float, tf: float,
                     duration_min: int, timestep_min: int, exclude: np.ndarray, inner_dt_min: float = 1.0) -> dict:
    """
    At each time t the routed volume Vr(t) (released so far) is stored in the reaches the front has reached.
    The stage in reach i is k(t)·h_normal_i; k is solved by bisection so that the stored volume equals Vr(t)
    (k ≤ 1: stage never exceeds the peak normal depth). Volume that cannot be stored behind the front
    is reported as 'in transit'. Cells flood where HAND < stage.
    """
    hv = hand["hand"]
    reaches = travel["reaches"]
    cr = travel["cell_reach"]
    hN = np.array([r["h_normal_m"] for r in reaches])
    arr = np.array([r["arrival_min"] for r in reaches])
    cand = (cr >= 0) & np.isfinite(hv) & ~exclude & (hv < hN.max())
    rr, cc = np.nonzero(cand)
    ch, creach = hv[cand], cr[cand]
    a = grid.cell_area

    times = np.arange(0, duration_min + 1e-9, inner_dt_min)
    vr = release_volume(times * 60, V, Qp, tf)
    flood_time = np.full(ch.shape, np.nan)
    max_depth = np.zeros(ch.shape)
    out_steps, residuals = [], []
    for t, target in zip(times, vr):
        reached = arr <= t
        stage_unit = np.where(reached[creach], hN[creach], 0.0)

        def stored(k):
            return np.maximum(0, k * stage_unit - ch).sum() * a

        cap = stored(1.0)
        if target <= 0 or cap <= 0:
            k = 0.0
        elif cap <= target:
            k = 1.0
        else:
            lo, hi = 0.0, 1.0
            for _ in range(60):
                mid = 0.5 * (lo + hi)
                lo, hi = (mid, hi) if stored(mid) < target else (lo, mid)
            k = 0.5 * (lo + hi)
        depth = np.maximum(0, k * stage_unit - ch)
        s = depth.sum() * a
        transit = max(0.0, target - s) if k >= 1.0 else 0.0
        resid = abs(target - s - transit) / target if target > 0 else 0.0
        residuals.append(resid)
        wet = depth > 0
        newly = wet & np.isnan(flood_time)
        flood_time[newly] = t
        max_depth = np.maximum(max_depth, depth)
        if abs(t / timestep_min - round(t / timestep_min)) < 1e-9:
            out_steps.append({"minutes": int(round(t)), "wet_idx": np.nonzero(wet)[0], "k": k, "released_m3": target,
                              "stored_m3": s, "transit_m3": transit, "residual": resid})
    log.info("Inundation: %d output steps, max flooded %.2f km², max |volume residual| %.2e, "
             "max in-transit volume %.0f m³", len(out_steps), max(len(s["wet_idx"]) for s in out_steps) * a / 1e6,
             max(residuals), max(s["transit_m3"] for s in out_steps))
    return {"rows": rr, "cols": cc, "hand": ch, "flood_time": flood_time, "max_depth": max_depth,
            "steps": out_steps, "max_residual": float(max(residuals)), "times": times, "released": vr}


# ============================================================================================
# STEP 8 — validation against Sentinel-1 (Sept 2024 flood)
# ============================================================================================
def otsu_threshold(values: np.ndarray, bins: int = 256) -> float:
    v = values[np.isfinite(values)]
    hist, edges = np.histogram(v, bins=bins)
    p = hist / hist.sum()
    mids = 0.5 * (edges[1:] + edges[:-1])
    w0 = np.cumsum(p)
    m0 = np.cumsum(p * mids)
    mt = m0[-1]
    w1 = 1 - w0
    between = np.where((w0 > 0) & (w1 > 0), (mt * w0 - m0) ** 2 / (w0 * w1 + 1e-12), 0)
    return float(mids[np.argmax(between)])


def contingency(model: np.ndarray, obs: np.ndarray) -> dict:
    hits = int((model & obs).sum())
    misses = int((~model & obs).sum())
    fa = int((model & ~obs).sum())
    return {"hits": hits, "misses": misses, "false_alarms": fa,
            "hit_rate": hits / (hits + misses) if hits + misses else float("nan"),
            "false_alarm_ratio": fa / (hits + fa) if hits + fa else float("nan"),
            "csi": hits / (hits + misses + fa) if hits + misses + fa else float("nan")}


def step8_validate(hand: dict, grid: Grid, zone: np.ndarray, exclude: np.ndarray, aoi_wgs84, window=("2024-09-13", "2024-09-22")) -> dict:
    """
    Water mask from Sentinel-1 VV sigma0 (Otsu threshold on dB) for the Sept 2024 Central European flood,
    compared with the HAND inundation model at the equivalent stage. Never raises: if anything is missing,
    returns status 'not_run' with the reason, so the output says so explicitly.
    """
    from . import s1
    try:
        scenes = s1.search_scenes(aoi_wgs84, *window)
    except DataUnavailable as e:
        return {"status": "not_run", "reason": f"Sentinel-1 catalogue search failed: {e}"}
    if not scenes:
        return {"status": "not_run", "reason": f"No Sentinel-1 IW GRDH scene over the AOI between {window[0]} and {window[1]}."}
    try:
        best = None
        for day in sorted({sc["start"][:10] for sc in scenes}):
            vv, valid = s1.fetch_vv_sigma0(grid, day)
            db = 10 * np.log10(np.where(valid & (vv > 0), vv, np.nan))
            m = zone & ~exclude & np.isfinite(db)
            if m.sum() < 1000:
                continue
            thr = otsu_threshold(db[m])
            water = (db < thr) & m
            frac = water.sum() / m.sum()
            log.info("S1 %s: Otsu threshold %.2f dB, water fraction in zone %.1f%%", day, thr, 100 * frac)
            if best is None or frac > best["water_fraction"]:
                best = {"day": day, "threshold_db": thr, "water": water, "m": m, "water_fraction": float(frac)}
    except DataUnavailable as e:
        return {"status": "not_run", "reason": str(e),
                "scenes_found": [sc["name"] for sc in scenes]}
    if best is None:
        return {"status": "not_run", "reason": "Sentinel-1 scenes had no valid pixels in the comparison zone.",
                "scenes_found": [sc["name"] for sc in scenes]}

    # Equivalent stage: the uniform HAND stage whose modelled extent matches the observed water area
    hv = hand["hand"][best["m"]]
    n_obs = int(best["water"][best["m"]].sum())
    h_eq = float(np.sort(hv)[min(n_obs, hv.size) - 1]) if n_obs else 0.0
    model = np.zeros(grid.shape, bool)
    model[best["m"]] = hand["hand"][best["m"]] <= h_eq
    scores = contingency(model[best["m"]], best["water"][best["m"]])
    log.info("Validation vs S1 %s at equivalent HAND stage %.2f m: H=%.2f FAR=%.2f CSI=%.2f",
             best["day"], h_eq, scores["hit_rate"], scores["false_alarm_ratio"], scores["csi"])
    return {"status": "ok", "scene_day": best["day"], "threshold_db": best["threshold_db"],
            "equivalent_hand_stage_m": h_eq, "observed_water_km2": n_obs * grid.cell_area / 1e6,
            "zone_km2": float(best["m"].sum() * grid.cell_area / 1e6),
            "scenes_found": [sc["name"] for sc in scenes], **scores}
