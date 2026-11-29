//! OpenStreetMap layers: building footprints, walk network, site candidates, rivers,
//! water areas.
//! Sentinel-1/2 resolve 10–20 m blocks, not single buildings, so OSM is the footprint source.
//! Read from a Geofabrik extract when one covers the AOI (`pbf`), else from Overpass in tiles.

use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

/// Public Overpass instances, tried in turn when one is overloaded (502/504 are common).
/// `OVERPASS_URLS` (comma-separated) replaces the list, e.g. with a self-hosted instance.
const OVERPASS_URLS: [&str; 4] = [
    "https://overpass-api.de/api/interpreter",
    "https://overpass.kumi.systems/api/interpreter",
    "https://overpass.private.coffee/api/interpreter",
    "https://maps.mail.ru/osm/tools/overpass/api/interpreter",
];

fn overpass_urls() -> Vec<String> {
    match std::env::var("OVERPASS_URLS") {
        Ok(v) if !v.trim().is_empty() => v.split(',').map(|u| u.trim().to_string()).collect(),
        _ => OVERPASS_URLS.iter().map(|u| u.to_string()).collect(),
    }
}
/// One OSM layer, cached in its own directory (or file, for rivers) of the city cache.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layer {
    Buildings,
    Walk,
    Sites,
    Rivers,
    Water,
}

/// Raw river response in the city cache (one query, no tiles).
pub const RIVERS_RAW: &str = "osm_rivers_raw.json";
/// Water areas (`WaterArea`) in the city cache.
pub const WATER_FILE: &str = "water_osm.json";

impl Layer {
    pub const ALL: [Layer; 5] = [Layer::Buildings, Layer::Walk, Layer::Sites, Layer::Rivers, Layer::Water];

    /// Directory of the raw Overpass tiles (and of the PBF extraction).
    pub fn tile_dir(self) -> &'static str {
        match self {
            Layer::Buildings => "osm_tiles",
            Layer::Walk => "osm_walk",
            Layer::Sites => "osm_sites",
            Layer::Rivers => "osm_rivers",
            Layer::Water => "osm_water",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Layer::Buildings => "buildings",
            Layer::Walk => "walk network",
            Layer::Sites => "site candidates",
            Layer::Rivers => "rivers",
            Layer::Water => "water areas",
        }
    }

    /// The layer built from the raw elements (`layers`): once it exists, the raw
    /// elements are only needed again for a refresh.
    pub fn built(self, dir: &Path) -> PathBuf {
        dir.join(match self {
            Layer::Buildings => "buildings.json",
            Layer::Walk => "walk_ways.json",
            Layer::Sites => "sites_osm.json",
            Layer::Rivers => crate::predict::RIVERS_FILE,
            Layer::Water => WATER_FILE,
        })
    }

    /// Where the PBF extraction writes this layer (Overpass JSON shape). Inside the
    /// tile directory, so a refresh that drops the tiles drops it too.
    pub fn pbf_output(self, dir: &Path) -> PathBuf {
        match self {
            Layer::Rivers => dir.join(RIVERS_RAW),
            _ => dir.join(self.tile_dir()).join("pbf.json"),
        }
    }
}

/// "Geofabrik czech-republic" or "Overpass", for layer metadata.
pub fn source(bbox: [f64; 4]) -> String {
    crate::pbf::describe(bbox).unwrap_or_else(|| "Overpass".into())
}

/// Download progress of a layer that is not built yet.
pub fn progress(bbox: [f64; 4], dir: &Path, layer: Layer) -> String {
    if crate::pbf::available(bbox) {
        return crate::pbf::status();
    }
    let n = tiles_for(bbox);
    let done = fs::read_dir(dir.join(layer.tile_dir()))
        .map(|d| d.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "json")).count())
        .unwrap_or(0);
    format!("{done}/{} tiles", n * n)
}

/// Margin around the AOI for river centerlines (°): the flood model needs the
/// reach just upstream and downstream of the city too.
pub const RIVER_MARGIN_DEG: f64 = 0.05;

/// Tile side in degrees: dense city tiles time out above roughly this size.
const TILE_DEG: f64 = 0.065;

/// The AOI is split into n × n Overpass queries (8 × 8 for the Prague AOI).
pub fn tiles_for(bbox: [f64; 4]) -> usize {
    let side = (bbox[2] - bbox[0]).max(bbox[3] - bbox[1]);
    ((side / TILE_DEG).ceil() as usize).clamp(1, 8)
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Building {
    pub id: i64,
    /// OSM `building=*` value (yes, house, apartments, school, …).
    pub kind: String,
    pub name: Option<String>,
    pub levels: Option<f64>,
    pub height_m: Option<f64>,
    /// Terrain elevation under the building (Copernicus DEM), m.
    pub ground_m: Option<f64>,
    /// [min_lon, min_lat, max_lon, max_lat]
    pub bbox: [f64; 4],
    /// Outer ring as [lon, lat].
    pub ring: Vec<[f64; 2]>,
}

#[derive(Deserialize)]
struct OverpassResponse {
    elements: Vec<Element>,
}

#[derive(Deserialize)]
struct Element {
    #[serde(rename = "type", default)]
    kind: String,
    id: i64,
    #[serde(default)]
    tags: HashMap<String, String>,
    #[serde(default)]
    geometry: Vec<Option<LatLon>>,
    #[serde(default)]
    nodes: Vec<i64>,
    /// Relation members (`out geom` gives each way's geometry).
    #[serde(default)]
    members: Vec<Member>,
    lat: Option<f64>,
    lon: Option<f64>,
}

#[derive(Deserialize)]
struct Member {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    geometry: Vec<Option<LatLon>>,
}

#[derive(Deserialize, Clone, Copy)]
struct LatLon {
    lat: f64,
    lon: f64,
}

/// Parse "12", "12.5", "12 m" → 12.0
fn number(s: Option<&String>) -> Option<f64> {
    s?.trim().trim_end_matches('m').trim().replace(',', ".").parse().ok()
}

/// The mirror list plus when each one may be tried again. A mirror that fails is
/// skipped by every worker and layer for `MIRROR_COOLDOWN`, so a hung mirror
/// (accepts the connection, never answers) costs one timeout instead of one per tile.
struct Mirrors {
    urls: Vec<String>,
    down_until: Mutex<Vec<Instant>>,
}

const MIRROR_COOLDOWN: Duration = Duration::from_secs(300);

impl Mirrors {
    /// Shared by the whole process.
    fn get() -> &'static Mirrors {
        static MIRRORS: OnceLock<Mirrors> = OnceLock::new();
        MIRRORS.get_or_init(|| {
            let urls = overpass_urls();
            let down_until = Mutex::new(vec![Instant::now(); urls.len()]);
            Mirrors { urls, down_until }
        })
    }

    /// First healthy mirror from `preferred` on, else the one that recovers soonest.
    fn pick(&self, preferred: usize) -> usize {
        let (n, now, d) = (self.urls.len(), Instant::now(), self.down_until.lock().unwrap());
        (0..n)
            .map(|k| (preferred + k) % n)
            .find(|&i| d[i] <= now)
            .unwrap_or_else(|| (0..n).min_by_key(|&i| d[i]).unwrap())
    }

    fn mark_down(&self, i: usize) {
        self.down_until.lock().unwrap()[i] = Instant::now() + MIRROR_COOLDOWN;
    }
}

/// Raw Overpass JSON for one query, preferring mirror `start` and rotating on failure.
fn query(http: &Client, mirrors: &Mirrors, start: usize, q: &str) -> Result<Vec<u8>> {
    let n = mirrors.urls.len();
    for attempt in 0..3 * n {
        let i = mirrors.pick(start + attempt);
        let url = &mirrors.urls[i];
        match http.post(url).form(&[("data", q)]).send() {
            Ok(r) if r.status().is_success() => return Ok(r.bytes()?.to_vec()),
            Ok(r) if r.status().as_u16() == 429 || r.status().is_server_error() => {
                eprintln!("    {url}: {} – trying next", r.status());
            }
            Ok(r) => bail!("Overpass error {} {}", r.status(), r.text().unwrap_or_default()),
            Err(e) => eprintln!("    {url}: {e} – trying next"),
        }
        mirrors.mark_down(i);
        // Back off only once every mirror has failed in this round.
        if (attempt + 1) % n == 0 {
            thread::sleep(Duration::from_secs(10 * (attempt / n + 1) as u64));
        }
    }
    bail!("Overpass failed on all mirrors ({}); retry later or set OVERPASS_URLS", mirrors.urls.join(", "))
}

/// Run `make_query(tile_bbox)` for every tile of the AOI and hand the parsed
/// elements to `f`. Missing tiles are downloaded in parallel, one worker per
/// mirror (each starts on its own mirror and rotates on failure). Raw responses
/// are kept in `tile_dir`, so an interrupted download resumes.
fn for_each_tile(
    bbox: [f64; 4],
    tile_dir: &Path,
    label: &str,
    make_query: impl Fn([f64; 4]) -> String + Sync,
    mut f: impl FnMut(Vec<Element>),
) -> Result<()> {
    fs::create_dir_all(tile_dir)?;
    let http = Client::builder()
        .timeout(Duration::from_secs(240))
        .user_agent("floodmaps/0.1 (Cassini hackathon)")
        .build()?;
    let n = tiles_for(bbox);
    let [x0, y0, x1, y1] = bbox;
    let (dx, dy) = ((x1 - x0) / n as f64, (y1 - y0) / n as f64);
    let tiles: Vec<([f64; 4], PathBuf)> = (0..n * n)
        .map(|i| {
            let (tx, ty) = (i % n, i / n);
            let tile = [
                x0 + tx as f64 * dx,
                y0 + ty as f64 * dy,
                x0 + (tx + 1) as f64 * dx,
                y0 + (ty + 1) as f64 * dy,
            ];
            (tile, tile_dir.join(format!("{tx}_{ty}.json")))
        })
        .collect();

    let missing: Vec<&([f64; 4], PathBuf)> = tiles.iter().filter(|(_, p)| !p.exists()).collect();
    if !missing.is_empty() {
        let mirrors = Mirrors::get();
        let workers = mirrors.urls.len().min(missing.len());
        println!("    {label}: downloading {} of {} tiles, {workers} in parallel", missing.len(), tiles.len());
        let (next, done, failed) = (AtomicUsize::new(0), AtomicUsize::new(0), Mutex::new(None));
        let (http, missing, make_query) = (&http, &missing, &make_query);
        let (next, done, failed) = (&next, &done, &failed);
        thread::scope(|s| {
            for w in 0..workers {
                s.spawn(move || loop {
                    // Stop taking tiles after a failure; what's cached so far is kept.
                    if failed.lock().unwrap().is_some() {
                        break;
                    }
                    let Some((tile, path)) = missing.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                    // Write to .part and rename, so a crash never leaves a truncated tile in the cache.
                    let part = path.with_extension("json.part");
                    let res = query(http, mirrors, w, &make_query(*tile))
                        .and_then(|raw| Ok(fs::write(&part, raw).and_then(|_| fs::rename(&part, path))?));
                    match res {
                        Ok(()) => {
                            let k = done.fetch_add(1, Ordering::Relaxed) + 1;
                            println!("    {label} downloaded {k}/{}", missing.len());
                        }
                        Err(e) => {
                            failed.lock().unwrap().get_or_insert(e);
                        }
                    }
                });
            }
        });
        if let Some(e) = failed.lock().unwrap().take() {
            return Err(e);
        }
    }

    for (i, (_, path)) in tiles.iter().enumerate() {
        let elements = parse(path)?;
        println!("    {label} tile {}/{}: {}", i + 1, tiles.len(), elements.len());
        f(elements);
    }
    Ok(())
}

fn parse(path: &Path) -> Result<Vec<Element>> {
    Ok(serde_json::from_slice::<OverpassResponse>(&fs::read(path)?)
        .with_context(|| format!("parse {}", path.display()))?
        .elements)
}

/// Elements of `layer` for the city in `dir`: from the PBF extraction when an extract
/// covers the AOI (falling back to Overpass if it fails), else from Overpass tiles.
fn elements(
    bbox: [f64; 4],
    dir: &Path,
    layer: Layer,
    make_query: impl Fn([f64; 4]) -> String + Sync,
    mut f: impl FnMut(Vec<Element>),
) -> Result<()> {
    if crate::pbf::available(bbox) {
        let file = layer.pbf_output(dir);
        match crate::pbf::extract(bbox, dir, layer) {
            Ok(()) => {
                let els = parse(&file)?;
                println!("    {}: {} elements from the OSM extract", layer.label(), els.len());
                f(els);
                return Ok(());
            }
            Err(e) => eprintln!("    OSM extract failed ({e:#}); using Overpass"),
        }
    }
    for_each_tile(bbox, &dir.join(layer.tile_dir()), layer.label(), make_query, f)
}

/// Overpass bbox order: south, west, north, east.
fn ob(b: [f64; 4]) -> String {
    format!("{},{},{},{}", b[1], b[0], b[3], b[2])
}

fn round7(p: LatLon) -> [f64; 2] {
    [(p.lon * 1e7).round() / 1e7, (p.lat * 1e7).round() / 1e7]
}

fn ring_of(el: &Element) -> Vec<[f64; 2]> {
    el.geometry.iter().flatten().map(|&p| round7(p)).collect()
}

fn ring_bbox(ring: &[[f64; 2]]) -> [f64; 4] {
    ring.iter().fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |b, p| {
        [b[0].min(p[0]), b[1].min(p[1]), b[2].max(p[0]), b[3].max(p[1])]
    })
}

/// All building footprints (closed ways) in the bbox, de-duplicated across tiles.
pub fn buildings(bbox: [f64; 4], dir: &Path) -> Result<Vec<Building>> {
    let mut by_id: HashMap<i64, Building> = HashMap::new();
    let q = |t| format!("[out:json][timeout:180];way[\"building\"]({});out tags geom;", ob(t));
    elements(bbox, dir, Layer::Buildings, q, |elements| {
        for el in elements {
            if el.geometry.len() < 4 || by_id.contains_key(&el.id) {
                continue;
            }
            let ring = ring_of(&el);
            by_id.insert(
                el.id,
                Building {
                    id: el.id,
                    kind: el.tags.get("building").cloned().unwrap_or_else(|| "yes".into()),
                    name: el.tags.get("name").cloned(),
                    levels: number(el.tags.get("building:levels")),
                    height_m: number(el.tags.get("height")),
                    ground_m: None,
                    bbox: ring_bbox(&ring),
                    ring,
                },
            );
        }
    })?;
    let mut out: Vec<Building> = by_id.into_values().collect();
    out.sort_unstable_by_key(|b| b.id);
    Ok(out)
}

/// Highways people can walk on (motorways and trunks only when foot is allowed).
pub(crate) const WALK_HIGHWAYS: &str = "footway|path|pedestrian|steps|living_street|residential|service|unclassified|\
tertiary|tertiary_link|secondary|secondary_link|primary|primary_link|track|cycleway|bridleway|road|corridor|crossing";

/// One OSM way of the walking network.
#[derive(Serialize, Deserialize, Clone)]
pub struct WalkWay {
    pub id: i64,
    /// OSM node ids, parallel to `pts`.
    pub nodes: Vec<i64>,
    /// [lon, lat]
    pub pts: Vec<[f64; 2]>,
    pub bridge: bool,
    /// tunnel, covered or layer < 0.
    pub underground: bool,
}

pub fn walk_ways(bbox: [f64; 4], dir: &Path) -> Result<Vec<WalkWay>> {
    let mut by_id: HashMap<i64, WalkWay> = HashMap::new();
    let q = |t| {
        let b = ob(t);
        format!(
            "[out:json][timeout:180];(way[\"highway\"~\"^({WALK_HIGHWAYS})$\"][\"foot\"!~\"^(no|private)$\"][\"access\"!~\"^(no|private)$\"]({b});\
             way[\"highway\"~\"^(motorway|trunk|motorway_link|trunk_link)$\"][\"foot\"~\"^(yes|designated)$\"]({b}););out tags geom;"
        )
    };
    elements(bbox, dir, Layer::Walk, q, |elements| {
        for el in elements {
            if el.geometry.len() < 2 || by_id.contains_key(&el.id) || el.geometry.iter().any(Option::is_none) {
                continue;
            }
            let pts = ring_of(&el);
            // Without node ids (older Overpass output), identical coordinates stand in for shared nodes.
            let nodes = if el.nodes.len() == pts.len() {
                el.nodes.clone()
            } else {
                pts.iter().map(|p| -(((p[0] * 1e7) as i64) << 32 ^ (p[1] * 1e7) as i64).abs() - 1).collect()
            };
            let tag = |k: &str| el.tags.get(k).map(String::as_str);
            let yes = |k: &str| tag(k).is_some_and(|v| v != "no");
            let layer: i32 = tag("layer").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
            by_id.insert(
                el.id,
                WalkWay {
                    id: el.id,
                    nodes,
                    pts,
                    bridge: yes("bridge"),
                    underground: yes("tunnel") || yes("covered") || (layer < 0 && !yes("bridge")),
                },
            );
        }
    })?;
    let mut out: Vec<WalkWay> = by_id.into_values().collect();
    out.sort_unstable_by_key(|w| w.id);
    Ok(out)
}

/// A candidate evacuation site from OSM: a building, an open area or a point.
#[derive(Serialize, Deserialize, Clone)]
pub struct OsmSite {
    /// "way/123" or "node/456".
    pub id: String,
    /// Most specific tag, e.g. "amenity=school", "leisure=park", "building=civic".
    pub kind: String,
    pub name: Option<String>,
    /// True when the polygon is a building footprint (indoor capacity).
    pub building: bool,
    pub levels: Option<f64>,
    /// Closed ring [lon, lat] for ways; None for nodes.
    pub ring: Option<Vec<[f64; 2]>>,
    /// Node position or ring centroid.
    pub point: [f64; 2],
}

pub(crate) const SITE_AMENITY: &str = "school|college|university|kindergarten|community_centre|townhall|social_centre|\
exhibition_centre|conference_centre|events_venue|library";
pub(crate) const SITE_LEISURE: &str = "sports_centre|sports_hall|stadium|pitch|park|recreation_ground";
pub(crate) const SITE_BUILDING: &str = "school|university|college|kindergarten|civic|public|sports_hall|gymnasium|government";

pub fn site_candidates(bbox: [f64; 4], dir: &Path) -> Result<Vec<OsmSite>> {
    let mut by_id: HashMap<String, OsmSite> = HashMap::new();
    let q = |t| {
        let b = ob(t);
        format!(
            "[out:json][timeout:180];(nw[\"amenity\"~\"^({SITE_AMENITY})$\"]({b});nw[\"leisure\"~\"^({SITE_LEISURE})$\"]({b});\
             way[\"landuse\"~\"^(recreation_ground|village_green)$\"]({b});way[\"building\"~\"^({SITE_BUILDING})$\"]({b}););out tags geom;"
        )
    };
    elements(bbox, dir, Layer::Sites, q, |elements| {
        for el in elements {
            let id = format!("{}/{}", el.kind, el.id);
            if by_id.contains_key(&id) {
                continue;
            }
            let tag = |k: &str| el.tags.get(k).cloned();
            let kind = ["amenity", "leisure", "landuse", "building"]
                .iter()
                .find_map(|k| tag(k).filter(|v| v != "yes").map(|v| format!("{k}={v}")))
                .unwrap_or_else(|| "building=yes".into());
            let (ring, point) = match (el.lat, el.lon) {
                (Some(lat), Some(lon)) => (None, [lon, lat]),
                _ => {
                    let ring = ring_of(&el);
                    if ring.len() < 4 || ring.first() != ring.last() {
                        continue; // unclosed way (e.g. a pitch drawn as a line)
                    }
                    let n = (ring.len() - 1) as f64;
                    let c = ring[..ring.len() - 1].iter().fold([0.0, 0.0], |a, p| [a[0] + p[0] / n, a[1] + p[1] / n]);
                    (Some(ring), c)
                }
            };
            by_id.insert(
                id.clone(),
                OsmSite {
                    id,
                    kind,
                    name: tag("name"),
                    building: el.tags.contains_key("building"),
                    levels: number(el.tags.get("building:levels")),
                    ring,
                    point,
                },
            );
        }
    })?;
    let mut out: Vec<OsmSite> = by_id.into_values().collect();
    out.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// One OSM `waterway=river` way, drawn in flow direction (OSM convention).
#[derive(Serialize, Deserialize, Clone)]
pub struct RiverWay {
    pub id: i64,
    pub name: Option<String>,
    /// [lon, lat], upstream → downstream.
    pub pts: Vec<[f64; 2]>,
}

/// River centerlines in the AOI plus `RIVER_MARGIN_DEG` (one query: rivers are few).
/// The raw response is cached in `dir/RIVERS_RAW`, so a refresh only re-parses.
pub fn rivers(bbox: [f64; 4], dir: &Path) -> Result<Vec<RiverWay>> {
    let raw = &dir.join(RIVERS_RAW);
    if !raw.exists() && crate::pbf::available(bbox) {
        if let Err(e) = crate::pbf::extract(bbox, dir, Layer::Rivers) {
            eprintln!("    OSM extract failed ({e:#}); using Overpass");
        }
    }
    if !raw.exists() {
        let m = RIVER_MARGIN_DEG;
        let bbox = [bbox[0] - m, bbox[1] - m, bbox[2] + m, bbox[3] + m];
        let http = Client::builder()
            .timeout(Duration::from_secs(240))
            .user_agent("floodmaps/0.1 (Cassini hackathon)")
            .build()?;
        let q = format!("[out:json][timeout:180];way[\"waterway\"=\"river\"]({});out tags geom;", ob(bbox));
        let bytes = query(&http, Mirrors::get(), 0, &q)?;
        let part = raw.with_extension("json.part");
        fs::write(&part, bytes)?;
        fs::rename(&part, raw)?;
    }
    let elements = parse(raw)?;
    let mut out: Vec<RiverWay> = elements
        .into_iter()
        .filter(|el| el.geometry.len() >= 2 && el.geometry.iter().all(Option::is_some))
        .map(|el| RiverWay { id: el.id, name: el.tags.get("name").cloned(), pts: ring_of(&el) })
        .collect();
    out.sort_unstable_by_key(|w| w.id);
    Ok(out)
}

/// An OSM water area: river surface (`natural=water` + `water=river`, or the old
/// `waterway=riverbank`), lake, pond, reservoir, canal, … Mapped to ~1 m, continuous
/// under bridges, where the 10 m Sentinel-1 mask breaks up.
#[derive(Serialize, Deserialize, Clone)]
pub struct WaterArea {
    pub id: i64,
    /// "way" or "relation" (multipolygon).
    pub osm_type: String,
    /// `water=*` (river, lake, pond, reservoir, canal, oxbow, …), else "river" for
    /// `waterway=riverbank`, the `waterway`/`landuse` value, or "water".
    pub kind: String,
    pub name: Option<String>,
    /// Polygons clipped to the AOI: outer ring then holes, [lon, lat].
    pub polygons: Vec<Vec<Vec<[f64; 2]>>>,
}

/// Overpass filters for water areas (the PBF filter in `pbf` matches the same tags).
const WATER_FILTERS: [&str; 3] = [r#"["natural"="water"]"#, r#"["waterway"~"^(riverbank|dock)$"]"#, r#"["landuse"~"^(reservoir|basin)$"]"#];

/// Water areas (closed ways and multipolygons) intersecting the AOI, clipped to it.
pub fn water_areas(bbox: [f64; 4], dir: &Path) -> Result<Vec<WaterArea>> {
    let mut by_id: HashMap<(String, i64), WaterArea> = HashMap::new();
    let q = |t| {
        let b = ob(t);
        let parts: String = WATER_FILTERS
            .iter()
            .map(|f| format!("way{f}({b});rel[\"type\"=\"multipolygon\"]{f}({b});"))
            .collect();
        format!("[out:json][timeout:180];({parts});out tags geom;")
    };
    elements(bbox, dir, Layer::Water, q, |elements| {
        for el in elements {
            let key = (el.kind.clone(), el.id);
            if by_id.contains_key(&key) {
                continue;
            }
            let polygons = clip(polygons_of(&el), bbox);
            if polygons.is_empty() {
                continue;
            }
            let tag = |k: &str| el.tags.get(k).map(String::as_str);
            let kind = match (tag("water"), tag("waterway"), tag("landuse")) {
                (Some(w), _, _) => w,
                (None, Some("riverbank"), _) => "river",
                (None, Some(w), _) => w,
                (None, None, Some(l)) => l,
                _ => "water",
            };
            let area = WaterArea { id: el.id, osm_type: el.kind.clone(), kind: kind.into(), name: el.tags.get("name").cloned(), polygons };
            by_id.insert(key, area);
        }
    })?;
    let mut out: Vec<WaterArea> = by_id.into_values().collect();
    out.sort_unstable_by(|a, b| (&a.osm_type, a.id).cmp(&(&b.osm_type, b.id)));
    Ok(out)
}

/// Polygons of a closed way or a multipolygon relation (outer/inner member ways
/// joined end to end into rings; rings that don't close are dropped).
fn polygons_of(el: &Element) -> Vec<Vec<Vec<[f64; 2]>>> {
    if el.kind != "relation" {
        let ring = ring_of(el);
        let closed = ring.len() >= 4 && ring.first() == ring.last() && el.geometry.iter().all(Option::is_some);
        return if closed { vec![vec![ring]] } else { vec![] };
    }
    let chains = |inner: bool| -> Vec<Vec<[f64; 2]>> {
        el.members
            .iter()
            .filter(|m| m.kind == "way" && (m.role == "inner") == inner && m.geometry.len() >= 2)
            .filter(|m| m.geometry.iter().all(Option::is_some))
            .map(|m| m.geometry.iter().flatten().map(|&p| round7(p)).collect())
            .collect()
    };
    let holes = join_rings(chains(true));
    join_rings(chains(false))
        .into_iter()
        .map(|outer| {
            let mut poly = vec![outer];
            let inside: Vec<Vec<[f64; 2]>> =
                holes.iter().filter(|h| crate::evac::grid::point_in_ring(h[0], &poly[0])).cloned().collect();
            poly.extend(inside);
            poly
        })
        .collect()
}

/// Closed rings from way chains that share end nodes.
fn join_rings(mut parts: Vec<Vec<[f64; 2]>>) -> Vec<Vec<[f64; 2]>> {
    let mut rings = Vec::new();
    while let Some(mut ring) = parts.pop() {
        loop {
            if ring.len() > 2 && ring.first() == ring.last() {
                if ring.len() >= 4 {
                    rings.push(ring);
                }
                break;
            }
            let end = *ring.last().unwrap();
            let Some(k) = parts.iter().position(|p| p[0] == end || p[p.len() - 1] == end) else { break };
            let mut next = parts.swap_remove(k);
            if next[0] != end {
                next.reverse();
            }
            ring.extend_from_slice(&next[1..]);
        }
    }
    rings
}

/// Polygons cut to `b` (only those reaching outside it are touched).
fn clip(polys: Vec<Vec<Vec<[f64; 2]>>>, b: [f64; 4]) -> Vec<Vec<Vec<[f64; 2]>>> {
    use geo::{BooleanOps, LineString, Polygon, Rect};
    let inside = |p: &[f64; 2]| b[0] <= p[0] && p[0] <= b[2] && b[1] <= p[1] && p[1] <= b[3];
    let rect = Rect::new((b[0], b[1]), (b[2], b[3])).to_polygon();
    let to_ls = |r: &Vec<[f64; 2]>| LineString::from(r.iter().map(|p| (p[0], p[1])).collect::<Vec<_>>());
    let from_ls = |ls: &LineString<f64>| ls.coords().map(|c| [c.x, c.y]).collect::<Vec<_>>();
    let mut out = Vec::new();
    for poly in polys {
        if poly[0].iter().all(inside) {
            out.push(poly);
        } else if intersects(&ring_bbox(&poly[0]), &b) {
            let g = Polygon::new(to_ls(&poly[0]), poly[1..].iter().map(to_ls).collect());
            for p in g.intersection(&rect).0 {
                out.push(std::iter::once(p.exterior()).chain(p.interiors()).map(from_ls).collect());
            }
        }
    }
    out
}

/// GeoJSON FeatureCollection for the buildings intersecting `bbox`, as a string.
pub fn to_geojson<'a>(buildings: impl Iterator<Item = &'a Building>) -> String {
    let features: Vec<serde_json::Value> = buildings
        .map(|b| {
            serde_json::json!({
                "type": "Feature",
                "id": b.id,
                "properties": {
                    "osm_id": b.id, "kind": b.kind, "name": b.name,
                    "levels": b.levels, "height_m": b.height_m, "ground_m": b.ground_m
                },
                "geometry": { "type": "Polygon", "coordinates": [b.ring] }
            })
        })
        .collect();
    serde_json::json!({ "type": "FeatureCollection", "features": features }).to_string()
}

pub fn intersects(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}
