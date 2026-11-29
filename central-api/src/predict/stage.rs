//! Water level per gauge for a scenario (spec §4.1): a prescribed stage, the
//! latest reading, a short linear trend, or an external forecast. Absolute levels
//! are gauge zero + stage; the vertical datum is not converted.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::gauges::{Gauge, Reading};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScenarioType {
    /// `stage_m` given per gauge (historical replay, what-if).
    #[default]
    PrescribedStage,
    /// Latest reading.
    Live,
    /// Latest reading + least-squares trend over `trend_window_min`, `horizon_min` ahead.
    LiveTrend,
    /// Maximum of the provider forecast (ČHMÚ H_F) and the latest reading within the horizon.
    ExternalForecast,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Scenario {
    #[serde(rename = "type")]
    pub kind: ScenarioType,
    pub horizon_min: f64,
    pub trend_window_min: f64,
    /// Use max(0, r): never forecast a fall (the safety scenario).
    pub rising_only: bool,
    /// Readings older than this are stale; the gauge is not used.
    pub max_age_min: f64,
    /// What-if offset added to every gauge's scenario stage, m.
    pub what_if_rise_m: f64,
}

impl Default for Scenario {
    fn default() -> Self {
        Self { kind: ScenarioType::default(), horizon_min: 60.0, trend_window_min: 30.0, rising_only: true, max_age_min: 90.0, what_if_rise_m: 0.0 }
    }
}

/// The longest trend extrapolation accepted.
pub const MAX_HORIZON_MIN: f64 = 360.0;

#[derive(Clone, Debug, Serialize)]
pub struct GaugeStage {
    pub station_id: String,
    pub name: Option<String>,
    pub river: Option<String>,
    pub longitude: f64,
    pub latitude: f64,
    pub gauge_zero_m: f64,
    pub vertical_datum: String,
    pub baseline_stage_m: Option<f64>,
    /// Latest reading used, if any.
    pub observed_stage_m: Option<f64>,
    pub observed_at: Option<String>,
    /// m/h over the trend window (live_trend).
    pub trend_m_per_h: Option<f64>,
    pub trend_points: Option<usize>,
    /// Scenario stage above the gauge zero (what-if included).
    pub stage_m: Option<f64>,
    pub method: String,
    /// Absolute baseline and scenario water level, m in `vertical_datum`.
    pub base_h_m: Option<f64>,
    pub peak_h_m: Option<f64>,
    /// Usable as a profile anchor (no blocking flag).
    pub usable: bool,
    pub flags: Vec<String>,
    /// Filled by the profile: river and snap distance.
    pub snapped_river: Option<String>,
    pub snap_m: Option<f64>,
    pub flood_levels: Vec<crate::gauges::FloodLevel>,
}

fn t(r: &Reading) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&r.timestamp).ok().map(|d| d.with_timezone(&Utc))
}

fn good(r: &Reading) -> bool {
    r.stage_m.is_finite() && r.quality.as_deref().is_none_or(|q| q.eq_ignore_ascii_case("ok"))
}

/// Least-squares slope (m/s) of the readings within `window_s` before the latest one.
pub fn trend(readings: &[(DateTime<Utc>, f64)], window_s: f64) -> Option<(f64, usize)> {
    let &(last, _) = readings.last()?;
    let pts: Vec<(f64, f64)> = readings
        .iter()
        .map(|(ts, v)| ((*ts - last).num_milliseconds() as f64 / 1000.0, *v))
        .filter(|(x, _)| *x >= -window_s)
        .collect();
    let span = pts.last()?.0 - pts.first()?.0;
    if pts.len() < 3 || span < window_s / 3.0 {
        return None;
    }
    let n = pts.len() as f64;
    let (mx, my) = (pts.iter().map(|p| p.0).sum::<f64>() / n, pts.iter().map(|p| p.1).sum::<f64>() / n);
    let sxx: f64 = pts.iter().map(|p| (p.0 - mx).powi(2)).sum();
    let sxy: f64 = pts.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    (sxx > 0.0).then(|| (sxy / sxx, pts.len()))
}

pub fn resolve(g: &Gauge, sc: &Scenario, now: DateTime<Utc>) -> GaugeStage {
    let mut flags = Vec::new();
    let mut obs: Vec<(DateTime<Utc>, f64)> = g.measurements.iter().filter(|r| good(r)).filter_map(|r| Some((t(r)?, r.stage_m))).collect();
    obs.sort_by_key(|o| o.0);
    obs.retain(|o| o.0 <= now + chrono::Duration::minutes(5));
    let latest = obs.last().copied();
    let stale = latest.is_none_or(|(ts, _)| (now - ts).num_seconds() as f64 > sc.max_age_min * 60.0);
    let horizon_s = sc.horizon_min.clamp(0.0, MAX_HORIZON_MIN) * 60.0;
    if sc.horizon_min > MAX_HORIZON_MIN {
        flags.push(format!("HORIZON_CAPPED: horizon limited to {MAX_HORIZON_MIN} min"));
    }
    let (mut trend_m_per_h, mut trend_points) = (None, None);
    let (stage, method) = match sc.kind {
        ScenarioType::PrescribedStage => match g.stage_m {
            Some(s) => (Some(s), "prescribed stage".to_string()),
            None => {
                flags.push("NO_STAGE: prescribed_stage scenario without stage_m".into());
                (None, "none".into())
            }
        },
        _ if latest.is_none() => {
            flags.push("NO_MEASUREMENTS: no valid readings".into());
            (None, "none".into())
        }
        _ if stale => {
            let (ts, _) = latest.unwrap();
            flags.push(format!("STALE: latest reading {ts} is older than {} min", sc.max_age_min));
            (None, "none".into())
        }
        ScenarioType::Live => (latest.map(|l| l.1), "latest reading".into()),
        ScenarioType::LiveTrend => {
            let (_, h) = latest.unwrap();
            match trend(&obs, sc.trend_window_min * 60.0) {
                Some((r, n)) => {
                    trend_m_per_h = Some(r * 3600.0);
                    trend_points = Some(n);
                    let r = if sc.rising_only { r.max(0.0) } else { r };
                    (Some(h + r * horizon_s), format!("latest + {}trend × {} min", if sc.rising_only { "rising-only " } else { "" }, horizon_s / 60.0))
                }
                None => {
                    flags.push(format!("TREND_INSUFFICIENT: < 3 readings over {} min; latest reading used", sc.trend_window_min));
                    (Some(h), "latest reading (no trend)".into())
                }
            }
        }
        ScenarioType::ExternalForecast => {
            let (ts, h) = latest.unwrap();
            let end = ts + chrono::Duration::seconds(horizon_s as i64);
            let fmax = g.forecast.iter().filter(|r| good(r)).filter_map(|r| Some((t(r)?, r.stage_m))).filter(|(ft, _)| *ft > ts && *ft <= end).map(|f| f.1).fold(f64::NAN, f64::max);
            if fmax.is_finite() {
                (Some(h.max(fmax)), format!("max(latest, provider forecast) over {} min", horizon_s / 60.0))
            } else {
                flags.push("NO_FORECAST: provider has no forecast in the horizon; latest reading used".into());
                (Some(h), "latest reading (no forecast)".into())
            }
        }
    };
    let stage = stage.map(|s| s + sc.what_if_rise_m);
    if sc.what_if_rise_m != 0.0 {
        flags.push(format!("WHAT_IF: {:+} m added to the scenario stage", sc.what_if_rise_m));
    }
    if g.baseline_stage_m.is_none() {
        flags.push("NO_BASELINE: no mean stage for the baseline water".into());
    }
    let base_h = g.baseline_stage_m.map(|b| g.gauge_zero_m + b);
    let peak_h = stage.map(|s| g.gauge_zero_m + s);
    GaugeStage {
        station_id: g.station_id.clone(),
        name: g.name.clone(),
        river: g.river.clone(),
        longitude: g.longitude,
        latitude: g.latitude,
        gauge_zero_m: g.gauge_zero_m,
        vertical_datum: g.vertical_datum.clone(),
        baseline_stage_m: g.baseline_stage_m,
        observed_stage_m: latest.map(|l| l.1),
        observed_at: latest.map(|l| l.0.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        trend_m_per_h,
        trend_points,
        stage_m: stage,
        method,
        base_h_m: base_h,
        peak_h_m: peak_h,
        usable: base_h.is_some() && peak_h.is_some(),
        flags,
        snapped_river: None,
        snap_m: None,
        flood_levels: g.flood_levels.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gauge(readings: &[(i64, f64)]) -> Gauge {
        Gauge {
            station_id: "g1".into(),
            name: None,
            river: None,
            longitude: 14.4,
            latitude: 50.0,
            gauge_zero_m: 186.51,
            vertical_datum: "Bpv".into(),
            baseline_stage_m: Some(0.67),
            stage_m: Some(7.82),
            measurements: readings
                .iter()
                .map(|&(min, v)| Reading { timestamp: (now() + chrono::Duration::minutes(min)).to_rfc3339(), stage_m: v, quality: None })
                .collect(),
            forecast: vec![],
            flood_levels: vec![],
            provider: None,
            url: None,
        }
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-29T12:00:00Z").unwrap().with_timezone(&Utc)
    }

    #[test]
    fn prescribed_is_gauge_zero_plus_stage() {
        let s = resolve(&gauge(&[]), &Scenario::default(), now());
        assert!((s.peak_h_m.unwrap() - 194.33).abs() < 1e-9);
        assert!((s.base_h_m.unwrap() - 187.18).abs() < 1e-9);
        assert!(s.usable);
    }

    #[test]
    fn trend_extrapolates_rising_only() {
        // +0.1 m per 10 min over 30 min → +0.6 m in 60 min.
        let g = gauge(&[(-30, 1.0), (-20, 1.1), (-10, 1.2), (0, 1.3)]);
        let sc = Scenario { kind: ScenarioType::LiveTrend, ..Default::default() };
        let s = resolve(&g, &sc, now());
        assert!((s.stage_m.unwrap() - 1.9).abs() < 1e-9, "{:?}", s.stage_m);
        assert!((s.trend_m_per_h.unwrap() - 0.6).abs() < 1e-9);
        // Falling: rising-only keeps the latest level.
        let g = gauge(&[(-30, 1.3), (-20, 1.2), (-10, 1.1), (0, 1.0)]);
        assert!((resolve(&g, &sc, now()).stage_m.unwrap() - 1.0).abs() < 1e-9);
        let both = Scenario { rising_only: false, ..sc };
        assert!((resolve(&g, &both, now()).stage_m.unwrap() - 0.4).abs() < 1e-9);
    }

    #[test]
    fn stale_and_insufficient_are_flagged() {
        let sc = Scenario { kind: ScenarioType::LiveTrend, ..Default::default() };
        let s = resolve(&gauge(&[(-200, 1.0)]), &sc, now());
        assert!(!s.usable && s.flags.iter().any(|f| f.starts_with("STALE")));
        let s = resolve(&gauge(&[(-5, 1.0), (0, 1.0)]), &sc, now());
        assert!(s.usable && s.flags.iter().any(|f| f.starts_with("TREND_INSUFFICIENT")));
    }
}
