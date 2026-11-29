mod cdse;
mod cities;
mod evac;
mod gauges;
mod layers;
mod maps;
mod osm;
mod pbf;
mod predict;
mod rainfall;
mod reliefgrid;
mod server;
mod vector;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

/// Flood maps from Copernicus: terrain (DEM), water (Sentinel-1), buildings (OSM),
/// and evacuation-site planning on top of them.
#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Download and build every layer into --dir, overwriting the cache
    Fetch {
        #[command(flatten)]
        aoi: AoiArgs,
        /// Contour interval in metres
        #[arg(long, default_value_t = 10.0)]
        interval: f64,
        /// Skip the OSM building download (slowest step)
        #[arg(long)]
        no_buildings: bool,
        /// Also download the OSM walk network, site candidates and (with
        /// RELIEFGRID_URL) GHSL population: the evacuation inputs
        #[arg(long)]
        evac: bool,
    },
    /// Rebuild contours and water polygons from cached rasters (no downloads)
    Vectors {
        #[command(flatten)]
        aoi: AoiArgs,
        #[arg(long, default_value_t = 10.0)]
        interval: f64,
    },
    /// Serve layers over HTTP; builds missing layers once, then serves from cache
    Serve {
        #[command(flatten)]
        aoi: AoiArgs,
        #[arg(long, default_value_t = 8080)]
        port: u16,
        /// Hours between Sentinel-1 catalog checks for a newer scene
        #[arg(long, default_value_t = 6.0)]
        check_hours: f64,
        /// Don't build the default city's layers at startup; every city is then
        /// built on its first request (or POST /api/prepare)
        #[arg(long)]
        no_prewarm: bool,
    },
    /// Plan or re-plan evacuation sites; downloads missing layers first
    Evacuate {
        #[command(flatten)]
        aoi: AoiArgs,
        /// JSON request (same as the POST /api/evacuation body); flags below override it
        #[arg(long)]
        request: Option<PathBuf>,
        /// plan | respond
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        modules_available: Option<u32>,
        /// Synthetic flood for respond: river + RISE_M metres
        #[arg(long)]
        rise_m: Option<f64>,
        /// Output directory for result.json, *.geojson and flood_state.png
        #[arg(long, default_value = "evac_out")]
        out: PathBuf,
    },
    /// River flood prediction (DETECTOR V4/V5) from gauge water levels
    Predict {
        #[command(flatten)]
        aoi: AoiArgs,
        #[command(flatten)]
        p: PredictArgs,
        /// Check inputs, gauges and stages without running the model
        #[arg(long)]
        dry_run: bool,
        /// Output directory: manifest.json, zones.png, v5_risk.tif, risk_zones.tif, …
        #[arg(long, default_value = "predict_out")]
        out: PathBuf,
    },
    /// Compare a prediction with an observed flood (evaluation only)
    Validate {
        #[command(flatten)]
        aoi: AoiArgs,
        #[command(flatten)]
        p: PredictArgs,
        /// Observed flood polygons (GeoJSON, EPSG:4326)
        #[arg(long)]
        observed: PathBuf,
        /// Area the observation mapped (GeoJSON); default the whole grid
        #[arg(long)]
        observed_aoi: Option<PathBuf>,
        /// Independent permanent water removed from both masks (GeoJSON); default Sentinel-1 reference water
        #[arg(long)]
        permanent_water: Option<PathBuf>,
        /// Evaluation ROI min_lon,min_lat,max_lon,max_lat
        #[arg(long, value_delimiter = ',', num_args = 4)]
        roi: Option<Vec<f64>>,
        #[arg(long, default_value = "validate_out")]
        out: PathBuf,
    },
}

#[derive(Args)]
struct PredictArgs {
    /// Prediction request JSON (POST /api/prediction body); flags below override it
    #[arg(long)]
    request: Option<PathBuf>,
    /// prescribed_stage | live | live_trend | external_forecast | rainfall
    #[arg(long)]
    scenario: Option<String>,
    /// Rainfall scenario: what-if storm, catchment-mean mm over --rain-hours from now
    #[arg(long)]
    rain_mm: Option<f64>,
    #[arg(long)]
    rain_hours: Option<f64>,
    /// Rainfall scenario: multiplier on the forecast rain
    #[arg(long)]
    rain_scale: Option<f64>,
    /// Rainfall scenario: SCS curve number (wet ≈ 85, dry ≈ 60)
    #[arg(long)]
    curve_number: Option<f64>,
    /// Also write animation frames (frame_K.png + timeline in the manifest)
    #[arg(long)]
    animate: bool,
    /// Scenario stage for a gauge, STATION_ID=METRES above gauge zero (repeatable)
    #[arg(long = "stage", value_parser = parse_stage)]
    stages: Vec<(String, f64)>,
    #[arg(long)]
    horizon_min: Option<f64>,
    /// What-if offset added to every gauge's stage, m
    #[arg(long, allow_hyphen_values = true)]
    what_if_m: Option<f64>,
    /// Only the request's gauges (no live providers)
    #[arg(long)]
    offline: bool,
    #[arg(long)]
    strict: bool,
}

fn parse_stage(s: &str) -> Result<(String, f64), String> {
    let (id, v) = s.rsplit_once('=').ok_or("expected STATION_ID=METRES")?;
    Ok((id.to_string(), v.parse().map_err(|e| format!("{e}"))?))
}

impl PredictArgs {
    fn request(self) -> Result<predict::Request> {
        let mut r = match &self.request {
            Some(p) => predict::read_request(p)?,
            None => Default::default(),
        };
        if let Some(s) = self.scenario {
            r.scenario.kind = serde_json::from_value(serde_json::json!(s)).context("--scenario")?;
        }
        if let Some(h) = self.horizon_min {
            r.scenario.horizon_min = h;
        }
        if let Some(w) = self.what_if_m {
            r.scenario.what_if_rise_m = w;
        }
        let rf = &mut r.scenario.rainfall;
        if let Some(v) = self.rain_mm {
            rf.extra_mm = v;
        }
        if let Some(v) = self.rain_hours {
            rf.extra_hours = v;
        }
        if let Some(v) = self.rain_scale {
            rf.scale = v;
        }
        if let Some(v) = self.curve_number {
            rf.curve_number = v;
        }
        r.animate |= self.animate;
        r.stages.extend(self.stages);
        if self.offline {
            r.gauge_source = predict::GaugeSource::Request;
        }
        r.strict |= self.strict;
        r.validate()?;
        Ok(r)
    }
}

/// Layers the detector (and so the predictor) needs; each built once.
fn ensure_layers(cfg: &layers::Config, rivers: bool) -> Result<()> {
    let steps: [(&str, fn(&layers::Config) -> Result<()>); 6] = [
        ("terrain_dem.png", layers::fetch_terrain),
        ("water.png", layers::fetch_water),
        ("buildings.json", layers::fetch_buildings),
        ("walk_ways.json", layers::fetch_walk_network),
        ("sites_osm.json", layers::fetch_sites),
        (predict::RIVERS_FILE, layers::fetch_rivers),
    ];
    for (file, f) in steps {
        if (rivers || file != predict::RIVERS_FILE) && !cfg.path(file).exists() {
            println!("building {file}");
            f(cfg)?;
        }
    }
    Ok(())
}

/// Gauges resolved and the model run, with a printed gauge table.
fn run_prediction(base: &predict::Base, req: &predict::Request) -> Result<(predict::Prediction, Vec<gauges::Gauge>)> {
    let (gs, notes) = predict::resolve_gauges(req, base.bbox);
    for n in &notes {
        eprintln!("gauges: {n}");
    }
    let p = predict::predict(base, req, &gs, &notes)?;
    for s in &p.gauges {
        println!(
            "  {:<22} {:<12} stage {:>6} m  ({}){}{}",
            s.name.clone().unwrap_or(s.station_id.clone()),
            s.river.clone().unwrap_or_default(),
            s.stage_m.map_or("—".into(), |v| format!("{v:.2}")),
            s.method,
            if s.usable { "" } else { "  NOT USED" },
            if s.flags.is_empty() { String::new() } else { format!("  {}", s.flags.join("; ")) },
        );
    }
    Ok((p, gs))
}

#[derive(Args)]
struct AoiArgs {
    /// City preset (prague, brno, vienna, …) or a bbox; overrides --bbox
    #[arg(long)]
    city: Option<String>,
    /// Bounding box min_lon,min_lat,max_lon,max_lat (default: Prague and surroundings)
    #[arg(long, value_delimiter = ',', num_args = 4,
          default_values_t = [14.20, 49.94, 14.72, 50.18])]
    bbox: Vec<f64>,
    /// Pixel size in metres (output is capped at 2500 px per side)
    #[arg(long, default_value_t = 20.0)]
    res: f64,
    /// Sentinel-1 window in days back from --to
    #[arg(long, default_value_t = 30)]
    days: i64,
    /// End of the Sentinel-1 window, YYYY-MM-DD (default: now)
    #[arg(long)]
    to: Option<String>,
    /// VV threshold in dB below which a pixel counts as water
    #[arg(long, default_value_t = -16.5, allow_hyphen_values = true)]
    vv_db: f64,
    /// VH threshold in dB below which a pixel counts as water
    #[arg(long, default_value_t = -23.0, allow_hyphen_values = true)]
    vh_db: f64,
    /// Elevation range (m) for the terrain PNG colour ramp
    #[arg(long, default_value_t = 150.0)]
    dem_min: f64,
    #[arg(long, default_value_t = 450.0)]
    dem_max: f64,
    /// Cache root; Prague uses it directly, other cities `cities/<slug>/` inside it
    #[arg(long, default_value = "data")]
    dir: PathBuf,
}

impl AoiArgs {
    /// City slug and bbox from --city, else from --bbox.
    fn city(&self) -> Result<(String, [f64; 4])> {
        if let Some(c) = &self.city {
            let (slug, _, bbox) = cities::resolve(c)?;
            return Ok((slug, bbox));
        }
        let bbox: [f64; 4] = self.bbox.as_slice().try_into()?;
        let slug = cities::preset_for(bbox).map(|c| c.slug.to_string()).unwrap_or_else(|| cities::slug_for(bbox));
        Ok((slug, bbox))
    }

    fn config(self) -> Result<layers::Config> {
        let (slug, bbox) = self.city()?;
        let id = std::env::var("CDSE_CLIENT_ID").context("CDSE_CLIENT_ID not set (see .env)")?;
        let secret = std::env::var("CDSE_CLIENT_SECRET")
            .context("CDSE_CLIENT_SECRET not set (see .env)")?;
        Ok(layers::Config {
            bbox,
            res: self.res,
            days: self.days,
            to: self.to,
            vv_db: self.vv_db,
            vh_db: self.vh_db,
            dem_min: self.dem_min,
            dem_max: self.dem_max,
            dir: cities::dir_for(&self.dir, &slug),
            client_id: id,
            client_secret: secret,
        })
    }
}

fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    match Cli::parse().cmd {
        Cmd::Fetch { aoi, interval, no_buildings, evac } => {
            let cfg = aoi.config()?;
            let a = cfg.aoi();
            println!("AOI {:?}, {}x{} px (~{} m) → {}", a.bbox, a.width, a.height, cfg.res, cfg.dir.display());
            println!("terrain");
            layers::fetch_terrain(&cfg)?;
            println!("contours ({interval} m)");
            layers::build_contours(&cfg, interval)?;
            println!("water");
            layers::fetch_water(&cfg)?;
            println!("OSM water areas");
            layers::fetch_osm_water(&cfg)?;
            if !no_buildings {
                println!("buildings");
                layers::fetch_buildings(&cfg)?;
            }
            if evac {
                println!("walk network");
                layers::fetch_walk_network(&cfg)?;
                println!("site candidates");
                layers::fetch_sites(&cfg)?;
                println!("rivers");
                layers::fetch_rivers(&cfg)?;
                if reliefgrid::url().is_some() {
                    println!("population (ReliefGrid)");
                    layers::fetch_population(&cfg)?;
                }
            }
            Ok(())
        }
        Cmd::Vectors { aoi, interval } => {
            let cfg = aoi.config()?;
            layers::build_contours(&cfg, interval)?;
            layers::build_water_vectors(&cfg)
        }
        Cmd::Serve { aoi, port, check_hours, no_prewarm } => {
            let (slug, _) = aoi.city()?;
            let root = aoi.dir.clone();
            let cfg = aoi.config()?;
            // Blocking reqwest must not run on the async runtime; the server
            // moves all CDSE/Overpass work onto spawn_blocking.
            tokio::runtime::Runtime::new()?.block_on(server::serve(cfg, root, slug, port, check_hours, !no_prewarm))
        }
        Cmd::Evacuate { aoi, request, mode, modules_available, rise_m, out } => {
            let cfg = aoi.config()?;
            let mut req: evac::config::Request = match request {
                Some(p) => serde_json::from_slice(&std::fs::read(&p)?).with_context(|| format!("parse {}", p.display()))?,
                None => Default::default(),
            };
            if let Some(m) = mode {
                req.config.mode = serde_json::from_value(serde_json::json!(m)).context("--mode plan|respond")?;
            }
            if modules_available.is_some() {
                req.config.modules_available = modules_available;
            }
            if let Some(r) = rise_m {
                req.flood = Some(evac::config::FloodInput { synthetic_rise_m: Some(r), ..Default::default() });
            }
            req.validate()?;
            let predicted = req.flood.as_ref().and_then(|f| f.prediction.clone());
            // Layers are built once; each step is skipped when its file exists.
            ensure_layers(&cfg, predicted.is_some())?;
            if reliefgrid::url().is_some() && !cfg.path("population_ghsl.json").exists() {
                println!("building population_ghsl.json");
                if let Err(e) = layers::fetch_population(&cfg) {
                    eprintln!("ReliefGrid population failed, using the OSM estimate: {e:#}");
                }
            }
            let data = evac::prepare(&cfg)?;
            let prediction = match &predicted {
                Some(pr) => Some(run_prediction(&predict::load_base(&cfg, &data)?, pr)?.0),
                None => None,
            };
            // The flow search recurses; give it a large stack.
            let result = std::thread::Builder::new()
                .stack_size(256 << 20)
                .spawn(move || evac::run_with(&data, &req, prediction.as_ref()))?
                .join()
                .map_err(|_| anyhow::anyhow!("evacuation worker panicked"))??;
            std::fs::create_dir_all(&out)?;
            std::fs::write(out.join("result.json"), serde_json::to_string_pretty(&result.json)?)?;
            for layer in ["stations", "assignments", "districts", "unavailable_sites"] {
                std::fs::write(out.join(format!("{layer}.geojson")), result.json["geojson"][layer].to_string())?;
            }
            std::fs::write(out.join("flood_state.png"), &result.png)?;
            println!("{} → {}", result.json["status"], out.display());
            println!("{}", serde_json::to_string_pretty(&result.json["summary"])?);
            Ok(())
        }
        Cmd::Predict { aoi, p, dry_run, out } => {
            let cfg = aoi.config()?;
            let req = p.request()?;
            ensure_layers(&cfg, true)?;
            let data = evac::prepare(&cfg)?;
            let base = predict::load_base(&cfg, &data)?;
            if dry_run {
                let (gs, notes) = predict::resolve_gauges(&req, base.bbox);
                println!("terrain: {} ({})", base.terrain.dataset, base.terrain.vertical_datum);
                println!("rivers: {}", base.rivers.iter().map(|r| format!("{} {:.1} km", r.name.clone().unwrap_or("unnamed".into()), r.length_m() / 1000.0)).collect::<Vec<_>>().join(", "));
                for n in notes.iter().chain(&base.notes) {
                    println!("note: {n}");
                }
                let now = chrono::Utc::now();
                for gg in &gs {
                    let s = predict::stage::resolve(gg, &req.scenario, now);
                    println!("  {} {:?}: stage {:?} m, usable {}, {:?}", s.station_id, s.name, s.stage_m, s.usable, s.flags);
                    if let Some(r) = &s.rain {
                        println!(
                            "    rain: catchment {:.0} km², antecedent {} mm, forecast {} mm, excess {} mm, k {} h; Q {} → {} m³/s at {}",
                            r.catchment_km2, r.antecedent_mm, r.forecast_mm, r.excess_mm, r.nash_k_h, r.discharge_now_m3s, r.peak_discharge_m3s, r.peak_at
                        );
                    }
                }
                return Ok(());
            }
            let (pr, gs) = run_prediction(&base, &req)?;
            write_prediction(&out, &base, &pr, &predict::replay_request(&req, &pr, &gs))?;
            println!("{}", serde_json::to_string_pretty(&pr.manifest["areas_km2"])?);
            println!("→ {}", out.display());
            Ok(())
        }
        Cmd::Validate { aoi, p, observed, observed_aoi, permanent_water, roi, out } => {
            let cfg = aoi.config()?;
            let req = p.request()?;
            ensure_layers(&cfg, true)?;
            let data = evac::prepare(&cfg)?;
            let base = predict::load_base(&cfg, &data)?;
            // Prediction first: the observation is read only afterwards, for scoring.
            let (pr, gs) = run_prediction(&base, &req)?;
            let g = &base.grid;
            let read = |path: &PathBuf| -> Result<Vec<bool>> {
                let v: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?).with_context(|| format!("parse {}", path.display()))?;
                let mut m = vec![false; g.len()];
                evac::grid::rasterize(g, &evac::polygons(&v, g)?, &mut m);
                Ok(m)
            };
            let obs = read(&observed)?;
            let obs_aoi = match &observed_aoi {
                Some(pth) => read(pth)?,
                None => vec![true; g.len()],
            };
            let water = match &permanent_water {
                Some(pth) => read(pth)?,
                None => base.permanent_water.clone(),
            };
            let roi: Option<[f64; 4]> = roi.map(|v| v.try_into().map_err(|_| anyhow::anyhow!("--roi needs 4 numbers"))).transpose()?;
            let region: Vec<bool> = (0..g.len())
                .map(|i| {
                    let [lon, lat] = g.to_lonlat(g.center(i));
                    let in_roi = roi.is_none_or(|r| lon >= r[0] && lon <= r[2] && lat >= r[1] && lat <= r[3]);
                    in_roi && obs_aoi[i] && pr.masks.valid[i] && pr.zones[i] != predict::model::Zone::Unknown
                })
                .collect();
            let cell_m2 = g.cell * g.cell;
            let m4 = predict::validate::metrics(&pr.masks.v4, &obs, &region, &water, cell_m2);
            let m5 = predict::validate::metrics(&pr.masks.v5, &obs, &region, &water, cell_m2);
            let report = serde_json::json!({
                "evaluation": "land only: ROI ∩ observed AOI ∩ valid model coverage, independent permanent water removed from both",
                "permanent_water": permanent_water.as_ref().map_or("Sentinel-1 reference water (cache)".to_string(), |p| p.display().to_string()),
                "observed": observed.display().to_string(),
                "roi": roi,
                "v4": m4,
                "v5": m5,
                "warnings": ["Static peak-stage scenario vs. observation time: exploratory unless the gauge stage matches the acquisition time"],
                "manifest": pr.manifest,
            });
            write_prediction(&out, &base, &pr, &predict::replay_request(&req, &pr, &gs))?;
            std::fs::write(out.join("metrics.json"), serde_json::to_string_pretty(&report)?)?;
            for (name, mask) in [("v4", &pr.masks.v4), ("v5", &pr.masks.v5)] {
                std::fs::write(out.join(format!("overlap_{name}.png")), predict::export::overlap_png(g, base.bbox, base.png_size, mask, &obs, &region, &water))?;
            }
            println!("V4: {}", serde_json::to_string(&m4)?);
            println!("V5: {}", serde_json::to_string(&m5)?);
            println!("→ {}", out.display());
            Ok(())
        }
    }
}

fn write_prediction(out: &std::path::Path, base: &predict::Base, p: &predict::Prediction, replay: &predict::Request) -> Result<()> {
    use predict::export;
    std::fs::create_dir_all(out)?;
    let g = &base.grid;
    let mut manifest = p.manifest.clone();
    manifest["gauges"] = serde_json::to_value(&p.gauges)?;
    manifest["outputs"] = serde_json::json!({
        "extent": "v5_risk.tif (band 1)", "exclusion_mask": "v5_risk.tif (band 3)", "risk_zones": "risk_zones.tif",
        "risk_envelope": "v5_risk.tif (band 3)", "validity": "v5_risk.tif (band 5)", "overlay": "zones.png (bounds = grid bbox)",
        "polygons": "zones.geojson", "stage_m": "stage_m.tif", "depth_proxy_m": "depth_proxy_m.tif", "terrain_correction_m": "terrain_correction_m.tif",
    });
    std::fs::write(out.join("manifest.json"), serde_json::to_string_pretty(&manifest)?)?;
    std::fs::write(out.join("replay_request.json"), serde_json::to_string_pretty(replay)?)?;
    std::fs::write(out.join("zones.png"), export::zones_png(p, g, base.bbox, base.png_size))?;
    std::fs::write(out.join("v5_risk.tif"), export::v5_tiff(p, g)?)?;
    std::fs::write(out.join("risk_zones.tif"), export::zones_tiff(p, g)?)?;
    std::fs::write(out.join("stage_m.tif"), export::f32_tiff(&p.stage_used, g, "scenario stage + margin, m")?)?;
    std::fs::write(out.join("depth_proxy_m.tif"), export::f32_tiff(&p.masks.depth_m, g, "V4 depth proxy (scenario), m")?)?;
    std::fs::write(out.join("terrain_correction_m.tif"), export::f32_tiff(&p.masks.correction_m, g, "V4 terrain lowering, m")?)?;
    std::fs::write(out.join("zones.geojson"), export::zones_geojson(p, g, 4.0)?.to_string())?;
    std::fs::write(out.join("context.geojson"), export::context_geojson(p).to_string())?;
    for (k, f) in p.frames.iter().enumerate() {
        std::fs::write(out.join(format!("frame_{k}.png")), &f.png)?;
    }
    Ok(())
}
