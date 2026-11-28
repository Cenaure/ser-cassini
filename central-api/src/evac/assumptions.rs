//! Hard-coded stand-ins for data the project does not have yet. Everything here
//! is a placeholder, listed in every response under `data_gaps`. Replace it by
//! passing real data in the request (`districts`, `sites`, `site_status`).

use crate::osm::{Building, OsmSite};

// ---------- population (OSM fallback without ReliefGrid; weights with it) ----------

/// Gross floor area per resident, m². Czech dwellings average ~30 m² of living
/// floor per person; walls, stairs and common areas add roughly a third.
pub const FLOOR_M2_PER_PERSON: f64 = 40.0;

/// Share of an untagged `building=yes` that is assumed residential.
const UNTAGGED_RESIDENTIAL_SHARE: f64 = 0.5;

/// (residential share, default storeys) for an OSM `building=*` value.
fn residential(kind: &str) -> Option<(f64, f64)> {
    Some(match kind {
        "apartments" => (1.0, 5.0),
        "residential" => (1.0, 4.0),
        "dormitory" => (1.0, 4.0),
        "house" | "detached" | "semidetached_house" | "terrace" | "bungalow" | "farm" => (1.0, 2.0),
        "yes" => (UNTAGGED_RESIDENTIAL_SHARE, 2.0),
        _ => return None,
    })
}

/// Footprints below this are sheds and garages, not dwellings.
const MIN_DWELLING_FOOTPRINT_M2: f64 = 30.0;

/// Estimated residents of one building (footprint area in m²).
pub fn residents(b: &Building, footprint_m2: f64) -> f64 {
    let Some((share, default_levels)) = residential(&b.kind) else { return 0.0 };
    if footprint_m2 < MIN_DWELLING_FOOTPRINT_M2 {
        return 0.0;
    }
    let levels = b
        .levels
        .or_else(|| b.height_m.map(|h| (h / 3.0).round()))
        .filter(|l| *l >= 1.0 && *l <= 60.0)
        .unwrap_or(default_levels);
    footprint_m2 * levels * share / FLOOR_M2_PER_PERSON
}

// ---------- evacuation sites (no surveyed capacities yet) ----------

/// Covered floor per evacuee, m² (Sphere minimum standard).
pub const SHELTER_M2_PER_PERSON: f64 = 3.5;
/// Share of a building's floor usable for sleeping (halls, classrooms; not corridors, toilets).
const USABLE_FLOOR_SHARE: f64 = 0.5;
/// People per deployable module (tent / container unit).
pub const MODULE_CAPACITY: f64 = 50.0;
/// Ground needed per module including spacing and access, m².
pub const MODULE_FOOTPRINT_M2: f64 = 250.0;
/// Share of an open area that can take modules (parks have trees, paths, slopes).
const OPEN_USABLE_SHARE: f64 = 0.5;
/// Campus polygons (amenity=school without building tag) are mostly built or paved.
const CAMPUS_USABLE_SHARE: f64 = 0.2;
const MAX_MODULES_PER_SITE: u32 = 40;
/// Smaller open areas (tennis courts, playgrounds) are skipped.
const MIN_OPEN_AREA_M2: f64 = 2000.0;
const MIN_BUILDING_FOOTPRINT_M2: f64 = 200.0;
/// Capacity assumed for a site mapped only as a point.
const POINT_SITE_CAPACITY: f64 = 100.0;

pub struct SiteCapacity {
    pub base: f64,
    pub q: f64,
    pub max_modules: u32,
}

/// B_j, q_j, M_j for an OSM candidate (area in m², None for points).
pub fn site_capacity(s: &OsmSite, area_m2: Option<f64>) -> Option<SiteCapacity> {
    let modules = |area: f64, share: f64| ((area * share / MODULE_FOOTPRINT_M2).floor() as u32).min(MAX_MODULES_PER_SITE);
    let open = s.kind.starts_with("leisure=") || s.kind.starts_with("landuse=");
    match area_m2 {
        None => Some(SiteCapacity { base: POINT_SITE_CAPACITY, q: MODULE_CAPACITY, max_modules: 0 }),
        Some(a) if s.building => {
            if a < MIN_BUILDING_FOOTPRINT_M2 {
                return None;
            }
            let levels = s.levels.filter(|l| *l >= 1.0 && *l <= 30.0).unwrap_or(match s.kind.as_str() {
                "building=sports_hall" | "leisure=sports_hall" | "building=gymnasium" => 1.0,
                _ => 2.0,
            });
            let base = (a * levels * USABLE_FLOOR_SHARE / SHELTER_M2_PER_PERSON).floor();
            Some(SiteCapacity { base, q: MODULE_CAPACITY, max_modules: 0 })
        }
        Some(a) if open => {
            if a < MIN_OPEN_AREA_M2 {
                return None;
            }
            let m = modules(a, OPEN_USABLE_SHARE);
            (m > 0).then_some(SiteCapacity { base: 0.0, q: MODULE_CAPACITY, max_modules: m })
        }
        Some(a) => {
            // School / community campus without a building tag: modules in the yard.
            let m = modules(a, CAMPUS_USABLE_SHARE);
            (m > 0).then_some(SiteCapacity { base: 0.0, q: MODULE_CAPACITY, max_modules: m })
        }
    }
}

/// Where a run's residents come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopulationSource {
    /// `districts` in the request.
    Table,
    /// GHSL GHS-POP 100 m cells from ReliefGrid, placed by the OSM estimate.
    Ghsl,
    /// OSM residential floor area only (hard-coded factors below).
    OsmEstimate,
}

impl PopulationSource {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Table => "district table from request",
            Self::Ghsl => "GHSL GHS-POP 2025 (100 m, via ReliefGrid), placed within cells by OSM residential floor area",
            Self::OsmEstimate => "estimate from OSM residential floor area (hard-coded)",
        }
    }
}

/// Human-readable list for the `data_gaps` field of every response.
pub fn data_gaps(population: PopulationSource, flood_observed: bool) -> Vec<String> {
    let mut v = Vec::new();
    if population == PopulationSource::Ghsl {
        v.push(
            "population: GHSL GHS-POP 2025 model (residents at night, 100 m cells), not census; \
             within each cell placed by OSM residential floor area. Pass `districts` for census figures."
                .into(),
        );
    }
    if population == PopulationSource::OsmEstimate {
        v.push(format!(
            "population: no census data; estimated from OSM residential floor area \
             ({FLOOR_M2_PER_PERSON} m² per person, untagged buildings {}% residential). \
             Pass `districts` to use real figures.",
            UNTAGGED_RESIDENTIAL_SHARE * 100.0
        ));
    }
    v.push(format!(
        "site capacities: estimated, not surveyed (indoor {SHELTER_M2_PER_PERSON} m²/person on \
         {}% of floor area; modules of {MODULE_CAPACITY} people per {MODULE_FOOTPRINT_M2} m² on \
         {}% of open areas). Pass `sites` with real B_j, q_j, M_j.",
        USABLE_FLOOR_SHARE * 100.0,
        OPEN_USABLE_SHARE * 100.0
    ));
    v.push("site suitability S_j: unknown for OSM candidates (all flagged NEEDS_SITE_CHECK).".into());
    v.push("modules_available: not configured (stock of deployable modules).".into());
    if !flood_observed {
        v.push(
            "observed flood extent: no Copernicus GFM product connected; pass `flood.extent` \
             (GeoJSON) or use `flood.synthetic_rise_m` for a what-if."
                .into(),
        );
    }
    v.push("SAR exclusion mask and flood likelihood (GFM): not available; nothing excluded, confidence null.".into());
    v.push(
        "reference water: 30-day Sentinel-1 median water mask instead of the GFM reference water \
         mask (airport runways can show as water)."
            .into(),
    );
    v.push("building footprints for ground elevation: OSM; DEM is a DSM (GLO-30 includes buildings).".into());
    v
}
