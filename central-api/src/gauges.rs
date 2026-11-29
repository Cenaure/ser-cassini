//! Live river gauges for the flood prediction: ČHMÚ open data (Czech rivers) and
//! PEGELONLINE (German federal waterways). Both give the gauge zero, the long-term
//! mean stage (the baseline), flood levels and 10–15 min water levels; ČHMÚ also
//! publishes its own hydrological model forecast (H_F).
//!
//! Gauge zeros are national height systems (Bpv, DHHN2016), not EGM2008 like the
//! DEM; no conversion is applied (`vertical_datum_verified = false` downstream).

use anyhow::{Context, Result};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

/// One water-level reading, metres above the gauge zero.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reading {
    /// RFC 3339.
    pub timestamp: String,
    pub stage_m: f64,
    /// Provider quality flag; anything but None / "ok" excludes the reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FloodLevel {
    pub name: String,
    pub stage_m: f64,
}

/// A gauge as the prediction uses it (also the request format for custom gauges).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gauge {
    pub station_id: String,
    #[serde(default)]
    pub name: Option<String>,
    /// River name, matched (case-insensitive) to the OSM river name.
    #[serde(default)]
    pub river: Option<String>,
    pub longitude: f64,
    pub latitude: f64,
    /// Absolute height of the gauge zero, m.
    pub gauge_zero_m: f64,
    pub vertical_datum: String,
    /// Ordinary (long-term mean) stage above the gauge zero, m: the baseline water.
    #[serde(default)]
    pub baseline_stage_m: Option<f64>,
    /// Prescribed scenario stage above the gauge zero, m (`prescribed_stage`).
    #[serde(default)]
    pub stage_m: Option<f64>,
    #[serde(default)]
    pub measurements: Vec<Reading>,
    /// Externally supplied forecast (e.g. ČHMÚ H_F).
    #[serde(default)]
    pub forecast: Vec<Reading>,
    #[serde(default)]
    pub flood_levels: Vec<FloodLevel>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

fn http() -> Result<Client> {
    Ok(Client::builder().timeout(Duration::from_secs(30)).user_agent("floodmaps/0.1 (Cassini hackathon)").build()?)
}

fn inside(b: [f64; 4], lon: f64, lat: f64) -> bool {
    lon >= b[0] && lon <= b[2] && lat >= b[1] && lat <= b[3]
}

/// Every gauge with live data inside `bbox`, from all providers. A provider that
/// fails is skipped with a message in the returned notes.
pub fn for_bbox(bbox: [f64; 4]) -> (Vec<Gauge>, Vec<String>) {
    let mut out = Vec::new();
    let mut notes = Vec::new();
    for (name, f) in [("ČHMÚ", chmi as fn([f64; 4]) -> Result<Vec<Gauge>>), ("PEGELONLINE", pegelonline)] {
        match f(bbox) {
            Ok(g) => out.extend(g),
            Err(e) => notes.push(format!("{name}: {e:#}")),
        }
    }
    (out, notes)
}

/// Cached provider responses: metadata for a day, live data for 5 minutes.
fn cached(key: &str, ttl: Duration, fetch: impl FnOnce() -> Result<Value>) -> Result<Value> {
    static CACHE: OnceLock<Mutex<std::collections::HashMap<String, (Instant, Value)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some((t, v)) = cache.lock().unwrap().get(key) {
        if t.elapsed() < ttl {
            return Ok(v.clone());
        }
    }
    let v = fetch()?;
    cache.lock().unwrap().insert(key.to_string(), (Instant::now(), v.clone()));
    Ok(v)
}

fn get_json(url: &str) -> Result<Value> {
    let r = http()?.get(url).send()?.error_for_status()?;
    Ok(r.json()?)
}

const CHMI: &str = "https://opendata.chmi.cz/hydrology/now";

/// ČHMÚ stations: `meta3.json` (WGS_ELE = gauge zero in Bpv, HA = mean stage in cm,
/// SPA1H–SPA4H = flood activity levels in cm) and per-station `data/<id>.json`.
fn chmi(bbox: [f64; 4]) -> Result<Vec<Gauge>> {
    let meta = cached("chmi/meta3", Duration::from_secs(86400), || get_json(&format!("{CHMI}/metadata/meta3.json")))?;
    let table = &meta["data"]["data"];
    let header: Vec<&str> = table["header"].as_str().context("meta3 header")?.split(',').collect();
    let col = |name: &str| header.iter().position(|h| *h == name);
    let (id, sta, river, lat, lon, zero, ha) =
        (col("objID"), col("STATION_NAME"), col("STREAM_NAME"), col("GEOGR1"), col("GEOGR2"), col("WGS_ELE"), col("HA"));
    let (Some(id), Some(lat), Some(lon), Some(zero)) = (id, lat, lon, zero) else {
        anyhow::bail!("meta3.json: unexpected columns {header:?}");
    };
    let mut out = Vec::new();
    for row in table["values"].as_array().context("meta3 values")? {
        let f = |c: Option<usize>| c.and_then(|c| row.get(c)).and_then(Value::as_f64);
        let s = |c: Option<usize>| c.and_then(|c| row.get(c)).and_then(Value::as_str).map(String::from);
        let (Some(la), Some(lo), Some(z)) = (f(Some(lat)), f(Some(lon)), f(Some(zero))) else { continue };
        if !inside(bbox, lo, la) {
            continue;
        }
        let station = s(Some(id)).unwrap_or_default();
        let levels = ["SPA1H", "SPA2H", "SPA3H", "SPA4H"]
            .iter()
            .zip(["1st flood degree (SPA)", "2nd flood degree (SPA)", "3rd flood degree (SPA)", "extreme flood (SPA4)"])
            .filter_map(|(c, name)| f(col(c)).map(|cm| FloodLevel { name: name.into(), stage_m: cm / 100.0 }))
            .collect();
        out.push(Gauge {
            station_id: station.clone(),
            name: s(sta),
            river: s(river),
            longitude: lo,
            latitude: la,
            gauge_zero_m: z,
            vertical_datum: "Bpv".into(),
            baseline_stage_m: f(ha).map(|cm| cm / 100.0),
            stage_m: None,
            measurements: Vec::new(),
            forecast: Vec::new(),
            flood_levels: levels,
            provider: Some("ČHMÚ open data (opendata.chmi.cz)".into()),
            url: s(col("WWW_CHMI")),
        });
    }
    std::thread::scope(|sc| {
        for g in out.iter_mut() {
            sc.spawn(move || {
                let url = format!("{CHMI}/data/{}.json", g.station_id);
                let Ok(v) = cached(&url, Duration::from_secs(300), || get_json(&url)) else { return };
                for ts in v["objList"][0]["tsList"].as_array().into_iter().flatten() {
                    let readings: Vec<Reading> = ts["tsData"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|d| {
                            Some(Reading { timestamp: d["dt"].as_str()?.to_string(), stage_m: d["value"].as_f64()? / 100.0, quality: None })
                        })
                        .collect();
                    match ts["tsConID"].as_str() {
                        Some("H") => g.measurements = readings,
                        Some("H_F") => g.forecast = readings,
                        _ => {}
                    }
                }
            });
        }
    });
    Ok(out)
}

const PEGEL: &str = "https://www.pegelonline.wsv.de/webservices/rest-api/v2";

/// PEGELONLINE stations around the bbox: gauge zero (m NHN), MW (mean stage) and
/// MHW / HHW, plus the last 3 h of W.
fn pegelonline(bbox: [f64; 4]) -> Result<Vec<Gauge>> {
    let (lon, lat) = ((bbox[0] + bbox[2]) / 2.0, (bbox[1] + bbox[3]) / 2.0);
    let dx = (bbox[2] - bbox[0]) / 2.0 * 111.32 * lat.to_radians().cos();
    let dy = (bbox[3] - bbox[1]) / 2.0 * 110.57;
    let radius = (dx * dx + dy * dy).sqrt().ceil();
    let url = format!(
        "{PEGEL}/stations.json?latitude={lat:.5}&longitude={lon:.5}&radius={radius}&includeTimeseries=true&includeCharacteristicValues=true"
    );
    let list = cached(&url, Duration::from_secs(86400), || get_json(&url))?;
    let mut out = Vec::new();
    for st in list.as_array().into_iter().flatten() {
        let (Some(lo), Some(la)) = (st["longitude"].as_f64(), st["latitude"].as_f64()) else { continue };
        if !inside(bbox, lo, la) {
            continue;
        }
        let Some(w) = st["timeseries"].as_array().into_iter().flatten().find(|t| t["shortname"] == "W") else { continue };
        let Some(zero) = w["gaugeZero"]["value"].as_f64() else { continue };
        let cv = |name: &str| {
            w["characteristicValues"].as_array().into_iter().flatten().find(|c| c["shortname"] == name).and_then(|c| c["value"].as_f64())
        };
        let levels = [("MHW", "mean annual flood (MHW)"), ("HHW", "highest recorded (HHW)")]
            .iter()
            .filter_map(|(k, name)| cv(k).map(|cm| FloodLevel { name: (*name).into(), stage_m: cm / 100.0 }))
            .collect();
        let uuid = st["uuid"].as_str().unwrap_or_default().to_string();
        let river = st["water"]["longname"].as_str().map(|r| {
            let mut c = r.chars();
            c.next().map(|f| f.to_uppercase().chain(c.flat_map(char::to_lowercase)).collect()).unwrap_or_default()
        });
        out.push(Gauge {
            station_id: format!("pegelonline:{uuid}"),
            name: st["longname"].as_str().map(String::from),
            river,
            longitude: lo,
            latitude: la,
            gauge_zero_m: zero,
            vertical_datum: w["gaugeZero"]["unit"].as_str().unwrap_or("m NHN").replace("m. ü. ", ""),
            baseline_stage_m: cv("MW").map(|cm| cm / 100.0),
            stage_m: None,
            measurements: Vec::new(),
            forecast: Vec::new(),
            flood_levels: levels,
            provider: Some("PEGELONLINE (WSV)".into()),
            url: Some(format!("https://www.pegelonline.wsv.de/gast/stammdaten?pegelnr={}", st["number"].as_str().unwrap_or(""))),
        });
        let m_url = format!("{PEGEL}/stations/{uuid}/W/measurements.json?start=PT3H");
        if let Ok(v) = cached(&m_url, Duration::from_secs(300), || get_json(&m_url)) {
            out.last_mut().unwrap().measurements = v
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| Some(Reading { timestamp: d["timestamp"].as_str()?.to_string(), stage_m: d["value"].as_f64()? / 100.0, quality: None }))
                .collect();
        }
    }
    Ok(out)
}
