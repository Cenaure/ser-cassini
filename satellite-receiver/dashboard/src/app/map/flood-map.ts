import { Component, ElementRef, afterNextRender, computed, effect, inject, linkedSignal, signal, untracked, viewChild } from '@angular/core';
import * as L from 'leaflet';

import { ApiService } from '../api/api.service';
import { Bbox, CatalogueSite, District, EvacResult, LiveGauge, PredictionResult, SiteCatalogue, Station } from '../api/types';
import { DashboardStore } from '../state/dashboard.store';
import { fmtInt, heightColor, utilColor } from '../shared/format';
import { Logo } from '../shared/logo';

const toBounds = (b: Bbox) => L.latLngBounds([b[1], b[0]], [b[3], b[2]]);

/** 2D map: basemap, city box, and either the site catalogue (sites view) or a run:
 *  flood state raster, districts, street routes, stations. */
@Component({
  selector: 'app-flood-map',
  imports: [Logo],
  templateUrl: './flood-map.html',
  styleUrl: './flood-map.css',
})
export class FloodMap {
  protected store = inject(DashboardStore);
  private api = inject(ApiService);
  private el = viewChild.required<ElementRef<HTMLDivElement>>('map');

  private map?: L.Map;
  private ready = signal(false);
  // canvas: a city-wide run has thousands of districts and assignment lines
  private renderer = L.canvas({ padding: 0.3 });
  private cityBox = L.layerGroup();
  private flood = L.layerGroup();
  private districts = L.layerGroup();
  private assignments = L.layerGroup();
  private stations = L.layerGroup();
  private unavailable = L.layerGroup();
  private water = L.layerGroup();
  private gauges = L.layerGroup();
  /** Prediction animation: one overlay whose image is swapped per frame. */
  private frames = L.layerGroup();
  private frameOverlay?: L.ImageOverlay;
  /** Zones are hidden while an animation frame is shown. */
  private frameShown = computed(() => this.store.frame() != null);
  private stationMarkers = new Map<string, L.CircleMarker>();
  private selLabel?: L.Tooltip;
  private fittedCity: string | null = null;

  /** What the map pulse announces: a prediction or an evacuation run in progress. */
  protected busy = computed(() => {
    if (this.store.mode() !== 'respond') return null;
    const run = this.store.activeRun();
    if (run && (run.state === 'running' || run.state === 'submitting'))
      return { label: 'Computing evacuation points', seconds: run.elapsedS ?? 0 };
    if (this.store.floodSource() === 'prediction' && this.store.predictionState()?.state === 'loading')
      return { label: 'Predicting flood', seconds: null };
    return null;
  });
  /** The last busy state, kept while the overlay fades out. */
  protected busyShown = linkedSignal<ReturnType<typeof this.busy>, ReturnType<typeof this.busy>>({
    source: this.busy,
    computation: (b, prev) => b ?? prev?.value ?? null,
  });
  protected floodLegend = (l: Record<string, string>) =>
    Object.entries(l)
      .filter(([, c]) => c !== 'transparent')
      .map(([k, c]) => [k.replace(/_/g, ' ').toLowerCase(), c] as const);

  constructor() {
    afterNextRender(() => this.init());

    // City box; fit the view once per city
    effect(() => {
      const c = this.store.city();
      if (!this.ready() || !c) return;
      this.cityBox.clearLayers();
      L.rectangle(toBounds(c.bbox), { color: '#9a9ca1', weight: 1.2, dashArray: '2 6', fill: false, interactive: false })
        .addTo(this.cityBox);
      if (this.fittedCity !== c.slug) {
        this.fittedCity = c.slug;
        this.map!.fitBounds(toBounds(c.bbox), { padding: [72, 72] });
      }
    });

    // Result layers (respond), else the predicted flood, or the site catalogue (sites view)
    effect(() => {
      const r = this.store.result();
      const p = this.store.prediction();
      const cat = this.store.mode() === 'sites' ? this.store.catalogue() : null;
      const frameShown = this.frameShown();
      if (!this.ready()) return;
      untracked(() => {
        this.drawResult(r);
        if (!r && p && !frameShown) this.drawPrediction(p);
        if (cat) this.drawSites(cat);
      });
    });

    // Prediction animation frame (only without an evacuation result on top)
    effect(() => {
      const f = this.store.result() ? null : this.store.frame();
      const t = this.store.timeline();
      if (!this.ready()) return;
      untracked(() => this.drawFrame(f?.url ?? null, t?.bounds ?? null));
    });

    // River gauges (gauge prediction source)
    effect(() => {
      const show = this.store.mode() === 'respond' && this.store.floodSource() === 'prediction';
      const live = this.store.liveGauges();
      const p = this.store.prediction();
      if (!this.ready()) return;
      untracked(() => this.drawGauges(show ? live : [], p));
    });

    // Water polygons (fetched once per city, only on demand)
    effect(() => {
      const slug = this.store.selectedSlug();
      const w = slug ? this.store.water()[slug] : undefined;
      if (!this.ready()) return;
      this.water.clearLayers();
      if (w && typeof w === 'object') {
        L.geoJSON(w, {
          renderer: this.renderer,
          interactive: false,
          // OSM outlines = mapped water; Sentinel-1 outside them = water the radar sees where
          // the map has none (floods, new ponds, or false positives such as runways).
          style: f =>
            f?.properties?.source === 'sentinel-1'
              ? { color: '#e0a458', weight: 0.6, fillColor: '#c77d2e', fillOpacity: 0.55 }
              : { color: '#6fa3b5', weight: 0.6, fillColor: '#2f6577', fillOpacity: 0.55 },
        } as L.GeoJSONOptions).addTo(this.water);
      }
    });

    // Selected station: highlight + fly to it
    effect(() => {
      const id = this.store.selectedStation();
      if (!this.ready()) return;
      untracked(() => this.focusStation(id));
    });
  }

  private init(): void {
    const map = L.map(this.el().nativeElement, { zoomControl: false, preferCanvas: true });
    this.map = map;
    L.control.zoom({ position: 'bottomright' }).addTo(map);

    // Esri tiles: no API key needed
    const esri = (svc: string, extra: L.TileLayerOptions = {}) =>
      L.tileLayer(`https://server.arcgisonline.com/ArcGIS/rest/services/${svc}/MapServer/tile/{z}/{y}/{x}`, {
        maxZoom: 19,
        attribution: 'Tiles &copy; Esri &mdash; Esri, HERE, Garmin, &copy; OpenStreetMap contributors',
        ...extra,
      });
    map.createPane('labels').style.zIndex = '360';
    map.getPane('labels')!.style.pointerEvents = 'none';
    map.createPane('flood').style.zIndex = '350';
    const bases = {
      Dark: L.layerGroup([
        esri('Canvas/World_Dark_Gray_Base', { maxZoom: 16 }),
        esri('Canvas/World_Dark_Gray_Reference', { maxZoom: 16, pane: 'labels' }),
      ]),
      Topographic: esri('World_Topo_Map'),
      Satellite: esri('World_Imagery'),
    };
    bases.Dark.addTo(map);
    [this.cityBox, this.flood, this.frames, this.assignments, this.districts, this.stations, this.gauges].forEach(l => l.addTo(map));
    const waterLabel = 'Water (OSM + Sentinel-1)';
    L.control
      .layers(
        bases,
        {
          'Flood state': this.flood,
          'Flood animation': this.frames,
          'Evacuation stations': this.stations,
          'People → station': this.assignments,
          Districts: this.districts,
          'Unavailable sites': this.unavailable,
          'River gauges': this.gauges,
          [waterLabel]: this.water,
        },
        { position: 'bottomright' },
      )
      .addTo(map);
    map.on('overlayadd', e => {
      if (e.name === waterLabel) void this.store.loadWater();
    });
    map.on('moveend', () => {
      const b = map.getBounds();
      this.store.viewBounds.set([b.getWest(), b.getSouth(), b.getEast(), b.getNorth()]);
    });
    map.setView([50.08, 14.43], 11);
    this.ready.set(true);
  }

  private drawResult(r: EvacResult | null): void {
    [this.flood, this.districts, this.assignments, this.stations, this.unavailable].forEach(l => l.clearLayers());
    this.stationMarkers.clear();
    if (!r) return;

    L.imageOverlay(this.api.imageUrl(r.flood_raster.url), toBounds(r.flood_raster.bounds), {
      opacity: 0.85,
      pane: 'flood',
      interactive: false,
    }).addTo(this.flood);

    const lines = r.geojson.assignments.features;
    const maxPeople = Math.max(1, ...lines.map(f => f.properties.people));
    for (const f of lines) {
      // Street route district → station (straight only when the API has no route)
      const path = (f.geometry as GeoJSON.LineString).coordinates.map(([lon, lat]) => [lat, lon] as L.LatLngTuple);
      const p = f.properties;
      L.polyline(
        path,
        {
          renderer: this.renderer,
          interactive: false,
          color: p.late ? '#e8833a' : '#e6e4df',
          weight: 0.6 + 2.4 * Math.sqrt(p.people / maxPeople),
          opacity: 0.3,
        },
      ).addTo(this.assignments);
    }

    for (const d of r.districts) {
      if (d.demand <= 0) continue;
      L.circleMarker([d.lat, d.lon], {
        renderer: this.renderer,
        radius: 2 + Math.sqrt(d.demand) / 6,
        weight: 0,
        fillColor: districtColor(d),
        fillOpacity: 0.75,
      })
        .bindTooltip(districtTip(d), { className: 'tip', direction: 'top' })
        .addTo(this.districts);
    }

    for (const u of r.unavailable_sites) {
      L.circleMarker([u.lat, u.lon], { renderer: this.renderer, radius: 3, color: '#5f6368', weight: 1, fill: false })
        .bindTooltip(`<b>${esc(u.name ?? u.kind)}</b><div class="t-sub">${esc(u.status)} · ${esc(u.reason)}</div>`, {
          className: 'tip',
        })
        .addTo(this.unavailable);
    }

    for (const s of r.stations) {
      const m = L.circleMarker([s.lat, s.lon], {
        renderer: this.renderer,
        radius: 4 + 2 * Math.log(s.capacity / 50 + 1),
        color: s.new ? '#f1efe9' : '#0c0d0f',
        weight: s.new ? 2 : 1.2,
        fillColor: utilColor(s.utilisation),
        fillOpacity: 0.95,
      })
        .bindTooltip(stationTip(s), { className: 'tip', direction: 'top' })
        .on('click', () => this.store.selectedStation.set(s.id))
        .addTo(this.stations);
      this.stationMarkers.set(s.id, m);
    }
    this.focusStation(this.store.selectedStation(), false);
  }

  private drawPrediction(p: PredictionResult): void {
    L.imageOverlay(this.api.imageUrl(p.overlay.url), toBounds(p.overlay.bounds), {
      opacity: 0.85,
      pane: 'flood',
      interactive: false,
    }).addTo(this.flood);
  }

  /** Swaps the frame image in place (the store preloads every frame, so no flicker). */
  private drawFrame(url: string | null, bounds: Bbox | null): void {
    if (!url || !bounds) {
      this.frames.clearLayers();
      this.frameOverlay = undefined;
      return;
    }
    if (this.frameOverlay && this.frames.hasLayer(this.frameOverlay)) {
      this.frameOverlay.setBounds(toBounds(bounds));
      this.frameOverlay.setUrl(this.api.url(url));
      return;
    }
    this.frameOverlay = L.imageOverlay(this.api.url(url), toBounds(bounds), { opacity: 0.9, pane: 'flood', interactive: false });
    this.frameOverlay.addTo(this.frames);
  }

  private drawGauges(live: LiveGauge[], p: PredictionResult | null): void {
    this.gauges.clearLayers();
    const used = new Map((p?.gauges ?? []).map(g => [g.station_id, g]));
    for (const g of live) {
      const u = used.get(g.station_id);
      const color = !u ? '#9a9ca1' : u.usable ? '#f1efe9' : '#5f6368';
      const stage = u?.stage_m ?? g.latest_stage_m;
      const sub = [
        g.river ?? '',
        g.latest_stage_m == null ? 'no reading' : `now ${g.latest_stage_m.toFixed(2)} m`,
        u?.stage_m != null ? `scenario ${u.stage_m.toFixed(2)} m` : '',
        u && !u.usable ? 'not used' : '',
      ].filter(Boolean);
      L.marker([g.latitude, g.longitude], {
        icon: L.divIcon({
          className: 'gauge-icon',
          html: `<span style="border-bottom-color:${color}"></span>`,
          iconSize: [14, 12],
          iconAnchor: [7, 10],
        }),
        keyboard: false,
      })
        .bindTooltip(
          `<b>${esc(g.name ?? g.station_id)}</b><div class="t-sub">${esc(sub.join(' · '))}</div>` +
            (stage != null && g.flood_levels.length
              ? `<div class="t-sub">${g.flood_levels.map(l => `${esc(l.name)} ${l.stage_m.toFixed(2)} m`).join('<br>')}</div>`
              : ''),
          { className: 'tip', direction: 'top' },
        )
        .addTo(this.gauges);
    }
  }

  private drawSites(cat: SiteCatalogue): void {
    for (const s of cat.sites) {
      const m = L.circleMarker([s.lat, s.lon], {
        renderer: this.renderer,
        radius: 4 + 2 * Math.log(s.capacity / 50 + 1),
        color: '#0c0d0f',
        weight: 1.2,
        fillColor: heightColor(s.hand_m),
        fillOpacity: 0.95,
      })
        .bindTooltip(siteTip(s), { className: 'tip', direction: 'top' })
        .on('click', () => this.store.selectedStation.set(s.id))
        .addTo(this.stations);
      this.stationMarkers.set(s.id, m);
    }
    this.focusStation(this.store.selectedStation(), false);
  }

  private focusStation(id: string | null, fly = true): void {
    if (this.selLabel) this.map!.removeLayer(this.selLabel);
    this.selLabel = undefined;
    if (!id) return;
    const st = this.store.result()?.stations.find(x => x.id === id);
    const site = st ? undefined : this.store.catalogue()?.sites.find(x => x.id === id);
    const s = st ?? site;
    if (!s) return;
    this.selLabel = L.tooltip({ permanent: true, direction: 'top', className: 'tip', offset: [0, -8] })
      .setLatLng([s.lat, s.lon])
      .setContent(st ? stationTip(st) : siteTip(site!))
      .addTo(this.map!);
    if (fly) this.map!.flyTo([s.lat, s.lon], Math.max(this.map!.getZoom(), 15), { duration: 0.8 });
  }
}

const esc = (s: unknown) =>
  String(s).replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]!);

function districtColor(d: District): string {
  if (d.unserved > 0.5) return '#ff4438';
  if (d.late > 0.5) return '#e8833a';
  return '#6b7178';
}

function districtTip(d: District): string {
  const parts = [`${fmtInt(d.demand)} to move`, `${fmtInt(d.served)} served`];
  if (d.late > 0.5) parts.push(`${fmtInt(d.late)} late`);
  if (d.unserved > 0.5) parts.push(`${fmtInt(d.unserved)} unserved`);
  return `<b>District ${esc(d.id)}</b><div class="t-sub">${parts.join(' · ')}</div>`;
}

function stationTip(s: Station): string {
  const util = s.utilisation == null ? '—' : Math.round(s.utilisation * 100) + '%';
  return (
    `<b>${esc(s.name ?? s.kind)}</b>${s.new ? ' <span class="t-sub">(new)</span>' : ''}` +
    `<div class="t-sub">${fmtInt(s.assigned)} / ${fmtInt(s.capacity)} people · ${util} · ${esc(s.kind)}` +
    (s.modules_total ? ` · ${s.modules_total} modules` : '') +
    `</div>`
  );
}

function siteTip(s: CatalogueSite): string {
  const mods = s.max_modules ? ` + ${s.max_modules} modules` : '';
  const height = s.hand_m == null ? '' : ` · ${s.hand_m.toFixed(0)} m above river`;
  return (
    `<b>${esc(s.name ?? s.kind)}</b>` +
    `<div class="t-sub">up to ${fmtInt(s.capacity)} people (building ${fmtInt(s.base_capacity)}${mods})${height}` +
    ` · ${esc(s.kind)}</div>`
  );
}
