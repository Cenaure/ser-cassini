"""
Land cover → Manning's n.

Ranges per land-cover class: USACE HEC-RAS 2D User's Manual, land-cover Manning's n table (NLCD classes).
The central value used is the midpoint; min / max are used for the arrival-time uncertainty.
The mapping of ESA WorldCover and Corine classes onto those classes is this pipeline's and is printed in report.md.
"""
from __future__ import annotations

import numpy as np

N_RANGES = {                       # class: (n min, n max)
    "open_water": (0.025, 0.05), "developed_open": (0.03, 0.05), "developed_low": (0.06, 0.12),
    "developed_medium": (0.08, 0.16), "developed_high": (0.12, 0.20), "barren": (0.023, 0.03),
    "deciduous_forest": (0.10, 0.20), "evergreen_forest": (0.08, 0.16), "mixed_forest": (0.08, 0.20),
    "shrub": (0.07, 0.16), "grassland": (0.025, 0.05), "pasture": (0.025, 0.05), "crops": (0.02, 0.05),
    "woody_wetland": (0.045, 0.15), "herbaceous_wetland": (0.05, 0.085)}
CLASSES = list(N_RANGES)

# ESA WorldCover 2021 v200 legend → class. WorldCover has a single tree class and a single built-up class,
# so forest uses the mixed-forest range and built-up the medium-density range (both cover the full spread).
WORLDCOVER_TO_CLASS = {10: "mixed_forest", 20: "shrub", 30: "grassland", 40: "crops", 50: "developed_medium",
                       60: "barren", 70: "barren", 80: "open_water", 90: "herbaceous_wetland",
                       95: "woody_wetland", 100: "grassland"}
WORLDCOVER_LABELS = {10: "Tree cover", 20: "Shrubland", 30: "Grassland", 40: "Cropland", 50: "Built-up",
                     60: "Bare / sparse vegetation", 70: "Snow and ice", 80: "Permanent water bodies",
                     90: "Herbaceous wetland", 95: "Mangroves", 100: "Moss and lichen"}

CLC_TO_CLASS = {
    111: "developed_high", 112: "developed_medium", 121: "developed_high", 122: "developed_low", 123: "developed_low",
    124: "developed_low", 131: "barren", 132: "barren", 133: "barren", 141: "developed_open", 142: "developed_open",
    211: "crops", 212: "crops", 213: "crops", 221: "shrub", 222: "shrub", 223: "shrub", 231: "pasture",
    241: "crops", 242: "crops", 243: "crops", 244: "mixed_forest", 311: "deciduous_forest", 312: "evergreen_forest",
    313: "mixed_forest", 321: "grassland", 322: "shrub", 323: "shrub", 324: "shrub", 331: "barren", 332: "barren",
    333: "barren", 334: "barren", 335: "barren", 411: "herbaceous_wetland", 412: "herbaceous_wetland",
    421: "herbaceous_wetland", 422: "herbaceous_wetland", 423: "herbaceous_wetland", 511: "open_water",
    512: "open_water", 521: "open_water", 522: "open_water", 523: "open_water"}


def codes_to_class_index(codes: np.ndarray, table: dict[int, str]) -> np.ndarray:
    """Source class codes → index into CLASSES (−1 where the code is not in the table)."""
    lut = np.full(max(table) + 1, -1, "int16")
    for code, cls in table.items():
        lut[code] = CLASSES.index(cls)
    c = codes.astype("int64")
    out = np.full(c.shape, -1, "int16")
    ok = (c >= 0) & (c < lut.size)
    out[ok] = lut[c[ok]]
    return out


def manning_n(lc: np.ndarray, which: str = "mid") -> np.ndarray:
    """Per-cell Manning's n from the class index. which = 'min' | 'mid' | 'max'. NaN where land cover is missing."""
    vals = np.array([{"min": lo, "max": hi, "mid": 0.5 * (lo + hi)}[which] for lo, hi in N_RANGES.values()])
    n = np.full(lc.shape, np.nan)
    ok = lc >= 0
    n[ok] = vals[lc[ok]]
    return n
