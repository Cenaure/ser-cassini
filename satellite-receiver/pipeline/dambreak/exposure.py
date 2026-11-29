"""
Steps 9–10: exposure (population, buildings, facilities, settlements) and the dispatch ranking.
"""
from __future__ import annotations

import logging

import numpy as np
from scipy import ndimage
from scipy.spatial import cKDTree

from .data import Grid, to_wgs

log = logging.getLogger("dambreak.exposure")

RESIDENTIAL = {"house", "residential", "apartments", "detached", "semidetached_house", "terrace", "bungalow",
               "dormitory", "farm", "cabin"}
KIND_PRIORITY = ["hospital", "care_home", "school", "shop"]
BUILDING_TAG_KIND = {"hospital": "hospital", "school": "school", "kindergarten": "school", "retail": "shop",
                     "supermarket": "shop", "kiosk": "shop"}


def dense_rasters(grid: Grid, inund: dict) -> tuple[np.ndarray, np.ndarray]:
    ft = np.full(grid.shape, np.nan)
    md = np.zeros(grid.shape)
    ft[inund["rows"], inund["cols"]] = inund["flood_time"]
    md[inund["rows"], inund["cols"]] = inund["max_depth"]
    return ft, md


def classify_buildings(osm: dict) -> np.ndarray:
    """Kind per building: facility tag on the building, a facility POI inside it, or the facility area it sits in."""
    import geopandas as gpd

    b, p = osm["buildings"], osm["pois"]
    kind = np.array([BUILDING_TAG_KIND.get(t.get("building")) or
                     ("home" if t.get("building") in RESIDENTIAL else "other") for t in b["tags"]], dtype=object)
    from .data import poi_kind
    own = np.array([poi_kind(t) for t in b["tags"]], dtype=object)
    kind = np.where(own != None, own, kind)  # noqa: E711
    if len(p):
        pts = gpd.GeoDataFrame({"pk": p["kind"].values}, geometry=p.geometry.representative_point(), crs=p.crs)
        areas = p[p.geometry.geom_type.isin(["Polygon", "MultiPolygon"])][["kind", "geometry"]]
        cent = gpd.GeoDataFrame({"bi": np.arange(len(b))}, geometry=b.geometry.representative_point(), crs=b.crs)
        j1 = gpd.sjoin(pts, b[["geometry"]], predicate="within", how="inner")            # POI inside building
        j2 = gpd.sjoin(cent, areas, predicate="within", how="inner")                     # building inside campus
        cand = [(int(i), k) for i, k in zip(j1["index_right"], j1["pk"])] + [(int(i), k) for i, k in zip(j2["bi"], j2["kind"])]
        for i, k in cand:
            cur = kind[i]
            if cur not in KIND_PRIORITY or KIND_PRIORITY.index(k) < KIND_PRIORITY.index(cur):
                kind[i] = k
    return kind


def step9_exposure(grid: Grid, inund: dict, pop: np.ndarray, osm: dict, travel: dict) -> dict:
    ft, md = dense_rasters(grid, inund)
    cell = grid.cell_area ** 0.5

    # Population at risk per output timestep
    pop_steps = []
    for s in inund["steps"]:
        w = s["wet_idx"]
        pop_steps.append(float(pop[inund["rows"][w], inund["cols"][w]].sum()))

    # Buildings: sample every footprint vertex + representative point; flood time = earliest, depth = max
    b = osm["buildings"]
    kinds = classify_buildings(osm)
    bid, xs, ys = [], [], []
    for i, g in enumerate(b.geometry):
        polys = g.geoms if g.geom_type == "MultiPolygon" else [g]
        for pg in polys:
            cx, cy = pg.exterior.coords.xy
            xs.extend(cx), ys.extend(cy), bid.extend([i] * len(cx))
        rp = g.representative_point()
        xs.append(rp.x), ys.append(rp.y), bid.append(i)
    bid = np.array(bid)
    r, c = grid.rowcol(np.array(xs), np.array(ys))
    inside = (r >= 0) & (r < grid.shape[0]) & (c >= 0) & (c < grid.shape[1])
    tb = np.full(len(b), np.inf)
    db = np.zeros(len(b))
    np.minimum.at(tb, bid[inside], np.nan_to_num(ft[r[inside], c[inside]], nan=np.inf))
    np.maximum.at(db, bid[inside], md[r[inside], c[inside]])
    flooded = np.isfinite(tb)
    rp = b.geometry.representative_point()
    lon, lat = to_wgs.transform(rp.x.values, rp.y.values)
    buildings = [{"id": b["id"].iat[i], "flood_time_min": round(float(tb[i]), 1), "max_depth_m": round(float(db[i]), 2),
                  "kind": kinds[i], "lat": round(float(lat[i]), 6), "lon": round(float(lon[i]), 6)}
                 for i in np.nonzero(flooded)[0]]

    # Facilities that flood (POIs as points; each counted once even if also a building)
    p = osm["pois"]
    if len(p):
        prp = p.geometry.representative_point()
        pr, pc = grid.rowcol(prp.x.values, prp.y.values)
        ok = (pr >= 0) & (pr < grid.shape[0]) & (pc >= 0) & (pc < grid.shape[1])
        pft = np.full(len(p), np.nan)
        pft[ok] = ft[pr[ok], pc[ok]]
    else:
        pft = np.array([])

    # Settlements: every flooded cell belongs to its nearest OSM place (city / town / village)
    pl = osm["places"]
    tree = cKDTree(np.c_[pl.geometry.x.values, pl.geometry.y.values])
    wet = np.isfinite(ft)
    wr, wc = np.nonzero(wet)
    wx, wy = grid.xy(wr, wc)
    _, owner = tree.query(np.c_[wx, wy])
    _, b_owner = tree.query(np.c_[rp.x.values, rp.y.values])
    if len(p):
        _, p_owner = tree.query(np.c_[prp.x.values, prp.y.values])
    v_of = travel.get("cell_velocity")
    settlements = []
    for k in range(len(pl)):
        cells = owner == k
        bsel = flooded & (b_owner == k)
        par = float(pop[wr[cells], wc[cells]].sum())
        if par < 1 and not bsel.any():
            continue
        if bsel.any():
            arrival, depth = float(tb[bsel].min()), float(db[bsel].max())
        else:
            popd = cells & (pop[wr, wc] > 0)
            arrival = float(np.nanmin(ft[wr[popd], wc[popd]]))
            depth = float(np.percentile(md[wr[popd], wc[popd]], 95))
        fac = {"hospital": 0, "school": 0, "care_home": 0, "shop": 0}
        if len(p):
            for kd, t in zip(p["kind"][p_owner == k], pft[p_owner == k]):
                if np.isfinite(t):
                    fac[kd] += 1
        vmax = float(np.nanmax(v_of[wr[cells], wc[cells]])) if v_of is not None and cells.any() else float("nan")
        lon_s, lat_s = to_wgs.transform(pl.geometry.x.iat[k], pl.geometry.y.iat[k])
        settlements.append({
            "name": pl["name"].iat[k], "lat": round(lat_s, 6), "lon": round(lon_s, 6),
            "population": int(round(par)), "arrival_minutes": int(round(arrival)), "max_depth_m": round(depth, 2),
            "hospitals": fac["hospital"], "schools": fac["school"], "care_homes": fac["care_home"],
            "shops": fac["shop"], "buildings_flooded": int(bsel.sum()), "max_velocity_ms": round(vmax, 2),
            "_k": k})
    settlements.sort(key=lambda s: s["arrival_minutes"])
    log.info("Exposure: %d flooded buildings, %d settlements affected, peak population at risk %.0f",
             len(buildings), len(settlements), max(pop_steps) if pop_steps else 0)
    return {"buildings": buildings, "settlements": settlements, "pop_steps": pop_steps,
            "ft": ft, "md": md, "owner_cells": (wr, wc, owner)}


DISPATCH_FORMULA = ("priority = (population_at_risk + W_FAC × (hospitals + care_homes + schools)) "
                    "/ (arrival_minutes + T0_MIN)")


def hazard_rating(depth: float, velocity: float) -> float:
    """Defra/EA FD2320 flood hazard rating HR = d·(v + 0.5) + DF, DF = 0.5 for d ≤ 0.25 m else 1.0."""
    return depth * (velocity + 0.5) + (0.5 if depth <= 0.25 else 1.0)


def step10_dispatch(grid: Grid, exposure: dict, w_fac: float, t0_min: float, staging_buffer_m: float) -> dict:
    """Rank settlements by the stated formula; derive team types and staging points from the data."""
    ft = exposure["ft"]
    ever = np.isfinite(ft)
    near_flood = ndimage.binary_dilation(ever, iterations=max(1, int(round(staging_buffer_m / grid.cell_area ** 0.5))))
    _, (ir, ic) = ndimage.distance_transform_edt(near_flood, return_indices=True)

    ranked = []
    for s in exposure["settlements"]:
        vuln = s["hospitals"] + s["care_homes"] + s["schools"]
        s["priority"] = (s["population"] + w_fac * vuln) / (s["arrival_minutes"] + t0_min)
        ranked.append(s)
    ranked.sort(key=lambda s: -s["priority"])

    tasks = []
    for s in ranked:
        x, y = grid.xy(*grid.rowcol(*_utm(s["lon"], s["lat"])))
        r, c = grid.rowcol(x, y)
        r, c = int(np.clip(r, 0, grid.shape[0] - 1)), int(np.clip(c, 0, grid.shape[1] - 1))
        sx, sy = grid.xy(ir[r, c], ic[r, c])
        slon, slat = to_wgs.transform(sx, sy)
        hr = hazard_rating(s["max_depth_m"], s["max_velocity_ms"] if np.isfinite(s["max_velocity_ms"]) else 0.0)
        teams = ["evacuation"]
        if s["hospitals"] + s["care_homes"] > 0:
            teams.append("medical")
        if hr > 2.0:
            teams.append("rescue")
        base = (f"{s['population']:,} residents in the flood zone, {s['buildings_flooded']} buildings; water arrives "
                f"T+{s['arrival_minutes']} min, up to {s['max_depth_m']:.1f} m deep (hazard rating {hr:.1f}).")
        why = {"evacuation": base,
               "medical": f"{s['hospitals']} hospital(s) and {s['care_homes']} care home(s) flood: move non-ambulatory people first. " + base,
               "rescue": f"Hazard rating {hr:.1f} > 2.0 (FD2320 'danger for all'): boats needed, do not wade. " + base}
        for t in teams:
            tasks.append({"rank": len(tasks) + 1, "settlement": s["name"], "team": t, "reason": why[t],
                          "act_before_minutes": s["arrival_minutes"], "staging_lat": round(slat, 6),
                          "staging_lon": round(slon, 6), "priority_score": round(s["priority"], 3)})
    return {"dispatch": tasks, "formula": DISPATCH_FORMULA.replace("W_FAC", f"{w_fac:g}").replace("T0_MIN", f"{t0_min:g}"),
            "formula_terms": {"W_FAC": w_fac, "T0_MIN": t0_min}}


def _utm(lon, lat):
    from .data import to_utm
    return to_utm.transform(lon, lat)
