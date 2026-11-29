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

/** Body of POST /api/evacuation (subset of `evac::config::Request`). */
export interface EvacRequest {
  config: {
    mode: Mode;
    modules_available?: number;
    district_cell_m?: number;
    timeout_s?: number;
  };
  aoi?: Bbox;
  flood?: { synthetic_rise_m: number };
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
}

export interface Summary {
  walking_demand: number;
  served: number;
  unserved: number;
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
}
