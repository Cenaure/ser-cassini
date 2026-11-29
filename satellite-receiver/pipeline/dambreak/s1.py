"""
Sentinel-1 GRD access through the Copernicus Data Space Ecosystem (CDSE).

  * Scene search: public OData catalogue (no account needed).
  * Pixels: CDSE Sentinel Hub Process API returns calibrated, terrain-corrected sigma0 (VV) directly on our
    UTM grid, so no SNAP processing chain is needed. This requires a free CDSE account and an OAuth client:
    set CDSE_CLIENT_ID and CDSE_CLIENT_SECRET (dataspace.copernicus.eu → User settings → OAuth clients).
"""
from __future__ import annotations

import json
import os

import numpy as np
import rasterio

from .data import WGS84, Grid
from .fetch import DataUnavailable, fetch

ODATA = "https://catalogue.dataspace.copernicus.eu/odata/v1/Products"
TOKEN = "https://identity.dataspace.copernicus.eu/auth/realms/CDSE/protocol/openid-connect/token"
PROCESS = "https://sh.dataspace.copernicus.eu/api/v1/process"

EVALSCRIPT = """//VERSION=3
function setup() { return { input: [{ bands: ["VV", "dataMask"] }], output: { bands: 2, sampleType: "FLOAT32" } }; }
function evaluatePixel(s) { return [s.VV, s.dataMask]; }"""


def search_scenes(aoi_wgs84, start: str, end: str) -> list[dict]:
    minx, miny, maxx, maxy = aoi_wgs84
    poly = f"POLYGON(({minx} {miny},{maxx} {miny},{maxx} {maxy},{minx} {maxy},{minx} {miny}))"
    flt = ("Collection/Name eq 'SENTINEL-1' and Attributes/OData.CSC.StringAttribute/any(att:att/Name eq 'productType' "
           "and att/OData.CSC.StringAttribute/Value eq 'IW_GRDH_1S') "
           f"and OData.CSC.Intersects(area=geography'SRID=4326;{poly}') "
           f"and ContentDate/Start gt {start}T00:00:00.000Z and ContentDate/Start lt {end}T00:00:00.000Z")
    p = fetch(ODATA, params={"$filter": flt, "$orderby": "ContentDate/Start", "$top": 50},
              dataset="Sentinel-1 GRD catalogue (CDSE OData)", suffix=".json")
    return [{"name": v["Name"], "start": v["ContentDate"]["Start"], "id": v["Id"]} for v in json.loads(p.read_text())["value"]]


def _token() -> str:
    cid, sec = os.environ.get("CDSE_CLIENT_ID"), os.environ.get("CDSE_CLIENT_SECRET")
    if not cid or not sec:
        raise DataUnavailable("Sentinel-1 pixels need CDSE credentials: set CDSE_CLIENT_ID and CDSE_CLIENT_SECRET "
                              "(free account at dataspace.copernicus.eu → OAuth clients). Validation not run.")
    p = fetch(TOKEN, method="POST", data={"grant_type": "client_credentials", "client_id": cid, "client_secret": sec},
              dataset="CDSE OAuth token", suffix=".json", cache=False, retries=1)
    tok = json.loads(p.read_text()).get("access_token")
    p.unlink(missing_ok=True)                     # never keep tokens on disk
    if not tok:
        raise DataUnavailable("CDSE token request returned no access_token.")
    return tok


def fetch_vv_sigma0(grid: Grid, day: str) -> tuple[np.ndarray, np.ndarray]:
    """VV sigma0 (linear) and a validity mask on `grid` for all IW acquisitions on `day` (UTC)."""
    h, w = grid.shape
    if max(h, w) > 2500:
        raise DataUnavailable(f"Validation grid {w}x{h} exceeds the Process API limit of 2500 px.")
    body = {
        "input": {"bounds": {"bbox": list(grid.bounds), "properties": {"crs": f"http://www.opengis.net/def/crs/EPSG/0/{grid.crs.split(':')[1]}"}},
                  "data": [{"type": "sentinel-1-grd",
                            "dataFilter": {"timeRange": {"from": f"{day}T00:00:00Z", "to": f"{day}T23:59:59Z"},
                                           "acquisitionMode": "IW", "polarization": "DV", "resolution": "HIGH"},
                            "processing": {"backCoeff": "SIGMA0_ELLIPSOID", "orthorectify": True, "demInstance": "COPERNICUS_30"}}]},
        "output": {"width": w, "height": h, "responses": [{"identifier": "default", "format": {"type": "image/tiff"}}]},
        "evalscript": EVALSCRIPT}
    p = fetch(PROCESS, method="POST", json_body=body, headers={"Authorization": f"Bearer {_token()}"},
              dataset=f"Sentinel-1 GRD sigma0 VV {day} (CDSE Process API)", suffix=".tif", timeout=600)
    with rasterio.open(p) as src:
        vv, dm = src.read(1).astype("float32"), src.read(2) > 0
    return vv, dm
