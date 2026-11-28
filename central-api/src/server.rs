//! HTTP API for the frontend. Every layer is built once into the city's cache dir
//! and served from disk afterwards; only Sentinel-1 water is refreshed, and only
//! when the catalog shows a newer scene than the one the cache was built from.
//!
//! Every endpoint takes `?city=` (a preset slug from /api/cities or a bbox
//! `min_lon,min_lat,max_lon,max_lat`); without it the AOI from the command line
//! is used. Each city has its own cache directory and its own locks.

use anyhow::{anyhow, Result};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, Mutex, RwLock, Semaphore};
use tower_http::{compression::CompressionLayer, cors::CorsLayer};

use crate::{
    cities,
    evac::{self, config::Request, CityData},
    layers::{self, Config},
    osm::{self, Building},
    reliefgrid,
};

/// Refuse building requests larger than this; the client should zoom in.
const MAX_BUILDINGS: usize = 60_000;
/// Finished evacuation runs kept in memory.
const MAX_JOBS: usize = 50;

struct City {
    slug: String,
    name: String,
    cfg: Config,
    // One lock per source so concurrent requests trigger a single download.
    terrain: Mutex<()>,
    water: Mutex<()>,
    contours: Mutex<()>,
    buildings_lock: Mutex<()>,
    buildings: RwLock<Option<Arc<Vec<Building>>>>,
    walk: Mutex<()>,
    sites: Mutex<()>,
    population: Mutex<()>,
    /// Detector inputs on the UTM grid, built once from the layers above.
    evac: RwLock<Option<Arc<CityData>>>,
    preparing: AtomicBool,
    prepare_error: std::sync::Mutex<Option<String>>,
}

enum JobState {
    Running,
    Done(Arc<Value>, Arc<Vec<u8>>),
    Failed(String),
}

struct Job {
    city: String,
    started: Instant,
    state: JobState,
}

struct App {
    base: Config,
    /// Cache root; each city's directory is `cities::dir_for(root, slug)`.
    root: std::path::PathBuf,
    default_slug: String,
    cities: Mutex<HashMap<String, Arc<City>>>,
    jobs: std::sync::Mutex<HashMap<String, Job>>,
    next_job: AtomicU64,
    /// HiGHS is multi-threaded; run at most two optimisations at once.
    solvers: Semaphore,
}

type Shared = Arc<App>;

struct ApiError(StatusCode, Value);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": format!("{e:#}") }))
    }
}

fn bad_request(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, json!({ "error": msg.into() }))
}

#[derive(Deserialize)]
struct CityParam {
    city: Option<String>,
}

impl App {
    /// The city named by `?city=`, created (without downloading anything) on first use.
    async fn city(&self, param: Option<&str>) -> Result<Arc<City>, ApiError> {
        let (slug, name, bbox) = match param {
            None | Some("") => {
                let name = cities::CITIES.iter().find(|c| c.slug == self.default_slug).map_or("default AOI", |c| c.name);
                (self.default_slug.clone(), name.to_string(), self.base.bbox)
            }
            Some(p) => cities::resolve(p).map_err(|e| bad_request(format!("{e:#}")))?,
        };
        let mut map = self.cities.lock().await;
        if let Some(c) = map.get(&slug) {
            return Ok(c.clone());
        }
        let mut cfg = self.base.clone();
        cfg.bbox = bbox;
        cfg.dir = cities::dir_for(&self.root, &slug);
        let city = Arc::new(City {
            slug: slug.clone(),
            name,
            cfg,
            terrain: Mutex::new(()),
            water: Mutex::new(()),
            contours: Mutex::new(()),
            buildings_lock: Mutex::new(()),
            buildings: RwLock::new(None),
            walk: Mutex::new(()),
            sites: Mutex::new(()),
            population: Mutex::new(()),
            evac: RwLock::new(None),
            preparing: AtomicBool::new(false),
            prepare_error: std::sync::Mutex::new(None),
        });
        map.insert(slug, city.clone());
        Ok(city)
    }
}

/// Run a blocking layer builder off the async runtime.
async fn blocking(cfg: &Config, f: fn(&Config) -> Result<()>) -> Result<()> {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || f(&cfg)).await?
}

/// Build `file` with `f` unless it is already cached.
async fn ensure(c: &City, lock: &Mutex<()>, file: &str, f: fn(&Config) -> Result<()>) -> Result<()> {
    if c.cfg.path(file).exists() {
        return Ok(());
    }
    let _guard = lock.lock().await;
    if !c.cfg.path(file).exists() {
        println!("[{}] building {file}", c.slug);
        blocking(&c.cfg, f).await?;
    }
    Ok(())
}

// The last file each builder writes marks the layer as complete.
async fn ensure_terrain(c: &City) -> Result<()> {
    ensure(c, &c.terrain, "terrain_dem.png", layers::fetch_terrain).await
}

async fn ensure_water(c: &City) -> Result<()> {
    ensure(c, &c.water, "water.png", layers::fetch_water).await?;
    ensure(c, &c.water, "water.geojson", layers::build_water_vectors).await
}

async fn ensure_contours(c: &City, interval: f64) -> Result<()> {
    ensure_terrain(c).await?;
    let file = layers::contours_file(interval);
    if c.cfg.path(&file).exists() {
        return Ok(());
    }
    let _guard = c.contours.lock().await;
    if !c.cfg.path(&file).exists() {
        let cfg = c.cfg.clone();
        tokio::task::spawn_blocking(move || layers::build_contours(&cfg, interval)).await??;
    }
    Ok(())
}

async fn buildings(c: &City) -> Result<Arc<Vec<Building>>> {
    if let Some(b) = c.buildings.read().await.clone() {
        return Ok(b);
    }
    ensure_terrain(c).await?;
    ensure(c, &c.buildings_lock, "buildings.json", layers::fetch_buildings).await?;
    let mut slot = c.buildings.write().await;
    if slot.is_none() {
        let cfg = c.cfg.clone();
        let loaded = tokio::task::spawn_blocking(move || layers::load_buildings(&cfg)).await??;
        *slot = Some(Arc::new(loaded));
    }
    Ok(slot.clone().unwrap())
}

/// Every layer the detector needs, then the detector's static inputs.
async fn prepare_evac(c: &City) -> Result<()> {
    ensure_terrain(c).await?;
    ensure_water(c).await?;
    ensure(c, &c.buildings_lock, "buildings.json", layers::fetch_buildings).await?;
    ensure(c, &c.walk, "walk_ways.json", layers::fetch_walk_network).await?;
    ensure(c, &c.sites, "sites_osm.json", layers::fetch_sites).await?;
    // Optional: without ReliefGrid the detector falls back to the OSM estimate.
    if reliefgrid::url().is_some() {
        if let Err(e) = ensure(c, &c.population, "population_ghsl.json", layers::fetch_population).await {
            eprintln!("[{}] ReliefGrid population failed, using the OSM estimate: {e:#}", c.slug);
        }
    }
    let cfg = c.cfg.clone();
    let data = tokio::task::spawn_blocking(move || evac::prepare(&cfg)).await??;
    *c.evac.write().await = Some(Arc::new(data));
    Ok(())
}

/// Start (re)building the detector inputs in the background; existing data stays
/// in use until the new one is ready.
fn start_prepare(c: Arc<City>) {
    if c.preparing.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        let r = prepare_evac(&c).await;
        *c.prepare_error.lock().unwrap() = r.as_ref().err().map(|e| format!("{e:#}"));
        match r {
            Ok(()) => println!("[{}] evacuation inputs ready", c.slug),
            Err(e) => eprintln!("[{}] evacuation inputs failed: {e:#}", c.slug),
        }
        c.preparing.store(false, Ordering::SeqCst);
    });
}

fn tile_progress(c: &City, dir: &str) -> String {
    let n = osm::tiles_for(c.cfg.bbox);
    let done = std::fs::read_dir(c.cfg.path(dir))
        .map(|d| d.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "json")).count())
        .unwrap_or(0);
    format!("{done}/{} tiles", n * n)
}

/// Which inputs exist for a city.
async fn readiness(c: &City) -> Value {
    let has = |f: &str| c.cfg.path(f).exists();
    json!({
        "city": c.slug,
        "name": c.name,
        "bbox": c.cfg.bbox,
        "evacuation_ready": c.evac.read().await.is_some(),
        "preparing": c.preparing.load(Ordering::SeqCst),
        "last_error": c.prepare_error.lock().unwrap().clone(),
        "layers": {
            "terrain": has("terrain_dem.png"),
            "water": has("water.geojson"),
            "buildings": if has("buildings.json") { json!(true) } else { json!(tile_progress(c, "osm_tiles")) },
            "walk_network": if has("walk_ways.json") { json!(true) } else { json!(tile_progress(c, "osm_walk")) },
            "sites": if has("sites_osm.json") { json!(true) } else { json!(tile_progress(c, "osm_sites")) },
            "population": if has("population_ghsl.json") { json!("ghsl") } else if reliefgrid::url().is_some() { json!(false) } else { json!("osm_estimate") },
        },
    })
}

async fn send_file(c: &City, file: &str, content_type: &str) -> Result<Response, ApiError> {
    let bytes = tokio::fs::read(c.cfg.path(file)).await.map_err(|e| anyhow!("read {file}: {e}"))?;
    Ok(([(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, "no-cache")], bytes).into_response())
}

// ---------- layer handlers ----------

async fn meta(State(app): State<Shared>, Query(cq): Query<CityParam>) -> Result<Json<Value>, ApiError> {
    let c = app.city(cq.city.as_deref()).await?;
    let mut m = layers::read_meta(&c.cfg);
    let aoi = c.cfg.aoi();
    let q = format!("city={}", c.slug);
    m["city"] = json!(c.slug);
    m["bbox"] = json!(aoi.bbox);
    m["layers"] = json!([
        { "id": "buildings", "type": "geojson", "url": format!("/api/layers/buildings?{q}&bbox={{minLon}},{{minLat}},{{maxLon}},{{maxLat}}"),
          "note": format!("bbox required, max {MAX_BUILDINGS} buildings per request") },
        { "id": "contours", "type": "geojson", "url": format!("/api/layers/contours?{q}&interval=10") },
        { "id": "water", "type": "geojson", "url": format!("/api/layers/water?{q}") },
        { "id": "terrain_png", "type": "image", "url": format!("/api/raster/terrain.png?{q}"), "bounds": aoi.bbox },
        { "id": "water_png", "type": "image", "url": format!("/api/raster/water.png?{q}"), "bounds": aoi.bbox },
        { "id": "terrain_tif", "type": "geotiff", "url": format!("/api/raster/terrain.tif?{q}") },
        { "id": "water_mask_tif", "type": "geotiff", "url": format!("/api/raster/water_mask.tif?{q}") },
        { "id": "s1_vv_tif", "type": "geotiff", "url": format!("/api/raster/s1_vv.tif?{q}") },
        { "id": "evacuation", "type": "json", "url": format!("/api/evacuation?{q}&mode=plan"),
          "note": "POST a JSON request body for full control; see /api/evacuation/schema" }
    ]);
    Ok(Json(m))
}

#[derive(Deserialize)]
struct BboxQuery {
    bbox: Option<String>,
}

async fn buildings_layer(
    State(app): State<Shared>,
    Query(cq): Query<CityParam>,
    Query(q): Query<BboxQuery>,
) -> Result<Response, ApiError> {
    let c = app.city(cq.city.as_deref()).await?;
    let raw = q.bbox.ok_or_else(|| bad_request("bbox=minLon,minLat,maxLon,maxLat is required"))?;
    let v: Vec<f64> = raw.split(',').filter_map(|s| s.trim().parse().ok()).collect();
    let bbox: [f64; 4] = v.try_into().map_err(|_| bad_request("bbox needs 4 numbers"))?;

    // Don't hold the request for the whole first download (can take tens of minutes).
    if c.buildings.read().await.is_none() && !c.cfg.path("buildings.json").exists() && c.buildings_lock.try_lock().is_err() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": format!("buildings still downloading from OpenStreetMap ({})", tile_progress(&c, "osm_tiles")) }),
        ));
    }
    let all = buildings(&c).await?;
    let hits: Vec<&Building> = all.iter().filter(|b| osm::intersects(&b.bbox, &bbox)).collect();
    if hits.len() > MAX_BUILDINGS {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": format!("{} buildings in bbox (max {MAX_BUILDINGS}); zoom in", hits.len()) }),
        ));
    }
    let body = osm::to_geojson(hits.into_iter());
    Ok(([(header::CONTENT_TYPE, "application/geo+json")], body).into_response())
}

#[derive(Deserialize)]
struct ContourQuery {
    interval: Option<f64>,
}

async fn contours_layer(
    State(app): State<Shared>,
    Query(cq): Query<CityParam>,
    Query(q): Query<ContourQuery>,
) -> Result<Response, ApiError> {
    let c = app.city(cq.city.as_deref()).await?;
    let interval = q.interval.unwrap_or(10.0);
    if !(1.0..=200.0).contains(&interval) || interval.fract() != 0.0 {
        return Err(bad_request("interval must be a whole number of metres, 1–200"));
    }
    ensure_contours(&c, interval).await?;
    send_file(&c, &layers::contours_file(interval), "application/geo+json").await
}

async fn water_layer(State(app): State<Shared>, Query(cq): Query<CityParam>) -> Result<Response, ApiError> {
    let c = app.city(cq.city.as_deref()).await?;
    ensure_water(&c).await?;
    send_file(&c, "water.geojson", "application/geo+json").await
}

async fn raster(
    State(app): State<Shared>,
    Query(cq): Query<CityParam>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let c = app.city(cq.city.as_deref()).await?;
    let (file, ct) = match name.as_str() {
        "terrain.png" => ("terrain_dem.png", "image/png"),
        "terrain.tif" => ("terrain_dem.tif", "image/tiff"),
        "water.png" => ("water.png", "image/png"),
        "water_mask.tif" => ("water_mask.tif", "image/tiff"),
        "s1_vv.tif" => ("s1_vv_db.tif", "image/tiff"),
        _ => return Err(ApiError(StatusCode::NOT_FOUND, json!({ "error": format!("unknown raster {name}") }))),
    };
    if file.starts_with("terrain") {
        ensure_terrain(&c).await?;
    } else {
        ensure_water(&c).await?;
    }
    send_file(&c, file, ct).await
}

#[derive(Deserialize)]
struct RefreshQuery {
    layer: String,
}

/// Force a rebuild of one source, ignoring the cache.
async fn refresh(
    State(app): State<Shared>,
    Query(cq): Query<CityParam>,
    Query(q): Query<RefreshQuery>,
) -> Result<Json<Value>, ApiError> {
    let c = app.city(cq.city.as_deref()).await?;
    match q.layer.as_str() {
        "water" => {
            let _g = c.water.lock().await;
            blocking(&c.cfg, layers::fetch_water).await?;
        }
        "terrain" => {
            let _g = c.terrain.lock().await;
            blocking(&c.cfg, layers::fetch_terrain).await?;
            // Contours derive from the DEM; drop them so they rebuild on demand.
            let _c = c.contours.lock().await;
            for e in std::fs::read_dir(&c.cfg.dir).map_err(anyhow::Error::from)?.flatten() {
                if e.file_name().to_string_lossy().starts_with("contours_") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        "buildings" => {
            ensure_terrain(&c).await?;
            let _g = c.buildings_lock.lock().await;
            let _ = std::fs::remove_dir_all(c.cfg.path("osm_tiles"));
            blocking(&c.cfg, layers::fetch_buildings).await?;
            *c.buildings.write().await = None;
        }
        "walk" => {
            let _g = c.walk.lock().await;
            let _ = std::fs::remove_dir_all(c.cfg.path("osm_walk"));
            blocking(&c.cfg, layers::fetch_walk_network).await?;
        }
        "sites" => {
            let _g = c.sites.lock().await;
            let _ = std::fs::remove_dir_all(c.cfg.path("osm_sites"));
            blocking(&c.cfg, layers::fetch_sites).await?;
        }
        "population" => {
            let _g = c.population.lock().await;
            blocking(&c.cfg, layers::fetch_population).await?;
        }
        other => return Err(bad_request(format!("unknown layer {other}; use water|terrain|buildings|walk|sites|population"))),
    }
    // The detector's static inputs derive from every layer: rebuild them if loaded.
    if c.evac.read().await.is_some() {
        start_prepare(c.clone());
    }
    Ok(Json(layers::read_meta(&c.cfg)))
}

// ---------- cities ----------

async fn cities_list(State(app): State<Shared>) -> Json<Value> {
    let mut out = Vec::new();
    for preset in cities::CITIES {
        let c = app.city(Some(preset.slug)).await.ok();
        let mut v = json!({ "slug": preset.slug, "name": preset.name, "country": preset.country, "bbox": preset.bbox });
        if let Some(c) = c {
            v["status"] = readiness(&c).await;
        }
        out.push(v);
    }
    Json(json!({
        "default": app.default_slug,
        "cities": out,
        "custom": "any ?city=min_lon,min_lat,max_lon,max_lat (sides ≤ 0.6°) works too; first use downloads its layers",
    }))
}

/// Start downloading/building everything the detector needs for a city.
async fn prepare(State(app): State<Shared>, Query(cq): Query<CityParam>) -> Result<Response, ApiError> {
    let c = app.city(cq.city.as_deref()).await?;
    if c.evac.read().await.is_none() {
        start_prepare(c.clone());
    }
    Ok((StatusCode::ACCEPTED, Json(readiness(&c).await)).into_response())
}

// ---------- evacuation ----------

fn not_ready(status: Value) -> ApiError {
    let mut body = json!({
        "status": "preparing",
        "error": "evacuation inputs for this city are still being built (first use downloads OSM data: tens of minutes for a large city)",
        "retry_after_s": 30,
    });
    body["progress"] = status;
    ApiError(StatusCode::SERVICE_UNAVAILABLE, body)
}

/// Optimisation on a dedicated thread with a large stack (the flow search recurses).
async fn compute(data: Arc<CityData>, req: Request) -> Result<evac::Output> {
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new().name("evac".into()).stack_size(256 << 20).spawn(move || {
        let _ = tx.send(evac::run(&data, &req));
    })?;
    rx.await.map_err(|_| anyhow!("evacuation worker crashed"))?
}

fn job_response(id: &str, job: &Job) -> Response {
    match &job.state {
        JobState::Running => (
            StatusCode::ACCEPTED,
            Json(json!({
                "id": id, "city": job.city, "status": "running",
                "elapsed_s": job.started.elapsed().as_secs(), "url": format!("/api/evacuation/{id}"),
            })),
        )
            .into_response(),
        JobState::Done(v, _) => Json(v.as_ref().clone()).into_response(),
        JobState::Failed(e) => {
            (StatusCode::BAD_REQUEST, Json(json!({ "id": id, "status": "failed", "error": e }))).into_response()
        }
    }
}

async fn submit(app: Shared, city: Option<&str>, req: Request, wait: bool) -> Result<Response, ApiError> {
    req.validate().map_err(|e| bad_request(format!("{e:#}")))?;
    let c = app.city(city).await?;
    let Some(data) = c.evac.read().await.clone() else {
        start_prepare(c.clone());
        return Err(not_ready(readiness(&c).await));
    };
    let id = format!(
        "{:x}{:04x}",
        chrono::Utc::now().timestamp_millis(),
        app.next_job.fetch_add(1, Ordering::Relaxed) & 0xffff
    );
    {
        let mut jobs = app.jobs.lock().unwrap();
        if jobs.len() >= MAX_JOBS {
            let oldest = jobs
                .iter()
                .filter(|(_, j)| !matches!(j.state, JobState::Running))
                .min_by_key(|(_, j)| j.started)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                jobs.remove(&k);
            }
        }
        jobs.insert(id.clone(), Job { city: c.slug.clone(), started: Instant::now(), state: JobState::Running });
    }
    let (app2, id2, slug, name) = (app.clone(), id.clone(), c.slug.clone(), c.name.clone());
    let task = tokio::spawn(async move {
        let _permit = app2.solvers.acquire().await;
        let state = match compute(data, req).await {
            Ok(out) => {
                let mut v = out.json;
                v["id"] = json!(id2);
                v["city"] = json!({ "slug": slug, "name": name });
                v["flood_raster"]["url"] = json!(format!("/api/evacuation/{id2}/flood_state.png"));
                v["links"] = json!({
                    "self": format!("/api/evacuation/{id2}"),
                    "stations": format!("/api/evacuation/{id2}/stations.geojson"),
                    "assignments": format!("/api/evacuation/{id2}/assignments.geojson"),
                    "districts": format!("/api/evacuation/{id2}/districts.geojson"),
                    "unavailable_sites": format!("/api/evacuation/{id2}/unavailable_sites.geojson"),
                    "flood_state_png": format!("/api/evacuation/{id2}/flood_state.png"),
                });
                println!("[{slug}] evacuation run {id2}: {} in {}s", v["status"], v["seconds"]);
                JobState::Done(Arc::new(v), Arc::new(out.png))
            }
            Err(e) => JobState::Failed(format!("{e:#}")),
        };
        if let Some(j) = app2.jobs.lock().unwrap().get_mut(&id2) {
            j.state = state;
        }
    });
    if wait {
        let _ = task.await;
    }
    let jobs = app.jobs.lock().unwrap();
    Ok(job_response(&id, jobs.get(&id).ok_or_else(|| anyhow!("job vanished"))?))
}

#[derive(Deserialize)]
struct EvacPostQuery {
    city: Option<String>,
    wait: Option<bool>,
}

/// Full control: the body is a detector request (see /api/evacuation/schema).
async fn evacuation_post(State(app): State<Shared>, Query(q): Query<EvacPostQuery>, body: Bytes) -> Result<Response, ApiError> {
    let req: Request = if body.iter().all(u8::is_ascii_whitespace) {
        Request::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| bad_request(format!("request body: {e}")))?
    };
    submit(app, q.city.as_deref(), req, q.wait.unwrap_or(false)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EvacGetQuery {
    city: Option<String>,
    mode: Option<evac::config::Mode>,
    modules_available: Option<u32>,
    max_new_stations: Option<u32>,
    /// Synthetic flood for `respond`: river + rise_m.
    rise_m: Option<f64>,
    /// Sub-area min_lon,min_lat,max_lon,max_lat.
    aoi: Option<String>,
    district_cell_m: Option<f64>,
    timeout_s: Option<f64>,
    /// Default true for GET: wait for the result.
    wait: Option<bool>,
}

/// Quick runs from a browser or curl, e.g. `?city=brno&mode=plan&modules_available=200`.
async fn evacuation_get(State(app): State<Shared>, Query(q): Query<EvacGetQuery>) -> Result<Response, ApiError> {
    let mut req = Request::default();
    let c = &mut req.config;
    if let Some(m) = q.mode {
        c.mode = m;
    }
    c.modules_available = q.modules_available;
    c.max_new_stations = q.max_new_stations;
    if let Some(v) = q.district_cell_m {
        c.district_cell_m = v;
    }
    if let Some(v) = q.timeout_s {
        c.timeout_s = v;
    }
    if let Some(r) = q.rise_m {
        req.flood = Some(evac::config::FloodInput { synthetic_rise_m: Some(r), ..Default::default() });
    }
    if let Some(a) = q.aoi {
        let v: Vec<f64> = a.split(',').filter_map(|s| s.trim().parse().ok()).collect();
        req.aoi = Some(v.try_into().map_err(|_| bad_request("aoi needs 4 numbers"))?);
    }
    submit(app, q.city.as_deref(), req, q.wait.unwrap_or(true)).await
}

async fn evacuation_job(State(app): State<Shared>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let jobs = app.jobs.lock().unwrap();
    let job = jobs.get(&id).ok_or_else(|| ApiError(StatusCode::NOT_FOUND, json!({ "error": format!("no run {id}") })))?;
    Ok(job_response(&id, job))
}

async fn evacuation_file(State(app): State<Shared>, Path((id, file)): Path<(String, String)>) -> Result<Response, ApiError> {
    let jobs = app.jobs.lock().unwrap();
    let job = jobs.get(&id).ok_or_else(|| ApiError(StatusCode::NOT_FOUND, json!({ "error": format!("no run {id}") })))?;
    let JobState::Done(v, png) = &job.state else {
        return Ok(job_response(&id, job));
    };
    if file == "flood_state.png" {
        return Ok(([(header::CONTENT_TYPE, "image/png")], png.as_ref().clone()).into_response());
    }
    let layer = file.strip_suffix(".geojson").unwrap_or("");
    match v["geojson"].get(layer) {
        Some(fc) if !layer.is_empty() => Ok(([(header::CONTENT_TYPE, "application/geo+json")], fc.to_string()).into_response()),
        _ => Err(ApiError(StatusCode::NOT_FOUND, json!({ "error": format!("unknown file {file}") }))),
    }
}

/// Defaults and an example body for POST /api/evacuation.
async fn evacuation_schema() -> Json<Value> {
    Json(json!({
        "defaults": Request::default(),
        "example_respond": {
            "config": { "mode": "respond", "modules_available": 50 },
            "flood": {
                "extent": { "type": "FeatureCollection", "features": ["… (Multi)Polygon features in EPSG:4326 …"] },
                "acquired": "2026-11-28T05:09:04Z",
                "source": "Copernicus GFM observed flood extent"
            },
            "preinstalled": [{ "site": "way/123456", "modules": 4 }],
            "site_status": { "way/123456": "operational" }
        },
        "example_synthetic": { "config": { "mode": "respond", "modules_available": 50 }, "flood": { "synthetic_rise_m": 3.0 } },
        "example_plan": { "config": { "mode": "plan", "modules_available": 300, "district_cell_m": 400 } },
        "population_table": { "districts": [{ "id": "praha-1", "lon": 14.42, "lat": 50.087, "population": 29000 }] },
    }))
}

/// Periodically refresh water when Sentinel-1 has a newer scene than the cache.
async fn watch_sentinel1(app: Shared, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let cities: Vec<Arc<City>> = app.cities.lock().await.values().cloned().collect();
        for c in cities.into_iter().filter(|c| c.cfg.path("water.png").exists()) {
            let cfg = c.cfg.clone();
            let latest = tokio::task::spawn_blocking(move || layers::latest_scene(&cfg)).await;
            let cached = layers::read_meta(&c.cfg)["water"]["most_recent_scene"].as_str().map(String::from);
            match latest {
                Ok(Ok(Some(new))) if Some(&new) > cached.as_ref() => {
                    println!("[{}] new Sentinel-1 scene {new}, refreshing water", c.slug);
                    let r = {
                        let _g = c.water.lock().await;
                        blocking(&c.cfg, layers::fetch_water).await
                    };
                    match r {
                        Err(e) => eprintln!("[{}] water refresh failed: {e:#}", c.slug),
                        Ok(()) if c.evac.read().await.is_some() => start_prepare(c.clone()),
                        Ok(()) => {}
                    }
                }
                Ok(Err(e)) => eprintln!("[{}] catalog check failed: {e:#}", c.slug),
                _ => {}
            }
        }
    }
}

/// Build every layer of the default city in the background so the first frontend request is fast.
async fn prewarm(app: Shared) {
    let Ok(c) = app.city(None).await else { return };
    let steps: [(&str, Result<()>); 4] = [
        ("terrain", ensure_terrain(&c).await),
        ("water", ensure_water(&c).await),
        ("contours", ensure_contours(&c, 10.0).await),
        ("buildings", buildings(&c).await.map(|_| ())),
    ];
    for (name, r) in steps {
        match r {
            Ok(()) => println!("layer ready: {name}"),
            Err(e) => eprintln!("layer {name} failed: {e:#}"),
        }
    }
    start_prepare(c);
}

/// `cfg` is the default city (its `dir` is already the city's directory); `root` the cache root.
pub async fn serve(cfg: Config, root: std::path::PathBuf, slug: String, port: u16, check_hours: f64, prewarm_default: bool) -> Result<()> {
    std::fs::create_dir_all(&cfg.dir)?;
    let app = Arc::new(App {
        base: cfg,
        root,
        default_slug: slug,
        cities: Mutex::new(HashMap::new()),
        jobs: std::sync::Mutex::new(HashMap::new()),
        next_job: AtomicU64::new(0),
        solvers: Semaphore::new(2),
    });
    if prewarm_default {
        tokio::spawn(prewarm(app.clone()));
    }
    tokio::spawn(watch_sentinel1(app.clone(), Duration::from_secs_f64(check_hours * 3600.0)));

    let router = Router::new()
        .route("/api/meta", get(meta))
        .route("/api/cities", get(cities_list))
        .route("/api/prepare", post(prepare))
        .route("/api/layers/buildings", get(buildings_layer))
        .route("/api/layers/contours", get(contours_layer))
        .route("/api/layers/water", get(water_layer))
        .route("/api/raster/{name}", get(raster))
        .route("/api/refresh", post(refresh))
        .route("/api/evacuation", get(evacuation_get).post(evacuation_post))
        .route("/api/evacuation/schema", get(evacuation_schema))
        .route("/api/evacuation/{id}", get(evacuation_job))
        .route("/api/evacuation/{id}/{file}", get(evacuation_file))
        .layer(CompressionLayer::new())
        .layer(CorsLayer::permissive())
        .with_state(app);

    let addr = format!("0.0.0.0:{port}");
    println!("serving API on http://localhost:{port}/api/meta");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, router).await?;
    Ok(())
}
