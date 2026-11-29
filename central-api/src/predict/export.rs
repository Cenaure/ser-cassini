//! Prediction outputs: zone PNG overlay (lon/lat, bounds = city bbox), GeoTIFFs on
//! the UTM working grid (the legacy five-band compatibility raster and the zone
//! raster) and GeoJSON (zone polygons, river centerlines, gauges).

use std::io::Cursor;

use anyhow::Result;
use contour::ContourBuilder;
use geo::{Area, Coord, MapCoords, Simplify};
use serde_json::{json, Value};
use tiff::{
    encoder::{colortype::ColorType, compression::DeflateLevel, Compression, TiffEncoder},
    tags::{PhotometricInterpretation, SampleFormat, Tag},
};

use super::{
    model::{Flood, Zone},
    Prediction,
};
use crate::evac::grid::GridSpec;

pub const ZONE_RGBA: [(Zone, [u8; 4]); 3] =
    [(Zone::HighRisk, [0xd7, 0x30, 0x1f, 190]), (Zone::PotentialFlood, [0xfd, 0x8d, 0x3c, 160]), (Zone::Unknown, [0x9a, 0x9a, 0x9a, 110])];

/// Zones resampled to the city's lon/lat raster: the modelled baseline river blue,
/// red / orange / gray zones, candidate zone transparent. Sentinel-1 water is a
/// separate layer of the API (it has false positives such as runways).
pub fn zones_png(p: &Prediction, g: &GridSpec, bbox: [f64; 4], size: (u32, u32)) -> Vec<u8> {
    let (w, h) = size;
    let [x0, y0, x1, y1] = bbox;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for row in 0..h {
        let lat = y1 - (row as f64 + 0.5) / h as f64 * (y1 - y0);
        for col in 0..w {
            let lon = x0 + (col as f64 + 0.5) / w as f64 * (x1 - x0);
            let Some(i) = g.cell_of(g.to_utm(lon, lat)) else { continue };
            let c = if p.masks.baseline[i] {
                [0x1f, 0x4e, 0x9c, 200]
            } else {
                match ZONE_RGBA.iter().find(|(z, _)| *z == p.zones[i]) {
                    Some((_, c)) => *c,
                    None => continue,
                }
            };
            let k = ((row * w + col) * 4) as usize;
            rgba[k..k + 4].copy_from_slice(&c);
        }
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    if let Ok(mut wr) = enc.write_header() {
        let _ = wr.write_image_data(&rgba);
    }
    out
}

/// Working-grid cell of every pixel of the lon/lat overlay (u32::MAX outside), row-major.
pub fn pixel_cells(g: &GridSpec, bbox: [f64; 4], size: (u32, u32)) -> Vec<u32> {
    let (w, h) = size;
    let [x0, y0, x1, y1] = bbox;
    (0..h)
        .flat_map(|row| {
            let lat = y1 - (row as f64 + 0.5) / h as f64 * (y1 - y0);
            (0..w).map(move |col| (x0 + (col as f64 + 0.5) / w as f64 * (x1 - x0), lat))
        })
        .map(|(lon, lat)| g.cell_of(g.to_utm(lon, lat)).map_or(u32::MAX, |i| i as u32))
        .collect()
}

/// Flood depth colour (V4 depth proxy, m): light → dark blue, like the manifest legend.
fn depth_rgba(d: f32) -> [u8; 4] {
    const STOPS: [(f32, [u8; 4]); 5] =
        [(0.0, [0xc6, 0xdb, 0xef, 170]), (0.5, [0x6b, 0xae, 0xd6, 190]), (1.5, [0x21, 0x71, 0xb5, 205]), (3.0, [0x08, 0x51, 0x9c, 215]), (5.0, [0x08, 0x30, 0x6b, 225])];
    let d = if d.is_finite() { d.max(0.0) } else { 0.0 };
    let j = STOPS.iter().position(|s| d < s.0).unwrap_or(STOPS.len());
    if j == 0 || j == STOPS.len() {
        return STOPS[j.min(STOPS.len() - 1)].1;
    }
    let ((a, ca), (b, cb)) = (STOPS[j - 1], STOPS[j]);
    let t = (d - a) / (b - a);
    std::array::from_fn(|k| (ca[k] as f32 + t * (cb[k] as f32 - ca[k] as f32)).round() as u8)
}

/// One animation frame: baseline river, V4 coloured by depth, HAND-only cells orange.
pub fn depth_png(pix: &[u32], size: (u32, u32), baseline: &[bool], fl: &Flood) -> Vec<u8> {
    let mut rgba = vec![0u8; pix.len() * 4];
    for (k, &i) in pix.iter().enumerate() {
        if i == u32::MAX {
            continue;
        }
        let i = i as usize;
        let c = if baseline[i] {
            [0x1f, 0x4e, 0x9c, 200]
        } else if fl.v4[i] {
            depth_rgba(fl.depth_m[i])
        } else if fl.hand[i] {
            [0xfd, 0x8d, 0x3c, 120]
        } else {
            continue;
        };
        rgba[k * 4..k * 4 + 4].copy_from_slice(&c);
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, size.0, size.1);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    if let Ok(mut wr) = enc.write_header() {
        let _ = wr.write_image_data(&rgba);
    }
    out
}

/// Validation overlay: green TP, red FN (missed), blue FP (extra), permanent water
/// neutral gray, outside the evaluation region transparent.
pub fn overlap_png(g: &GridSpec, bbox: [f64; 4], size: (u32, u32), pred: &[bool], obs: &[bool], region: &[bool], water: &[bool]) -> Vec<u8> {
    let (w, h) = size;
    let [x0, y0, x1, y1] = bbox;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for row in 0..h {
        let lat = y1 - (row as f64 + 0.5) / h as f64 * (y1 - y0);
        for col in 0..w {
            let lon = x0 + (col as f64 + 0.5) / w as f64 * (x1 - x0);
            let Some(i) = g.cell_of(g.to_utm(lon, lat)) else { continue };
            if !region[i] {
                continue;
            }
            let c = match (water[i], pred[i], obs[i]) {
                (true, _, _) => [0x80, 0x80, 0x80, 140],
                (_, true, true) => [0x1b, 0x99, 0x5a, 200],
                (_, false, true) => [0xd5, 0x3b, 0x31, 200],
                (_, true, false) => [0x27, 0x89, 0xd3, 200],
                _ => continue,
            };
            let k = ((row * w + col) * 4) as usize;
            rgba[k..k + 4].copy_from_slice(&c);
        }
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    if let Ok(mut wr) = enc.write_header() {
        let _ = wr.write_image_data(&rgba);
    }
    out
}

/// Five 8-bit samples per pixel (band-interleaved).
struct Gray8x5;
impl ColorType for Gray8x5 {
    type Inner = u8;
    const TIFF_VALUE: PhotometricInterpretation = PhotometricInterpretation::BlackIsZero;
    const BITS_PER_SAMPLE: &'static [u16] = &[8; 5];
    const SAMPLE_FORMAT: &'static [SampleFormat] = &[SampleFormat::Uint; 5];
    fn horizontal_predict(row: &[u8], result: &mut Vec<u8>) {
        result.extend_from_slice(row);
    }
}

/// Georeferencing written into a GeoTIFF.
pub struct GeoRef {
    /// GeoKey directory entries (key, value), SHORT values only.
    pub keys: Vec<(u16, u16)>,
    /// Top-left corner in CRS units and pixel size.
    pub x0: f64,
    pub y0: f64,
    pub dx: f64,
    pub dy: f64,
}

impl GeoRef {
    pub fn utm(g: &GridSpec) -> Self {
        // GTModelType projected, PixelIsArea, ProjectedCSType EPSG, linear unit metre.
        Self { keys: vec![(1024, 1), (1025, 1), (3072, g.utm.epsg() as u16), (3076, 9001)], x0: g.x0, y0: g.y0, dx: g.cell, dy: g.cell }
    }
}

fn geo_tags<W: std::io::Write + std::io::Seek, C: ColorType>(
    img: &mut tiff::encoder::ImageEncoder<'_, W, C, tiff::encoder::TiffKindStandard>,
    geo: &GeoRef,
    descriptions: &[&str],
    nodata: Option<&str>,
) -> Result<()> {
    let mut dir: Vec<u16> = vec![1, 1, 0, geo.keys.len() as u16];
    for &(k, v) in &geo.keys {
        dir.extend_from_slice(&[k, 0, 1, v]);
    }
    let e = img.encoder();
    e.write_tag(Tag::GeoKeyDirectoryTag, &dir[..])?;
    e.write_tag(Tag::ModelPixelScaleTag, &[geo.dx, geo.dy, 0.0][..])?;
    e.write_tag(Tag::ModelTiepointTag, &[0.0, 0.0, 0.0, geo.x0, geo.y0, 0.0][..])?;
    if descriptions.len() > 1 {
        e.write_tag(Tag::ExtraSamples, &vec![0u16; descriptions.len() - 1][..])?;
    }
    let items: String = descriptions
        .iter()
        .enumerate()
        .map(|(b, d)| format!("<Item name=\"DESCRIPTION\" sample=\"{b}\" role=\"description\">{d}</Item>"))
        .collect();
    e.write_tag(Tag::Unknown(42112), format!("<GDALMetadata>{items}</GDALMetadata>").as_str())?;
    if let Some(nd) = nodata {
        e.write_tag(Tag::GdalNodata, nd)?;
    }
    Ok(())
}

fn encoder(buf: &mut Cursor<Vec<u8>>) -> Result<TiffEncoder<&mut Cursor<Vec<u8>>>> {
    Ok(TiffEncoder::new(buf)?.with_compression(Compression::Deflate(DeflateLevel::Balanced)))
}

/// Legacy compatibility raster: 1 V4 peak, 2 HAND screening, 3 V5 risk union,
/// 4 baseline water proxy, 5 valid (0/1 each; band 5 is the coverage convention).
pub fn v5_tiff(p: &Prediction, g: &GridSpec) -> Result<Vec<u8>> {
    let m = &p.masks;
    let mut data = Vec::with_capacity(g.len() * 5);
    for i in 0..g.len() {
        data.extend_from_slice(&[m.v4[i] as u8, m.hand[i] as u8, m.v5[i] as u8, m.baseline[i] as u8, m.valid[i] as u8]);
    }
    let mut buf = Cursor::new(Vec::new());
    {
        let mut enc = encoder(&mut buf)?;
        let mut img = enc.new_image::<Gray8x5>(g.w as u32, g.h as u32)?;
        geo_tags(&mut img, &GeoRef::utm(g), &["V4 peak", "HAND screening", "V5 risk union", "baseline water proxy", "valid"], None)?;
        img.write_data(&data)?;
    }
    Ok(buf.into_inner())
}

/// Zone codes 0 unknown, 1 high risk, 2 potential flood, 3 candidate.
pub fn zones_tiff(p: &Prediction, g: &GridSpec) -> Result<Vec<u8>> {
    let data: Vec<u8> = p.zones.iter().map(|&z| z as u8).collect();
    let mut buf = Cursor::new(Vec::new());
    {
        let mut enc = encoder(&mut buf)?;
        let mut img = enc.new_image::<tiff::encoder::colortype::Gray8>(g.w as u32, g.h as u32)?;
        geo_tags(&mut img, &GeoRef::utm(g), &["zone: 0 unknown, 1 high risk (V4), 2 potential flood (HAND only), 3 candidate"], None)?;
        img.write_data(&data)?;
    }
    Ok(buf.into_inner())
}

/// Float32 single-band GeoTIFF (stage, depth proxy, terrain correction), NaN no-data.
pub fn f32_tiff(values: &[f32], g: &GridSpec, description: &str) -> Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut enc = encoder(&mut buf)?;
        let mut img = enc.new_image::<tiff::encoder::colortype::Gray32Float>(g.w as u32, g.h as u32)?;
        geo_tags(&mut img, &GeoRef::utm(g), &[description], Some("nan"))?;
        img.write_data(values)?;
    }
    Ok(buf.into_inner())
}

/// Lon/lat Float32 GeoTIFF (tests: a GEDTM30-like clip).
#[cfg(test)]
pub fn lonlat_f32_tiff(values: &[f32], w: usize, h: usize, x0: f64, y0: f64, d: f64, nodata: Option<&str>) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut enc = TiffEncoder::new(&mut buf).unwrap();
        let mut img = enc.new_image::<tiff::encoder::colortype::Gray32Float>(w as u32, h as u32).unwrap();
        let geo = GeoRef { keys: vec![(1024, 2), (1025, 1), (2048, 4326)], x0, y0, dx: d, dy: d };
        geo_tags(&mut img, &geo, &["elevation"], nodata).unwrap();
        img.write_data(values).unwrap();
    }
    buf.into_inner()
}

/// Zone polygons (WGS84) traced on the working grid; blobs under `min_cells` dropped.
pub fn zones_geojson(p: &Prediction, g: &GridSpec, min_cells: f64) -> Result<Value> {
    let mut features = Vec::new();
    let to_ll = |c: Coord<f64>| {
        let [lon, lat] = g.to_lonlat([g.x0 + c.x * g.cell, g.y0 - c.y * g.cell]);
        Coord { x: (lon * 1e6).round() / 1e6, y: (lat * 1e6).round() / 1e6 }
    };
    for (zone, name) in [(Zone::HighRisk, "high_risk"), (Zone::PotentialFlood, "potential_flood"), (Zone::Unknown, "unknown")] {
        let v: Vec<f64> = p.zones.iter().map(|&z| if z == zone { 1.0 } else { 0.0 }).collect();
        let bands = ContourBuilder::new(g.w, g.h, true).contours(&v, &[0.5])?;
        for poly in bands.iter().flat_map(|c| c.geometry().0.iter()) {
            if poly.unsigned_area() < min_cells {
                continue;
            }
            let area_m2 = (poly.unsigned_area() * g.cell * g.cell).round();
            let poly = poly.simplify(0.25).map_coords(to_ll);
            let ring = |ls: &geo::LineString<f64>| ls.points().map(|q| json!([q.x(), q.y()])).collect::<Vec<_>>();
            let coords: Vec<Value> = std::iter::once(poly.exterior()).chain(poly.interiors()).map(|r| json!(ring(r))).collect();
            features.push(json!({
                "type": "Feature",
                "properties": { "zone": name, "code": zone as u8, "area_m2": area_m2 },
                "geometry": { "type": "Polygon", "coordinates": coords },
            }));
        }
    }
    Ok(json!({ "type": "FeatureCollection", "features": features }))
}

/// River centerlines (gauged or not) and gauges with their stages.
pub fn context_geojson(p: &Prediction) -> Value {
    let mut features: Vec<Value> = p
        .centerlines
        .iter()
        .map(|(name, line, gauged)| {
            json!({
                "type": "Feature",
                "properties": { "kind": "river", "name": name, "gauged": gauged },
                "geometry": { "type": "LineString", "coordinates": line.iter().map(|q| [(q[0] * 1e6).round() / 1e6, (q[1] * 1e6).round() / 1e6]).collect::<Vec<_>>() },
            })
        })
        .collect();
    for s in &p.gauges {
        features.push(json!({
            "type": "Feature",
            "properties": { "kind": "gauge", "station_id": s.station_id, "name": s.name, "river": s.river, "usable": s.usable,
                            "stage_m": s.stage_m, "observed_stage_m": s.observed_stage_m, "flags": s.flags },
            "geometry": { "type": "Point", "coordinates": [s.longitude, s.latitude] },
        }));
    }
    json!({ "type": "FeatureCollection", "features": features })
}

#[cfg(test)]
mod tests {
    use super::super::terrain::GeoRaster;
    use super::*;

    #[test]
    fn float32_meters_not_rescaled_and_nodata_masked() {
        let nd = 3.4028235e38f32;
        let vals = vec![200.5, 201.0, nd, 202.0];
        let bytes = lonlat_f32_tiff(&vals, 2, 2, 14.0, 50.0, 1.0 / 3600.0, Some("3.4028234663852886e+38"));
        let dir = std::env::temp_dir().join(format!("gedtm_test_{}.tif", std::process::id()));
        std::fs::write(&dir, bytes).unwrap();
        let r = GeoRaster::read(&dir).unwrap();
        std::fs::remove_file(&dir).ok();
        assert_eq!(r.values[0], 200.5);
        assert_eq!(r.values[1], 201.0);
        assert!(r.values[2].is_nan());
        assert_eq!(r.encoding.scale, 1.0);
        assert!((r.x0 - 14.0).abs() < 1e-12 && (r.y0 - 50.0).abs() < 1e-12);
    }

    #[test]
    fn integer_decimetres_scaled_once() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut enc = TiffEncoder::new(&mut buf).unwrap();
            let mut img = enc.new_image::<tiff::encoder::colortype::Gray16>(2, 1).unwrap();
            let geo = GeoRef { keys: vec![(1024, 2), (1025, 1), (2048, 4326)], x0: 14.0, y0: 50.0, dx: 0.001, dy: 0.001 };
            geo_tags(&mut img, &geo, &["z"], None).unwrap();
            img.encoder()
                .write_tag(Tag::Unknown(42112), r#"<GDALMetadata><Item name="SCALE" sample="0" role="scale">0.1</Item></GDALMetadata>"#)
                .unwrap();
            img.write_data(&[1865u16, 1900]).unwrap();
        }
        let p = std::env::temp_dir().join(format!("dm_test_{}.tif", std::process::id()));
        std::fs::write(&p, buf.into_inner()).unwrap();
        let r = GeoRaster::read(&p).unwrap();
        std::fs::remove_file(&p).ok();
        assert!((r.values[0] - 186.5).abs() < 1e-4 && (r.values[1] - 190.0).abs() < 1e-4);
    }

    #[test]
    fn projected_crs_rejected_for_terrain() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut enc = TiffEncoder::new(&mut buf).unwrap();
            let mut img = enc.new_image::<tiff::encoder::colortype::Gray32Float>(2, 2).unwrap();
            let geo = GeoRef { keys: vec![(1024, 1), (3072, 32633)], x0: 0.0, y0: 0.0, dx: 30.0, dy: 30.0 };
            geo_tags(&mut img, &geo, &["z"], None).unwrap();
            img.write_data(&[1.0, 2.0, 3.0, 4.0]).unwrap();
        }
        let p = std::env::temp_dir().join(format!("utm_test_{}.tif", std::process::id()));
        std::fs::write(&p, buf.into_inner()).unwrap();
        assert!(GeoRaster::read(&p).is_err());
        std::fs::remove_file(&p).ok();
    }
}
