mod cdse;
mod cities;
mod evac;
mod layers;
mod maps;
mod osm;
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
            if !no_buildings {
                println!("buildings");
                layers::fetch_buildings(&cfg)?;
            }
            if evac {
                println!("walk network");
                layers::fetch_walk_network(&cfg)?;
                println!("site candidates");
                layers::fetch_sites(&cfg)?;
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
            // Layers are built once; each step is skipped when its file exists.
            let steps: [(&str, fn(&layers::Config) -> Result<()>); 5] = [
                ("terrain_dem.png", layers::fetch_terrain),
                ("water.png", layers::fetch_water),
                ("buildings.json", layers::fetch_buildings),
                ("walk_ways.json", layers::fetch_walk_network),
                ("sites_osm.json", layers::fetch_sites),
            ];
            for (file, f) in steps {
                if !cfg.path(file).exists() {
                    println!("building {file}");
                    f(&cfg)?;
                }
            }
            if reliefgrid::url().is_some() && !cfg.path("population_ghsl.json").exists() {
                println!("building population_ghsl.json");
                if let Err(e) = layers::fetch_population(&cfg) {
                    eprintln!("ReliefGrid population failed, using the OSM estimate: {e:#}");
                }
            }
            let data = evac::prepare(&cfg)?;
            // The flow search recurses; give it a large stack.
            let result = std::thread::Builder::new()
                .stack_size(256 << 20)
                .spawn(move || evac::run(&data, &req))?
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
    }
}
