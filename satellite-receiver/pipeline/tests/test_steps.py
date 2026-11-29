"""
Offline unit tests on SYNTHETIC terrain. They check the algorithms only; they never write out/ and their
numbers never reach event.json.   Run:  .venv/bin/python -m pytest -q tests
"""
import sys
from pathlib import Path

import numpy as np
import pytest
from affine import Affine

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from dambreak import hydro  # noqa: E402
from dambreak.data import Grid  # noqa: E402


def synthetic_valley(nx=240, ny=120, cell=30.0, slope=0.003, side=0.04, floodplain=8):
    """Valley running west→east, floor sloping down `slope`, flat floodplain ±`floodplain` cells, V-shaped sides."""
    x = np.arange(nx) * cell
    y = np.abs(np.arange(ny) - ny // 2)
    dist_side = np.maximum(0, y - floodplain) * cell
    rng = np.random.default_rng(0)
    dem = 300 - slope * x[None, :] + side * dist_side[:, None] + rng.normal(0, 0.05, (ny, nx))
    grid = Grid(Affine(cell, 0, 500000, 0, -cell, 5600000), (ny, nx))
    return dem.astype("float32"), grid


def test_mock_and_detect():
    s = hydro.mock_sensor_series(290.0, drop_m=2.4, drop_minutes=8)
    d = hydro.detect_breach(s)
    assert len(s["readings"]) == 30
    assert abs(d["level_before_m"] - 290.0) < 0.02
    assert 7 <= d["drop_minutes"] <= 9
    assert d["rate_m_per_min"] < 0


def test_otsu_and_contingency():
    rng = np.random.default_rng(1)
    v = np.r_[rng.normal(-20, 1.5, 3000), rng.normal(-8, 1.5, 7000)]
    t = hydro.otsu_threshold(v)
    assert -17 < t < -11
    m = np.array([1, 1, 0, 0, 1], bool)
    o = np.array([1, 0, 1, 0, 1], bool)
    c = hydro.contingency(m, o)
    assert (c["hits"], c["misses"], c["false_alarms"]) == (2, 1, 1)
    assert c["csi"] == pytest.approx(0.5)


def test_froehlich_and_release_volume():
    p = hydro.froehlich_peak(5e6, 30)
    assert p["Qp_m3s"] == pytest.approx(0.607 * 5e6 ** 0.295 * 30 ** 1.24)
    t = np.arange(0, 6 * 3600, 10.0)
    v = hydro.release_volume(t, 5e6, p["Qp_m3s"], p["tf_s"])
    assert np.all(np.diff(v) >= 0) and v[-1] == pytest.approx(5e6, rel=1e-3)


def test_manning_n_ranges():
    from dambreak.landcover import CLC_TO_CLASS, WORLDCOVER_TO_CLASS, codes_to_class_index
    clc = codes_to_class_index(np.array([[111, 211], [311, 511]]), CLC_TO_CLASS)
    lo, mid, hi = (hydro.manning_n(clc, w) for w in ("min", "mid", "max"))
    assert np.all(lo < mid) and np.all(mid < hi)
    assert mid[1, 1] == pytest.approx(0.0375)


def test_hydraulic_chain_on_synthetic_valley():
    dem, grid = synthetic_valley()
    cond = hydro.step3_condition_dem(dem, grid)
    # start the path at the west end of the valley axis
    from shapely.geometry import LineString
    x0, y0 = grid.xy(60, 2)
    dam = LineString([(x0, y0 - 200), (x0, y0 + 200)])
    path = hydro.step5_trace_flow_path(cond, grid, dam, z_ws=1e9, max_km=10)
    assert path["dist_m"][-1] > 5000
    assert np.all(np.diff(np.asarray(cond["filled"])[path["rc"][:, 0], path["rc"][:, 1]]) <= 1e-3)  # downhill

    hand = hydro.compute_hand(cond, path, grid)
    h = hand["hand"]
    assert np.nanmin(h) == pytest.approx(0, abs=1e-6)
    n = np.full(grid.shape, 0.04)
    peak = hydro.froehlich_peak(2e6, 20)
    travel = hydro.step6_wave_travel(path, hand, dem, n, grid, peak["Qp_m3s"], reach_m=500)
    arr = [r["arrival_min"] for r in travel["reaches"]]
    assert np.all(np.diff(arr) > 0)
    for r in travel["reaches"]:   # Manning consistency
        assert r["v_ms"] == pytest.approx((1 / r["n"]) * r["R_m"] ** (2 / 3) * r["S"] ** 0.5)

    exclude = np.zeros(grid.shape, bool)
    inund = hydro.step7_inundation(hand, travel, grid, 2e6, peak["Qp_m3s"], peak["tf_s"], 120, 10, exclude)
    assert inund["max_residual"] < 1e-6                     # volume conservation
    for st in inund["steps"]:
        assert st["released_m3"] == pytest.approx(st["stored_m3"] + st["transit_m3"], rel=1e-6, abs=1.0)
    ft = inund["flood_time"]
    flooded = np.isfinite(ft)
    assert flooded.any()
    # cells nearer the drainage (lower HAND) in the same reach flood no later than higher cells
    assert np.nanmean(ft[inund["hand"] < 0.5]) <= np.nanmean(ft[(inund["hand"] > 1.0) & flooded])


def test_burn_streams_removes_obstruction():
    dem, grid = synthetic_valley()
    r0 = grid.shape[0] // 2
    dem[r0 - 2:r0 + 3, 100:104] += 25          # "canopy / bridge" across the channel
    from shapely.geometry import LineString
    xa, ya = grid.xy(r0, 0)
    xb, yb = grid.xy(r0, grid.shape[1] - 1)
    burned, n = hydro.burn_streams(dem, grid, [LineString([(xa, ya), (xb, yb)])])
    assert n > 0
    prof = burned[r0, :]
    assert np.all(np.diff(prof) <= 1e-6)        # channel never rises downstream
    assert prof[102] <= dem[r0, 99] < dem[r0, 102]   # obstruction removed, using upstream DEM values only


def test_worldcover_classes():
    from dambreak.landcover import WORLDCOVER_TO_CLASS, codes_to_class_index
    wc = codes_to_class_index(np.array([10, 50, 80, 0]), WORLDCOVER_TO_CLASS)
    n = hydro.manning_n(wc)
    assert np.isfinite(n[:3]).all() and np.isnan(n[3])       # no land cover → no invented n
