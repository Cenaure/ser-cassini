//! River flood prediction: DETECTOR V4 / V5 static inundation screening
//! (`docs/DETECTOR_V4_V5_SPEC.md`, safety-first revision).
//!
//! Gauge water levels (live, trend, forecast or prescribed) → longitudinal stage
//! profile along the gauged OSM rivers → V4 moderate (connected bathtub on a
//! corrected terrain) and HAND screening → V5 = V4 ∪ HAND, the default exclusion
//! envelope → mutually exclusive zones (red V4, orange HAND-only, green, gray
//! unknown). Static and stage-conditioned: no discharge, arrival time or velocity.
//! Not operationally validated; the green zone is not certified safe.

pub mod export;
pub mod model;
pub mod profile;
pub mod runoff;
pub mod stage;
pub mod terrain;
pub mod validate;

use std::{collections::HashMap, fs, path::Path};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use self::{
    model::{Masks, Zone, PARAMS},
    profile::{Anchor, KdTree, Profile, River},
    stage::{GaugeStage, Scenario},
    terrain::TerrainInfo,
};
use crate::{
    evac::{grid::GridSpec, CityData},
    gauges::Gauge,
    layers,
    osm::RiverWay,
};

pub const MODEL_VERSION: &str = "v5";
pub const EXCLUSION_POLICY: &str = "v5_union_strict";

/// Gauge snapped farther than this from its river is not used.
const MAX_SNAP_M: f64 = 500.0;
/// Cells whose nearest river is an ungauged one, within this distance (the V4
/// correction corridor), are outside the reliable coverage K.
const UNGAUGED_CORRIDOR_M: f64 = 1000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GaugeSource {
    /// Live gauges in and around the city (ČHMÚ, PEGELONLINE) plus `gauges`.
    #[default]
    Auto,
    /// Only the gauges in the request.
    Request,
}

/// A prediction request (POST /api/prediction body, also `flood.prediction` of an evacuation).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Request {
    pub gauge_source: GaugeSource,
    /// Extra or replacement gauges (same station_id replaces a provider gauge).
    pub gauges: Vec<Gauge>,
    /// Scenario stage (m above gauge zero) per station_id; sets `stage_m`.
    pub stages: HashMap<String, f64>,
    /// station_ids to leave out.
    pub exclude: Vec<String>,
    pub scenario: Scenario,
    /// River centerlines (GeoJSON LineString/MultiLineString, flow direction)
    /// replacing the OSM rivers.
    pub river: Option<Value>,
    /// Refuse to run with unverified vertical datums or a terrain other than GEDTM30.
    pub strict: bool,
    /// Area for the reported areas [min_lon, min_lat, max_lon, max_lat]; default the city.
    pub aoi: Option<[f64; 4]>,
    /// "Now" for live scenarios (RFC 3339), default the current time.
    pub reference_time: Option<String>,
    /// Also compute animation frames: the flood at each step of the gauges' stage
    /// series (time-varying scenarios) or a ramp from the baseline (prescribed).
    pub animate: bool,
}

impl Request {
    pub fn validate(&self) -> Result<()> {
        let s = &self.scenario;
        if !(s.horizon_min >= 0.0 && s.trend_window_min > 0.0 && s.max_age_min > 0.0) {
            bail!("scenario: horizon_min ≥ 0, trend_window_min > 0 and max_age_min > 0 required");
        }
        if !(s.step_min >= 0.0) {
            bail!("scenario.step_min must be ≥ 0 (0 = automatic)");
        }
        s.rainfall.validate()?;
        if !(-10.0..=15.0).contains(&s.what_if_rise_m) {
            bail!("scenario.what_if_rise_m must be within −10…15 m");
        }
        for (id, v) in &self.stages {
            if !v.is_finite() || !(-5.0..=30.0).contains(v) {
                bail!("stages.{id}: stage must be −5…30 m above the gauge zero");
            }
        }
        if let Some(a) = self.aoi {
            if !(a[0] < a[2] && a[1] < a[3]) {
                bail!("aoi must be min_lon,min_lat,max_lon,max_lat");
            }
        }
        if let Some(t) = &self.reference_time {
            DateTime::parse_from_rfc3339(t).context("reference_time")?;
        }
        Ok(())
    }
}

/// Gauges for a request: providers (when `auto`) merged with the request's own,
/// stage overrides applied, exclusions removed. Network access happens here only.
pub fn resolve_gauges(req: &Request, bbox: [f64; 4]) -> (Vec<Gauge>, Vec<String>) {
    let mut notes = Vec::new();
    let mut out: Vec<Gauge> = if req.gauge_source == GaugeSource::Auto {
        let m = 0.05;
        let (g, n) = crate::gauges::for_bbox([bbox[0] - m, bbox[1] - m, bbox[2] + m, bbox[3] + m]);
        notes = n;
        g
    } else {
        Vec::new()
    };
    for g in &req.gauges {
        out.retain(|o| o.station_id != g.station_id);
        out.push(g.clone());
    }
    out.retain(|g| !req.exclude.contains(&g.station_id));
    for g in &mut out {
        if let Some(&s) = req.stages.get(&g.station_id) {
            g.stage_m = Some(s);
        }
    }
    if req.scenario.kind == stage::ScenarioType::Rainfall {
        let rp = &req.scenario.rainfall;
        if rp.hourly_mm.is_empty() || rp.antecedent_hours > 0.0 {
            crate::rainfall::fill(&mut out, rp.antecedent_hours, req.scenario.horizon_min, &mut notes);
        }
    }
    (out, notes)
}

/// Static inputs of the predictor for one city.
pub struct Base {
    pub grid: GridSpec,
    pub bbox: [f64; 4],
    pub z: Vec<f32>,
    /// `percentile_filter(z, 5, 25)`, static per terrain.
    pub q: Vec<f32>,
    pub terrain: TerrainInfo,
    pub rivers: Vec<River>,
    pub rivers_hash: String,
    pub permanent_water: Vec<bool>,
    pub png_size: (u32, u32),
    pub notes: Vec<String>,
}

pub const RIVERS_FILE: &str = "rivers_osm.json";

/// GEDTM30 clip for a city: `<city dir>/gedtm30.tif`, else `GEDTM30_PATH`.
fn gedtm30_path(cfg: &layers::Config) -> Option<std::path::PathBuf> {
    let local = cfg.path("gedtm30.tif");
    if local.exists() {
        return Some(local);
    }
    std::env::var("GEDTM30_PATH").ok().map(Into::into).filter(|p: &std::path::PathBuf| p.exists())
}

impl Base {
    pub fn build(cfg: &layers::Config, city: &CityData) -> Result<Self> {
        let g = city.grid.clone();
        let mut notes = Vec::new();
        let valid_dem = city.dem.iter().filter(|v| v.is_finite()).count().max(1);
        let gedtm = match gedtm30_path(cfg) {
            Some(p) => match terrain::GeoRaster::read(&p) {
                Ok(mut r) => {
                    let mut z = r.resample(&g);
                    // Verify units against the Copernicus DEM: GEDTM30 exports can carry a
                    // 0.1 scale tag while already holding metres (spec §3.1).
                    let med = |a: &[f32]| {
                        let mut d: Vec<f32> = a.iter().zip(&city.dem).filter(|(x, y)| x.is_finite() && y.is_finite()).map(|(x, y)| x - y).collect();
                        if d.is_empty() {
                            return f32::NAN;
                        }
                        let k = d.len() / 2;
                        *d.select_nth_unstable_by(k, f32::total_cmp).1
                    };
                    let off = med(&z);
                    if off.abs() > 30.0 && r.encoding.scale != 1.0 {
                        r.unscale();
                        let z_raw = r.resample(&g);
                        let off_raw = med(&z_raw);
                        if off_raw.abs() <= 30.0 {
                            notes.push(format!(
                                "GEDTM30 clip carries scale {} but its values are metres (median difference to Copernicus DEM {off:.0} m scaled, {off_raw:.1} m unscaled): scale ignored",
                                r.encoding.scale
                            ));
                            r.encoding.scale = 1.0;
                            r.encoding.offset = 0.0;
                            z = z_raw;
                        }
                    }
                    let off = med(&z);
                    if !(off.abs() <= 30.0) {
                        bail!("GEDTM30 clip {}: units unverified (median difference to Copernicus DEM {off} m)", p.display());
                    }
                    notes.push(format!("GEDTM30 units checked: median GEDTM30 − Copernicus DEM = {off:.1} m"));
                    let cover = z.iter().filter(|v| v.is_finite()).count() as f64 / valid_dem as f64;
                    if cover < 0.5 {
                        notes.push(format!("GEDTM30 clip {} covers only {:.0}% of the city; not used", p.display(), cover * 100.0));
                        None
                    } else {
                        let info = TerrainInfo {
                            dataset: "GEDTM30 (OpenLandMap global ensemble DTM, 1 arc-second)".into(),
                            path: Some(p.display().to_string()),
                            vertical_datum: "EGM2008".into(),
                            bare_earth: true,
                            encoding: Some(r.encoding.clone()),
                            resampling: format!("bilinear onto the {} m UTM working grid (EPSG:{})", g.cell, g.utm.epsg()),
                            hash: terrain::fnv1a(&fs::read(&p)?),
                        };
                        Some((z, info))
                    }
                }
                Err(e) => {
                    notes.push(format!("GEDTM30 clip {} unreadable: {e:#}", p.display()));
                    None
                }
            },
            None => None,
        };
        let (z, terrain) = gedtm.unwrap_or_else(|| {
            let hash = fs::read(cfg.path("terrain_dem.tif")).map(|b| terrain::fnv1a(&b)).unwrap_or_default();
            (
                city.dem.clone(),
                TerrainInfo {
                    dataset: "Copernicus DEM GLO-30 (CDSE) — substitute for GEDTM30".into(),
                    path: Some(cfg.path("terrain_dem.tif").display().to_string()),
                    vertical_datum: "EGM2008".into(),
                    bare_earth: false,
                    encoding: None,
                    resampling: format!("bilinear onto the {} m UTM working grid (EPSG:{})", g.cell, g.utm.epsg()),
                    hash,
                },
            )
        });
        let q = model::percentile_filter(&g, &z, PARAMS.terrain_filter_window_cells, PARAMS.terrain_filter_percentile);
        let raw = fs::read(cfg.path(RIVERS_FILE)).with_context(|| format!("missing {RIVERS_FILE}; fetch the rivers first"))?;
        let ways: Vec<RiverWay> = serde_json::from_slice(&raw)?;
        let rivers = profile::main_stems(&ways, &g);
        println!("  predict: terrain {}, {} river stems from {} OSM ways", terrain.dataset, rivers.len(), ways.len());
        Ok(Self {
            grid: g,
            bbox: city.bbox,
            z,
            q,
            terrain,
            rivers,
            rivers_hash: terrain::fnv1a(&raw),
            permanent_water: city.reference_water.clone(),
            png_size: city.png_size,
            notes,
        })
    }
}

/// Lines from GeoJSON (LineString / MultiLineString, any wrapper) → rivers.
fn rivers_from_geojson(v: &Value, g: &GridSpec) -> Result<Vec<River>> {
    let mut ways = Vec::new();
    fn walk(v: &Value, name: Option<String>, out: &mut Vec<RiverWay>) -> Result<()> {
        let line = |c: &Value| -> Result<Vec<[f64; 2]>> {
            c.as_array()
                .context("line coordinates")?
                .iter()
                .map(|p| Ok([p[0].as_f64().context("lon")?, p[1].as_f64().context("lat")?]))
                .collect()
        };
        match v["type"].as_str() {
            Some("FeatureCollection") => {
                for f in v["features"].as_array().context("features")? {
                    walk(f, None, out)?;
                }
            }
            Some("Feature") => walk(&v["geometry"], v["properties"]["name"].as_str().map(String::from), out)?,
            Some("LineString") => out.push(RiverWay { id: out.len() as i64, name, pts: line(&v["coordinates"])? }),
            Some("MultiLineString") => {
                for c in v["coordinates"].as_array().context("coordinates")? {
                    out.push(RiverWay { id: out.len() as i64, name: name.clone(), pts: line(c)? });
                }
            }
            other => bail!("river GeoJSON: unsupported type {other:?} (need LineString/MultiLineString)"),
        }
        Ok(())
    }
    walk(v, None, &mut ways)?;
    Ok(profile::main_stems(&ways, g))
}

/// Result of one prediction on the working grid.
pub struct Prediction {
    pub masks: Masks,
    pub zones: Vec<Zone>,
    /// Stage used for V4 (peak + margin), for the WSE of flooded cells.
    pub stage_used: Vec<f32>,
    pub gauges: Vec<GaugeStage>,
    pub manifest: Value,
    /// The gauged centerlines, lon/lat, for display.
    pub centerlines: Vec<(Option<String>, Vec<[f64; 2]>, bool)>,
    /// Animation frames (`Request::animate`): depth overlays, bounds = city bbox.
    pub frames: Vec<Frame>,
}

/// The flood at one step of the scenario.
pub struct Frame {
    pub png: Vec<u8>,
    pub info: Value,
}

/// How the frames advance: along the gauges' series, or a ramp to a prescribed stage.
#[derive(Clone, Copy, PartialEq)]
enum Timeline {
    Time,
    Ramp,
}

/// Frames of a prescribed scenario: baseline → stage in this many steps.
const RAMP_STEPS: usize = 8;

fn seg_dist(p: [f64; 2], line: &[[f64; 2]]) -> f64 {
    line.windows(2).map(|w| crate::evac::grid::seg_dist(p, w[0], w[1])).fold(f64::INFINITY, f64::min)
}

fn same_river(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

pub fn predict(base: &Base, req: &Request, gauges: &[Gauge], notes: &[String]) -> Result<Prediction> {
    req.validate()?;
    let g = &base.grid;
    let n = g.len();
    let now = match &req.reference_time {
        Some(t) => DateTime::parse_from_rfc3339(t)?.with_timezone(&Utc),
        None => Utc::now(),
    };
    let mut warnings: Vec<Value> = vec![json!({ "code": "EXPERIMENTAL", "message": "Experimental screening; not a certified safety assessment. Static, stage-conditioned: no discharge, arrival time or velocity." })];
    let mut warn = |code: &str, msg: String| warnings.push(json!({ "code": code, "message": msg }));
    for note in notes.iter().chain(&base.notes) {
        warn("INPUT_NOTE", note.clone());
    }
    if !base.terrain.bare_earth {
        if req.strict {
            bail!("strict: terrain is {} (no GEDTM30 clip found: put gedtm30.tif in the city cache or set GEDTM30_PATH)", base.terrain.dataset);
        }
        warn("TERRAIN_SUBSTITUTE", format!("{} used instead of GEDTM30 (surface model: roofs and trees raise the terrain; the V4 correction partly offsets this)", base.terrain.dataset));
    }

    let rivers: Vec<River> = match &req.river {
        Some(v) => rivers_from_geojson(v, g)?,
        None => base.rivers.clone(),
    };
    if rivers.is_empty() {
        bail!("no river centerlines in the city");
    }

    // ---- gauges → stages → anchors ----
    let mut stages: Vec<GaugeStage> = gauges.iter().map(|gg| stage::resolve(gg, &req.scenario, now)).collect();
    let datums: std::collections::BTreeSet<String> = stages.iter().filter(|s| s.usable).map(|s| s.vertical_datum.clone()).collect();
    if !datums.is_empty() {
        if req.strict {
            bail!("strict: gauge datum(s) {datums:?} vs terrain {} have no verified vertical transformation", base.terrain.vertical_datum);
        }
        warn("VERTICAL_DATUM_UNVERIFIED", format!("gauge heights in {datums:?} compared with {} terrain without conversion", base.terrain.vertical_datum));
    }
    let mut anchors: Vec<Vec<(usize, f64, f64)>> = vec![Vec::new(); rivers.len()]; // (gauge, base, peak)
    for (k, s) in stages.iter_mut().enumerate() {
        if !s.usable {
            continue;
        }
        let p = g.to_utm(s.longitude, s.latitude);
        let cand = rivers
            .iter()
            .enumerate()
            .filter(|(_, r)| match (&s.river, &r.name) {
                (Some(a), Some(b)) => same_river(a, b),
                (Some(_), None) => false,
                (None, _) => true,
            })
            .map(|(i, r)| (i, seg_dist(p, &r.line)))
            .min_by(|a, b| a.1.total_cmp(&b.1));
        match cand {
            Some((ri, d)) if d <= MAX_SNAP_M => {
                s.snapped_river = rivers[ri].name.clone().or(Some(format!("river #{ri}")));
                s.snap_m = Some((d * 10.0).round() / 10.0);
                anchors[ri].push((k, s.base_h_m.unwrap(), s.peak_h_m.unwrap()));
            }
            Some((_, d)) => {
                s.usable = false;
                s.snap_m = Some(d.round());
                s.flags.push(format!("GAUGE_OFF_RIVER: {d:.0} m from its river (max {MAX_SNAP_M} m)"));
            }
            None => {
                s.usable = false;
                s.flags.push(format!("RIVER_NOT_FOUND: no OSM river named {:?} in the city", s.river.clone().unwrap_or_default()));
            }
        }
    }

    // ---- profiles of gauged rivers ----
    let mut profiles: Vec<(Profile, Vec<f64>, Vec<f64>)> = Vec::new();
    // (gauge index, profile sample) of every anchor, per profile.
    let mut profile_anchors: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut profile_info = Vec::new();
    for (ri, r) in rivers.iter().enumerate() {
        if anchors[ri].is_empty() {
            continue;
        }
        let Some(p) = profile::profile(ri, r, g, &base.z, &PARAMS) else {
            for &(k, _, _) in &anchors[ri] {
                stages[k].usable = false;
                stages[k].flags.push("NO_TERRAIN_ALONG_RIVER: river has no valid terrain samples".into());
            }
            continue;
        };
        let tree = KdTree::new(&p.pts);
        let mut a = Vec::new();
        let mut ak = Vec::new();
        for &(k, bh, ph) in &anchors[ri] {
            let (d, sample) = tree.nearest(g.to_utm(stages[k].longitude, stages[k].latitude)).unwrap();
            a.push(Anchor { sample: sample as usize, base_h: bh, peak_h: ph });
            ak.push((k, sample as usize));
            stages[k].snap_m = Some((d * 10.0).round() / 10.0);
        }
        profile_anchors.push(ak);
        let (bh, ph) = profile::stages(&p, &a);
        profile_info.push(json!({
            "river": r.name, "length_km": (r.length_m() / 100.0).round() / 10.0, "samples": p.pts.len(),
            "gauges": anchors[ri].iter().map(|&(k, _, _)| stages[k].station_id.clone()).collect::<Vec<_>>(),
            "proxy_range_m": [p.u_smooth.first().map(|v| (v * 100.0).round() / 100.0), p.u_smooth.last().map(|v| (v * 100.0).round() / 100.0)],
            "rise_at_gauges_m": a.iter().map(|x| ((x.peak_h - x.base_h) * 100.0).round() / 100.0).collect::<Vec<_>>(),
        }));
        profiles.push((p, bh, ph));
    }
    let anchored: Vec<bool> = (0..rivers.len()).map(|ri| profiles.iter().any(|(p, _, _)| p.river == ri)).collect();
    if profiles.is_empty() {
        warn("NO_GAUGED_RIVER", "no usable gauge on any river: the whole city is UNKNOWN".into());
    }
    for (ri, r) in rivers.iter().enumerate() {
        if !anchored[ri] {
            warn("UNGAUGED_RIVER", format!("{} ({:.1} km) has no usable gauge: cells near it are UNKNOWN", r.name.clone().unwrap_or("unnamed river".into()), r.length_m() / 1000.0));
        }
    }

    // ---- per-cell stage from the nearest gauged sample ----
    let mut pts = Vec::new();
    let (mut sb, mut sp) = (Vec::new(), Vec::new());
    let mut seeds = vec![false; n];
    let mut centerline = vec![false; n];
    for (p, bh, ph) in &profiles {
        pts.extend_from_slice(&p.pts);
        sb.extend(bh.iter().map(|&v| v as f32));
        sp.extend(ph.iter().map(|&v| v as f32));
        for &s in &p.seeds {
            seeds[s] = true;
        }
        profile::rasterize_line(g, &rivers[p.river].line, &mut centerline);
    }
    let nearest = profile::nearest_all(g, &KdTree::new(&pts));
    let dist_m: Vec<f32> = nearest.iter().map(|x| x.0).collect();
    let base_h: Vec<f32> = nearest.iter().map(|x| if x.1 == u32::MAX { f32::NAN } else { sb[x.1 as usize] }).collect();
    let peak_h: Vec<f32> = nearest.iter().map(|x| if x.1 == u32::MAX { f32::NAN } else { sp[x.1 as usize] }).collect();

    // Coverage K: valid terrain, a gauged river exists, not closer to an ungauged river.
    let mut all_pts = pts.clone();
    let mut is_gauged = vec![true; pts.len()];
    for (ri, r) in rivers.iter().enumerate() {
        if !anchored[ri] {
            for (p, _) in profile::resample(&r.line, PARAMS.profile_step_m) {
                all_pts.push(p);
                is_gauged.push(false);
            }
        }
    }
    let near_any = if all_pts.len() > pts.len() { Some(profile::nearest_all(g, &KdTree::new(&all_pts))) } else { None };
    let inp = model::ModelInput { z: &base.z, q: &base.q, base_h: &base_h, peak_h: &peak_h, dist_m: &dist_m, seeds: &seeds, centerline: &centerline };
    let st = model::prepare(g, &inp, &PARAMS);

    // ---- animation frames: the same model at each step's gauge stages ----
    let aoi = req.aoi.unwrap_or(base.bbox);
    let in_aoi: Vec<bool> = (0..n)
        .map(|i| {
            let [lon, lat] = g.to_lonlat(g.center(i));
            lon >= aoi[0] && lon <= aoi[2] && lat >= aoi[1] && lat <= aoi[3]
        })
        .collect();
    let cell_km2 = g.cell * g.cell / 1e6;
    let timeline = if req.scenario.kind == stage::ScenarioType::PrescribedStage {
        Timeline::Ramp
    } else {
        Timeline::Time
    };
    let n_frames = match timeline {
        Timeline::Ramp => RAMP_STEPS + 1,
        Timeline::Time => stages.iter().filter(|s| s.usable).map(|s| s.series.len()).max().unwrap_or(0),
    };
    let (step_min, _) = req.scenario.frames();
    let mut frames = Vec::new();
    if req.animate && n_frames > 1 && !profiles.is_empty() {
        // Stage of gauge k at frame f (m above gauge zero).
        let stage_at = |k: usize, f: usize| -> f64 {
            let s = &stages[k];
            match timeline {
                Timeline::Time => s.stage_at(f).unwrap_or_default(),
                Timeline::Ramp => {
                    let top = s.stage_m.unwrap_or_default();
                    let from = s.observed_stage_m.or(s.baseline_stage_m).unwrap_or(top).min(top);
                    from + (top - from) * f as f64 / RAMP_STEPS as f64
                }
            }
        };
        let pix = export::pixel_cells(g, base.bbox, base.png_size);
        let threads = std::thread::available_parallelism().map_or(2, |c| c.get()).min(4);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build()?;
        use rayon::prelude::*;
        frames = pool.install(|| {
            (0..n_frames)
                .into_par_iter()
                .map(|f| {
                    let mut sp_f: Vec<f32> = Vec::with_capacity(pts.len());
                    for ((p, _, _), ak) in profiles.iter().zip(&profile_anchors) {
                        let a: Vec<Anchor> = ak
                            .iter()
                            .map(|&(k, sample)| Anchor { sample, base_h: stages[k].base_h_m.unwrap(), peak_h: stages[k].gauge_zero_m + stage_at(k, f) })
                            .collect();
                        sp_f.extend(profile::stages(p, &a).1.iter().map(|&v| v as f32));
                    }
                    let peak_f: Vec<f32> = nearest.iter().map(|x| if x.1 == u32::MAX { f32::NAN } else { sp_f[x.1 as usize] }).collect();
                    let fl = model::flood_at(g, &st, &inp, &peak_f, &PARAMS);
                    let count = |m: &dyn Fn(usize) -> bool| ((0..n).filter(|&i| in_aoi[i] && m(i)).count() as f64 * cell_km2 * 1000.0).round() / 1000.0;
                    // Over land only: the channel's depth proxy carries DEM artefacts.
                    let max_depth = (0..n).filter(|&i| in_aoi[i] && fl.v4[i] && !st.baseline[i] && !base.permanent_water[i]).map(|i| fl.depth_m[i]).fold(0.0f32, f32::max);
                    let mut gauges = serde_json::Map::new();
                    for (k, s) in stages.iter().enumerate().filter(|(_, s)| s.usable) {
                        gauges.insert(s.station_id.clone(), json!((stage_at(k, f) * 100.0).round() / 100.0));
                    }
                    let time = match timeline {
                        Timeline::Time => Some(now + chrono::Duration::seconds((f as f64 * step_min * 60.0) as i64)),
                        Timeline::Ramp => None,
                    };
                    let info = json!({
                        "index": f,
                        "time": time.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
                        "hours": time.map(|t| ((t - now).num_minutes() as f64 / 6.0).round() / 10.0),
                        "fraction": (timeline == Timeline::Ramp).then(|| f as f64 / RAMP_STEPS as f64),
                        "stages_m": gauges,
                        "areas_km2": {
                            "v4_additional": count(&|i| fl.v4[i] && !st.baseline[i]),
                            "v5_additional": count(&|i| (fl.v4[i] || fl.hand[i]) && !st.baseline[i]),
                        },
                        "max_depth_on_land_m": (max_depth * 100.0).round() / 100.0,
                    });
                    Frame { png: export::depth_png(&pix, base.png_size, &st.baseline, &fl), info }
                })
                .collect::<Vec<_>>()
        });
    }
    let masks = model::run_with(g, st, &inp, &PARAMS);
    let covered: Vec<bool> = (0..n)
        .map(|i| {
            let ungauged_near = near_any.as_ref().is_some_and(|na| {
                let (d, k) = na[i];
                k != u32::MAX && !is_gauged[k as usize] && (d as f64) <= UNGAUGED_CORRIDOR_M
            });
            masks.valid[i] && !profiles.is_empty() && !ungauged_near
        })
        .collect();
    let zones = model::zones(&masks, &covered);
    let margin = PARAMS.stage_margin_m as f32;
    let stage_used: Vec<f32> = peak_h.iter().map(|h| h + margin).collect();

    // ---- areas inside the AOI ----
    let km2 = |f: &dyn Fn(usize) -> bool| ((0..n).filter(|&i| in_aoi[i] && f(i)).count() as f64 * cell_km2 * 1000.0).round() / 1000.0;
    let m = &masks;
    let pw = &base.permanent_water;
    let areas = json!({
        "v4_peak": km2(&|i| m.v4[i]),
        "hand": km2(&|i| m.hand[i]),
        "v5_union": km2(&|i| m.v5[i]),
        "baseline_water_proxy": km2(&|i| m.baseline[i]),
        "raw_peak": km2(&|i| m.raw_peak[i]),
        "v4_additional": km2(&|i| m.v4[i] && !m.baseline[i]),
        "v5_additional": km2(&|i| m.v5[i] && !m.baseline[i]),
        "hand_only": km2(&|i| m.v5[i] && !m.v4[i]),
        "v5_flood_on_land": km2(&|i| m.v5[i] && !pw[i]),
        "permanent_water_s1": km2(&|i| pw[i]),
        "zones": {
            "high_risk": km2(&|i| zones[i] == Zone::HighRisk),
            "potential_flood": km2(&|i| zones[i] == Zone::PotentialFlood),
            "candidate": km2(&|i| zones[i] == Zone::Candidate),
            "unknown": km2(&|i| zones[i] == Zone::Unknown),
        },
        "terrain_lowered": km2(&|i| m.correction_m[i] > 0.0),
    });
    let max_depth = m.depth_m.iter().zip(&in_aoi).filter(|(d, a)| **a && d.is_finite()).map(|(d, _)| *d).fold(0.0f32, f32::max);
    let used = stages.iter().filter(|s| s.usable).count();
    if used == 0 && !stages.is_empty() {
        warn("NO_USABLE_GAUGE", format!("{} gauges found, none usable (see gauges[].flags)", stages.len()));
    }
    let scenario_type = serde_json::to_value(req.scenario.kind)?;
    let manifest = json!({
        "model_version": MODEL_VERSION,
        "exclusion_policy": EXCLUSION_POLICY,
        "scenario_type": scenario_type,
        "scenario": req.scenario,
        "reference_time": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "vertical_datum_verified": false,
        "forecast_skill_validated": false,
        "operationally_validated": false,
        "strict": req.strict,
        "terrain": base.terrain,
        "rivers": {
            "source": if req.river.is_some() { "request GeoJSON" } else { "OpenStreetMap waterway=river (main stems)" },
            "hash": if req.river.is_some() { terrain::fnv1a(req.river.as_ref().unwrap().to_string().as_bytes()) } else { base.rivers_hash.clone() },
            "gauged": profile_info,
            "ungauged": rivers.iter().enumerate().filter(|(ri, _)| !anchored[*ri]).map(|(_, r)| json!({ "river": r.name, "length_km": (r.length_m() / 100.0).round() / 10.0 })).collect::<Vec<_>>(),
        },
        "profile_method": "20 m samples, 20th percentile within 75 m, median(15) → isotonic → Gaussian(σ=12); offsets interpolated along chainage between gauges",
        "parameters": PARAMS,
        "coverage": {
            "definition": "K = valid terrain ∧ a gauged river exists ∧ not nearer to an ungauged river (within 1000 m)",
            "ungauged_corridor_m": UNGAUGED_CORRIDOR_M,
        },
        "grid": { "crs": format!("EPSG:{}", g.utm.epsg()), "cell_m": g.cell, "width": g.w, "height": g.h, "x0": g.x0, "y0": g.y0, "bbox": base.bbox },
        "aoi": aoi,
        "gauges_used": used,
        "areas_km2": areas,
        "max_depth_proxy_m": (max_depth * 100.0).round() / 100.0,
        "zones": {
            "1": "high_risk (red): K ∧ V4 — exclude",
            "2": "potential_flood (orange): K ∧ V5 ∧ ¬V4 (HAND only) — exclude",
            "3": "candidate (green): K ∧ ¬V5 — eligible for further checks only, NOT certified safe",
            "0": "unknown (gray): ¬K — exclude from automatic placement, review required",
        },
        "warnings": warnings,
        "timeline": if frames.is_empty() { Value::Null } else { json!({
            "kind": if timeline == Timeline::Ramp { "ramp" } else { "time" },
            "step_min": if timeline == Timeline::Time { json!(step_min) } else { Value::Null },
            "description": if timeline == Timeline::Ramp {
                "prescribed stages reached in equal steps from the latest reading (or the mean stage); no timing implied"
            } else {
                "the flood at each step of the gauges' stage series (now + k · step_min); the zones use the maximum"
            },
            "legend": { "depth_m": [[0.0, "#c6dbef"], [0.5, "#6baed6"], [1.5, "#2171b5"], [3.0, "#08519c"], [5.0, "#08306b"]], "hand_only": "#fd8d3c", "water": "#1f4e9c" },
            "frames": frames.iter().map(|f| f.info.clone()).collect::<Vec<_>>(),
        }) },
    });
    let centerlines = rivers.iter().enumerate().map(|(ri, r)| (r.name.clone(), r.line.iter().map(|&p| g.to_lonlat(p)).collect(), anchored[ri])).collect();
    Ok(Prediction { masks, zones, stage_used, gauges: stages, manifest, centerlines, frames })
}

/// Request that replays a prediction as prescribed stages (what the evacuation
/// run uses, so it optimises exactly the map the user saw).
pub fn replay_request(req: &Request, p: &Prediction, gauges: &[Gauge]) -> Request {
    let used: Vec<Gauge> = p
        .gauges
        .iter()
        .filter(|s| s.usable)
        .filter_map(|s| {
            let mut gg = gauges.iter().find(|x| x.station_id == s.station_id)?.clone();
            gg.stage_m = s.stage_m;
            gg.measurements.clear();
            gg.forecast.clear();
            gg.rainfall.clear();
            Some(gg)
        })
        .collect();
    Request {
        gauge_source: GaugeSource::Request,
        gauges: used,
        stages: HashMap::new(),
        exclude: Vec::new(),
        scenario: Scenario { kind: stage::ScenarioType::PrescribedStage, what_if_rise_m: 0.0, rainfall: Default::default(), ..req.scenario.clone() },
        river: req.river.clone(),
        strict: req.strict,
        aoi: req.aoi,
        reference_time: None,
        animate: false,
    }
}

/// Load a city's predictor base from its cache (CLI and server).
pub fn load_base(cfg: &layers::Config, city: &CityData) -> Result<Base> {
    if !cfg.path(RIVERS_FILE).exists() {
        layers::fetch_rivers(cfg)?;
    }
    Base::build(cfg, city)
}

/// Read a request file (CLI).
pub fn read_request(p: &Path) -> Result<Request> {
    serde_json::from_slice(&fs::read(p)?).with_context(|| format!("parse {}", p.display()))
}
