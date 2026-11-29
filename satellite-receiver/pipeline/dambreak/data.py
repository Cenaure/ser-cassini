"""
Steps 0–2: obtain every real input dataset and put it on one metric grid (UTM 33N, 30 m).

  step0_resolve_dam         OSM dam line + reservoir polygon near the given coordinates
  step1_fetch_dem           Copernicus DEM GLO-30 (AWS open data), mosaic, reproject to UTM 33N
  step2_fetch_landcover     ESA WorldCover 2021 (default) or Corine Land Cover 2018 on the DEM grid
  step2b_fetch_population   GHSL GHS-POP 2020 (JRC) on the DEM grid, mass-preserving
  step2c_fetch_osm          OSM buildings, schools / hospitals / social facilities / shops, places
"""
from __future__ import annotations

import json
import logging
import math
import zipfile
from dataclasses import dataclass

import numpy as np
import rasterio
from affine import Affine
from pyproj import Transformer
from rasterio.warp import Resampling, reproject, transform_bounds
from shapely.geometry import LineString, Point, Polygon, MultiPolygon, box, shape
from shapely.ops import linemerge, polygonize, unary_union

from .fetch import DataUnavailable, fetch, fetch_first

log = logging.getLogger("dambreak.data")

UTM = "EPSG:32633"            # UTM zone 33N — all computation happens here
WGS84 = "EPSG:4326"
CELL = 30.0                   # metres, native GLO-30 spacing

OVERPASS = ["https://overpass-api.de/api/interpreter",
            "https://overpass.kumi.systems/api/interpreter",
            "https://overpass.private.coffee/api/interpreter"]


@dataclass
class Grid:
    transform: Affine
    shape: tuple[int, int]
    crs: str = UTM

    @property
    def cell_area(self) -> float:
        return abs(self.transform.a * self.transform.e)

    @property
    def bounds(self) -> tuple[float, float, float, float]:
        t, (h, w) = self.transform, self.shape
        return t.c, t.f + t.e * h, t.c + t.a * w, t.f

    def rowcol(self, x, y):
        inv = ~self.transform
        c, r = inv * (np.asarray(x, float), np.asarray(y, float))
        return np.floor(r).astype(int), np.floor(c).astype(int)

    def xy(self, r, c):
        x, y = self.transform * (np.asarray(c) + 0.5, np.asarray(r) + 0.5)
        return x, y


to_utm = Transformer.from_crs(WGS84, UTM, always_xy=True)
to_wgs = Transformer.from_crs(UTM, WGS84, always_xy=True)


# --------------------------------------------------------------------------------------------
# OSM helpers
# --------------------------------------------------------------------------------------------
def overpass(query: str, dataset: str) -> dict:
    p = fetch_first(OVERPASS, dataset=dataset, method="POST", data={"data": query}, suffix=".json", timeout=400)
    try:
        d = json.loads(p.read_text())
    except json.JSONDecodeError as e:
        p.unlink(missing_ok=True)
        raise DataUnavailable(f"{dataset}: Overpass returned non-JSON (server busy?): {e}") from e
    if d.get("remark", "").lower().startswith(("runtime error", "error")):
        p.unlink(missing_ok=True)
        raise DataUnavailable(f"{dataset}: Overpass error: {d['remark']}")
    return d


def _way_geom(el) -> LineString | Polygon | None:
    pts = [(g["lon"], g["lat"]) for g in el.get("geometry", []) if g]
    if len(pts) < 2:
        return None
    if len(pts) >= 4 and pts[0] == pts[-1]:
        return Polygon(pts)
    return LineString(pts)


def _relation_polys(el) -> Polygon | MultiPolygon | None:
    outer, inner = [], []
    for m in el.get("members", []):
        if m.get("type") != "way" or not m.get("geometry"):
            continue
        ls = LineString([(g["lon"], g["lat"]) for g in m["geometry"] if g])
        (inner if m.get("role") == "inner" else outer).append(ls)
    if not outer:
        return None
    polys = list(polygonize(linemerge(outer)))
    holes = list(polygonize(linemerge(inner))) if inner else []
    if not polys:
        return None
    g = unary_union(polys)
    if holes:
        g = g.difference(unary_union(holes))
    return g


def element_geometry(el):
    if el["type"] == "node":
        return Point(el["lon"], el["lat"])
    if el["type"] == "way":
        return _way_geom(el)
    if el["type"] == "relation":
        return _relation_polys(el)
    return None


def project(geom, tr=to_utm):
    from shapely.ops import transform as stransform
    return stransform(lambda x, y, z=None: tr.transform(x, y), geom)


# --------------------------------------------------------------------------------------------
# STEP 0 — dam and reservoir from OSM
# --------------------------------------------------------------------------------------------
def step0_resolve_dam(lat: float, lon: float, search_m: float = 8000, name_hint: str | None = None) -> dict:
    """Find the OSM dam nearest to (lat, lon) — preferring one whose name contains `name_hint` — and the
    reservoir polygon it impounds. The input coordinates are only a hint; the OSM geometry is what is used."""
    q = f"""[out:json][timeout:120];
    ( way(around:{search_m},{lat},{lon})[waterway=dam];
      way(around:{search_m},{lat},{lon})[man_made=dam]; );
    out tags geom;"""
    d = overpass(q, "OSM dam (Overpass)")
    here = Point(*to_utm.transform(lon, lat))
    dams = []
    for el in d["elements"]:
        g = element_geometry(el)
        if g is None:
            continue
        gu = project(g)
        dams.append((gu.distance(here), el, g, gu))
    if not dams:
        raise DataUnavailable(f"No OSM dam (waterway=dam / man_made=dam) within {search_m} m of {lat},{lon}")
    if name_hint:
        named = [t for t in dams if name_hint.lower() in " ".join(
            v for k, v in t[1].get("tags", {}).items() if k.startswith("name")).lower()]
        if named:
            dams = named
        else:
            log.warning("No OSM dam named like %r within %d m; using the nearest dam instead.", name_hint, search_m)
    dams.sort(key=lambda t: t[0])
    _, el, g, gu = dams[0]
    line_u = gu.exterior if isinstance(gu, Polygon) else gu

    dlon, dlat = to_wgs.transform(*line_u.interpolate(0.5, normalized=True).coords[0])
    q = f"""[out:json][timeout:120];
    ( way(around:1000,{dlat},{dlon})[natural=water][water=reservoir];
      relation(around:1000,{dlat},{dlon})[natural=water][water=reservoir];
      way(around:1000,{dlat},{dlon})[landuse=reservoir];
      relation(around:1000,{dlat},{dlon})[landuse=reservoir]; );
    out tags geom;"""
    r = overpass(q, "OSM reservoir (Overpass)")
    cands = []
    for e in r["elements"]:
        pg = element_geometry(e)
        if pg is None or pg.geom_type not in ("Polygon", "MultiPolygon"):
            continue
        pu = project(pg)
        if pu.distance(line_u) <= 150:              # the reservoir must touch (or nearly touch) the dam
            cands.append((pu.area, e, pu))
    if not cands:
        raise DataUnavailable("No OSM reservoir polygon touching the dam was found; cannot compute volume.")
    cands.sort(key=lambda t: -t[0])
    _, res_el, res_u = cands[0]

    c = to_wgs.transform(*line_u.interpolate(0.5, normalized=True).coords[0])
    info = {
        "dam_name": el.get("tags", {}).get("name") or el.get("tags", {}).get("name:en") or f"OSM way {el['id']}",
        "dam_osm": f"{el['type']}/{el['id']}",
        "lat": round(c[1], 6), "lon": round(c[0], 6),
        "dam_line_utm": line_u,
        "reservoir_osm": f"{res_el['type']}/{res_el['id']}",
        "reservoir_name": res_el.get("tags", {}).get("name"),
        "reservoir_utm": res_u,
        "distance_from_input_m": round(dams[0][0], 1),
    }
    log.info("Dam resolved from OSM: %s (%s) at %.6f, %.6f — %.0f m from the input coordinates; "
             "reservoir %s (%s), surface area %.3f km²", info["dam_name"], info["dam_osm"], info["lat"], info["lon"],
             info["distance_from_input_m"], info["reservoir_name"], info["reservoir_osm"], res_u.area / 1e6)
    return info


# --------------------------------------------------------------------------------------------
# STEP 1 — Copernicus DEM GLO-30
# --------------------------------------------------------------------------------------------
def utm_grid_for_bbox(bbox_wgs84: tuple[float, float, float, float], cell: float = CELL) -> Grid:
    minx, miny, maxx, maxy = transform_bounds(WGS84, UTM, *bbox_wgs84, densify_pts=21)
    minx, miny = math.floor(minx / cell) * cell, math.floor(miny / cell) * cell
    maxx, maxy = math.ceil(maxx / cell) * cell, math.ceil(maxy / cell) * cell
    w, h = int((maxx - minx) / cell), int((maxy - miny) / cell)
    return Grid(Affine(cell, 0, minx, 0, -cell, maxy), (h, w))


def cop_dem_tile_url(lat: int, lon: int) -> str:
    ns, ew = ("N" if lat >= 0 else "S"), ("E" if lon >= 0 else "W")
    name = f"Copernicus_DSM_COG_10_{ns}{abs(lat):02d}_00_{ew}{abs(lon):03d}_00_DEM"
    return f"https://copernicus-dem-30m.s3.amazonaws.com/{name}/{name}.tif"


def step1_fetch_dem(bbox_wgs84: tuple[float, float, float, float]) -> tuple[np.ndarray, Grid, list[str]]:
    """Download the GLO-30 tiles covering bbox and warp them onto a 30 m UTM 33N grid (bilinear)."""
    grid = utm_grid_for_bbox(bbox_wgs84)
    dem = np.full(grid.shape, np.nan, dtype="float32")
    urls = []
    for la in range(math.floor(bbox_wgs84[1]), math.floor(bbox_wgs84[3]) + 1):
        for lo in range(math.floor(bbox_wgs84[0]), math.floor(bbox_wgs84[2]) + 1):
            url = cop_dem_tile_url(la, lo)
            p = fetch(url, dataset=f"Copernicus DEM GLO-30 tile N{la}E{lo}", suffix=".tif")
            urls.append(url)
            part = np.full(grid.shape, np.nan, dtype="float32")
            with rasterio.open(p) as src:
                reproject(rasterio.band(src, 1), part, dst_transform=grid.transform, dst_crs=grid.crs,
                          dst_nodata=np.nan, resampling=Resampling.bilinear)
            dem = np.where(np.isnan(dem), part, dem)
    if np.isnan(dem).mean() > 0.001:
        raise DataUnavailable(f"DEM mosaic has {np.isnan(dem).mean():.1%} missing cells inside the bbox.")
    log.info("DEM grid %s x %s cells at %.0f m, elevation %.1f–%.1f m", *grid.shape, CELL, np.nanmin(dem), np.nanmax(dem))
    return dem, grid, urls


# --------------------------------------------------------------------------------------------
# STEP 2 — land cover (ESA WorldCover by default; Corine Land Cover optional)
# --------------------------------------------------------------------------------------------
CLC_CODES = [111, 112, 121, 122, 123, 124, 131, 132, 133, 141, 142, 211, 212, 213, 221, 222, 223, 231, 241, 242,
             243, 244, 311, 312, 313, 321, 322, 323, 324, 331, 332, 333, 334, 335, 411, 412, 421, 422, 423, 511,
             512, 521, 522, 523]                     # CLC nomenclature; GRID_CODE k ↔ CLC_CODES[k-1]
CLC_IMAGESERVER = "https://land.discomap.eea.europa.eu/arcgis/rest/services/Land/CLC_accounting_layer_2018/ImageServer"
WORLDCOVER = ("https://esa-worldcover.s3.eu-central-1.amazonaws.com/v200/2021/map/"
              "ESA_WorldCover_10m_2021_v200_{ns}{lat:02d}{ew}{lon:03d}_Map.tif")


def _clc_values_to_codes(arr: np.ndarray, nodata) -> np.ndarray:
    v = arr.astype("int32")
    valid = np.ones(v.shape, bool) if nodata is None else (v != nodata)
    vals = np.unique(v[valid])
    if vals.size == 0:
        raise DataUnavailable("Corine raster contains no valid cells in the area of interest.")
    out = np.zeros(v.shape, "int16")
    if vals.max() <= 48:          # GRID_CODE 1..44 (48 = no data)
        lut = np.zeros(256, "int16")
        lut[1:45] = CLC_CODES
        out[valid] = lut[np.clip(v[valid], 0, 255)]
    elif vals.min() >= 100:       # already 3-digit CLC codes
        out[valid] = v[valid]
    else:
        raise DataUnavailable(f"Corine raster values not recognised as CLC classes: {vals[:20]}")
    out[~np.isin(out, CLC_CODES)] = 0
    return out


def _check_coverage(lc: np.ndarray, name: str):
    cov = (lc >= 0).mean()
    if cov < 0.95:
        raise DataUnavailable(f"{name} covers only {cov:.0%} of the analysis grid.")


def step2_fetch_landcover(grid: Grid, source: str = "worldcover", clc_file: str | None = None) -> tuple[np.ndarray, str]:
    """Land-cover class index (see landcover.CLASSES) for every DEM cell, and a description of the source."""
    from .landcover import CLC_TO_CLASS, WORLDCOVER_TO_CLASS, codes_to_class_index

    if clc_file or source == "clc":
        return _landcover_clc(grid, clc_file, CLC_TO_CLASS, codes_to_class_index)

    # ESA WorldCover 2021 v200, 10 m, 3°×3° tiles named by their south-west corner; class codes → mode to 30 m
    w, s, e, n = transform_bounds(grid.crs, WGS84, *grid.bounds, densify_pts=21)
    codes = np.zeros(grid.shape, "uint8")
    urls = []
    for la in range(int(math.floor(s / 3) * 3), int(math.floor(n / 3) * 3) + 1, 3):
        for lo in range(int(math.floor(w / 3) * 3), int(math.floor(e / 3) * 3) + 1, 3):
            url = WORLDCOVER.format(ns="N" if la >= 0 else "S", lat=abs(la), ew="E" if lo >= 0 else "W", lon=abs(lo))
            p = fetch(url, dataset=f"ESA WorldCover 2021 v200 tile {la}/{lo}", suffix=".tif", timeout=900)
            urls.append(url)
            part = np.zeros(grid.shape, "uint8")
            with rasterio.open(p) as src:
                reproject(rasterio.band(src, 1), part, dst_transform=grid.transform, dst_crs=grid.crs,
                          resampling=Resampling.mode, src_nodata=0, dst_nodata=0)
            codes = np.where(codes == 0, part, codes)
    lc = codes_to_class_index(codes, WORLDCOVER_TO_CLASS)
    _check_coverage(lc, "ESA WorldCover")
    vals, cnt = np.unique(codes[codes > 0], return_counts=True)
    log.info("WorldCover on grid: %s", {int(v): f"{100 * c / cnt.sum():.0f}%" for v, c in zip(vals, cnt)})
    return lc, "ESA WorldCover 2021 v200 (10 m, mode-resampled to 30 m): " + ", ".join(urls)


def _landcover_clc(grid: Grid, clc_file, table, to_index) -> tuple[np.ndarray, str]:
    if clc_file:
        src_path, source = clc_file, f"Corine Land Cover 2018, local file {clc_file} (official CLMS raster)"
    else:
        minx, miny, maxx, maxy = transform_bounds(grid.crs, "EPSG:3035", *grid.bounds, densify_pts=21)
        w, h = int(math.ceil((maxx - minx) / 100)), int(math.ceil((maxy - miny) / 100))
        params = {"bbox": f"{minx},{miny},{maxx},{maxy}", "bboxSR": 3035, "imageSR": 3035, "size": f"{w},{h}",
                  "format": "tiff", "interpolation": "RSP_NearestNeighbor", "f": "image"}
        p = fetch(CLC_IMAGESERVER + "/exportImage", params=params, dataset="Corine Land Cover 2018 (EEA ImageServer)",
                  suffix=".tif", timeout=180)
        src_path, source = str(p), "Corine Land Cover 2018, " + CLC_IMAGESERVER
    try:
        with rasterio.open(src_path) as src:
            nodata = src.nodata
            if src.crs is None:      # ArcGIS sometimes omits georeferencing in tiff exports
                raise DataUnavailable("Corine export has no CRS; refusing to guess its georeferencing.")
            dst = np.zeros(grid.shape, "float32")
            reproject(rasterio.band(src, 1), dst, dst_transform=grid.transform, dst_crs=grid.crs,
                      resampling=Resampling.nearest, dst_nodata=nodata if nodata is not None else 0)
    except rasterio.errors.RasterioIOError as e:
        raise DataUnavailable(f"Corine raster could not be read ({src_path}): {e}") from e
    lc = to_index(_clc_values_to_codes(dst, nodata), table)
    _check_coverage(lc, "Corine Land Cover")
    return lc, source


# --------------------------------------------------------------------------------------------
# STEP 2b — GHSL population
# --------------------------------------------------------------------------------------------
GHSL_TILES = ("https://jeodpp.jrc.ec.europa.eu/ftp/jrc-opendata/GHSL/GHS_POP_GLOBE_R2023A/"
              "GHS_POP_E2020_GLOBE_R2023A_54009_100/V1-0/tiles/GHS_POP_E2020_GLOBE_R2023A_54009_100_V1_0_R{r}_C{c}.zip")
# GHSL 54009 tiling: 1000 km tiles from the Mollweide grid origin (GHSL data package documentation).
GHSL_X0, GHSL_Y0, GHSL_TILE = -18041000.0, 9000000.0, 1_000_000.0


def step2b_fetch_population(grid: Grid) -> tuple[np.ndarray, list[str], float]:
    """Residents per DEM cell from GHS-POP 2020 (100 m, Mollweide), resampled as a density so totals are kept."""
    minx, miny, maxx, maxy = transform_bounds(grid.crs, "ESRI:54009", *grid.bounds, densify_pts=21)
    cols = range(int((minx - GHSL_X0) // GHSL_TILE) + 1, int((maxx - GHSL_X0) // GHSL_TILE) + 2)
    rows = range(int((GHSL_Y0 - maxy) // GHSL_TILE) + 1, int((GHSL_Y0 - miny) // GHSL_TILE) + 2)
    density = np.zeros(grid.shape, "float64")
    urls, src_total = [], 0.0
    for r in rows:
        for c in cols:
            url = GHSL_TILES.format(r=r, c=c)
            p = fetch(url, dataset=f"GHSL GHS-POP E2020 100 m tile R{r} C{c}", suffix=".zip", timeout=900)
            urls.append(url)
            with zipfile.ZipFile(p) as z:
                tif = next((n for n in z.namelist() if n.endswith(".tif")), None)
            if tif is None:
                raise DataUnavailable(f"GHSL tile {url} contains no GeoTIFF.")
            with rasterio.open(f"zip://{p}!{tif}") as src:
                tb = src.bounds
                if tb.right < minx or tb.left > maxx or tb.top < miny or tb.bottom > maxy:
                    raise DataUnavailable(f"GHSL tile R{r} C{c} does not overlap the AOI (tile grid assumption wrong).")
                win = rasterio.windows.from_bounds(minx, miny, maxx, maxy, src.transform).round_offsets().round_lengths()
                pop = src.read(1, window=win, boundless=True, fill_value=0).astype("float64")
                pop[pop < 0] = 0
                src_total += pop.sum()
                wt = src.window_transform(win)
                dens = pop / abs(wt.a * wt.e)                       # persons per m² (equal-area projection)
                part = np.zeros(grid.shape, "float64")
                reproject(dens, part, src_transform=wt, src_crs=src.crs, dst_transform=grid.transform,
                          dst_crs=grid.crs, resampling=Resampling.average, src_nodata=None, dst_nodata=0)
                density += part
    pop_grid = density * grid.cell_area
    ratio = pop_grid.sum() / src_total if src_total else float("nan")
    log.info("GHSL population on grid: %.0f persons (source window %.0f, ratio %.3f — the source window is the "
             "bbox of the reprojected grid, so a ratio slightly below 1 is expected)", pop_grid.sum(), src_total, ratio)
    return pop_grid.astype("float32"), urls, ratio


# --------------------------------------------------------------------------------------------
# STEP 2c — OSM buildings, facilities, places
# --------------------------------------------------------------------------------------------
def _tiles(bbox, step=0.1):
    minx, miny, maxx, maxy = bbox
    y = miny
    while y < maxy:
        x = minx
        while x < maxx:
            yield (round(x, 5), round(y, 5), round(min(x + step, maxx), 5), round(min(y + step, maxy), 5))
            x += step
        y += step


def step2c_fetch_osm(bbox_wgs84) -> dict:
    """Buildings (with footprints), POIs (school / hospital / care home / shop) and places, all projected to UTM."""
    import geopandas as gpd

    buildings, pois, places = {}, {}, {}
    for (w, s, e, n) in _tiles(bbox_wgs84):
        bb = f"{s},{w},{n},{e}"
        d = overpass(f"""[out:json][timeout:300][maxsize:1073741824];
            ( way[building]({bb}); relation[building]({bb}); );
            out tags geom;""", f"OSM buildings {bb}")
        for el in d["elements"]:
            buildings[f"{el['type']}/{el['id']}"] = el
        d = overpass(f"""[out:json][timeout:300];
            ( nwr[amenity~"^(school|hospital|social_facility|nursing_home)$"]({bb}); nwr[shop]({bb}); );
            out tags geom;""", f"OSM facilities {bb}")
        for el in d["elements"]:
            pois[f"{el['type']}/{el['id']}"] = el
    d = overpass(f"""[out:json][timeout:120];
        node[place~"^(city|town|village)$"]({bbox_wgs84[1]},{bbox_wgs84[0]},{bbox_wgs84[3]},{bbox_wgs84[2]});
        out tags;""", "OSM places")
    for el in d["elements"]:
        places[f"node/{el['id']}"] = el

    def frame(items, kind_fn=None):
        rows = []
        for oid, el in items.items():
            g = element_geometry(el)
            if g is None or g.is_empty:
                continue
            if el["type"] != "node" and g.geom_type == "LineString":
                continue
            rows.append({"id": oid, "tags": el.get("tags", {}), "geometry": project(g)})
        return gpd.GeoDataFrame(rows, geometry="geometry", crs=UTM) if rows else gpd.GeoDataFrame(
            {"id": [], "tags": []}, geometry=[], crs=UTM)

    b = frame(buildings)
    b = b[b.geometry.geom_type.isin(["Polygon", "MultiPolygon"])].reset_index(drop=True)
    p = frame(pois)
    p["kind"] = [poi_kind(t) for t in p["tags"]]
    p = p[p["kind"].notna()].reset_index(drop=True)
    pl = frame(places)
    pl["name"] = [t.get("name") for t in pl["tags"]]
    pl["osm_population"] = [t.get("population") for t in pl["tags"]]
    pl = pl[pl["name"].notna()].reset_index(drop=True)
    if len(b) == 0:
        raise DataUnavailable("Overpass returned no buildings for the area of interest.")
    log.info("OSM: %d buildings, %d facilities (%s), %d places", len(b), len(p),
             p["kind"].value_counts().to_dict(), len(pl))
    return {"buildings": b, "pois": p, "places": pl}


def poi_kind(tags: dict) -> str | None:
    a = tags.get("amenity")
    if a == "hospital":
        return "hospital"
    if a in ("social_facility", "nursing_home"):
        return "care_home"
    if a == "school":
        return "school"
    if "shop" in tags:
        return "shop"
    return None


# --------------------------------------------------------------------------------------------
# STEP 2d — OSM river centrelines (used to burn the channel into the DEM in step 3)
# --------------------------------------------------------------------------------------------
def step2d_fetch_waterways(bbox_wgs84) -> list:
    """Rivers and canals as UTM lines, merged in their OSM drawing direction (= flow direction by OSM convention)."""
    s_, w_, n_, e_ = bbox_wgs84[1], bbox_wgs84[0], bbox_wgs84[3], bbox_wgs84[2]
    d = overpass(f"""[out:json][timeout:180];
        way[waterway~"^(river|canal)$"]({s_},{w_},{n_},{e_});
        out tags geom;""", "OSM rivers (Overpass)")
    lines = [project(g) for el in d["elements"] if (g := _way_geom(el)) is not None and g.geom_type == "LineString"]
    if not lines:
        raise DataUnavailable("No OSM rivers found in the DEM area; cannot correct the DEM for canopy over channels.")
    merged = linemerge(lines, directed=True)
    out = list(merged.geoms) if merged.geom_type == "MultiLineString" else [merged]
    log.info("OSM rivers: %d ways merged into %d directed lines, %.0f km", len(lines), len(out), sum(l.length for l in out) / 1000)
    return out
