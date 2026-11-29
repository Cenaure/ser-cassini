//! OSM layers from a Geofabrik PBF extract instead of Overpass.
//!
//! The public Overpass mirrors are slow and often down (the Prague buildings took hours
//! in 64 tiles). A country extract is one file download (Czech Republic ≈ 950 MB, a few
//! minutes) and is filtered locally in two parallel passes: nodes inside the AOI window,
//! then the ways that use them. The same tag filters as the Overpass queries in `osm.rs`.
//! Water areas need whole polygons: multipolygon relations are read in the first pass, and
//! a third pass fetches the nodes of water outlines that reach beyond the window.
//! Each layer's result is written in Overpass JSON shape, so `osm.rs` parses both alike.
//!
//! The extract lives in `<cache root>/osm_pbf/` and is shared by every city it covers.
//! `OSM_PBF=a.osm.pbf,b.osm.pbf` uses local files for every AOI; `OSM_PBF=off` forces Overpass.
//! `OSM_PBF_MAX_AGE_DAYS` (default 30): an older extract is re-downloaded before the next extraction.

use anyhow::{bail, Context, Result};
use osmpbf::{BlobDecode, BlobReader, Element, RelMemberType};
use rayon::prelude::*;
use reqwest::{blocking::Client, header, StatusCode};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    cities,
    osm::{Layer, RIVER_MARGIN_DEG, SITE_AMENITY, SITE_BUILDING, SITE_LEISURE, WALK_HIGHWAYS},
};

/// A Geofabrik extract.
struct Region {
    name: &'static str,
    /// Path on download.geofabrik.de without `-latest.osm.pbf`.
    path: &'static str,
    /// City presets whose bbox it covers (with the others listed for the same city).
    presets: &'static [&'static str],
    /// A box well inside the region: a custom AOI inside it needs no other extract.
    inner: Option<[f64; 4]>,
}

const CZ_PRESETS: &[&str] =
    &["prague", "brno", "ostrava", "plzen", "olomouc", "usti-nad-labem", "ceske-budejovice", "hradec-kralove"];

const REGIONS: &[Region] = &[
    Region {
        name: "czech-republic",
        path: "europe/czech-republic/czech-republic",
        presets: CZ_PRESETS,
        inner: Some([13.3, 49.2, 17.0, 50.2]),
    },
    // Bratislava's bbox reaches into Austria and Hungary.
    Region { name: "slovakia", path: "europe/slovakia/slovakia", presets: &["bratislava"], inner: None },
    Region { name: "austria", path: "europe/austria/austria", presets: &["vienna", "bratislava"], inner: None },
    Region { name: "hungary", path: "europe/hungary/hungary", presets: &["budapest", "bratislava"], inner: None },
    Region { name: "sachsen", path: "europe/germany/sachsen", presets: &["dresden"], inner: None },
];

/// Nodes this far outside the AOI are kept too, so ways crossing its edge stay whole.
const NODE_MARGIN_DEG: f64 = 0.05;

enum Pbf {
    Local(PathBuf),
    Region(&'static Region),
}

impl Pbf {
    fn label(&self) -> String {
        match self {
            Pbf::Local(p) => p.display().to_string(),
            Pbf::Region(r) => format!("Geofabrik {}", r.name),
        }
    }
}

/// The extracts that cover `bbox`, or None when it must come from Overpass.
fn sources(bbox: [f64; 4]) -> Option<Vec<Pbf>> {
    match std::env::var("OSM_PBF") {
        Ok(v) if ["off", "overpass", "none"].contains(&v.trim()) => return None,
        Ok(v) if !v.trim().is_empty() => {
            return Some(v.split(',').map(|p| Pbf::Local(PathBuf::from(p.trim()))).collect());
        }
        _ => {}
    }
    let inside = |outer: &[f64; 4]| outer[0] <= bbox[0] && outer[1] <= bbox[1] && outer[2] >= bbox[2] && outer[3] >= bbox[3];
    let regions: Vec<&Region> = match cities::CITIES.iter().find(|c| inside(&c.bbox)) {
        Some(c) => REGIONS.iter().filter(|r| r.presets.contains(&c.slug)).collect(),
        None => REGIONS.iter().filter(|r| r.inner.as_ref().is_some_and(inside)).take(1).collect(),
    };
    (!regions.is_empty()).then(|| regions.into_iter().map(Pbf::Region).collect())
}

pub fn available(bbox: [f64; 4]) -> bool {
    sources(bbox).is_some()
}

/// "Geofabrik czech-republic", for layer metadata.
pub fn describe(bbox: [f64; 4]) -> Option<String> {
    Some(sources(bbox)?.iter().map(Pbf::label).collect::<Vec<_>>().join(" + "))
}

/// Shared extract directory: the cache root, also for cities under `cities/<slug>/`.
fn store(city_dir: &Path) -> PathBuf {
    let root = match city_dir.parent() {
        Some(p) if p.file_name().is_some_and(|n| n == "cities") => p.parent().unwrap_or(p),
        _ => city_dir,
    };
    root.join("osm_pbf")
}

/// What the extractor is doing, for `/api/cities` readiness.
static STATUS: Mutex<String> = Mutex::new(String::new());
/// One download or extraction at a time (each holds a large node index).
static LOCK: Mutex<()> = Mutex::new(());

fn set_status(s: impl Into<String>) {
    *STATUS.lock().unwrap() = s.into();
}

pub fn status() -> String {
    let s = STATUS.lock().unwrap();
    if s.is_empty() { "waiting for OSM extract".into() } else { s.clone() }
}

fn max_age() -> Duration {
    let days = std::env::var("OSM_PBF_MAX_AGE_DAYS").ok().and_then(|v| v.parse().ok()).unwrap_or(30u64);
    Duration::from_secs(days * 86_400)
}

/// Local path of the extract, downloaded (or renewed when too old) first.
fn local(pbf: &Pbf, city_dir: &Path) -> Result<PathBuf> {
    let r = match pbf {
        Pbf::Local(p) if p.exists() => return Ok(p.clone()),
        Pbf::Local(p) => bail!("OSM_PBF file {} not found", p.display()),
        Pbf::Region(r) => r,
    };
    let dir = store(city_dir);
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}-latest.osm.pbf", r.name));
    let age = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok());
    match age {
        Some(a) if a <= max_age() => {}
        _ => download(&format!("https://download.geofabrik.de/{}-latest.osm.pbf", r.path), &path, r.name)?,
    }
    Ok(path)
}

/// Download to `.part` and rename. A broken transfer resumes with a Range request;
/// `If-Range` (the first response's Last-Modified, kept next to the part) restarts
/// it instead if Geofabrik published a newer extract meanwhile.
fn download(url: &str, path: &Path, name: &str) -> Result<()> {
    let part = path.with_extension("pbf.part");
    let stamp = path.with_extension("pbf.part.modified");
    let http = Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(6 * 3600))
        .user_agent("floodmaps/0.1 (Cassini hackathon)")
        .build()?;
    let mut last_err = None;
    for attempt in 0..6u64 {
        if attempt > 0 {
            thread::sleep(Duration::from_secs(5 * attempt));
        }
        let have = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        let mut req = http.get(url);
        if let (true, Ok(modified)) = (have > 0, fs::read_to_string(&stamp)) {
            req = req.header(header::RANGE, format!("bytes={have}-")).header(header::IF_RANGE, modified.trim());
        }
        let mut resp = match req.send() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("  {name}: {e} – retrying");
                last_err = Some(e.into());
                continue;
            }
        };
        let resumed = resp.status() == StatusCode::PARTIAL_CONTENT;
        if !resumed && !resp.status().is_success() {
            let _ = fs::remove_file(&part);
            last_err = Some(anyhow::anyhow!("{url}: {}", resp.status()));
            continue;
        }
        let total = if resumed {
            resp.headers()
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()?.rsplit('/').next()?.parse::<u64>().ok())
        } else {
            resp.content_length()
        };
        if !resumed {
            let modified = resp.headers().get(header::LAST_MODIFIED).and_then(|v| v.to_str().ok()).unwrap_or("");
            fs::write(&stamp, modified)?;
        }
        let mut file = fs::OpenOptions::new().create(true).write(true).append(resumed).truncate(!resumed).open(&part)?;
        let mut done = if resumed { have } else { 0 };
        let mb = |b: u64| b / 1_000_000;
        let total_mb = total.map_or("?".into(), |t| mb(t).to_string());
        println!("  {name}: downloading {url} ({total_mb} MB{})", if resumed { format!(", resuming at {} MB", mb(have)) } else { String::new() });
        let (mut buf, mut shown) = (vec![0u8; 1 << 20], 0);
        let res: Result<()> = loop {
            match resp.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    file.write_all(&buf[..n])?;
                    done += n as u64;
                    set_status(format!("downloading {name} extract: {}/{total_mb} MB", mb(done)));
                    if mb(done) >= shown + 50 {
                        shown = mb(done);
                        println!("  {name}: {shown}/{total_mb} MB");
                    }
                }
                Err(e) => break Err(e.into()),
            }
        };
        file.flush()?;
        match (res, total) {
            (Ok(()), Some(t)) if done == t => {
                fs::rename(&part, path)?;
                let _ = fs::remove_file(&stamp);
                return Ok(());
            }
            (Ok(()), _) => last_err = Some(anyhow::anyhow!("{name}: transfer ended at {done} of {total:?} bytes")),
            (Err(e), _) => {
                eprintln!("  {name}: {e:#} at {} MB – resuming", mb(done));
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("download failed")).context(format!("download {url}")))
}

// ---------- filters (the Overpass queries of `osm.rs`, applied locally) ----------

fn one_of(list: &str, v: Option<&str>) -> bool {
    v.is_some_and(|v| list.split('|').any(|x| x == v))
}

fn get<'a>(tags: &[(&'a str, &'a str)], k: &str) -> Option<&'a str> {
    tags.iter().find(|(key, _)| *key == k).map(|(_, v)| *v)
}

fn way_matches(layer: Layer, tags: &[(&str, &str)]) -> bool {
    let tag = |k: &str| get(tags, k);
    match layer {
        Layer::Buildings => tag("building").is_some(),
        Layer::Walk => {
            let open = |k| !one_of("no|private", tag(k));
            (one_of(WALK_HIGHWAYS, tag("highway")) && open("foot") && open("access"))
                || (one_of("motorway|trunk|motorway_link|trunk_link", tag("highway")) && one_of("yes|designated", tag("foot")))
        }
        Layer::Sites => {
            one_of(SITE_AMENITY, tag("amenity"))
                || one_of(SITE_LEISURE, tag("leisure"))
                || one_of("recreation_ground|village_green", tag("landuse"))
                || one_of(SITE_BUILDING, tag("building"))
        }
        Layer::Rivers => tag("waterway") == Some("river"),
        Layer::Water => water_area(tags),
    }
}

/// `osm::WATER_FILTERS`.
fn water_area(tags: &[(&str, &str)]) -> bool {
    get(tags, "natural") == Some("water")
        || one_of("riverbank|dock", get(tags, "waterway"))
        || one_of("reservoir|basin", get(tags, "landuse"))
}

fn relation_matches(layer: Layer, tags: &[(&str, &str)]) -> bool {
    layer == Layer::Water && get(tags, "type") == Some("multipolygon") && water_area(tags)
}

fn node_matches(layer: Layer, tags: &[(&str, &str)]) -> bool {
    let tag = |k: &str| get(tags, k);
    layer == Layer::Sites && (one_of(SITE_AMENITY, tag("amenity")) || one_of(SITE_LEISURE, tag("leisure")))
}

/// Tags the layer builders read; the rest (addresses, refs) would only bloat the cache.
const KEEP_TAGS: [&str; 17] = [
    "building", "name", "building:levels", "height", "highway", "foot", "access", "bridge", "tunnel", "covered",
    "layer", "amenity", "leisure", "landuse", "waterway", "natural", "water",
];

fn kept(tags: &[(&str, &str)]) -> BTreeMap<String, String> {
    tags.iter().filter(|(k, _)| KEEP_TAGS.contains(k)).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

// ---------- extraction ----------

/// Overpass JSON element (`out tags geom`, plus node ids).
#[derive(Serialize)]
struct Out {
    #[serde(rename = "type")]
    kind: &'static str,
    id: i64,
    tags: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    nodes: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    geometry: Vec<Pt>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    members: Vec<Member>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lon: Option<f64>,
}

#[derive(Serialize)]
struct Member {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(rename = "ref")]
    id: i64,
    role: String,
    geometry: Vec<Pt>,
}

#[derive(Serialize)]
struct Pt {
    lat: f64,
    lon: f64,
}

/// A bbox in OSM's 1e-7° integers.
#[derive(Clone, Copy)]
struct IBox([i32; 4]);

impl IBox {
    fn new(b: [f64; 4], margin: f64) -> IBox {
        let f = |x: f64| (x * 1e7).round() as i32;
        IBox([f(b[0] - margin), f(b[1] - margin), f(b[2] + margin), f(b[3] + margin)])
    }
    fn has(&self, lon: i32, lat: i32) -> bool {
        self.0[0] <= lon && lon <= self.0[2] && self.0[1] <= lat && lat <= self.0[3]
    }
}

struct Job {
    layer: Layer,
    area: IBox,
    out: PathBuf,
}

impl Job {
    /// Areas must stay whole polygons: no clipping to the node window.
    fn whole(&self) -> bool {
        self.layer == Layer::Water
    }
}

/// A matching multipolygon: its tags and (way id, role) members.
struct Rel {
    job: usize,
    id: i64,
    tags: BTreeMap<String, String>,
    members: Vec<(i64, String)>,
}

/// A matching way of a `whole` job, with every node id.
struct Area {
    job: usize,
    id: i64,
    tags: BTreeMap<String, String>,
    refs: Vec<i64>,
}

type Node = (i64, i32, i32);

#[derive(Default)]
struct NodePass {
    /// (id, lon, lat) of every node in the window.
    nodes: Vec<Node>,
    /// Byte offsets of blobs holding ways (pass 2 decodes only these) and nodes (pass 3).
    way_blobs: Vec<u64>,
    node_blobs: Vec<u64>,
    /// Tagged nodes per job.
    hits: Vec<Vec<Out>>,
    rels: Vec<Rel>,
}

#[derive(Default)]
struct WayPass {
    hits: Vec<Vec<Out>>,
    areas: Vec<Area>,
    /// Node ids of the ways that are members of a `Rel`.
    members: Vec<(i64, Vec<i64>)>,
}

/// Write the missing layers of `city_dir` (bbox = the city's AOI) from the extracts:
/// `need`, plus every other layer that isn't built yet (they share the passes).
pub fn extract(bbox: [f64; 4], city_dir: &Path, need: Layer) -> Result<()> {
    let Some(srcs) = sources(bbox) else { bail!("no OSM extract covers {bbox:?}") };
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let m = RIVER_MARGIN_DEG;
    let jobs: Vec<Job> = Layer::ALL
        .into_iter()
        .map(|layer| {
            let b = if layer == Layer::Rivers { [bbox[0] - m, bbox[1] - m, bbox[2] + m, bbox[3] + m] } else { bbox };
            Job { layer, area: IBox::new(b, 0.0), out: layer.pbf_output(city_dir) }
        })
        // `out` may have been written by another thread while we waited.
        .filter(|j| !j.out.exists() && (j.layer == need || !j.layer.built(city_dir).exists()))
        .collect();
    if jobs.is_empty() {
        return Ok(());
    }
    let window = IBox::new(if jobs.iter().any(|j| j.layer == Layer::Rivers) { [bbox[0] - m, bbox[1] - m, bbox[2] + m, bbox[3] + m] } else { bbox }, NODE_MARGIN_DEG);

    let mut results: Vec<Vec<Out>> = jobs.iter().map(|_| Vec::new()).collect();
    let mut seen: Vec<HashSet<(&'static str, i64)>> = jobs.iter().map(|_| HashSet::new()).collect();
    for src in &srcs {
        let path = local(src, city_dir)?;
        let t = Instant::now();
        set_status(format!("extracting OSM layers from {}", src.label()));
        println!("  OSM extract {}: {} layer(s)", src.label(), jobs.len());
        let per_job = extract_one(&path, &jobs, window).with_context(|| format!("read {}", path.display()))?;
        for (k, els) in per_job.into_iter().enumerate() {
            // Extracts of neighbouring countries share the ways that cross the border.
            results[k].extend(els.into_iter().filter(|e| seen[k].insert((e.kind, e.id))));
        }
        println!("  OSM extract {}: done in {:.0} s", src.label(), t.elapsed().as_secs_f64());
    }
    for (job, els) in jobs.iter().zip(results) {
        fs::create_dir_all(job.out.parent().unwrap())?;
        let part = job.out.with_extension("json.part");
        let mut w = BufWriter::new(fs::File::create(&part)?);
        serde_json::to_writer(&mut w, &serde_json::json!({ "elements": els }))?;
        w.flush()?;
        drop(w);
        fs::rename(&part, &job.out)?;
        println!("  {}: {} elements → {}", job.layer.label(), els.len(), job.out.display());
    }
    set_status("");
    Ok(())
}

fn extract_one(path: &Path, jobs: &[Job], window: IBox) -> Result<Vec<Vec<Out>>> {
    // Pass 1: node coordinates in the window, tagged nodes, and which blobs hold ways.
    let pass1 = BlobReader::seekable_from_path(path)?
        .par_bridge()
        .map(|blob| -> Result<NodePass> {
            let blob = blob?;
            let mut p = NodePass { hits: jobs.iter().map(|_| Vec::new()).collect(), ..Default::default() };
            let BlobDecode::OsmData(block) = blob.decode()? else { return Ok(p) };
            let mut node = |id: i64, lon: i32, lat: i32, tags: &mut dyn Iterator<Item = (&str, &str)>| {
                if !window.has(lon, lat) {
                    return;
                }
                p.nodes.push((id, lon, lat));
                let tags: Vec<(&str, &str)> = tags.collect();
                if tags.is_empty() {
                    return;
                }
                for (k, job) in jobs.iter().enumerate() {
                    if job.area.has(lon, lat) && node_matches(job.layer, &tags) {
                        let (lon, lat) = (lon as f64 / 1e7, lat as f64 / 1e7);
                        p.hits[k].push(Out {
                            kind: "node", id, tags: kept(&tags), nodes: vec![], geometry: vec![], members: vec![],
                            lat: Some(lat), lon: Some(lon),
                        });
                    }
                }
            };
            let (mut has_ways, mut has_nodes, mut rels) = (false, false, Vec::new());
            for el in block.elements() {
                match el {
                    Element::DenseNode(n) => {
                        has_nodes = true;
                        node(n.id(), n.decimicro_lon(), n.decimicro_lat(), &mut n.tags())
                    }
                    Element::Node(n) => {
                        has_nodes = true;
                        node(n.id(), n.decimicro_lon(), n.decimicro_lat(), &mut n.tags())
                    }
                    Element::Way(_) => has_ways = true,
                    Element::Relation(r) => {
                        let tags: Vec<(&str, &str)> = r.tags().collect();
                        for k in (0..jobs.len()).filter(|&k| relation_matches(jobs[k].layer, &tags)) {
                            let members = r
                                .members()
                                .filter(|m| m.member_type == RelMemberType::Way)
                                .map(|m| (m.member_id, m.role().unwrap_or("").to_string()))
                                .collect();
                            rels.push(Rel { job: k, id: r.id(), tags: kept(&tags), members });
                        }
                    }
                }
            }
            p.rels = rels;
            let offset = blob.offset().map(|o| o.0);
            if has_ways {
                p.way_blobs.extend(offset);
            }
            if has_nodes {
                p.node_blobs.extend(offset);
            }
            Ok(p)
        })
        .collect::<Result<Vec<NodePass>>>()?;

    let mut nodes = Vec::with_capacity(pass1.iter().map(|p| p.nodes.len()).sum());
    let mut out: Vec<Vec<Out>> = jobs.iter().map(|_| Vec::new()).collect();
    let (mut way_blobs, mut node_blobs, mut rels) = (HashSet::new(), HashSet::new(), Vec::new());
    for p in pass1 {
        nodes.extend(p.nodes);
        way_blobs.extend(p.way_blobs);
        node_blobs.extend(p.node_blobs);
        rels.extend(p.rels);
        for (k, hits) in p.hits.into_iter().enumerate() {
            out[k].extend(hits);
        }
    }
    nodes.sort_unstable_by_key(|n| n.0);
    let member_ways: HashSet<i64> = rels.iter().flat_map(|r| r.members.iter().map(|m| m.0)).collect();
    println!("    {} nodes in window, {} way blobs", nodes.len(), way_blobs.len());

    // Pass 2: matching ways with at least one node in the job's area.
    let ways = BlobReader::seekable_from_path(path)?
        .par_bridge()
        .map(|blob| -> Result<WayPass> {
            let blob = blob?;
            let mut p = WayPass { hits: jobs.iter().map(|_| Vec::new()).collect(), ..Default::default() };
            if !blob.offset().is_some_and(|o| way_blobs.contains(&o.0)) {
                return Ok(p);
            }
            let BlobDecode::OsmData(block) = blob.decode()? else { return Ok(p) };
            for el in block.elements() {
                let Element::Way(w) = el else { continue };
                let member = member_ways.contains(&w.id());
                let tags: Vec<(&str, &str)> = w.tags().collect();
                let wanted: Vec<usize> = (0..jobs.len()).filter(|&k| way_matches(jobs[k].layer, &tags)).collect();
                if wanted.is_empty() && !member {
                    continue;
                }
                let refs: Vec<i64> = w.refs().collect();
                if member {
                    p.members.push((w.id(), refs.clone()));
                }
                let pts: Vec<Option<Node>> = refs.iter().map(|&id| find(&nodes, id)).collect();
                for k in wanted {
                    if !pts.iter().flatten().any(|&(_, lon, lat)| jobs[k].area.has(lon, lat)) {
                        continue;
                    }
                    if jobs[k].whole() {
                        p.areas.push(Area { job: k, id: w.id(), tags: kept(&tags), refs: refs.clone() });
                        continue;
                    }
                    // A way leaving the node window keeps its longest stretch inside it.
                    let run = longest_run(&pts);
                    if run.len() < 2 {
                        continue;
                    }
                    p.hits[k].push(Out {
                        kind: "way",
                        id: w.id(),
                        tags: kept(&tags),
                        nodes: run.iter().map(|n| n.0).collect(),
                        geometry: run.iter().map(pt).collect(),
                        members: vec![],
                        lat: None,
                        lon: None,
                    });
                }
            }
            Ok(p)
        })
        .collect::<Result<Vec<_>>>()?;
    let (mut areas, mut members) = (Vec::new(), HashMap::new());
    for p in ways {
        for (k, h) in p.hits.into_iter().enumerate() {
            out[k].extend(h);
        }
        areas.extend(p.areas);
        members.extend(p.members);
    }

    // Multipolygons with a member node in their job's area.
    let rels: Vec<Rel> = rels
        .into_iter()
        .filter(|r| {
            r.members.iter().filter_map(|m| members.get(&m.0)).flatten().any(|&id| {
                find(&nodes, id).is_some_and(|(_, lon, lat)| jobs[r.job].area.has(lon, lat))
            })
        })
        .collect();

    // Pass 3: the nodes of those outlines that lie outside the window.
    let missing: HashSet<i64> = areas
        .iter()
        .flat_map(|a| a.refs.iter())
        .chain(rels.iter().flat_map(|r| r.members.iter().filter_map(|m| members.get(&m.0)).flatten()))
        .copied()
        .filter(|&id| find(&nodes, id).is_none())
        .collect();
    if !missing.is_empty() {
        let extra = BlobReader::seekable_from_path(path)?
            .par_bridge()
            .map(|blob| -> Result<Vec<Node>> {
                let blob = blob?;
                let mut found = Vec::new();
                if !blob.offset().is_some_and(|o| node_blobs.contains(&o.0)) {
                    return Ok(found);
                }
                let BlobDecode::OsmData(block) = blob.decode()? else { return Ok(found) };
                for el in block.elements() {
                    let n = match el {
                        Element::DenseNode(n) => (n.id(), n.decimicro_lon(), n.decimicro_lat()),
                        Element::Node(n) => (n.id(), n.decimicro_lon(), n.decimicro_lat()),
                        _ => continue,
                    };
                    if missing.contains(&n.0) {
                        found.push(n);
                    }
                }
                Ok(found)
            })
            .collect::<Result<Vec<_>>>()?;
        nodes.extend(extra.into_iter().flatten());
        nodes.sort_unstable_by_key(|n| n.0);
        println!("    {} outline nodes outside the window", missing.len());
    }
    // An outline with a node missing from the extract (cut at its border) is dropped.
    let line = |refs: &[i64]| -> Option<Vec<Pt>> { refs.iter().map(|&id| find(&nodes, id).as_ref().map(pt)).collect() };
    for a in areas {
        if let Some(geometry) = line(&a.refs) {
            out[a.job].push(Out { kind: "way", id: a.id, tags: a.tags, nodes: vec![], geometry, members: vec![], lat: None, lon: None });
        }
    }
    for r in rels {
        let ms: Vec<Member> = r
            .members
            .into_iter()
            .filter_map(|(id, role)| Some(Member { kind: "way", id, role, geometry: line(members.get(&id)?)? }))
            .collect();
        out[r.job].push(Out { kind: "relation", id: r.id, tags: r.tags, nodes: vec![], geometry: vec![], members: ms, lat: None, lon: None });
    }
    for o in &mut out {
        o.sort_unstable_by_key(|e| (e.kind, e.id));
    }
    Ok(out)
}

fn find(nodes: &[Node], id: i64) -> Option<Node> {
    nodes.binary_search_by_key(&id, |n| n.0).ok().map(|i| nodes[i])
}

fn pt(n: &Node) -> Pt {
    Pt { lat: n.2 as f64 / 1e7, lon: n.1 as f64 / 1e7 }
}

fn longest_run(pts: &[Option<Node>]) -> Vec<Node> {
    let mut best: &[Option<Node>] = &[];
    for run in pts.split(Option::is_none) {
        if run.len() > best.len() {
            best = run;
        }
    }
    best.iter().flatten().copied().collect()
}
