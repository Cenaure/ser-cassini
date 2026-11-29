//! Raster → vector: contour lines from the DEM, water polygons from the mask.
//! Output is GeoJSON in EPSG:4326, written by hand to keep dependencies small.

use anyhow::{bail, Context, Result};
use contour::ContourBuilder;
use geo::{Area, Coord, LineString, MapCoords, Polygon, Simplify};
use serde_json::{json, Value};
use std::{fs::File, io::BufReader, path::Path};
use tiff::decoder::{Decoder, DecodingResult};

use crate::maps::Aoi;

/// Simplification tolerance in pixels (~5 m at 20 m pixels): drops redundant vertices only.
const SIMPLIFY_PX: f64 = 0.25;

pub struct Grid {
    pub width: usize,
    pub height: usize,
    pub values: Vec<f64>,
}

impl Grid {
    pub fn read(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut dec = Decoder::new(BufReader::new(file))?;
        let (w, h) = dec.dimensions()?;
        let values = match dec.read_image()? {
            DecodingResult::F32(v) => v.into_iter().map(f64::from).collect(),
            DecodingResult::U8(v) => v.into_iter().map(f64::from).collect(),
            _ => bail!("unsupported sample type in {}", path.display()),
        };
        Ok(Self { width: w as usize, height: h as usize, values })
    }

    /// Value at a lon/lat inside the AOI (nearest pixel).
    pub fn sample(&self, aoi: &Aoi, lon: f64, lat: f64) -> Option<f64> {
        let [x0, y0, x1, y1] = aoi.bbox;
        let col = ((lon - x0) / (x1 - x0) * self.width as f64).floor();
        let row = ((y1 - lat) / (y1 - y0) * self.height as f64).floor();
        if col < 0.0 || row < 0.0 || col >= self.width as f64 || row >= self.height as f64 {
            return None;
        }
        let v = self.values[row as usize * self.width + col as usize];
        v.is_finite().then_some(v)
    }
}

/// Contours are traced in pixel space (x right, y down, origin at the grid's top-left
/// corner) and only then mapped to lon/lat. Flipping y inside the builder would reverse
/// ring winding, which the tracer uses to tell outer rings from holes.
fn builder(g: &Grid) -> ContourBuilder {
    ContourBuilder::new(g.width, g.height, true)
}

fn to_lonlat(aoi: &Aoi, g: &Grid) -> impl Fn(Coord<f64>) -> Coord<f64> {
    let [x0, y0, x1, y1] = aoi.bbox;
    let dx = (x1 - x0) / g.width as f64;
    let dy = (y1 - y0) / g.height as f64;
    move |c| Coord { x: x0 + c.x * dx, y: y1 - c.y * dy }
}

fn coords(ls: &LineString<f64>) -> Value {
    ls.points()
        .map(|p| json!([(p.x() * 1e6).round() / 1e6, (p.y() * 1e6).round() / 1e6]))
        .collect()
}

fn polygon_coords(p: &Polygon<f64>) -> Value {
    std::iter::once(p.exterior()).chain(p.interiors()).map(coords).collect()
}

fn collection(features: Vec<Value>) -> Value {
    json!({ "type": "FeatureCollection", "features": features })
}

/// Elevation contour lines every `interval` m; every 5th line is `major`.
pub fn contours(aoi: &Aoi, dem: &Grid, interval: f64) -> Result<Value> {
    let finite = dem.values.iter().copied().filter(|v| v.is_finite());
    let (min, max) = finite.fold((f64::MAX, f64::MIN), |(a, b), v| (a.min(v), b.max(v)));
    if min > max {
        bail!("DEM has no valid pixels");
    }
    // NaN would break marching squares; push no-data below every threshold.
    let values: Vec<f64> =
        dem.values.iter().map(|v| if v.is_finite() { *v } else { min - interval }).collect();

    let first = (min / interval).ceil() as i64;
    let last = (max / interval).floor() as i64;
    let thresholds: Vec<f64> = (first..=last).map(|k| k as f64 * interval).collect();

    let lines = builder(dem).lines(&values, &thresholds)?;
    let geo = to_lonlat(aoi, dem);
    let features = lines
        .iter()
        .filter_map(|l| {
            let mls = l.geometry().simplify(SIMPLIFY_PX).map_coords(&geo);
            let parts: Vec<Value> =
                mls.0.iter().filter(|ls| ls.0.len() > 1).map(coords).collect();
            if parts.is_empty() {
                return None;
            }
            let elev = l.threshold();
            let major = ((elev / interval).round() as i64) % 5 == 0;
            Some(json!({
                "type": "Feature",
                "properties": { "elevation_m": elev, "major": major },
                "geometry": { "type": "MultiLineString", "coordinates": parts }
            }))
        })
        .collect();
    Ok(collection(features))
}

/// Water polygons from the mask (1 = water); drops blobs smaller than `min_px` pixels.
pub fn water_polygons(aoi: &Aoi, mask: &Grid, min_px: f64) -> Result<Value> {
    let values: Vec<f64> = mask.values.iter().map(|v| if *v == 1.0 { 1.0 } else { 0.0 }).collect();
    let px_m2 = pixel_m2(aoi, mask);
    let geo = to_lonlat(aoi, mask);

    let bands = builder(mask).contours(&values, &[0.5])?;
    let features = bands
        .iter()
        .flat_map(|c| c.geometry().0.iter())
        .filter(|p| p.unsigned_area() >= min_px)
        .map(|p| {
            let area_m2 = (p.unsigned_area() * px_m2).round();
            let p = p.simplify(SIMPLIFY_PX).map_coords(&geo);
            json!({
                "type": "Feature",
                "properties": { "source": "sentinel-1", "area_m2": area_m2 },
                "geometry": { "type": "Polygon", "coordinates": polygon_coords(&p) }
            })
        })
        .collect();
    Ok(collection(features))
}

/// Clear the mask's water (1 → 0) inside the polygons ([lon, lat], outer ring + holes)
/// and up to `grow` pixels around them.
pub fn mask_out(aoi: &Aoi, mask: &mut Grid, polygons: &[&Vec<Vec<[f64; 2]>>], grow: usize) {
    let [x0, y0, x1, y1] = aoi.bbox;
    let (w, h) = (mask.width, mask.height);
    let (dx, dy) = ((x1 - x0) / w as f64, (y1 - y0) / h as f64);
    let mut inside = vec![false; w * h];
    for poly in polygons {
        let Some(outer) = poly.first() else { continue };
        let (lo, hi) = crate::evac::grid::ring_bbox(outer);
        let col = |x: f64| ((x - x0) / dx).floor().clamp(0.0, w as f64 - 1.0) as usize;
        let row = |y: f64| ((y1 - y) / dy).floor().clamp(0.0, h as f64 - 1.0) as usize;
        for r in row(hi[1])..=row(lo[1]) {
            for c in col(lo[0])..=col(hi[0]) {
                let p = [x0 + (c as f64 + 0.5) * dx, y1 - (r as f64 + 0.5) * dy];
                let pip = crate::evac::grid::point_in_ring;
                if pip(p, outer) && !poly[1..].iter().any(|hole| pip(p, hole)) {
                    inside[r * w + c] = true;
                }
            }
        }
    }
    let g = grow as isize;
    for i in (0..w * h).filter(|&i| inside[i]) {
        let (r, c) = ((i / w) as isize, (i % w) as isize);
        for rr in (r - g).max(0)..=(r + g).min(h as isize - 1) {
            for cc in (c - g).max(0)..=(c + g).min(w as isize - 1) {
                let k = rr as usize * w + cc as usize;
                if mask.values[k] == 1.0 {
                    mask.values[k] = 0.0;
                }
            }
        }
    }
}

/// Ground area of one pixel in m² (at the AOI's mid latitude).
fn pixel_m2(aoi: &Aoi, g: &Grid) -> f64 {
    let [x0, y0, x1, y1] = aoi.bbox;
    let mid = ((y0 + y1) / 2.0).to_radians();
    (x1 - x0) * 111_320.0 * mid.cos() / g.width as f64 * (y1 - y0) * 110_574.0 / g.height as f64
}
