//! Historical spatial validation (spec §8): land-only masks on one common grid
//! and evaluation region, independent permanent water removed from both.
//! Observations are evaluation inputs only; the prediction path never reads them.

use serde::Serialize;
use serde_json::{json, Value};

#[derive(Clone, Debug, Serialize)]
pub struct Metrics {
    pub tp_km2: f64,
    pub fp_km2: f64,
    pub fn_km2: f64,
    pub predicted_km2: f64,
    pub observed_km2: f64,
    pub evaluation_km2: f64,
    pub iou: Value,
    pub recall: Value,
    pub precision: Value,
    pub fnr: Value,
    /// (TP + FP) / (TP + FN), a multiplier.
    pub area_ratio: Value,
    /// area_ratio − 1: signed net area difference relative to the observed area.
    pub overestimation: Value,
}

/// num / den, or null with the reason when the denominator is zero.
fn ratio(num: f64, den: f64, what: &str) -> Value {
    if den > 0.0 {
        json!(num / den)
    } else {
        json!({ "value": null, "reason": format!("{what} is zero") })
    }
}

/// `region` = ROI ∩ observed AOI ∩ valid model extent ∩ reliably observed;
/// `water` = independent permanent water, removed from P and O.
pub fn metrics(pred: &[bool], obs: &[bool], region: &[bool], water: &[bool], cell_m2: f64) -> Metrics {
    let (mut tp, mut fp, mut fneg, mut eval) = (0usize, 0usize, 0usize, 0usize);
    for i in 0..pred.len() {
        if !region[i] || water[i] {
            continue;
        }
        eval += 1;
        match (pred[i], obs[i]) {
            (true, true) => tp += 1,
            (true, false) => fp += 1,
            (false, true) => fneg += 1,
            _ => {}
        }
    }
    let km = |c: usize| c as f64 * cell_m2 / 1e6;
    let (tp, fp, fneg) = (km(tp), km(fp), km(fneg));
    let ar = ratio(tp + fp, tp + fneg, "observed area");
    Metrics {
        tp_km2: tp,
        fp_km2: fp,
        fn_km2: fneg,
        predicted_km2: tp + fp,
        observed_km2: tp + fneg,
        evaluation_km2: km(eval),
        iou: ratio(tp, tp + fp + fneg, "union area"),
        recall: ratio(tp, tp + fneg, "observed area"),
        precision: ratio(tp, tp + fp, "predicted area"),
        fnr: ratio(fneg, tp + fneg, "observed area"),
        overestimation: ar.as_f64().map_or(ar.clone(), |a| json!(a - 1.0)),
        area_ratio: ar,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(p: &[u8], o: &[u8]) -> Metrics {
        let p: Vec<bool> = p.iter().map(|&x| x == 1).collect();
        let o: Vec<bool> = o.iter().map(|&x| x == 1).collect();
        let n = p.len();
        metrics(&p, &o, &vec![true; n], &vec![false; n], 1e6)
    }

    #[test]
    fn perfect_disjoint_partial_empty() {
        let m = run(&[1, 1, 0, 0], &[1, 1, 0, 0]);
        assert_eq!((m.iou.as_f64(), m.recall.as_f64(), m.precision.as_f64()), (Some(1.0), Some(1.0), Some(1.0)));
        let m = run(&[1, 1, 0, 0], &[0, 0, 1, 1]);
        assert_eq!((m.iou.as_f64(), m.recall.as_f64(), m.fnr.as_f64()), (Some(0.0), Some(0.0), Some(1.0)));
        // TP 1, FP 1, FN 2.
        let m = run(&[1, 1, 0, 0, 0], &[1, 0, 1, 1, 0]);
        assert_eq!(m.iou.as_f64(), Some(0.25));
        assert!((m.recall.as_f64().unwrap() - 1.0 / 3.0).abs() < 1e-12);
        assert_eq!(m.precision.as_f64(), Some(0.5));
        // Nothing observed: recall undefined, not 100%.
        let m = run(&[1, 0], &[0, 0]);
        assert!(m.recall.is_object() && m.recall["value"].is_null());
    }

    #[test]
    fn full_recall_half_iou_is_double_area() {
        let m = run(&[1, 1, 1, 1], &[1, 1, 0, 0]);
        assert_eq!((m.recall.as_f64(), m.iou.as_f64(), m.area_ratio.as_f64()), (Some(1.0), Some(0.5), Some(2.0)));
        assert_eq!(m.overestimation.as_f64(), Some(1.0));
    }

    #[test]
    fn permanent_water_and_region_excluded_from_both() {
        let p = vec![true, true, true, false];
        let o = vec![true, false, true, true];
        let water = vec![false, false, true, false];
        let region = vec![true, true, true, false];
        let m = metrics(&p, &o, &region, &water, 1e6);
        assert_eq!((m.tp_km2, m.fp_km2, m.fn_km2, m.evaluation_km2), (1.0, 1.0, 0.0, 2.0));
    }

    #[test]
    fn v5_recall_not_below_v4() {
        let o = vec![true, true, true, false, false, true];
        let v4 = vec![true, false, true, false, false, false];
        let v5: Vec<bool> = v4.iter().zip([false, true, false, true, false, false]).map(|(a, b)| *a || b).collect();
        let n = o.len();
        let r = |p: &[bool]| metrics(p, &o, &vec![true; n], &vec![false; n], 1.0).recall.as_f64().unwrap();
        assert!(r(&v5) >= r(&v4));
    }
}
