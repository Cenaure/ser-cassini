//! Process API requests for the two maps: terrain (Copernicus DEM) and water (Sentinel-1).

use serde_json::{json, Value};

/// Sentinel Hub limit for output width/height in pixels.
const MAX_PX: u32 = 2500;

pub struct Aoi {
    /// [min_lon, min_lat, max_lon, max_lat] in WGS84.
    pub bbox: [f64; 4],
    pub width: u32,
    pub height: u32,
}

impl Aoi {
    /// Pixel grid for a bbox at roughly `res_m` metres per pixel.
    pub fn new(bbox: [f64; 4], res_m: f64) -> Self {
        let mid_lat = ((bbox[1] + bbox[3]) / 2.0).to_radians();
        let w_m = (bbox[2] - bbox[0]) * 111_320.0 * mid_lat.cos();
        let h_m = (bbox[3] - bbox[1]) * 110_574.0;
        let px = |m: f64| ((m / res_m).round() as u32).clamp(1, MAX_PX);
        Self { bbox, width: px(w_m), height: px(h_m) }
    }
}

pub struct MapRequest {
    pub file: &'static str,
    pub accept: &'static str,
    pub body: Value,
}

fn request(aoi: &Aoi, data: Value, evalscript: String, accept: &str) -> Value {
    json!({
        "input": {
            "bounds": {
                "bbox": aoi.bbox,
                "properties": { "crs": "http://www.opengis.net/def/crs/EPSG/0/4326" }
            },
            "data": [data]
        },
        "output": {
            "width": aoi.width,
            "height": aoi.height,
            "responses": [{ "identifier": "default", "format": { "type": accept } }]
        },
        "evalscript": evalscript
    })
}

fn dem_data() -> Value {
    json!({
        "type": "dem",
        // Default instance: an explicit "COPERNICUS_30" filter returns 403 on CDSE free accounts.
        "processing": { "upsampling": "BILINEAR", "downsampling": "BILINEAR" }
    })
}

fn s1_data(from: &str, to: &str) -> Value {
    json!({
        "type": "sentinel-1-grd",
        "dataFilter": {
            "timeRange": { "from": from, "to": to },
            "acquisitionMode": "IW",
            "polarization": "DV",
            "resolution": "HIGH"
        },
        "processing": {
            "backCoeff": "SIGMA0_ELLIPSOID",
            "orthorectify": true,
            "demInstance": "COPERNICUS",
            "speckleFilter": { "type": "LEE", "windowSizeX": 5, "windowSizeY": 5 }
        }
    })
}

/// Elevation in metres, FLOAT32 GeoTIFF (for flood modelling).
pub fn dem_tiff(aoi: &Aoi) -> MapRequest {
    let es = r#"//VERSION=3
function setup() {
  return { input: ["DEM", "dataMask"], output: { bands: 1, sampleType: "FLOAT32" } };
}
function evaluatePixel(s) { return [s.dataMask ? s.DEM : NaN]; }
"#;
    MapRequest {
        file: "terrain_dem.tif",
        accept: "image/tiff",
        body: request(aoi, dem_data(), es.into(), "image/tiff"),
    }
}

/// Colour-ramped elevation, PNG (for the dashboard).
pub fn dem_png(aoi: &Aoi, min_m: f64, max_m: f64) -> MapRequest {
    let es = format!(
        r#"//VERSION=3
const ramp = new ColorRampVisualizer([
  [0.00, 0x1a9850], [0.25, 0x91cf60], [0.50, 0xfee08b],
  [0.75, 0xd73027], [1.00, 0x7f3b08]
]);
function setup() {{
  return {{ input: ["DEM", "dataMask"], output: {{ bands: 4 }} }};
}}
function evaluatePixel(s) {{
  const t = Math.min(1, Math.max(0, (s.DEM - {min_m}) / ({max_m} - {min_m})));
  return [...ramp.process(t), s.dataMask];
}}
"#
    );
    MapRequest {
        file: "terrain_dem.png",
        accept: "image/png",
        body: request(aoi, dem_data(), es, "image/png"),
    }
}


// Shared Sentinel-1 evalscript: all scenes in the window (ORBIT mosaicking),
// per-pixel median of VV and VH in dB. The median suppresses speckle, wind
// roughening and one-off acquisitions, giving a stable "normal water" baseline.
fn s1_script(out: &str, eval_body: &str) -> String {
    format!(
        r#"//VERSION=3
function setup() {{
  return {{ input: ["VV", "VH", "dataMask"], output: {out}, mosaicking: "ORBIT" }};
}}
function median(a) {{
  a.sort((x, y) => x - y);
  const m = a.length >> 1;
  return a.length % 2 ? a[m] : (a[m - 1] + a[m]) / 2;
}}
const db = (x) => 10 * Math.log10(Math.max(x, 1e-6));
function evaluatePixel(samples) {{
  const vvs = [], vhs = [];
  for (const s of samples) if (s.dataMask) {{ vvs.push(s.VV); vhs.push(s.VH); }}
  const ok = vvs.length > 0;
  const vv = ok ? db(median(vvs)) : NaN;
  const vh = ok ? db(median(vhs)) : NaN;
  {eval_body}
}}
"#
    )
}

/// Median Sentinel-1 VV backscatter in dB, FLOAT32 GeoTIFF.
pub fn s1_vv_tiff(aoi: &Aoi, from: &str, to: &str) -> MapRequest {
    let es = s1_script(r#"{ bands: 1, sampleType: "FLOAT32" }"#, "return [vv];");
    MapRequest {
        file: "s1_vv_db.tif",
        accept: "image/tiff",
        body: request(aoi, s1_data(from, to), es, "image/tiff"),
    }
}

// Water is a specular reflector: very low VV and VH backscatter.
fn water_test(vv_db: f64, vh_db: f64) -> String {
    format!("const water = vv < {vv_db} && vh < {vh_db};")
}

/// Water mask, UINT8 GeoTIFF: 1 = water, 0 = land, 255 = no data.
pub fn water_mask_tiff(aoi: &Aoi, from: &str, to: &str, vv_db: f64, vh_db: f64) -> MapRequest {
    let body = format!(
        "if (!ok) return [255];\n  {}\n  return [water ? 1 : 0];",
        water_test(vv_db, vh_db)
    );
    let es = s1_script(r#"{ bands: 1, sampleType: "UINT8" }"#, &body);
    MapRequest {
        file: "water_mask.tif",
        accept: "image/tiff",
        body: request(aoi, s1_data(from, to), es, "image/tiff"),
    }
}

/// Water in blue over grey VV backscatter, PNG (for the dashboard).
pub fn water_png(aoi: &Aoi, from: &str, to: &str, vv_db: f64, vh_db: f64) -> MapRequest {
    let body = format!(
        "if (!ok) return [0, 0, 0, 0];
  {}
  if (water) return [0.05, 0.35, 0.85, 1];
  const g = Math.min(1, Math.max(0, (vv + 25) / 25));
  return [g, g, g, 1];",
        water_test(vv_db, vh_db)
    );
    let es = s1_script("{ bands: 4 }", &body);
    MapRequest {
        file: "water.png",
        accept: "image/png",
        body: request(aoi, s1_data(from, to), es, "image/png"),
    }
}
