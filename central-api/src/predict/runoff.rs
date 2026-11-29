//! Rainfall → river stage for the rainfall scenario (not in the V4/V5 spec; a
//! lumped, uncalibrated screening model):
//!
//! 1. catchment-mean hourly rain (Open-Meteo, `crate::rainfall`) over the
//!    antecedent window and the horizon, scaled / topped up by the request;
//! 2. SCS curve number: cumulative rain → cumulative direct runoff (losses and
//!    initial abstraction 0.2 S), hourly excess rain;
//! 3. Nash cascade unit hydrograph (n = 3 reservoirs, k = 0.54 · A^0.37 h: ~6 h
//!    peak lag at 100 km², ~2 days at the Vltava in Prague) → direct runoff, m³/s;
//! 4. the change of that runoff since "now" is added to the observed discharge
//!    (what fell before now is already in the river), and the gauge's own
//!    stage–discharge pairs (ČHMÚ: dry-weather, mean, flood degrees + the live
//!    reading) turn discharge into stage, anchored at the latest reading.
//!
//! Reservoirs (the Vltava cascade), snowmelt, channel routing between gauges and
//! groundwater are ignored.

use chrono::{DateTime, Duration, DurationRound, Utc};
use serde::{Deserialize, Serialize};

use crate::gauges::Gauge;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RainParams {
    /// Multiplier on the forecast rain (after now).
    pub scale: f64,
    /// What-if storm: catchment-mean mm added, spread evenly over `extra_hours` from now.
    pub extra_mm: f64,
    pub extra_hours: f64,
    /// Catchment-mean mm per hour from now, replacing the forecast (then 0 beyond it).
    pub hourly_mm: Vec<f64>,
    /// SCS curve number (wet antecedent conditions ≈ 85, dry ≈ 60).
    pub curve_number: f64,
    /// Rain counted before now, h (soil wetting and the wave already on its way).
    pub antecedent_hours: f64,
}

impl Default for RainParams {
    fn default() -> Self {
        Self { scale: 1.0, extra_mm: 0.0, extra_hours: 24.0, hourly_mm: Vec::new(), curve_number: 75.0, antecedent_hours: 72.0 }
    }
}

impl RainParams {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!((0.0..=10.0).contains(&self.scale), "scenario.rainfall.scale must be 0…10");
        anyhow::ensure!((0.0..=1000.0).contains(&self.extra_mm), "scenario.rainfall.extra_mm must be 0…1000");
        anyhow::ensure!(self.extra_hours >= 1.0 && self.extra_hours <= 240.0, "scenario.rainfall.extra_hours must be 1…240");
        anyhow::ensure!((30.0..=98.0).contains(&self.curve_number), "scenario.rainfall.curve_number must be 30…98");
        anyhow::ensure!((0.0..=720.0).contains(&self.antecedent_hours), "scenario.rainfall.antecedent_hours must be 0…720");
        anyhow::ensure!(self.hourly_mm.len() <= 24 * 16 && self.hourly_mm.iter().all(|v| v.is_finite() && (0.0..=200.0).contains(v)), "scenario.rainfall.hourly_mm: ≤ 384 values of 0…200 mm");
        Ok(())
    }
}

pub const NASH_N: i32 = 3;

/// Nash storage constant, h, for a catchment area in km².
pub fn nash_k_h(area_km2: f64) -> f64 {
    (0.54 * area_km2.powf(0.37)).clamp(1.0, 72.0)
}

/// Unit hydrograph per hour (sums to 1), long enough for 99.9 % of the volume.
pub fn unit_hydrograph(k_h: f64) -> Vec<f64> {
    let len = (12.0 * k_h).ceil() as usize + 2;
    let w: Vec<f64> = (0..len).map(|d| { let t = d as f64 + 0.5; t.powi(NASH_N - 1) * (-t / k_h).exp() }).collect();
    let s: f64 = w.iter().sum();
    w.into_iter().map(|x| x / s).collect()
}

/// SCS-CN excess rain per step from rain per step (mm), cumulative from the first step.
pub fn scs_excess(rain: &[f64], cn: f64) -> Vec<f64> {
    let s = 25400.0 / cn - 254.0;
    let ia = 0.2 * s;
    let q = |p: f64| if p > ia { (p - ia).powi(2) / (p - ia + s) } else { 0.0 };
    let mut cum = 0.0;
    let mut prev = 0.0;
    rain.iter()
        .map(|r| {
            cum += r.max(0.0);
            let now = q(cum);
            let e = now - prev;
            prev = now;
            e
        })
        .collect()
}

/// Monotone stage–discharge relation, piecewise linear in √Q (open-channel
/// rating curves are close to h ∝ Q^0.5 at high flows), extrapolated linearly in √Q.
#[derive(Clone, Debug)]
pub struct Rating {
    /// (√Q, stage m), both strictly increasing.
    pts: Vec<(f64, f64)>,
}

impl Rating {
    /// From [stage, Q] pairs; `anchor` (the live pair) wins over published pairs that contradict it.
    pub fn new(pairs: &[[f64; 2]], anchor: Option<[f64; 2]>) -> Option<Self> {
        let mut p: Vec<[f64; 2]> = pairs.iter().copied().filter(|[h, q]| h.is_finite() && q.is_finite() && *q > 0.0).collect();
        if let Some([ha, qa]) = anchor.filter(|[h, q]| h.is_finite() && q.is_finite() && *q > 0.0) {
            p.retain(|[h, q]| (q < &qa && h < &ha) || (q > &qa && h > &ha));
            p.push([ha, qa]);
        }
        p.sort_by(|a, b| a[1].total_cmp(&b[1]));
        let mut pts: Vec<(f64, f64)> = Vec::new();
        for [h, q] in p {
            if pts.last().is_none_or(|&(sq, sh)| q.sqrt() > sq + 1e-9 && h > sh + 1e-6) {
                pts.push((q.sqrt(), h));
            }
        }
        (pts.len() >= 2).then_some(Self { pts })
    }

    fn seg(&self, x: f64, key: impl Fn(&(f64, f64)) -> f64) -> usize {
        let n = self.pts.len();
        (0..n - 1).find(|&i| x <= key(&self.pts[i + 1])).unwrap_or(n - 2)
    }

    pub fn stage(&self, q: f64) -> f64 {
        let x = q.max(0.0).sqrt();
        let i = self.seg(x, |p| p.0);
        let ((x0, h0), (x1, h1)) = (self.pts[i], self.pts[i + 1]);
        h0 + (x - x0) * (h1 - h0) / (x1 - x0)
    }

    pub fn discharge(&self, h: f64) -> f64 {
        let i = self.seg(h, |p| p.1);
        let ((x0, h0), (x1, h1)) = (self.pts[i], self.pts[i + 1]);
        (x0 + (h - h0) * (x1 - x0) / (h1 - h0)).max(0.0).powi(2)
    }

    pub fn len(&self) -> usize {
        self.pts.len()
    }

    /// Highest discharge of the pairs, m³/s.
    pub fn max_q(&self) -> f64 {
        self.pts.last().map_or(0.0, |p| p.0 * p.0)
    }
}

/// Direct runoff of the catchment on an hourly axis.
#[derive(Clone, Debug)]
pub struct Hydro {
    /// Time of index 0 (whole hour); index i is t0 + i h.
    pub t0: DateTime<Utc>,
    /// Rain in the hour ending at index i, mm (after scale / what-if).
    pub rain_mm: Vec<f64>,
    /// Direct runoff at index i, m³/s.
    pub q_m3s: Vec<f64>,
    pub k_h: f64,
    pub antecedent_mm: f64,
    pub forecast_mm: f64,
    pub excess_mm: f64,
    pub snow_cm: f64,
    /// Hours of the window with provider data.
    pub hours_with_data: usize,
}

impl Hydro {
    /// Runoff at time t, linear between hours (clamped to the axis).
    pub fn q_at(&self, t: DateTime<Utc>) -> f64 {
        let x = ((t - self.t0).num_seconds() as f64 / 3600.0).clamp(0.0, (self.q_m3s.len() - 1) as f64);
        let i = (x.floor() as usize).min(self.q_m3s.len() - 1);
        let j = (i + 1).min(self.q_m3s.len() - 1);
        self.q_m3s[i] + (x - i as f64) * (self.q_m3s[j] - self.q_m3s[i])
    }

    /// Rain in (a, b], mm.
    pub fn rain_between(&self, a: DateTime<Utc>, b: DateTime<Utc>) -> f64 {
        (0..self.rain_mm.len())
            .filter(|&i| {
                let end = self.t0 + Duration::hours(i as i64);
                end > a && end <= b
            })
            .map(|i| self.rain_mm[i])
            .sum()
    }
}

/// Runs the catchment model from `now − antecedent` to `now + horizon`.
pub fn simulate(g: &Gauge, rp: &RainParams, now: DateTime<Utc>, horizon_h: f64) -> Result<Hydro, String> {
    let area = g.catchment_km2.filter(|a| *a > 0.0).ok_or("NO_CATCHMENT: gauge has no catchment area; rainfall not counted")?;
    let hour = now.duration_trunc(Duration::hours(1)).unwrap_or(now);
    let t0 = hour - Duration::hours(rp.antecedent_hours.ceil() as i64);
    let len = (rp.antecedent_hours.ceil() + horizon_h.ceil()) as usize + 2;
    let mut rain = vec![0.0; len];
    let mut has = vec![false; len];
    let mut snow = 0.0;
    for r in &g.rainfall {
        let Ok(t) = DateTime::parse_from_rfc3339(&r.timestamp) else { continue };
        let i = (t.with_timezone(&Utc) - t0).num_seconds() as f64 / 3600.0;
        if i < 0.0 || i.round() as usize >= len || !r.mm.is_finite() {
            continue;
        }
        let i = i.round() as usize;
        rain[i] = r.mm.max(0.0);
        has[i] = true;
        snow += r.snow_cm.unwrap_or(0.0);
    }
    let idx_now = (hour - t0).num_hours() as usize;
    let hours_with_data = has.iter().filter(|h| **h).count();
    if hours_with_data == 0 && rp.hourly_mm.is_empty() && rp.extra_mm == 0.0 {
        return Err("NO_RAIN_DATA: no rainfall for the catchment; latest reading used".into());
    }
    for (i, r) in rain.iter_mut().enumerate().skip(idx_now + 1) {
        *r = if rp.hourly_mm.is_empty() { *r * rp.scale } else { rp.hourly_mm.get(i - idx_now - 1).copied().unwrap_or(0.0) };
    }
    let extra_n = rp.extra_hours.round().max(1.0) as usize;
    if rp.extra_mm > 0.0 {
        for r in rain.iter_mut().skip(idx_now + 1).take(extra_n) {
            *r += rp.extra_mm / extra_n as f64;
        }
    }
    let excess = scs_excess(&rain, rp.curve_number);
    let k_h = nash_k_h(area);
    let uh = unit_hydrograph(k_h);
    // mm over km² per hour → m³/s: 1 mm · 1 km² = 1000 m³.
    let c = area * 1000.0 / 3600.0;
    let mut q = vec![0.0; len];
    for (i, e) in excess.iter().enumerate().filter(|(_, e)| **e > 0.0) {
        for (d, u) in uh.iter().enumerate() {
            if i + d >= len {
                break;
            }
            q[i + d] += e * c * u;
        }
    }
    Ok(Hydro {
        t0,
        antecedent_mm: rain[..=idx_now.min(len - 1)].iter().sum(),
        forecast_mm: rain[(idx_now + 1).min(len)..].iter().sum(),
        excess_mm: excess.iter().sum(),
        rain_mm: rain,
        q_m3s: q,
        k_h,
        snow_cm: snow,
        hours_with_data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rating_matches_prague_2002() {
        // ČHMÚ Praha-Chuchle pairs (dry, mean, SPA1–4); 2002 peak ≈ 5160 m³/s at 7.82 m.
        let pairs = [[0.45, 47.4], [0.67, 134.0], [1.28, 450.0], [2.24, 1000.0], [3.06, 1500.0], [5.61, 3150.0]];
        let r = Rating::new(&pairs, None).unwrap();
        assert!((r.stage(5160.0) - 7.82).abs() < 0.3, "{}", r.stage(5160.0));
        assert!((r.stage(1000.0) - 2.24).abs() < 1e-9);
        assert!((r.discharge(r.stage(777.0)) - 777.0).abs() < 1e-6);
        // A contradicting live pair replaces the published ones around it.
        let r = Rating::new(&pairs, Some([0.43, 41.8])).unwrap();
        assert!((r.stage(41.8) - 0.43).abs() < 1e-9);
    }

    #[test]
    fn scs_and_unit_hydrograph_conserve_volume() {
        let uh = unit_hydrograph(nash_k_h(26_729.0));
        assert!((uh.iter().sum::<f64>() - 1.0).abs() < 1e-12);
        let peak = uh.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0;
        assert!((40..=52).contains(&peak), "peak lag {peak} h");
        // CN 75 (S = 84.7 mm, Ia = 16.9 mm): 100 mm → 41.1 mm of runoff, none below Ia.
        let e = scs_excess(&[10.0; 10], 75.0);
        assert!((e.iter().sum::<f64>() - 41.1).abs() < 0.1);
        assert_eq!(e[0], 0.0);
    }
}
