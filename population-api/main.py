import rasterio
import numpy as np
import folium
import requests
import shutil
import zipfile

from pathlib import Path
from math import floor, ceil
from contextlib import ExitStack
from tempfile import TemporaryDirectory
from threading import Lock

from fastapi import FastAPI, HTTPException
from fastapi.responses import HTMLResponse
from pydantic import BaseModel, Field

from rasterio.merge import merge
from rasterio.warp import transform_bounds, transform

app = FastAPI(title="ReliefGrid API")


# ==================================================
# 1. CONFIGURATION
# ==================================================

DATA_DIR = Path(__file__).resolve().parent / "data" / "ghsl"
DATA_DIR.mkdir(parents=True, exist_ok=True)

DATASET = "GHS_POP_E2025_GLOBE_R2023A_54009_100"
VERSION = "V1_0"

BASE_URL = (
    "https://jeodpp.jrc.ec.europa.eu/ftp/"
    "jrc-opendata/GHSL/GHS_POP_GLOBE_R2023A/"
    f"{DATASET}/V1-0/tiles"
)

GHSL_CRS = "ESRI:54009"
WGS84 = "EPSG:4326"

PIXEL_SIZE = 100
TILE_SIZE = 1_000_000

ORIGIN_X = -18_041_000
ORIGIN_Y = 9_000_000

NODATA = -200

MAX_CELLS = 10_000

# Compact cell list (/api/population/cells) has no polygons, so it allows more
MAX_COMPACT_CELLS = 1_000_000
MAX_PIXELS = 10_000_000

# One lock per tile: a download blocks only requests that need the same tile
TILE_LOCKS: dict[tuple[int, int], Lock] = {}
TILE_LOCKS_GUARD = Lock()


# ==================================================
# 2. REQUEST MODELS
# ==================================================


class BoundingBox(BaseModel):
    west: float = Field(ge=-180, le=180)
    south: float = Field(ge=-90, le=90)
    east: float = Field(ge=-180, le=180)
    north: float = Field(ge=-90, le=90)


class PopulationRequest(BaseModel):
    bbox: BoundingBox
    cell_size: int = Field(default=500, ge=100)


# ==================================================
# 3. VALIDATE REQUEST
# ==================================================


def validate_request(bbox, cell_size):

    if bbox.west >= bbox.east:
        raise HTTPException(status_code=400, detail="West must be smaller than east")

    if bbox.south >= bbox.north:
        raise HTTPException(status_code=400, detail="South must be smaller than north")

    if cell_size < 100 or cell_size % 100 != 0:
        raise HTTPException(
            status_code=400, detail="Cell size must be a multiple of 100"
        )


# ==================================================
# 4. FIND REQUIRED GHSL TILES
# ==================================================


def get_required_tiles(bounds):

    left, bottom, right, top = bounds

    col_start = floor((left - ORIGIN_X) / TILE_SIZE) + 1

    col_end = ceil((right - ORIGIN_X) / TILE_SIZE)

    row_start = floor((ORIGIN_Y - top) / TILE_SIZE) + 1

    row_end = ceil((ORIGIN_Y - bottom) / TILE_SIZE)

    tiles = []

    for row in range(row_start, row_end + 1):
        for col in range(col_start, col_end + 1):

            if 1 <= row <= 18 and 1 <= col <= 36:
                tiles.append((row, col))

    return tiles


# ==================================================
# 5. DOWNLOAD GHSL TILE
# ==================================================


def download_tile(row, col):

    filename = f"{DATASET}_{VERSION}_R{row}_C{col}"

    tif_path = DATA_DIR / f"{filename}.tif"

    with TILE_LOCKS_GUARD:
        tile_lock = TILE_LOCKS.setdefault((row, col), Lock())

    with tile_lock:

        # Use cached file if it already exists
        if tif_path.exists():
            print(f"Using cached tile: R{row}_C{col}")
            return tif_path

        url = f"{BASE_URL}/{filename}.zip"

        print(f"Downloading tile: R{row}_C{col}")

        try:

            with TemporaryDirectory(dir=DATA_DIR) as tmp:

                zip_path = Path(tmp) / "tile.zip"
                temp_tif = Path(tmp) / "tile.tif"

                with requests.get(url, stream=True, timeout=(15, 120)) as response:

                    if response.status_code == 404:
                        return None

                    response.raise_for_status()

                    with open(zip_path, "wb") as file:

                        for chunk in response.iter_content(chunk_size=1024 * 1024):
                            if chunk:
                                file.write(chunk)

                # Extract only the GeoTIFF file
                with zipfile.ZipFile(zip_path) as archive:

                    tif_name = next(
                        (
                            name
                            for name in archive.namelist()
                            if name.lower().endswith(".tif")
                        ),
                        None,
                    )

                    if tif_name is None:
                        raise ValueError("No TIFF file in archive")

                    with archive.open(tif_name) as source:
                        with open(temp_tif, "wb") as target:
                            shutil.copyfileobj(source, target)

                # Validate downloaded raster
                with rasterio.open(temp_tif) as src:

                    if not np.allclose(src.res, (100, 100)):
                        raise ValueError("Unexpected raster resolution")

                    if src.crs != rasterio.crs.CRS.from_string(GHSL_CRS):
                        raise ValueError("Unexpected coordinate system")

                temp_tif.replace(tif_path)

            print(f"Saved: {tif_path}")

            return tif_path

        except (
            requests.RequestException,
            zipfile.BadZipFile,
            OSError,
            ValueError,
            rasterio.errors.RasterioError,
        ) as error:

            raise HTTPException(
                status_code=502, detail=f"GHSL download failed: {error}"
            ) from error


# ==================================================
# 6. LOAD AND MERGE POPULATION DATA
# ==================================================


def load_population_data(bounds):

    tiles = get_required_tiles(bounds)

    if not tiles:
        raise HTTPException(status_code=404, detail="No GHSL tiles for this territory")

    tile_paths = []

    for row, col in tiles:

        path = download_tile(row, col)

        if path is not None:
            tile_paths.append(path)

    if not tile_paths:
        raise HTTPException(status_code=404, detail="Population data unavailable")

    # Read only requested area
    with ExitStack() as stack:

        datasets = [stack.enter_context(rasterio.open(path)) for path in tile_paths]

        population, affine = merge(
            datasets,
            bounds=bounds,
            res=(100, 100),
            nodata=NODATA,
            dtype="float32",
            target_aligned_pixels=True,
        )

    population = np.ma.masked_invalid(population[0])
    population = np.ma.masked_less(population, 0)

    return population, affine


# ==================================================
# 7. CALCULATE POPULATION GRID
# ==================================================


def compute_cells(bbox: BoundingBox, cell_size: int, max_cells: int) -> dict:
    """Population sums on a global cell_size grid (GHSL projection) covering bbox."""

    validate_request(bbox, cell_size)

    step = cell_size // PIXEL_SIZE

    # Convert geographic coordinates to GHSL projection
    bounds = transform_bounds(
        WGS84, GHSL_CRS, bbox.west, bbox.south, bbox.east, bbox.north
    )

    left, bottom, right, top = bounds

    # Align requested area to a global grid of cell_size squares, so the
    # whole bbox is covered and the same cells come back for any bbox
    bounds = (
        floor(left / cell_size) * cell_size,
        floor(bottom / cell_size) * cell_size,
        ceil(right / cell_size) * cell_size,
        ceil(top / cell_size) * cell_size,
    )

    left, bottom, right, top = bounds

    width = round((right - left) / PIXEL_SIZE)
    height = round((top - bottom) / PIXEL_SIZE)

    rows = height // step
    cols = width // step

    if rows * cols > max_cells:
        raise HTTPException(
            status_code=400, detail="Too many cells. Increase cell size"
        )

    if width * height > MAX_PIXELS:
        raise HTTPException(status_code=400, detail="Selected territory is too large")

    population, affine = load_population_data(bounds)

    if population.shape != (height, width):
        raise HTTPException(status_code=500, detail="Unexpected raster window size")

    # Split raster into cells: (rows, step, cols, step) blocks
    blocks = population.reshape(rows, step, cols, step)

    return {
        "rows": rows,
        "cols": cols,
        "left": left,
        "top": top,
        "coverage": blocks.count(axis=(1, 3)) / (step * step),
        "sums": blocks.sum(axis=(1, 3)).filled(0),
    }


def to_lonlat(xs, ys):
    """GHSL projection → (lons, lats) arrays shaped like xs, in one call."""

    xs = np.asarray(xs, dtype=float)
    ys = np.asarray(ys, dtype=float)

    lons, lats = transform(GHSL_CRS, WGS84, xs.ravel().tolist(), ys.ravel().tolist())

    return np.reshape(lons, xs.shape), np.reshape(lats, xs.shape)


def calculate_population_grid(bbox: BoundingBox, cell_size: int) -> dict:

    grid = compute_cells(bbox, cell_size, MAX_CELLS)

    rows, cols = grid["rows"], grid["cols"]
    coverage, sums = grid["coverage"], grid["sums"]

    # Cell corners and centers in the GHSL projection
    x_edges = grid["left"] + np.arange(cols + 1) * cell_size
    y_edges = grid["top"] - np.arange(rows + 1) * cell_size

    corner_lon, corner_lat = to_lonlat(*np.meshgrid(x_edges, y_edges))

    center_lon, center_lat = to_lonlat(
        *np.meshgrid(x_edges[:-1] + cell_size / 2, y_edges[:-1] - cell_size / 2)
    )

    features = []
    square_id = 1

    for row in range(rows):
        for col in range(cols):

            cell_coverage = float(coverage[row, col])

            # Calculate estimated population
            people = round(float(sums[row, col])) if cell_coverage == 1 else None

            # Polygon corners: bottom-left, bottom-right, top-right, top-left
            corners = [
                (row + 1, col),
                (row + 1, col + 1),
                (row, col + 1),
                (row, col),
                (row + 1, col),
            ]

            coordinates = [
                [float(corner_lon[r, c]), float(corner_lat[r, c])] for r, c in corners
            ]

            feature = {
                "type": "Feature",
                "properties": {
                    "id": square_id,
                    "population": people,
                    "cell_size": cell_size,
                    "center_lat": float(center_lat[row, col]),
                    "center_lon": float(center_lon[row, col]),
                    "data_coverage": cell_coverage,
                },
                "geometry": {"type": "Polygon", "coordinates": [coordinates]},
            }

            features.append(feature)

            square_id += 1

    return {"type": "FeatureCollection", "features": features}


# ==================================================
# 8. ENDPOINT: POPULATION DATA
# ==================================================


@app.post("/api/population/grid")
def get_population_grid(request: PopulationRequest):

    grid = calculate_population_grid(bbox=request.bbox, cell_size=request.cell_size)

    squares = []

    for feature in grid["features"]:

        props = feature["properties"]

        coordinates = feature["geometry"]["coordinates"][0]

        lons = [point[0] for point in coordinates]
        lats = [point[1] for point in coordinates]

        squares.append(
            {
                "id": props["id"],
                "population": props["population"],
                "bounds": {
                    "west": min(lons),
                    "south": min(lats),
                    "east": max(lons),
                    "north": max(lats),
                },
                "center": {
                    "latitude": props["center_lat"],
                    "longitude": props["center_lon"],
                },
                "coordinates": coordinates,
                "data_coverage": props["data_coverage"],
            }
        )

    return {
        "population_year": 2025,
        "cell_size": request.cell_size,
        "total_squares": len(squares),
        "total_population": sum(
            square["population"]
            for square in squares
            if square["population"] is not None
        ),
        "unknown_population_squares": sum(
            square["population"] is None for square in squares
        ),
        "squares": squares,
    }


# ==================================================
# 9. ENDPOINT: GEOJSON
# ==================================================


@app.post("/api/population/geojson")
def get_population_geojson(request: PopulationRequest):

    return calculate_population_grid(bbox=request.bbox, cell_size=request.cell_size)


# ==================================================
# 10. ENDPOINT: INTERACTIVE SATELLITE MAP
# ==================================================


@app.post("/api/population/map", response_class=HTMLResponse)
def get_population_map(request: PopulationRequest):

    grid = calculate_population_grid(bbox=request.bbox, cell_size=request.cell_size)

    bbox = request.bbox

    m = folium.Map(
        location=[(bbox.south + bbox.north) / 2, (bbox.west + bbox.east) / 2],
        zoom_start=12,
        tiles=None,
    )

    # Satellite map
    folium.TileLayer(
        tiles=(
            "https://server.arcgisonline.com/ArcGIS/"
            "rest/services/World_Imagery/"
            "MapServer/tile/{z}/{y}/{x}"
        ),
        attr="Esri World Imagery",
        name="Satellite",
    ).add_to(m)

    # Population colors
    def get_color(feature):

        people = feature["properties"]["population"]

        if people is None:
            return "#808080"

        if people == 0:
            return "#ffffff"

        if people <= 100:
            return "#22c55e"

        if people <= 500:
            return "#eab308"

        if people <= 1000:
            return "#f97316"

        return "#dc2626"

    # Population grid
    folium.GeoJson(
        grid,
        name="Population Grid",
        style_function=lambda feature: {
            "color": "white",
            "weight": 1,
            "fillColor": get_color(feature),
            "fillOpacity": 0.35,
        },
        tooltip=folium.GeoJsonTooltip(
            fields=["id", "population", "cell_size", "data_coverage"],
            aliases=["Square ID:", "Population:", "Cell size (m):", "Data coverage:"],
        ),
    ).add_to(m)

    # Population labels
    labels = folium.FeatureGroup(name="Population Labels", show=True)

    for feature in grid["features"]:

        props = feature["properties"]
        people = props["population"]

        label = str(people) if people is not None else "N/A"

        folium.Marker(
            location=[props["center_lat"], props["center_lon"]],
            interactive=False,
            icon=folium.DivIcon(
                icon_size=(40, 26),
                icon_anchor=(20, 13),
                html=f"""
                <div style="
                    color: white;
                    font-size: 9px;
                    font-weight: bold;
                    text-align: center;
                    line-height: 11px;
                    text-shadow: 1px 1px 3px black;
                    pointer-events: none;
                    white-space: nowrap;
                ">
                    #{props['id']}<br>
                    {label}
                </div>
                """,
            ),
        ).add_to(labels)

    labels.add_to(m)

    folium.LayerControl().add_to(m)

    m.fit_bounds([[bbox.south, bbox.west], [bbox.north, bbox.east]])

    return HTMLResponse(
        content=m.get_root().render(),
        headers={"Content-Disposition": 'attachment; filename="population_map.html"'},
    )


# ==================================================
# 11. ENDPOINT: VIEW MAP IN BROWSER
# ==================================================


@app.get("/api/population/view", response_class=HTMLResponse)
def view_population_map(
    west: float, south: float, east: float, north: float, cell_size: int = 500
):

    request = PopulationRequest(
        bbox=BoundingBox(west=west, south=south, east=east, north=north),
        cell_size=cell_size,
    )

    response = get_population_map(request)

    return HTMLResponse(content=response.body)


# ==================================================
# 12. ENDPOINT: COMPACT CELLS (FOR THE FLOOD MAPS API)
# ==================================================


@app.get("/api/population/cells")
def get_population_cells(
    west: float, south: float, east: float, north: float, cell_size: int = 100
):
    """Cell centers and population only, for machine use.

    Only cells whose center lies inside the bbox are counted, so neighbouring
    bboxes never share a cell. Cells without population and cells with
    incomplete data are left out; the latter are counted in unknown_cells.
    Population keeps two decimals, so sums over many small cells stay exact.
    """

    bbox = BoundingBox(west=west, south=south, east=east, north=north)

    grid = compute_cells(bbox, cell_size, MAX_COMPACT_CELLS)

    rows, cols = grid["rows"], grid["cols"]
    coverage, sums = grid["coverage"], grid["sums"]

    complete = coverage == 1

    # The projected grid covers more than the bbox: keep centers inside it
    x_centers = grid["left"] + (np.arange(cols) + 0.5) * cell_size
    y_centers = grid["top"] - (np.arange(rows) + 0.5) * cell_size

    center_lon, center_lat = to_lonlat(*np.meshgrid(x_centers, y_centers))

    inside = (
        (center_lon >= west)
        & (center_lon < east)
        & (center_lat >= south)
        & (center_lat < north)
    )

    keep = inside & complete & (sums > 0)

    lons, lats, people = center_lon[keep], center_lat[keep], sums[keep]

    return {
        "dataset": DATASET,
        "population_year": 2025,
        "crs": GHSL_CRS,
        "cell_size": cell_size,
        "total_cells": int(inside.sum()),
        "unknown_cells": int((inside & ~complete).sum()),
        "total_population": round(float(people.sum())),
        "columns": ["lon", "lat", "population"],
        "cells": [
            [round(float(lon), 6), round(float(lat), 6), round(float(p), 2)]
            for lon, lat, p in zip(lons, lats, people)
        ],
    }


# ==================================================
# 13. HEALTH CHECK
# ==================================================


@app.get("/")
def root():

    return {
        "project": "ReliefGrid",
        "status": "online",
        "population_dataset": DATASET,
        "endpoints": [
            "/api/population/grid",
            "/api/population/geojson",
            "/api/population/map",
            "/api/population/view",
            "/api/population/cells",
        ],
    }
