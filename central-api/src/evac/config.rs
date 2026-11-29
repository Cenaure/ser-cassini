//! Request and configuration (spec §13). Every default is provisional, not a
//! validated standard. Unknown keys are rejected.

use std::collections::HashMap;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::milp::Objective;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Before a flood: choose sites freely.
    Plan,
    /// Flood map required: keep surviving sites, open dry ones, reassign people.
    #[default]
    Respond,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Variant {
    #[default]
    ServiceFirst,
    ResourceFirst,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BridgePolicy {
    /// Spec default: bridges stay open; over FLOODED* they are flagged.
    AllowFlagged,
    /// Bridges over FLOODED* are closed.
    Block,
    /// Not in the spec, default: bridges over the river (`CityData::river`) or
    /// FLOODED* are closed in both modes, so nobody is routed across the river
    /// during a flood. Bridges over roads, rails and small brooks stay open.
    #[default]
    BlockWater,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UnknownPolicy {
    #[default]
    Penalize,
    Block,
    Allow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DemandRule {
    /// Residents of AT_RISK cells or within `demand_buffer_m` of the flood.
    #[default]
    Buffer,
    AllResidents,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SiteStatus {
    Operational,
    DryByData,
    Unknown,
    Unavailable,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TargetsConfig {
    pub max_unserved: f64,
    pub alpha: f64,
    pub max_redundancy: Option<f64>,
    pub max_reserve: Option<f64>,
    pub beta: Option<f64>,
}

impl Default for TargetsConfig {
    fn default() -> Self {
        Self { max_unserved: 0.0, alpha: 0.95, max_redundancy: None, max_reserve: None, beta: None }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub mode: Mode,
    pub variant: Variant,
    /// None = mode default.
    pub priority_order: Option<Vec<Objective>>,
    pub t0_s: u32,
    pub t_max_s: u32,
    pub walk_speed_mps: f64,
    pub slope_speed: bool,
    /// None = 0.8 in plan, 1.0 in respond.
    pub rho: Option<f64>,
    pub redundancy_groups: u32,
    pub kappa: f64,
    pub redundancy_in_respond: bool,
    pub n1: bool,
    pub modules_available: Option<u32>,
    pub max_new_stations: Option<u32>,
    pub salvage_lost_modules: bool,
    pub targets: TargetsConfig,
    // Stage B
    pub gamma: f64,
    pub min_boundary_cells: usize,
    pub smooth_window: usize,
    pub max_depth_m: f64,
    pub infer_unknown: bool,
    pub infer_epsilon_m: f64,
    pub at_risk_dh_m: f64,
    pub at_risk_distance_m: f64,
    // Stage C
    pub channel_area_km2: f64,
    pub hand_bands_m: Vec<f64>,
    /// Plan: sites need at least this height above the nearest channel (HAND, 10th
    /// percentile around the site), so stations stay out of the flood plain.
    pub plan_min_hand_m: Option<f64>,
    /// Plan (not in the spec): only residents less than this high above the river
    /// (HAND to reference water and channels ≥ 50 km²) need a place; None = all
    /// residents, as in the spec. Keep it ≤ `plan_min_hand_m`.
    pub plan_demand_max_hand_m: Option<f64>,
    // Stage D/E
    pub district_cell_m: f64,
    pub snap_m: f64,
    pub need_share: f64,
    pub demand: DemandRule,
    pub demand_buffer_m: f64,
    pub edge_sample_m: f64,
    pub wading_depth_m: f64,
    pub tunnel_buffer_m: f64,
    pub bridge: BridgePolicy,
    pub unknown_edges: UnknownPolicy,
    pub unknown_penalty: f64,
    pub at_risk_penalty: f64,
    // Stage F
    pub site_radius_m: f64,
    pub ring_m: f64,
    pub site_buffer_m: f64,
    pub freeboard_m: f64,
    pub unknown_share: f64,
    pub at_risk_sites_unusable: bool,
    pub usable_statuses: Vec<SiteStatus>,
    pub max_map_age_h: f64,
    pub timeout_s: f64,
    // Not in the spec: implementation limits and stand-ins for missing data.
    /// Prune 𝓔 to keep the MILP tractable city-wide: per district keep the k
    /// fastest sites plus every pair used by a min-cost max-flow over all pairs
    /// with every eligible site at full potential capacity. None = all pairs.
    pub max_sites_per_district: Option<usize>,
    /// OSM candidates have no surveyed suitability. true: S_j = 1 with
    /// NEEDS_SITE_CHECK; false: S_j = 0 as the spec says for unknown suitability.
    pub assume_osm_sites_suitable: bool,
    /// Sites whose full potential capacity (building + all modules) is below this
    /// are not candidates, so the plan uses a few large evacuation points instead
    /// of many small buildings. Pre-installed sites are always kept. None = no minimum.
    pub min_station_capacity: Option<f64>,
    /// Respond (not in the spec): districts the regular rules (T_max, minimum
    /// station capacity) cannot fully serve may walk up to this long. None = off.
    pub fallback_t_max_s: Option<u32>,
    /// Respond: those districts may also use sites below `min_station_capacity`.
    pub fallback_small_sites: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: Mode::Respond,
            variant: Variant::ServiceFirst,
            priority_order: None,
            t0_s: 900,
            t_max_s: 1800,
            walk_speed_mps: 1.25,
            slope_speed: false,
            rho: None,
            redundancy_groups: 2,
            kappa: 0.25,
            redundancy_in_respond: false,
            n1: false,
            modules_available: None,
            max_new_stations: None,
            salvage_lost_modules: false,
            targets: TargetsConfig::default(),
            gamma: 3.0,
            min_boundary_cells: 5,
            smooth_window: 7,
            max_depth_m: 10.0,
            infer_unknown: true,
            infer_epsilon_m: 0.0,
            at_risk_dh_m: 1.0,
            at_risk_distance_m: 1000.0,
            channel_area_km2: 1.0,
            hand_bands_m: vec![2.0, 5.0, 10.0],
            plan_min_hand_m: Some(5.0),
            plan_demand_max_hand_m: Some(5.0),
            district_cell_m: 200.0,
            snap_m: 250.0,
            need_share: 1.0,
            demand: DemandRule::Buffer,
            demand_buffer_m: 250.0,
            edge_sample_m: 10.0,
            wading_depth_m: 0.0,
            tunnel_buffer_m: 50.0,
            bridge: BridgePolicy::BlockWater,
            unknown_edges: UnknownPolicy::Penalize,
            unknown_penalty: 1.5,
            at_risk_penalty: 0.0,
            site_radius_m: 30.0,
            ring_m: 30.0,
            site_buffer_m: 50.0,
            freeboard_m: 1.0,
            unknown_share: 0.5,
            at_risk_sites_unusable: true,
            usable_statuses: vec![SiteStatus::Operational, SiteStatus::DryByData],
            max_map_age_h: 12.0,
            timeout_s: 120.0,
            max_sites_per_district: Some(12),
            assume_osm_sites_suitable: true,
            min_station_capacity: Some(1000.0),
            fallback_t_max_s: Some(3600),
            fallback_small_sites: true,
        }
    }
}

impl Config {
    pub fn rho(&self) -> f64 {
        self.rho.unwrap_or(if self.mode == Mode::Plan { 0.8 } else { 1.0 })
    }

    /// True when respond runs may use fallback pairs (long walks, small sites).
    pub fn fallback(&self) -> bool {
        self.mode == Mode::Respond && (self.fallback_t_max_s.is_some() || self.fallback_small_sites)
    }

    /// Longest walk a pair may have: T_max, or the fallback limit in respond.
    pub fn reach_s(&self) -> u32 {
        match (self.mode, self.fallback_t_max_s) {
            (Mode::Respond, Some(t)) => t.max(self.t_max_s),
            _ => self.t_max_s,
        }
    }

    pub fn order(&self) -> Vec<Objective> {
        use Objective::*;
        if let Some(o) = &self.priority_order {
            return o.clone();
        }
        match (self.variant, self.mode) {
            (Variant::ResourceFirst, _) => vec![NewStations, NewModules, Walk],
            (_, Mode::Plan) => {
                let mut o = vec![Unserved, Reserve, Late, Redundancy];
                if self.n1 {
                    o.push(N1);
                }
                o.extend([NewStations, NewModules, Walk]);
                o
            }
            (_, Mode::Respond) => {
                // Fallback (long walks, small sites) only where nothing else serves.
                let mut o = vec![Unserved, Fallback, Late];
                if self.redundancy_in_respond {
                    o.push(Redundancy);
                }
                if self.n1 {
                    o.push(N1);
                }
                o.extend([NewStations, NewModules, Walk]);
                o
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        let pos = |name: &str, v: f64| if v > 0.0 && v.is_finite() { Ok(()) } else { bail!("{name} must be > 0") };
        let nonneg = |name: &str, v: f64| if v >= 0.0 && v.is_finite() { Ok(()) } else { bail!("{name} must be ≥ 0") };
        let unit = |name: &str, v: f64| if (0.0..=1.0).contains(&v) { Ok(()) } else { bail!("{name} must be in [0, 1]") };
        if self.t0_s == 0 || self.t0_s > self.t_max_s {
            bail!("need 0 < t0_s ≤ t_max_s");
        }
        if self.t_max_s > 4 * 3600 {
            bail!("t_max_s above 4 h is not a walking evacuation");
        }
        if let Some(t) = self.fallback_t_max_s {
            if t < self.t_max_s || t > 4 * 3600 {
                bail!("need t_max_s ≤ fallback_t_max_s ≤ 4 h");
            }
        }
        pos("walk_speed_mps", self.walk_speed_mps)?;
        if self.walk_speed_mps > 3.0 {
            bail!("walk_speed_mps is in metres per second (default 1.25)");
        }
        if let Some(r) = self.rho {
            if !(r > 0.0 && r <= 1.0) {
                bail!("rho must be in (0, 1]");
            }
        }
        unit("kappa", self.kappa)?;
        unit("need_share", self.need_share)?;
        unit("unknown_share", self.unknown_share)?;
        unit("targets.alpha", self.targets.alpha)?;
        if let Some(b) = self.targets.beta {
            unit("targets.beta", b)?;
        }
        pos("gamma", self.gamma)?;
        if self.smooth_window % 2 == 0 || self.smooth_window > 51 {
            bail!("smooth_window must be odd and ≤ 51");
        }
        for (n, v) in [
            ("max_depth_m", self.max_depth_m),
            ("at_risk_dh_m", self.at_risk_dh_m),
            ("at_risk_distance_m", self.at_risk_distance_m),
            ("demand_buffer_m", self.demand_buffer_m),
            ("wading_depth_m", self.wading_depth_m),
            ("tunnel_buffer_m", self.tunnel_buffer_m),
            ("at_risk_penalty", self.at_risk_penalty),
            ("ring_m", self.ring_m),
            ("site_buffer_m", self.site_buffer_m),
            ("freeboard_m", self.freeboard_m),
            ("infer_epsilon_m", self.infer_epsilon_m),
            ("max_map_age_h", self.max_map_age_h),
        ] {
            nonneg(n, v)?;
        }
        for (n, v) in [
            ("channel_area_km2", self.channel_area_km2),
            ("district_cell_m", self.district_cell_m),
            ("snap_m", self.snap_m),
            ("edge_sample_m", self.edge_sample_m),
            ("site_radius_m", self.site_radius_m),
            ("timeout_s", self.timeout_s),
        ] {
            pos(n, v)?;
        }
        if self.unknown_penalty < 1.0 {
            bail!("unknown_penalty multiplies edge time and must be ≥ 1");
        }
        if !self.hand_bands_m.windows(2).all(|w| w[0] < w[1]) {
            bail!("hand_bands_m must be increasing");
        }
        if self.district_cell_m < 20.0 || self.district_cell_m > 5000.0 {
            bail!("district_cell_m must be 20–5000 m");
        }
        if self.timeout_s > 3600.0 {
            bail!("timeout_s must be ≤ 3600");
        }
        if let Some(o) = &self.priority_order {
            let mut seen = std::collections::HashSet::new();
            if o.is_empty() || !o.iter().all(|x| seen.insert(*x)) {
                bail!("priority_order must be non-empty without repeats");
            }
            if self.mode == Mode::Respond && o.contains(&Objective::Reserve) && self.rho() >= 1.0 {
                bail!("reserve in respond needs rho < 1");
            }
        }
        if let Some(h) = self.plan_demand_max_hand_m {
            nonneg("plan_demand_max_hand_m", h)?;
        }
        if let Some(h) = self.plan_min_hand_m {
            nonneg("plan_min_hand_m", h)?;
        }
        if let Some(c) = self.min_station_capacity {
            nonneg("min_station_capacity", c)?;
        }
        if self.max_sites_per_district == Some(0) {
            bail!("max_sites_per_district must be ≥ 1");
        }
        Ok(())
    }
}

/// Flood map for `respond`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FloodInput {
    /// Observed flood extent: GeoJSON (Geometry, Feature or FeatureCollection) of
    /// (Multi)Polygons in EPSG:4326, e.g. a Copernicus GFM "observed flood extent".
    pub extent: Option<Value>,
    /// SAR exclusion mask (cells the sensor cannot see), same format.
    pub exclusion: Option<Value>,
    /// Acquisition time of the flood map, RFC 3339.
    pub acquired: Option<String>,
    /// Free-text source label shown in provenance.
    pub source: Option<String>,
    /// Synthetic what-if instead of an observation: everything up to `rise_m`
    /// above the river (HAND to reference water) counts as FLOODED. Labelled
    /// SYNTHETIC_FLOOD in the output; for demos and testing only.
    pub synthetic_rise_m: Option<f64>,
    /// Predicted flood from river gauges (DETECTOR V4/V5): the V5 envelope is the
    /// exclusion mask (red V4 → FLOODED, orange HAND-only → AT_RISK, gray → UNKNOWN).
    /// See POST /api/prediction; its `replay_request` goes here.
    pub prediction: Option<crate::predict::Request>,
}

/// A district from a population table (replaces the hard-coded estimate).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DistrictRow {
    pub id: String,
    pub lon: f64,
    pub lat: f64,
    pub population: f64,
}

/// A candidate site from a table (added to the OSM candidates).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteRow {
    pub id: String,
    pub name: Option<String>,
    pub lon: f64,
    pub lat: f64,
    /// Ring [[lon, lat], …]; None = point ⊕ site_radius_m.
    pub footprint: Option<Vec<[f64; 2]>>,
    pub base_capacity: f64,
    pub module_capacity: f64,
    pub max_modules: u32,
    /// None = unknown (see `assume_osm_sites_suitable`).
    pub suitable: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualStatus {
    Operational,
    Unavailable,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preinstalled {
    pub site: String,
    pub modules: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixedAssignment {
    pub district: String,
    pub site: String,
    pub people: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Request {
    pub config: Config,
    /// Sub-area [min_lon, min_lat, max_lon, max_lat]; default = the whole city.
    pub aoi: Option<[f64; 4]>,
    pub flood: Option<FloodInput>,
    /// Population table; None = hard-coded estimate from OSM buildings.
    pub districts: Option<Vec<DistrictRow>>,
    pub sites: Vec<SiteRow>,
    /// Manual station status by site id.
    pub site_status: HashMap<String, ManualStatus>,
    /// Stations already installed (x⁰, m⁰), e.g. from a previous `plan`.
    pub preinstalled: Vec<Preinstalled>,
    /// People already at a site from a previous run; fixed if the site stays eligible.
    pub fixed_assignments: Vec<FixedAssignment>,
}

impl Request {
    pub fn validate(&self) -> Result<()> {
        self.config.validate()?;
        if let Some(a) = self.aoi {
            if !(a[0] < a[2] && a[1] < a[3]) {
                bail!("aoi must be min_lon,min_lat,max_lon,max_lat");
            }
        }
        if let Some(f) = &self.flood {
            let sources = [f.extent.is_some(), f.synthetic_rise_m.is_some(), f.prediction.is_some()];
            if sources.iter().filter(|&&s| s).count() > 1 {
                bail!("flood: give one of extent, synthetic_rise_m or prediction");
            }
            if let Some(p) = &f.prediction {
                p.validate()?;
            }
            if let Some(r) = f.synthetic_rise_m {
                if !(0.0..=30.0).contains(&r) {
                    bail!("flood.synthetic_rise_m must be 0–30 m");
                }
            }
        }
        for d in self.districts.iter().flatten() {
            if !(d.population >= 0.0 && d.population.is_finite()) {
                bail!("district {}: population must be ≥ 0", d.id);
            }
        }
        for s in &self.sites {
            if s.base_capacity < 0.0 || s.module_capacity < 0.0 {
                bail!("site {}: capacities must be ≥ 0", s.id);
            }
            if s.base_capacity + s.module_capacity * s.max_modules as f64 <= 0.0 {
                bail!("site {}: needs B_j + q_j·M_j > 0", s.id);
            }
        }
        Ok(())
    }
}
