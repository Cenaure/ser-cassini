//! City presets. Any city works through a custom bbox; presets only save typing.
//! Each city gets its own cache directory, so layers never mix.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use serde::Serialize;

#[derive(Serialize, Clone, Copy)]
pub struct City {
    pub slug: &'static str,
    pub name: &'static str,
    pub country: &'static str,
    /// City and surroundings, [min_lon, min_lat, max_lon, max_lat].
    pub bbox: [f64; 4],
}

pub const CITIES: &[City] = &[
    City { slug: "prague", name: "Praha", country: "CZ", bbox: [14.20, 49.94, 14.72, 50.18] },
    City { slug: "brno", name: "Brno", country: "CZ", bbox: [16.45, 49.10, 16.75, 49.30] },
    City { slug: "ostrava", name: "Ostrava", country: "CZ", bbox: [18.10, 49.73, 18.40, 49.92] },
    City { slug: "plzen", name: "Plzeň", country: "CZ", bbox: [13.28, 49.68, 13.48, 49.81] },
    City { slug: "olomouc", name: "Olomouc", country: "CZ", bbox: [17.18, 49.54, 17.34, 49.65] },
    City { slug: "usti-nad-labem", name: "Ústí nad Labem", country: "CZ", bbox: [13.95, 50.60, 14.12, 50.72] },
    City { slug: "ceske-budejovice", name: "České Budějovice", country: "CZ", bbox: [14.40, 48.93, 14.54, 49.02] },
    City { slug: "hradec-kralove", name: "Hradec Králové", country: "CZ", bbox: [15.75, 50.15, 15.92, 50.26] },
    City { slug: "bratislava", name: "Bratislava", country: "SK", bbox: [16.95, 48.05, 17.25, 48.25] },
    City { slug: "vienna", name: "Wien", country: "AT", bbox: [16.18, 48.11, 16.58, 48.33] },
    City { slug: "dresden", name: "Dresden", country: "DE", bbox: [13.58, 50.97, 13.90, 51.14] },
    City { slug: "budapest", name: "Budapest", country: "HU", bbox: [18.92, 47.35, 19.33, 47.62] },
];

/// Largest custom AOI side in degrees (Sentinel Hub caps outputs at 2500 px ≈ 50 km at 20 m).
const MAX_SIDE_DEG: f64 = 0.6;

/// A preset slug, or "min_lon,min_lat,max_lon,max_lat" → (slug, name, bbox).
pub fn resolve(s: &str) -> Result<(String, String, [f64; 4])> {
    let s = s.trim();
    if let Some(c) = CITIES.iter().find(|c| c.slug.eq_ignore_ascii_case(s)) {
        return Ok((c.slug.into(), c.name.into(), c.bbox));
    }
    let v: Vec<f64> = s.split(',').filter_map(|x| x.trim().parse().ok()).collect();
    let Ok(b) = <[f64; 4]>::try_from(v) else {
        let names: Vec<&str> = CITIES.iter().map(|c| c.slug).collect();
        bail!("unknown city {s:?}; use one of {} or a bbox min_lon,min_lat,max_lon,max_lat", names.join(", "));
    };
    validate_bbox(b)?;
    Ok((slug_for(b), format!("custom {s}"), b))
}

pub fn validate_bbox(b: [f64; 4]) -> Result<()> {
    if !(b[0] < b[2] && b[1] < b[3] && b[0] >= -180.0 && b[2] <= 180.0 && b[1] >= -85.0 && b[3] <= 85.0) {
        bail!("bbox must be min_lon,min_lat,max_lon,max_lat in degrees");
    }
    if b[2] - b[0] > MAX_SIDE_DEG || b[3] - b[1] > MAX_SIDE_DEG {
        bail!("bbox sides must be ≤ {MAX_SIDE_DEG}° (about 40 km)");
    }
    Ok(())
}

/// Stable directory-safe name for a custom bbox.
pub fn slug_for(b: [f64; 4]) -> String {
    let f = |x: f64| format!("{:.3}", x).replace('-', "m").replace('.', "p");
    format!("bbox_{}_{}_{}_{}", f(b[0]), f(b[1]), f(b[2]), f(b[3]))
}

/// Preset whose bbox equals `b`, if any (so `--bbox` with Prague's values is "prague").
pub fn preset_for(b: [f64; 4]) -> Option<&'static City> {
    CITIES.iter().find(|c| c.bbox.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-9))
}

/// Cache directory of a city under the cache root. Prague keeps the original
/// top-level cache; every other city lives in `cities/<slug>/`.
pub fn dir_for(root: &Path, slug: &str) -> PathBuf {
    if slug == "prague" { root.to_path_buf() } else { root.join("cities").join(slug) }
}
