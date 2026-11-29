//! Stage F: candidate sites, ground elevation, risk group and status (spec §7).

use serde::Serialize;

use super::{
    assumptions,
    config::{Config, ManualStatus, Mode, SiteRow, SiteStatus},
    flood::State,
    grid::{ring_area, ring_dist, GridSpec},
    hand::{self, Hand},
};
use crate::osm::OsmSite;

pub struct Site {
    pub id: String,
    pub name: Option<String>,
    pub kind: String,
    pub source: &'static str,
    pub lonlat: [f64; 2],
    pub xy: [f64; 2],
    /// Footprint ring in UTM; None = point ⊕ site_radius_m.
    pub ring: Option<Vec<[f64; 2]>>,
    pub base: f64,
    pub q: f64,
    pub max_modules: u32,
    pub suitable: Option<bool>,
}

impl Site {
    pub fn from_osm(s: &OsmSite, g: &GridSpec) -> Option<Self> {
        let ring: Option<Vec<[f64; 2]>> = s.ring.as_ref().map(|r| r.iter().map(|p| g.to_utm(p[0], p[1])).collect());
        let cap = assumptions::site_capacity(s, ring.as_deref().map(ring_area))?;
        Some(Self {
            id: s.id.clone(),
            name: s.name.clone(),
            kind: s.kind.clone(),
            source: "osm",
            lonlat: s.point,
            xy: g.to_utm(s.point[0], s.point[1]),
            ring,
            base: cap.base,
            q: cap.q,
            max_modules: cap.max_modules,
            suitable: None,
        })
    }

    pub fn from_row(r: &SiteRow, g: &GridSpec) -> Self {
        Self {
            id: r.id.clone(),
            name: r.name.clone(),
            kind: "input".into(),
            source: "request",
            lonlat: [r.lon, r.lat],
            xy: g.to_utm(r.lon, r.lat),
            ring: r.footprint.as_ref().map(|f| f.iter().map(|p| g.to_utm(p[0], p[1])).collect()),
            base: r.base_capacity,
            q: r.module_capacity,
            max_modules: r.max_modules,
            suitable: r.suitable,
        }
    }

    /// Distance from the footprint (0 inside).
    fn footprint_dist(&self, p: [f64; 2], radius: f64) -> f64 {
        match &self.ring {
            Some(r) => ring_dist(p, r),
            None => (super::network::dist(p, self.xy) - radius).max(0.0),
        }
    }
}

/// Per-site raster facts.
pub struct SiteGeo {
    /// z_j^g: 10th percentile of the DEM in (footprint ⊕ ring) \ footprint.
    pub ground_m: Option<f64>,
    pub hand_m: Option<f64>,
    /// g_j = (HAND band, bank) packed as bank << 8 | band.
    pub group: Option<u64>,
    pub group_label: Option<String>,
    /// Ω = footprint ⊕ site_buffer_m.
    pub omega: Vec<usize>,
}

pub(crate) fn percentile(mut v: Vec<f64>, p: f64) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable_by(f64::total_cmp);
    let k = ((v.len() - 1) as f64 * p).round() as usize;
    Some(v[k])
}

pub fn geo(s: &Site, g: &GridSpec, dem: &[f32], hand: &Hand, cfg: &Config) -> SiteGeo {
    let reach = cfg.ring_m.max(cfg.site_buffer_m) + g.cell;
    let (lo, hi) = match &s.ring {
        Some(r) => super::grid::ring_bbox(r),
        None => ([s.xy[0] - cfg.site_radius_m, s.xy[1] - cfg.site_radius_m], [s.xy[0] + cfg.site_radius_m, s.xy[1] + cfg.site_radius_m]),
    };
    let (lo, hi) = ([lo[0] - reach, lo[1] - reach], [hi[0] + reach, hi[1] + reach]);
    let mut ring_z = Vec::new();
    let mut ring_hand = Vec::new();
    let mut banks: std::collections::HashMap<u32, usize> = Default::default();
    let mut omega = Vec::new();
    for i in g.cells_in_box(lo, hi) {
        let d = s.footprint_dist(g.center(i), cfg.site_radius_m);
        if d <= cfg.site_buffer_m {
            omega.push(i);
        }
        if d > 0.0 && d <= cfg.ring_m {
            if dem[i].is_finite() {
                ring_z.push(dem[i] as f64);
            }
            if hand.hand[i].is_finite() {
                ring_hand.push(hand.hand[i] as f64);
            }
            if hand.bank[i] != u32::MAX {
                *banks.entry(hand.bank[i]).or_default() += 1;
            }
        }
    }
    let hand_m = percentile(ring_hand, 0.1);
    let bank = banks.into_iter().max_by_key(|&(b, n)| (n, std::cmp::Reverse(b))).map(|(b, _)| b);
    let (group, group_label) = match (hand_m, bank) {
        (Some(h), Some(b)) => {
            let band = hand::band(h, &cfg.hand_bands_m);
            (Some(((b as u64) << 8) | band as u64), Some(format!("bank{b}/band{band}")))
        }
        _ => (None, None),
    };
    SiteGeo { ground_m: percentile(ring_z, 0.1), hand_m, group, group_label, omega }
}

/// Why a site cannot be an evacuation spot whatever the flood (None = it can):
/// unsuitable, lower than `plan_min_hand_m` above the river (when `check_height`),
/// or smaller than `min_station_capacity` (pre-installed sites exempt).
pub fn rule_out(s: &Site, geo: &SiteGeo, cfg: &Config, preinstalled: bool, check_height: bool) -> Option<String> {
    if !s.suitable.unwrap_or(cfg.assume_osm_sites_suitable) {
        return Some("not suitable".into());
    }
    if let (true, Some(min)) = (check_height, cfg.plan_min_hand_m) {
        if !geo.hand_m.is_some_and(|h| h >= min) {
            let h = geo.hand_m.map_or("unknown".into(), |h| format!("{h:.1} m"));
            return Some(format!("height above river {h} < plan_min_hand_m {min} m"));
        }
    }
    if let Some(min) = cfg.min_station_capacity {
        let cap = s.base + s.q * s.max_modules as f64;
        if cap < min && !preinstalled {
            return Some(format!("capacity {cap:.0} < min_station_capacity {min:.0}"));
        }
    }
    None
}

#[derive(Clone, Debug, Serialize)]
pub struct StatusResult {
    pub status: SiteStatus,
    pub reason: Option<String>,
    /// z_j^g − WSE of the nearest flood (within the at-risk distance).
    pub freeboard_m: Option<f64>,
    /// Manual "operational" overruled by the data.
    pub conflict: bool,
}

/// Flood context for site status in `respond`.
pub struct SiteFlood<'a> {
    pub state: &'a [State],
    /// WSE of the nearest FLOODED* cell within the at-risk distance, NaN if none.
    pub nearest_wse: &'a [f32],
}

/// Status rules of spec §7, first match wins.
pub fn status(geo: &SiteGeo, s: &Site, g: &GridSpec, manual: Option<ManualStatus>, flood: Option<&SiteFlood>, cfg: &Config) -> StatusResult {
    let res = |status, reason: Option<String>, freeboard, conflict| StatusResult { status, reason, freeboard_m: freeboard, conflict };
    let operational = manual == Some(ManualStatus::Operational);
    if manual == Some(ManualStatus::Unavailable) {
        return res(SiteStatus::Unavailable, Some("manual: unavailable".into()), None, false);
    }
    let Some(f) = flood.filter(|_| cfg.mode == Mode::Respond) else {
        return res(if operational { SiteStatus::Operational } else { SiteStatus::DryByData }, None, None, false);
    };
    let water = geo.omega.iter().any(|&i| f.state[i].is_water());
    if water {
        return res(SiteStatus::Unavailable, Some(format!("flood or water within {} m", cfg.site_buffer_m)), None, operational);
    }
    if cfg.at_risk_sites_unusable && geo.omega.iter().any(|&i| f.state[i] == State::AtRisk) {
        return res(SiteStatus::Unavailable, Some(format!("AT_RISK cells within {} m", cfg.site_buffer_m)), None, operational);
    }
    let wse = g.cell_of(s.xy).map(|i| f.nearest_wse[i]).filter(|w| w.is_finite()).map(|w| w as f64);
    let freeboard = match (geo.ground_m, wse) {
        (Some(z), Some(w)) => Some(z - w),
        _ => None,
    };
    if let Some(fb) = freeboard {
        if fb < cfg.freeboard_m {
            return res(
                SiteStatus::Unavailable,
                Some(format!("freeboard {fb:.1} m < {} m above nearest flood", cfg.freeboard_m)),
                freeboard,
                operational,
            );
        }
    }
    if operational {
        return res(SiteStatus::Operational, Some("manual: operational".into()), freeboard, false);
    }
    let unknown = geo.omega.iter().filter(|&&i| f.state[i] == State::Unknown).count();
    if !geo.omega.is_empty() && unknown as f64 / geo.omega.len() as f64 > cfg.unknown_share {
        return res(SiteStatus::Unknown, Some("mostly UNKNOWN in satellite data".into()), freeboard, false);
    }
    if wse.is_some() && geo.ground_m.is_none() {
        return res(SiteStatus::Unknown, Some("no ground elevation near a flood".into()), None, false);
    }
    res(SiteStatus::DryByData, None, freeboard, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evac::hand;

    fn setup() -> (GridSpec, Vec<f32>, Hand) {
        let g = GridSpec::synthetic(40, 40, 20.0);
        let dem = vec![100.0; g.len()];
        let h = hand::compute(&g, &dem, &vec![false; g.len()], 1e9);
        (g, dem, h)
    }

    fn point_site(xy: [f64; 2]) -> Site {
        Site { id: "s".into(), name: None, kind: "t".into(), source: "test", lonlat: [0.0, 0.0], xy, ring: None, base: 100.0, q: 50.0, max_modules: 0, suitable: None }
    }

    fn st(g: &GridSpec, state: &[State], wse: &[f32], s: &Site, manual: Option<ManualStatus>, dem: &[f32], h: &Hand) -> StatusResult {
        let cfg = Config::default();
        let geo = geo(s, g, dem, h, &cfg);
        status(&geo, s, g, manual, Some(&SiteFlood { state, nearest_wse: wse }), &cfg)
    }

    #[test]
    fn flood_40m_away_unavailable() {
        let (g, dem, h) = setup();
        let s = point_site([410.0, 410.0]);
        let mut state = vec![State::Dry; g.len()];
        state[g.cell_of([410.0, 410.0 + 30.0 + 40.0]).unwrap()] = State::Flooded;
        let wse = vec![f32::NAN; g.len()];
        assert_eq!(st(&g, &state, &wse, &s, None, &dem, &h).status, SiteStatus::Unavailable);
        // Manual "operational" does not override, and the conflict is reported.
        let r = st(&g, &state, &wse, &s, Some(ManualStatus::Operational), &dem, &h);
        assert_eq!(r.status, SiteStatus::Unavailable);
        assert!(r.conflict);
    }

    #[test]
    fn half_metre_above_wse_unavailable() {
        let (g, dem, h) = setup();
        let s = point_site([410.0, 410.0]);
        let state = vec![State::Dry; g.len()];
        let wse = vec![99.5; g.len()];
        let r = st(&g, &state, &wse, &s, None, &dem, &h);
        assert_eq!(r.status, SiteStatus::Unavailable);
        assert_eq!(r.freeboard_m, Some(0.5));
    }

    #[test]
    fn mostly_unknown() {
        let (g, dem, h) = setup();
        let s = point_site([410.0, 410.0]);
        let state = vec![State::Unknown; g.len()];
        let wse = vec![f32::NAN; g.len()];
        assert_eq!(st(&g, &state, &wse, &s, None, &dem, &h).status, SiteStatus::Unknown);
    }

    #[test]
    fn ground_from_ring_not_roof() {
        // A 40 m building whose roof (DSM) is 20 m above the street.
        let (g, mut dem, h) = setup();
        let ring = vec![[390.0, 390.0], [430.0, 390.0], [430.0, 430.0], [390.0, 430.0]];
        for i in 0..g.len() {
            if super::super::grid::point_in_ring(g.center(i), &ring) {
                dem[i] = 120.0;
            }
        }
        let mut s = point_site([410.0, 410.0]);
        s.ring = Some(ring);
        let geo = geo(&s, &g, &dem, &h, &Config::default());
        assert_eq!(geo.ground_m, Some(100.0));
    }
}
