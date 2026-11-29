/**
 * Shapes returned by central-api (`../central-api/src/server.rs`, `src/evac/output.rs`).
 * Only the fields the dashboard reads are typed; the rest stays `unknown`.
 */

export type Bbox = [minLon: number, minLat: number, maxLon: number, maxLat: number];

/** A layer is `true` when cached, or a "done/total tiles" string while OSM tiles download. */
export type LayerState = boolean | string;

export interface CityStatus {
  city: string;
  name: string;
  bbox: Bbox;
  evacuation_ready: boolean;
  preparing: boolean;
  last_error: string | null;
  layers: {
    terrain: boolean;
    water: boolean;
    buildings: LayerState;
    walk_network: LayerState;
    sites: LayerState;
    /** "ghsl" | "osm_estimate" | false (ReliefGrid configured but not fetched yet) */
    population: string | false;
    /** OSM river centerlines for the flood prediction (fetched from Overpass on first prediction). */
    rivers?: boolean;
    /** A GEDTM30 bare-earth terrain clip is available (else the Copernicus DEM substitutes). */
    gedtm30?: boolean;
  };
}

export interface CityPreset {
  slug: string;
  name: string;
  country: string;
  bbox: Bbox;
  status?: CityStatus;
}

export interface CitiesResponse {
  default: string;
  cities: CityPreset[];
}

export type Mode = 'plan' | 'respond';
/** Dashboard view: the city's evacuation sites (no flood, no solve) or a flood projection run. */
export type ViewMode = 'sites' | 'respond';

/** One usable evacuation spot from GET /api/evacuation/sites (`evac::catalogue`). */
export interface CatalogueSite {
  id: string;
  name: string | null;
  kind: string;
  lon: number;
  lat: number;
  base_capacity: number;
  module_capacity: number;
  max_modules: number;
  /** Building plus every module the site can take. */
  capacity: number;
  ground_m: number | null;
  /** Height above the nearest stream, m. */
  hand_m: number | null;
}

export interface SiteCatalogue {
  city: { slug: string; name: string };
  aoi: Bbox;
  rules: { plan_min_hand_m: number | null; min_station_capacity: number | null; freeboard_m: number; snap_m: number };
  summary: {
    candidates: number;
    sites: number;
    capacity: number;
    capacity_without_modules: number;
    excluded: { low: number; small: number; unsuitable: number; off_network: number };
  };
  sites: CatalogueSite[];
}

/** Body of POST /api/evacuation (subset of `evac::config::Request`). */
export interface EvacRequest {
  config: {
    mode: Mode;
    modules_available?: number;
    max_new_stations?: number;
    district_cell_m?: number;
    timeout_s?: number;
  };
  aoi?: Bbox;
  flood?: { synthetic_rise_m: number } | { prediction: PredictionRequest };
}

// ---------- river flood prediction (DETECTOR V4/V5, `central-api/src/predict/`) ----------

export type ScenarioType = 'prescribed_stage' | 'live' | 'live_trend' | 'external_forecast' | 'rainfall';

/** Rainfall scenario inputs (`predict::runoff::RainParams`). */
export interface RainfallParams {
  /** Multiplier on the forecast rain. */
  scale?: number;
  /** What-if storm: catchment-mean mm over `extra_hours` from now. */
  extra_mm?: number;
  extra_hours?: number;
  /** Catchment-mean mm per hour from now, replacing the forecast. */
  hourly_mm?: number[];
  curve_number?: number;
  antecedent_hours?: number;
}

export interface FloodLevel {
  name: string;
  stage_m: number;
}

/** A gauge from GET /api/prediction/gauges (ČHMÚ / PEGELONLINE). Stages are m above the gauge zero. */
export interface LiveGauge {
  station_id: string;
  name: string | null;
  river: string | null;
  longitude: number;
  latitude: number;
  gauge_zero_m: number;
  vertical_datum: string;
  baseline_stage_m: number | null;
  flood_levels: FloodLevel[];
  provider: string | null;
  url: string | null;
  latest_stage_m: number | null;
  latest_at: string | null;
  trend_m_per_h: number | null;
  trend_60min_stage_m: number | null;
  forecast_max_stage_m: number | null;
  forecast_60min_stage_m: number | null;
  /** [timestamp, stage_m] */
  forecast: [string, number][];
  recent: [string, number][];
  flags: string[];
}

export interface GaugesResponse {
  city: { slug: string; name: string };
  gauges: LiveGauge[];
  notes: string[];
  fetched: string;
}

/** Body of POST /api/prediction (`predict::Request`). */
export interface PredictionRequest {
  gauge_source?: 'auto' | 'request';
  gauges?: unknown[];
  stages?: Record<string, number>;
  exclude?: string[];
  scenario?: {
    type?: ScenarioType;
    horizon_min?: number;
    trend_window_min?: number;
    rising_only?: boolean;
    max_age_min?: number;
    what_if_rise_m?: number;
    /** Time between animation frames, min; 0 = automatic. */
    step_min?: number;
    rainfall?: RainfallParams;
  };
  strict?: boolean;
  aoi?: Bbox;
  /** Also compute animation frames (`timeline`). */
  animate?: boolean;
}

/** Per-gauge stage a prediction used (`predict::stage::GaugeStage`). */
export interface GaugeStage {
  station_id: string;
  name: string | null;
  river: string | null;
  longitude: number;
  latitude: number;
  baseline_stage_m: number | null;
  observed_stage_m: number | null;
  observed_at: string | null;
  trend_m_per_h: number | null;
  stage_m: number | null;
  method: string;
  usable: boolean;
  flags: string[];
  snap_m: number | null;
  flood_levels: FloodLevel[];
  /** Stage on the frame axis (time-varying scenarios). */
  series?: SeriesPoint[];
  rain?: RainSummary;
}

export interface SeriesPoint {
  time: string;
  stage_m: number;
  discharge_m3s?: number;
  /** Catchment rain since the previous point, mm. */
  rain_mm?: number;
}

/** What the rainfall scenario computed for a gauge (`predict::stage::RainSummary`). */
export interface RainSummary {
  catchment_km2: number;
  catchment_center: [number, number] | null;
  antecedent_mm: number;
  forecast_mm: number;
  excess_mm: number;
  snow_cm: number;
  curve_number: number;
  nash_k_h: number;
  discharge_now_m3s: number;
  peak_discharge_m3s: number;
  peak_at: string;
  /** [hour end, mm] from the antecedent window to the horizon. */
  hourly: [string, number][];
}

export interface TimelineFrame {
  index: number;
  /** Null for a ramp (prescribed stages). */
  time: string | null;
  hours: number | null;
  fraction: number | null;
  stages_m: Record<string, number>;
  areas_km2: { v4_additional: number; v5_additional: number };
  max_depth_on_land_m: number;
  url: string;
}

/** Animation of a prediction: the flood at each step of the gauges' stage series. */
export interface Timeline {
  kind: 'time' | 'ramp';
  step_min: number | null;
  description: string;
  legend: { depth_m: [number, string][]; hand_only: string; water: string };
  frames: TimelineFrame[];
  bounds: Bbox;
}

export interface PredictionAreas {
  v4_peak: number;
  hand: number;
  v5_union: number;
  hand_only: number;
  v4_additional: number;
  v5_additional: number;
  v5_flood_on_land: number;
  baseline_water_proxy: number;
  zones: { high_risk: number; potential_flood: number; candidate: number; unknown: number };
}

/** Response of POST /api/prediction: the manifest plus links. */
export interface PredictionResult {
  id: string;
  city: { slug: string; name: string };
  model_version: string;
  exclusion_policy: string;
  scenario_type: ScenarioType;
  reference_time: string;
  vertical_datum_verified: boolean;
  forecast_skill_validated: boolean;
  terrain: { dataset: string; bare_earth: boolean };
  gauges_used: number;
  areas_km2: PredictionAreas;
  max_depth_proxy_m: number;
  warnings: { code: string; message: string }[];
  gauges: GaugeStage[];
  rivers: { gauged: { river: string | null; gauges: string[] }[]; ungauged: { river: string | null; length_km: number }[] };
  /** Pass as `flood.prediction` of an evacuation run: the same map as prescribed stages. */
  replay_request: PredictionRequest;
  overlay: { url: string; bounds: Bbox; legend: Record<string, string> };
  timeline?: Timeline | null;
  links: Record<string, string>;
  seconds: number;
}

export interface JobRunning {
  id: string;
  city: string;
  status: 'running';
  elapsed_s: number;
  url: string;
}

export interface JobFailed {
  id: string;
  status: 'failed';
  error: string;
}

export interface NotReady {
  status: 'preparing';
  error: string;
  retry_after_s: number;
  progress: CityStatus;
}

export interface Station {
  id: string;
  name: string | null;
  kind: string;
  source: string;
  status: string;
  provisional: boolean;
  new: boolean;
  base_capacity: number;
  module_capacity: number;
  modules_total: number;
  modules_new: number;
  max_modules: number;
  capacity: number;
  assigned: number;
  utilisation: number | null;
  risk_group: string | null;
  hand_m: number | null;
  ground_elevation_m: number | null;
  freeboard_m: number | null;
  flags: string[];
  lon: number;
  lat: number;
}

export interface District {
  id: string;
  population: number;
  demand: number;
  served: number;
  late: number;
  unserved: number;
  /** Why people stay unserved (null when everyone is placed). */
  unserved_reason: 'NO_NETWORK' | 'NO_SITE_IN_REACH' | 'CAPACITY' | null;
  rescue: number;
  coverage: number | null;
  timely_coverage: number | null;
  flags: string[];
  lon: number;
  lat: number;
}

export interface UnavailableSite {
  id: string;
  name: string | null;
  kind: string;
  status: string;
  reason: string;
  lon: number;
  lat: number;
}

export interface Assignment {
  district: string;
  site: string;
  people: number;
  walk_s: number | null;
  late: boolean;
  route_flags: string[];
  /** Walk beyond t_max or to a site below the minimum station size. */
  fallback: boolean;
}

export interface Summary {
  walking_demand: number;
  served: number;
  unserved: number;
  unserved_by_reason: { no_network: number; no_site_in_reach: number; capacity: number };
  /** People on fallback pairs (long walk or small site). */
  served_by_fallback: number;
  served_within_t0: number;
  rescue_demand: number;
  stations_open: number;
  stations_new: number;
  modules_new: number;
  modules_left: number | null;
  total_capacity: number;
  reserve: number;
  coverage: number | null;
  timely_coverage: number | null;
  peak_utilisation: number | null;
  mean_walk_s: number | null;
  districts: number;
  candidate_sites: number;
  eligible_sites: number;
}

type FC<P> = GeoJSON.FeatureCollection<GeoJSON.Geometry, P>;

export interface EvacResult {
  id: string;
  city: { slug: string; name: string };
  status: 'OPTIMAL' | 'FEASIBLE' | 'PARTIAL' | 'INFEASIBLE';
  mode: Mode;
  seconds: number;
  provenance: Record<string, unknown> & { population?: string; flood_map?: string; grid_m?: number };
  warnings: unknown[];
  data_gaps: unknown[];
  limitations: string[];
  summary: Summary;
  flood: {
    area_km2: Record<'permanent_water' | 'flooded' | 'flooded_inferred' | 'at_risk' | 'unknown' | 'dry', number>;
    max_depth_m: number | null;
  };
  stations: Station[];
  districts: District[];
  assignments: Assignment[];
  unavailable_sites: UnavailableSite[];
  geojson: {
    stations: FC<Station>;
    assignments: FC<Assignment>;
    districts: FC<District>;
    unavailable_sites: FC<UnavailableSite>;
  };
  flood_raster: { url: string; bounds: Bbox; legend: Record<string, string> };
  /** Present when the flood came from a gauge prediction. */
  prediction?: {
    model_version: string;
    areas_km2: PredictionAreas;
    excluded_candidates: { candidates: number; v4: number; hand_only: number; unknown: number; permanent_water: number; access: number; any: number };
  } | null;
}
