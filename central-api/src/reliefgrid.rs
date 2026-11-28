//! ReliefGrid population API (`ReliefGrid/`, GHSL GHS-POP 2025 at 100 m).
//! Enabled by `RELIEFGRID_URL`; without it the detector keeps the OSM estimate.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};

/// Base URL of the ReliefGrid service, e.g. `http://localhost:8000`.
pub const URL_ENV: &str = "RELIEFGRID_URL";

/// GHSL's native resolution: one cell per raster pixel.
pub const CELL_M: u32 = 100;

pub fn url() -> Option<String> {
    let u = std::env::var(URL_ENV).ok()?;
    let u = u.trim().trim_end_matches('/');
    (!u.is_empty()).then(|| u.to_string())
}

/// `GET /api/population/cells`: populated cells only.
#[derive(Serialize, Deserialize)]
pub struct Cells {
    pub dataset: String,
    pub population_year: u32,
    /// Cell side in metres (equal-area Mollweide cells).
    pub cell_size: f64,
    /// Cells with incomplete GHSL data, left out of `cells`.
    pub unknown_cells: u64,
    pub total_population: f64,
    /// [lon, lat, residents] of each cell centre.
    pub cells: Vec<[f64; 3]>,
}

pub fn cells(base: &str, bbox: [f64; 4]) -> Result<Cells> {
    // The first request for a region downloads its GHSL tiles (~70 MB each).
    let http = Client::builder().timeout(Duration::from_secs(900)).build()?;
    let [west, south, east, north] = bbox;
    let r = http
        .get(format!(
            "{base}/api/population/cells?west={west}&south={south}&east={east}&north={north}&cell_size={CELL_M}"
        ))
        .send()
        .with_context(|| format!("ReliefGrid at {base} unreachable"))?;
    let status = r.status();
    if !status.is_success() {
        bail!("ReliefGrid {status}: {}", r.text().unwrap_or_default());
    }
    r.json().context("ReliefGrid response")
}
