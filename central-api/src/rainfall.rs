//! Hourly catchment rainfall for the rainfall scenario: Open-Meteo (no key; ECMWF,
//! DWD ICON and other models blended, analysed past + forecast). The catchment is
//! approximated by a disk of the gauge's catchment area around
//! `Gauge::catchment_center`, sampled at 19 points (centre, 6 at half the radius,
//! 12 at 0.85 radius), snapped to a 0.05° grid, and averaged with equal weights.

use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;

use crate::gauges::{cached, get_json, Gauge, RainHour};

const OPEN_METEO: &str = "https://api.open-meteo.com/v1/forecast";

/// Sample points [lon, lat] of a disk of `area_km2` around `center`.
pub fn sample_points(center: [f64; 2], area_km2: f64) -> Vec<[f64; 2]> {
    let r = (area_km2 / std::f64::consts::PI).sqrt();
    let (kx, ky) = (111.32 * center[1].to_radians().cos(), 110.57);
    let mut out = vec![center];
    for (n, f) in [(6, 0.5), (12, 0.85)] {
        for k in 0..n {
            let a = std::f64::consts::TAU * (k as f64 + 0.5 * (n == 12) as u8 as f64) / n as f64;
            out.push([center[0] + f * r * a.cos() / kx, center[1] + f * r * a.sin() / ky]);
        }
    }
    out
}

/// Points snapped to a 0.05° grid (~4–5 km, the forecast models' resolution), deduplicated.
fn snap(points: &[[f64; 2]]) -> Vec<[i32; 2]> {
    let mut out: Vec<[i32; 2]> = points.iter().map(|p| [(p[0] / 0.05).round() as i32, (p[1] / 0.05).round() as i32]).collect();
    out.sort();
    out.dedup();
    out
}

/// Hourly rain + showers and snowfall per point, `past_days` back and `forecast_days`
/// ahead. One request per 100 points (sequential: Open-Meteo rate-limits bursts),
/// cached 30 min.
fn point_series(points: &[[i32; 2]], past_days: u32, forecast_days: u32) -> Result<Vec<Vec<(DateTime<Utc>, f64, f64)>>> {
    let mut out = Vec::with_capacity(points.len());
    for chunk in points.chunks(100) {
        let coord = |k: usize| chunk.iter().map(|p| format!("{:.2}", p[k] as f64 * 0.05)).collect::<Vec<_>>().join(",");
        let url = format!(
            "{OPEN_METEO}?latitude={}&longitude={}&hourly=rain,showers,snowfall&past_days={past_days}&forecast_days={forecast_days}&timezone=UTC",
            coord(1),
            coord(0)
        );
        let v = cached(&url, Duration::from_secs(1800), || get_json(&url))?;
        // One location → an object, several → an array.
        let locs: Vec<&Value> = match &v {
            Value::Array(a) => a.iter().collect(),
            o => vec![o],
        };
        anyhow::ensure!(locs.len() == chunk.len(), "Open-Meteo: {} locations for {} points", locs.len(), chunk.len());
        for l in locs {
            let h = &l["hourly"];
            let times = h["time"].as_array().context("Open-Meteo: no hourly time")?;
            let val = |name: &str, k: usize| h[name].get(k).and_then(Value::as_f64);
            let mut series = Vec::with_capacity(times.len());
            for (k, t) in times.iter().enumerate() {
                let t = NaiveDateTime::parse_from_str(t.as_str().unwrap_or_default(), "%Y-%m-%dT%H:%M").context("Open-Meteo time")?;
                let Some(r) = val("rain", k) else { continue };
                series.push((t.and_utc(), r + val("showers", k).unwrap_or(0.0), val("snowfall", k).unwrap_or(0.0)));
            }
            out.push(series);
        }
    }
    Ok(out)
}

/// Fills `rainfall` of every gauge with a catchment: the mean over its sample
/// points. Gauges that already carry rainfall (request) are kept.
pub fn fill(gauges: &mut [Gauge], past_hours: f64, horizon_min: f64, notes: &mut Vec<String>) {
    let past_days = (past_hours / 24.0).ceil().clamp(1.0, 92.0) as u32;
    let forecast_days = ((horizon_min / 1440.0).ceil() as u32 + 1).clamp(1, 16);
    let wanted: Vec<(usize, Vec<[i32; 2]>)> = gauges
        .iter()
        .enumerate()
        .filter(|(_, g)| g.rainfall.is_empty())
        .filter_map(|(i, g)| Some((i, snap(&sample_points(g.catchment_center.unwrap_or([g.longitude, g.latitude]), g.catchment_km2?)))))
        .collect();
    let mut all: Vec<[i32; 2]> = wanted.iter().flat_map(|(_, p)| p.iter().copied()).collect();
    all.sort();
    all.dedup();
    if all.is_empty() {
        return;
    }
    let series = match point_series(&all, past_days, forecast_days) {
        Ok(s) => s,
        Err(e) => return notes.push(format!("Open-Meteo rainfall: {e:#}")),
    };
    let now = Utc::now();
    for (i, pts) in wanted {
        let idx: Vec<usize> = pts.iter().filter_map(|p| all.binary_search(p).ok()).collect();
        let mut sum: std::collections::BTreeMap<DateTime<Utc>, (f64, f64, usize)> = Default::default();
        for &k in &idx {
            for &(t, mm, snow) in &series[k] {
                let e = sum.entry(t).or_default();
                e.0 += mm;
                e.1 += snow;
                e.2 += 1;
            }
        }
        gauges[i].rainfall = sum
            .into_iter()
            .map(|(t, (mm, snow, n))| RainHour {
                timestamp: t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                mm: mm / n as f64,
                snow_cm: (snow > 0.0).then_some(snow / n as f64),
                forecast: t > now,
            })
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_samples_cover_the_radius() {
        let pts = sample_points([14.4, 50.0], 10_000.0);
        assert_eq!(pts.len(), 19);
        let r = (10_000.0 / std::f64::consts::PI).sqrt();
        let far = pts.iter().map(|p| (((p[0] - 14.4) * 111.32 * 50f64.to_radians().cos()).powi(2) + ((p[1] - 50.0) * 110.57).powi(2)).sqrt()).fold(0.0, f64::max);
        assert!((far - 0.85 * r).abs() < 0.5, "{far} vs {}", 0.85 * r);
    }
}
