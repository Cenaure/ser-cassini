//! Water level per gauge for a scenario (spec §4.1): a prescribed stage, the
//! latest reading, a short linear trend, an external forecast, or the response to
//! catchment rainfall (`runoff`, not in the spec). Absolute levels are gauge zero +
//! stage; the vertical datum is not converted.
//!
//! Time-varying scenarios also give a stage series on the frame axis
//! (now + k · step), which the animation uses; the scenario stage is its maximum.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::runoff::{self, RainParams, Rating};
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
    /// Latest reading + the catchment's response to rain (past `antecedent_hours`
    /// and the forecast over the horizon): SCS-CN → Nash cascade → rating curve.
    Rainfall,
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
    /// Time between animation frames, min; 0 = automatic (10 min … 1 day, ≤ 24 frames).
    pub step_min: f64,
    /// Rainfall scenario inputs.
    pub rainfall: RainParams,
}

impl Default for Scenario {
    fn default() -> Self {
        Self {
            kind: ScenarioType::default(),
            horizon_min: 60.0,
            trend_window_min: 30.0,
            rising_only: true,
            max_age_min: 90.0,
            what_if_rise_m: 0.0,
            step_min: 0.0,
            rainfall: RainParams::default(),
        }
    }
}

/// The longest trend extrapolation accepted.
pub const MAX_HORIZON_MIN: f64 = 360.0;
/// The longest forecast / rainfall horizon (7 days).
pub const MAX_FORECAST_HORIZON_MIN: f64 = 10_080.0;
/// At most this many frames after the first.
pub const MAX_FRAMES: usize = 48;
/// Automatic frame steps, min: the first giving ≤ 24 frames.
const NICE_STEPS_MIN: [f64; 12] = [10.0, 15.0, 20.0, 30.0, 60.0, 120.0, 180.0, 240.0, 360.0, 480.0, 720.0, 1440.0];

impl Scenario {
    pub fn max_horizon_min(&self) -> f64 {
        match self.kind {
            ScenarioType::LiveTrend => MAX_HORIZON_MIN,
            _ => MAX_FORECAST_HORIZON_MIN,
        }
    }

    /// Frame step, min, and the number of steps after "now".
    pub fn frames(&self) -> (f64, usize) {
        let h = self.horizon_min.clamp(0.0, self.max_horizon_min());
        let auto = NICE_STEPS_MIN.iter().copied().find(|&st| h / st <= 24.0).unwrap_or(h / MAX_FRAMES as f64);
        let mut step = if self.step_min > 0.0 { self.step_min } else { auto };
        if h / step > MAX_FRAMES as f64 {
            step = h / MAX_FRAMES as f64;
        }
        (step, if h > 0.0 { (h / step).ceil() as usize } else { 0 })
    }
}

/// One point of a gauge's stage series.
#[derive(Clone, Debug, Serialize)]
pub struct SeriesPoint {
    pub time: String,
    /// Scenario stage above the gauge zero (what-if included), m.
    pub stage_m: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discharge_m3s: Option<f64>,
    /// Catchment rain since the previous point, mm (rainfall scenario).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rain_mm: Option<f64>,
}

/// What the rainfall scenario computed for a gauge.
#[derive(Clone, Debug, Serialize)]
pub struct RainSummary {
    pub catchment_km2: f64,
    pub catchment_center: Option<[f64; 2]>,
    pub antecedent_mm: f64,
    pub forecast_mm: f64,
    pub excess_mm: f64,
    pub snow_cm: f64,
    pub curve_number: f64,
    pub nash_n: i32,
    pub nash_k_h: f64,
    pub rating_points: usize,
    pub discharge_now_m3s: f64,
    pub peak_discharge_m3s: f64,
    pub peak_at: String,
    /// Hourly catchment rain from `antecedent_hours` before now to the horizon: [RFC 3339 hour end, mm].
    pub hourly: Vec<(String, f64)>,
}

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
    /// Stage on the frame axis (time-varying scenarios); empty = constant.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub series: Vec<SeriesPoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rain: Option<RainSummary>,
}

impl GaugeStage {
    /// Scenario stage at frame k (the constant stage without a series).
    pub fn stage_at(&self, k: usize) -> Option<f64> {
        if self.series.is_empty() {
            self.stage_m
        } else {
            self.series.get(k).or(self.series.last()).map(|p| p.stage_m)
        }
    }
}

fn rfc(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Linear interpolation in a time-sorted series; constant beyond its ends.
fn interp(pts: &[(DateTime<Utc>, f64)], t: DateTime<Utc>) -> Option<f64> {
    let (first, last) = (pts.first()?, pts.last()?);
    if t <= first.0 {
        return Some(first.1);
    }
    if t >= last.0 {
        return Some(last.1);
    }
    let j = pts.windows(2).position(|w| t <= w[1].0)?;
    let ((ta, a), (tb, b)) = (pts[j], pts[j + 1]);
    let f = (t - ta).num_seconds() as f64 / (tb - ta).num_seconds().max(1) as f64;
    Some(a + f * (b - a))
}

/// Rainfall response series of a gauge whose latest reading is `h` (stage m).
fn rain_series(g: &Gauge, sc: &Scenario, now: DateTime<Utc>, h: f64, flags: &mut Vec<String>) -> Option<(Vec<SeriesPoint>, RainSummary)> {
    let rating = Rating::new(&g.rating, g.discharge_m3s.map(|q| [h, q]));
    let Some(rating) = rating else {
        flags.push("NO_RATING: fewer than 2 stage–discharge pairs; rainfall not counted, latest reading used".into());
        return None;
    };
    let (step, k) = sc.frames();
    let horizon_h = step * k as f64 / 60.0;
    let hydro = match runoff::simulate(g, &sc.rainfall, now, horizon_h) {
        Ok(x) => x,
        Err(e) => {
            flags.push(e);
            return None;
        }
    };
    let q_now = g.discharge_m3s.unwrap_or_else(|| rating.discharge(h));
    let r_now = hydro.q_at(now);
    let mut pts = Vec::with_capacity(k + 1);
    for i in 0..=k {
        let t = now + Duration::seconds((i as f64 * step * 60.0) as i64);
        let mut q = q_now + hydro.q_at(t) - r_now;
        if sc.rising_only {
            q = q.max(q_now);
        }
        q = q.max(0.05 * q_now);
        let stage = h + rating.stage(q) - rating.stage(q_now);
        let prev = now + Duration::seconds(((i as f64 - 1.0) * step * 60.0) as i64);
        pts.push(SeriesPoint { time: rfc(t), stage_m: stage, discharge_m3s: Some((q * 10.0).round() / 10.0), rain_mm: Some(if i == 0 { 0.0 } else { hydro.rain_between(prev, t) }) });
    }
    let q_peak = pts.iter().filter_map(|p| p.discharge_m3s).fold(0.0, f64::max);
    if q_peak > 1.2 * rating.max_q() {
        flags.push(format!(
            "RATING_EXTRAPOLATED: peak {q_peak:.0} m³/s is beyond the highest stage–discharge pair ({:.0} m³/s); stage extrapolated (h ∝ √Q), weirs and floodplain storage not represented",
            rating.max_q()
        ));
    }
    if hydro.snow_cm >= 1.0 {
        flags.push(format!("SNOW: {:.0} cm of snowfall in the catchment window not counted (melt not modelled)", hydro.snow_cm));
    }
    if hydro.hours_with_data < hydro.rain_mm.len() / 2 {
        flags.push(format!("RAIN_DATA_PARTIAL: provider rainfall for {} of {} hours", hydro.hours_with_data, hydro.rain_mm.len()));
    }
    let peak = pts.iter().max_by(|a, b| a.stage_m.total_cmp(&b.stage_m)).unwrap();
    let summary = RainSummary {
        catchment_km2: g.catchment_km2.unwrap_or_default(),
        catchment_center: g.catchment_center,
        antecedent_mm: (hydro.antecedent_mm * 10.0).round() / 10.0,
        forecast_mm: (hydro.forecast_mm * 10.0).round() / 10.0,
        excess_mm: (hydro.excess_mm * 10.0).round() / 10.0,
        snow_cm: (hydro.snow_cm * 10.0).round() / 10.0,
        curve_number: sc.rainfall.curve_number,
        nash_n: runoff::NASH_N,
        nash_k_h: (hydro.k_h * 10.0).round() / 10.0,
        rating_points: rating.len(),
        discharge_now_m3s: (q_now * 10.0).round() / 10.0,
        peak_discharge_m3s: peak.discharge_m3s.unwrap_or_default(),
        peak_at: peak.time.clone(),
        hourly: hydro.rain_mm.iter().enumerate().map(|(i, mm)| (rfc(hydro.t0 + Duration::hours(i as i64)), (mm * 100.0).round() / 100.0)).collect(),
    };
    Some((pts, summary))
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
    let max_h = sc.max_horizon_min();
    let horizon_s = sc.horizon_min.clamp(0.0, max_h) * 60.0;
    if sc.horizon_min > max_h {
        flags.push(format!("HORIZON_CAPPED: horizon limited to {max_h} min"));
    }
    let (step_min, n_steps) = sc.frames();
    let axis: Vec<DateTime<Utc>> = (0..=n_steps).map(|i| now + Duration::seconds((i as f64 * step_min * 60.0) as i64)).collect();
    let (mut trend_m_per_h, mut trend_points) = (None, None);
    let mut series: Vec<SeriesPoint> = Vec::new();
    let mut rain = None;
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
                    series = axis.iter().map(|t| SeriesPoint { time: rfc(*t), stage_m: h + r * (*t - now).num_seconds() as f64, discharge_m3s: None, rain_mm: None }).collect();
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
            let fc: Vec<(DateTime<Utc>, f64)> = g.forecast.iter().filter(|r| good(r)).filter_map(|r| Some((t(r)?, r.stage_m))).filter(|(ft, _)| *ft > ts && *ft <= end).collect();
            let fmax = fc.iter().map(|f| f.1).fold(f64::NAN, f64::max);
            if fmax.is_finite() {
                let mut pts = vec![(ts, h)];
                pts.extend(fc.iter().copied());
                let mut hi = f64::NEG_INFINITY;
                series = axis
                    .iter()
                    .map(|t| {
                        let mut v = interp(&pts, *t).unwrap_or(h);
                        if sc.rising_only {
                            hi = hi.max(v);
                            v = hi;
                        }
                        SeriesPoint { time: rfc(*t), stage_m: v, discharge_m3s: None, rain_mm: None }
                    })
                    .collect();
                (Some(h.max(fmax)), format!("max(latest, provider forecast) over {} min", horizon_s / 60.0))
            } else {
                flags.push("NO_FORECAST: provider has no forecast in the horizon; latest reading used".into());
                (Some(h), "latest reading (no forecast)".into())
            }
        }
        ScenarioType::Rainfall => {
            let (_, h) = latest.unwrap();
            match rain_series(g, sc, now, h, &mut flags) {
                Some((pts, summary)) => {
                    let peak = pts.iter().map(|p| p.stage_m).fold(h, f64::max);
                    series = pts;
                    rain = Some(summary);
                    (Some(peak), format!("latest + rainfall response (SCS-CN {}, Nash cascade, rating curve) over {} min", sc.rainfall.curve_number, horizon_s / 60.0))
                }
                None => (Some(h), "latest reading (rainfall not counted)".into()),
            }
        }
    };
    let stage = stage.map(|s| s + sc.what_if_rise_m);
    for p in &mut series {
        p.stage_m += sc.what_if_rise_m;
    }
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
        series,
        rain,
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
            catchment_km2: None,
            catchment_center: None,
            rating: vec![],
            discharge_m3s: None,
            rainfall: vec![],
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
