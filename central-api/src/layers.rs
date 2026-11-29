//! Layer store: builds each layer once into a cache directory and reuses it.
//!
//! Files in `dir`:
//!   terrain_dem.tif / .png    Copernicus DEM            (static, fetched once)
//!   s1_vv_db.tif, water_mask.tif, water.png   Sentinel-1 (refreshed on new scenes)
//!   contours_<interval>.geojson   from terrain_dem.tif
//!   water.geojson                 from water_mask.tif
//!   buildings.json                OSM footprints + ground elevation
//!   osm_tiles/                    raw Overpass responses (resume / refresh source)
//!   walk_ways.json, osm_walk/     OSM walking network (evacuation routing)
//!   sites_osm.json, osm_sites/    OSM evacuation-site candidates
//!   population_ghsl.json          GHSL residents per 100 m cell (ReliefGrid)
//!   rivers_osm.json, osm_rivers_raw.json   OSM river centerlines (flood prediction)
//!   gedtm30.tif                   optional GEDTM30 terrain clip (placed by hand, see `predict::terrain`)
//!   meta.json                     what was built, when, from which scenes

use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{cdse::Cdse, maps, maps::Aoi, osm, reliefgrid, vector};

#[derive(Clone)]
pub struct Config {
    pub bbox: [f64; 4],
    pub res: f64,
    pub days: i64,
    /// End of the Sentinel-1 window (YYYY-MM-DD); None = now.
    pub to: Option<String>,
    pub vv_db: f64,
    pub vh_db: f64,
    pub dem_min: f64,
    pub dem_max: f64,
    pub dir: PathBuf,
    pub client_id: String,
    pub client_secret: String,
}

impl Config {
    pub fn aoi(&self) -> Aoi {
        Aoi::new(self.bbox, self.res)
    }

    pub fn path(&self, file: &str) -> PathBuf {
        self.dir.join(file)
    }

    fn login(&self) -> Result<Cdse> {
        Cdse::login(&self.client_id, &self.client_secret)
    }

    /// Sentinel-1 time window as RFC 3339 strings.
    fn window(&self) -> Result<(String, String)> {
        let to = match &self.to {
            Some(d) => chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")?
                .and_hms_opt(23, 59, 59)
                .unwrap()
                .and_utc(),
            None => Utc::now(),
        };
        let from = (to - Duration::days(self.days)).format("%Y-%m-%dT00:00:00Z").to_string();
        Ok((from, to.format("%Y-%m-%dT%H:%M:%SZ").to_string()))
    }
}

pub fn read_meta(cfg: &Config) -> Value {
    fs::read_to_string(cfg.path("meta.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
}

fn update_meta(cfg: &Config, key: &str, value: Value) -> Result<()> {
    let aoi = cfg.aoi();
    let mut meta = read_meta(cfg);
    meta["bbox"] = json!(aoi.bbox);
    meta["crs"] = json!("EPSG:4326");
    meta["width"] = json!(aoi.width);
    meta["height"] = json!(aoi.height);
    meta["resolution_m"] = json!(cfg.res);
    meta[key] = value;
    fs::write(cfg.path("meta.json"), serde_json::to_string_pretty(&meta)?)?;
    Ok(())
}

fn save(cfg: &Config, cdse: &Cdse, r: &maps::MapRequest) -> Result<()> {
    let bytes = cdse.process(&r.body, r.accept).with_context(|| r.file)?;
    fs::write(cfg.path(r.file), &bytes)?;
    println!("  wrote {} ({} kB)", cfg.path(r.file).display(), bytes.len() / 1024);
    Ok(())
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Copernicus DEM as FLOAT32 GeoTIFF + dashboard PNG.
pub fn fetch_terrain(cfg: &Config) -> Result<()> {
    fs::create_dir_all(&cfg.dir)?;
    let aoi = cfg.aoi();
    let cdse = cfg.login()?;
    save(cfg, &cdse, &maps::dem_tiff(&aoi))?;
    save(cfg, &cdse, &maps::dem_png(&aoi, cfg.dem_min, cfg.dem_max))?;
    update_meta(
        cfg,
        "terrain",
        json!({ "source": "Copernicus DEM (CDSE default instance)", "units": "m",
                "png_range_m": [cfg.dem_min, cfg.dem_max], "fetched": now() }),
    )
}

/// Newest Sentinel-1 scene over the AOI in the current window.
pub fn latest_scene(cfg: &Config) -> Result<Option<String>> {
    let (from, to) = cfg.window()?;
    Ok(cfg.login()?.scene_dates("sentinel-1-grd", cfg.bbox, &from, &to)?.into_iter().next())
}

/// Sentinel-1 median backscatter, water mask and dashboard PNG.
pub fn fetch_water(cfg: &Config) -> Result<()> {
    fs::create_dir_all(&cfg.dir)?;
    let aoi = cfg.aoi();
    let (from, to) = cfg.window()?;
    let cdse = cfg.login()?;
    let scenes = cdse.scene_dates("sentinel-1-grd", cfg.bbox, &from, &to)?;
    let Some(latest) = scenes.first().cloned() else {
        anyhow::bail!("no Sentinel-1 scenes between {from} and {to}; widen --days");
    };
    println!("  Sentinel-1: {} scenes, most recent {latest}", scenes.len());
    save(cfg, &cdse, &maps::s1_vv_tiff(&aoi, &from, &to))?;
    save(cfg, &cdse, &maps::water_mask_tiff(&aoi, &from, &to, cfg.vv_db, cfg.vh_db))?;
    save(cfg, &cdse, &maps::water_png(&aoi, &from, &to, cfg.vv_db, cfg.vh_db))?;
    // Vector water depends on the mask: rebuild it now so it never goes stale.
    build_water_vectors(cfg)?;
    update_meta(
        cfg,
        "water",
        json!({ "source": "Sentinel-1 GRD IW, sigma0 ellipsoid, Lee 5x5, per-pixel median of all scenes in window",
                "window": [from, to], "scenes": scenes.len(), "most_recent_scene": latest,
                "threshold_db": { "vv": cfg.vv_db, "vh": cfg.vh_db },
                "mask_values": { "water": 1, "land": 0, "nodata": 255 }, "fetched": now() }),
    )
}

pub fn contours_file(interval: f64) -> String {
    format!("contours_{interval}.geojson")
}

pub fn build_contours(cfg: &Config, interval: f64) -> Result<()> {
    let dem = vector::Grid::read(&cfg.path("terrain_dem.tif"))?;
    let gj = vector::contours(&cfg.aoi(), &dem, interval)?;
    write_json(&cfg.path(&contours_file(interval)), &gj)
}

pub fn build_water_vectors(cfg: &Config) -> Result<()> {
    let mask = vector::Grid::read(&cfg.path("water_mask.tif"))?;
    // Ignore blobs under 4 px (~1600 m²): mostly speckle and roofs.
    let gj = vector::water_polygons(&cfg.aoi(), &mask, 4.0)?;
    write_json(&cfg.path("water.geojson"), &gj)
}

/// OSM footprints with terrain elevation sampled from the DEM (needs terrain first).
pub fn fetch_buildings(cfg: &Config) -> Result<()> {
    fs::create_dir_all(&cfg.dir)?;
    let mut buildings = osm::buildings(cfg.bbox, &cfg.path("osm_tiles"))?;
    let aoi = cfg.aoi();
    let dem = vector::Grid::read(&cfg.path("terrain_dem.tif"))?;
    for b in &mut buildings {
        let n = b.ring.len() as f64;
        let (lon, lat) = b.ring.iter().fold((0.0, 0.0), |(x, y), p| (x + p[0] / n, y + p[1] / n));
        b.ground_m = dem.sample(&aoi, lon, lat).map(|v| (v * 10.0).round() / 10.0);
    }
    fs::write(cfg.path("buildings.json"), serde_json::to_vec(&buildings)?)?;
    println!("  wrote {} ({} buildings)", cfg.path("buildings.json").display(), buildings.len());
    update_meta(
        cfg,
        "buildings",
        json!({ "source": "OpenStreetMap (ODbL) via Overpass", "count": buildings.len(),
                "ground_m": "Copernicus DEM at footprint centroid", "fetched": now() }),
    )
}

/// OSM walking network for evacuation routing.
pub fn fetch_walk_network(cfg: &Config) -> Result<()> {
    fs::create_dir_all(&cfg.dir)?;
    let ways = osm::walk_ways(cfg.bbox, &cfg.path("osm_walk"))?;
    fs::write(cfg.path("walk_ways.json"), serde_json::to_vec(&ways)?)?;
    println!("  wrote {} ({} ways)", cfg.path("walk_ways.json").display(), ways.len());
    update_meta(
        cfg,
        "walk_network",
        json!({ "source": "OpenStreetMap (ODbL) via Overpass, walkable highways", "ways": ways.len(), "fetched": now() }),
    )
}

/// OSM evacuation-site candidates (schools, halls, community buildings, parks, pitches).
pub fn fetch_sites(cfg: &Config) -> Result<()> {
    fs::create_dir_all(&cfg.dir)?;
    let sites = osm::site_candidates(cfg.bbox, &cfg.path("osm_sites"))?;
    fs::write(cfg.path("sites_osm.json"), serde_json::to_vec(&sites)?)?;
    println!("  wrote {} ({} candidates)", cfg.path("sites_osm.json").display(), sites.len());
    update_meta(
        cfg,
        "sites",
        json!({ "source": "OpenStreetMap (ODbL) via Overpass: amenity/leisure/building tags", "count": sites.len(), "fetched": now() }),
    )
}

/// Margin around the AOI for river centerlines (°): the flood model needs the
/// reach just upstream and downstream of the city too.
const RIVER_MARGIN_DEG: f64 = 0.05;

/// OSM river centerlines for the flood prediction (`predict`).
pub fn fetch_rivers(cfg: &Config) -> Result<()> {
    fs::create_dir_all(&cfg.dir)?;
    let [x0, y0, x1, y1] = cfg.bbox;
    let m = RIVER_MARGIN_DEG;
    let rivers = osm::rivers([x0 - m, y0 - m, x1 + m, y1 + m], &cfg.path("osm_rivers_raw.json"))?;
    fs::write(cfg.path("rivers_osm.json"), serde_json::to_vec(&rivers)?)?;
    println!("  wrote {} ({} river ways)", cfg.path("rivers_osm.json").display(), rivers.len());
    update_meta(
        cfg,
        "rivers",
        json!({ "source": "OpenStreetMap (ODbL) via Overpass: waterway=river", "ways": rivers.len(),
                "margin_deg": m, "fetched": now() }),
    )
}

/// GHSL residents per 100 m cell from the ReliefGrid service (needs `RELIEFGRID_URL`).
pub fn fetch_population(cfg: &Config) -> Result<()> {
    let Some(base) = reliefgrid::url() else {
        anyhow::bail!("{} not set; population stays the OSM estimate", reliefgrid::URL_ENV);
    };
    fs::create_dir_all(&cfg.dir)?;
    let cells = reliefgrid::cells(&base, cfg.bbox)?;
    fs::write(cfg.path("population_ghsl.json"), serde_json::to_vec(&cells)?)?;
    println!(
        "  wrote {} ({} cells, {:.0} residents)",
        cfg.path("population_ghsl.json").display(),
        cells.cells.len(),
        cells.total_population
    );
    update_meta(
        cfg,
        "population",
        json!({ "source": format!("{} via ReliefGrid", cells.dataset), "year": cells.population_year,
                "cell_m": cells.cell_size, "residents": cells.total_population.round(),
                "unknown_cells": cells.unknown_cells, "fetched": now() }),
    )
}

pub fn load_buildings(cfg: &Config) -> Result<Vec<osm::Building>> {
    let bytes = fs::read(cfg.path("buildings.json"))?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn write_json(path: &Path, v: &Value) -> Result<()> {
    let s = v.to_string();
    fs::write(path, &s)?;
    println!("  wrote {} ({} kB)", path.display(), s.len() / 1024);
    Ok(())
}
