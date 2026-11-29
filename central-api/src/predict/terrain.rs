//! Terrain for the flood model (spec §2–3). The specified dataset is GEDTM30
//! (bare-earth, EGM2008). It is read from a local GeoTIFF clip, EPSG:4326, with
//! its geotransform, GDAL no-data and scale/offset applied exactly once. Without
//! a clip the cached Copernicus DEM (a surface model: roofs, trees) is used and
//! the run is labelled `TERRAIN_SUBSTITUTE`.

use std::{fs::File, io::BufReader, path::Path};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use tiff::{
    decoder::{Decoder, DecodingResult},
    tags::Tag,
};

use crate::evac::grid::GridSpec;

/// A north-up lon/lat raster with its geotransform.
pub struct GeoRaster {
    pub width: usize,
    pub height: usize,
    /// Top-left corner (lon, lat) and pixel size (deg; dy > 0 going south).
    pub x0: f64,
    pub y0: f64,
    pub dx: f64,
    pub dy: f64,
    /// Decoded metres, NaN for no-data.
    pub values: Vec<f32>,
    pub encoding: Encoding,
}

#[derive(Clone, Debug, Serialize)]
pub struct Encoding {
    pub sample_type: String,
    pub scale: f64,
    pub offset: f64,
    pub nodata: Option<f64>,
    pub scale_from_metadata: bool,
}

/// GDAL_METADATA item with the given role for band 0, e.g. `<Item name="SCALE" sample="0" role="scale">0.1</Item>`.
fn gdal_item(xml: &str, role: &str) -> Option<f64> {
    xml.split("<Item").skip(1).find_map(|item| {
        let head = item.split('>').next()?;
        let ok = head.contains(&format!("role=\"{role}\"")) && !head.contains("sample=\"1\"");
        ok.then(|| item.split('>').nth(1)?.split('<').next()?.trim().parse().ok()).flatten()
    })
}

impl GeoRaster {
    pub fn read(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut dec = Decoder::new(BufReader::new(file))?;
        let (w, h) = dec.dimensions()?;
        let scale_px = dec.get_tag_f64_vec(Tag::ModelPixelScaleTag).context("terrain: no ModelPixelScale (not a GeoTIFF?)")?;
        let tie = dec.get_tag_f64_vec(Tag::ModelTiepointTag).context("terrain: no ModelTiepoint")?;
        let keys = dec.get_tag_u16_vec(Tag::GeoKeyDirectoryTag).context("terrain: no GeoKeyDirectory")?;
        // GeoKey entries: (key, location, count, value) after a 4-value header.
        let key = |k: u16| keys.get(4..)?.chunks(4).find(|e| e[0] == k).map(|e| e[3]);
        match (key(1024), key(2048)) {
            (Some(2), Some(4326)) => {}
            (m, gcs) => bail!("terrain must be geographic EPSG:4326 (GTModelType {m:?}, GeographicType {gcs:?})"),
        }
        if scale_px.len() < 2 || tie.len() < 6 || scale_px[0] <= 0.0 || scale_px[1] <= 0.0 {
            bail!("terrain: malformed geotransform");
        }
        // PixelIsPoint (1025 = 2) shifts the tie point by half a pixel.
        let half = if key(1025) == Some(2) { 0.5 } else { 0.0 };
        let (dx, dy) = (scale_px[0], scale_px[1]);
        let x0 = tie[3] - (tie[0] + half) * dx;
        let y0 = tie[4] + (tie[1] + half) * dy;
        let nodata: Option<f64> = dec.get_tag_ascii_string(Tag::GdalNodata).ok().and_then(|s| s.trim().trim_end_matches('\0').parse().ok());
        let meta = dec.get_tag_ascii_string(Tag::Unknown(42112)).unwrap_or_default();
        let (scale, offset) = (gdal_item(&meta, "scale"), gdal_item(&meta, "offset"));
        let (raw, sample_type, integer): (Vec<f64>, &str, bool) = match dec.read_image()? {
            DecodingResult::F32(v) => (v.into_iter().map(f64::from).collect(), "float32", false),
            DecodingResult::F64(v) => (v, "float64", false),
            DecodingResult::I16(v) => (v.into_iter().map(f64::from).collect(), "int16", true),
            DecodingResult::I32(v) => (v.into_iter().map(f64::from).collect(), "int32", true),
            DecodingResult::U16(v) => (v.into_iter().map(f64::from).collect(), "uint16", true),
            _ => bail!("terrain: unsupported sample type"),
        };
        if integer && scale.is_none() {
            bail!("terrain: {sample_type} raster without a GDAL scale; cannot tell the units (GEDTM30 integer exports are decimetres)");
        }
        let (s, o) = (scale.unwrap_or(1.0), offset.unwrap_or(0.0));
        // Float32 exports with nodata ≈ 3.4028235e38: compare with a relative tolerance.
        let is_nodata = |v: f64| nodata.is_some_and(|nd| v == nd || (nd.abs() > 1e30 && (v - nd).abs() <= nd.abs() * 1e-6));
        let values = raw.iter().map(|&v| if !v.is_finite() || is_nodata(v) { f32::NAN } else { (v * s + o) as f32 }).collect();
        Ok(Self {
            width: w as usize,
            height: h as usize,
            x0,
            y0,
            dx,
            dy,
            values,
            encoding: Encoding { sample_type: sample_type.into(), scale: s, offset: o, nodata, scale_from_metadata: scale.is_some() },
        })
    }

    /// Undo the scale/offset (values back to the stored numbers).
    pub fn unscale(&mut self) {
        let (s, o) = (self.encoding.scale as f32, self.encoding.offset as f32);
        for v in &mut self.values {
            *v = (*v - o) / s;
        }
    }

    /// Bilinear onto the working grid; NaN where any contributing pixel is no-data
    /// or the cell is outside the raster (never treated as dry).
    pub fn resample(&self, g: &GridSpec) -> Vec<f32> {
        (0..g.len())
            .map(|i| {
                let [lon, lat] = g.to_lonlat(g.center(i));
                let u = (lon - self.x0) / self.dx - 0.5;
                let v = (self.y0 - lat) / self.dy - 0.5;
                if u < 0.0 || v < 0.0 || u > (self.width - 1) as f64 || v > (self.height - 1) as f64 {
                    return f32::NAN;
                }
                let (c0, r0) = (u.floor() as usize, v.floor() as usize);
                let (c1, r1) = ((c0 + 1).min(self.width - 1), (r0 + 1).min(self.height - 1));
                let (fu, fv) = ((u - c0 as f64) as f32, (v - r0 as f64) as f32);
                let at = |r: usize, c: usize| self.values[r * self.width + c];
                let z = at(r0, c0) * (1.0 - fu) * (1.0 - fv) + at(r0, c1) * fu * (1.0 - fv) + at(r1, c0) * (1.0 - fu) * fv + at(r1, c1) * fu * fv;
                if z.is_finite() { z } else { f32::NAN }
            })
            .collect()
    }
}

/// Which terrain a run used, for the manifest.
#[derive(Clone, Debug, Serialize)]
pub struct TerrainInfo {
    pub dataset: String,
    pub path: Option<String>,
    pub vertical_datum: String,
    pub bare_earth: bool,
    pub encoding: Option<Encoding>,
    pub resampling: String,
    pub hash: String,
}

/// FNV-1a 64 of a byte slice, for input hashes in the manifest.
pub fn fnv1a(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("fnv1a64:{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdal_scale_offset_parsed_once() {
        let xml = r#"<GDALMetadata><Item name="SCALE" sample="0" role="scale">0.1</Item><Item name="OFFSET" sample="0" role="offset">0</Item></GDALMetadata>"#;
        assert_eq!(gdal_item(xml, "scale"), Some(0.1));
        assert_eq!(gdal_item(xml, "offset"), Some(0.0));
        assert_eq!(gdal_item("<GDALMetadata></GDALMetadata>", "scale"), None);
    }
}
