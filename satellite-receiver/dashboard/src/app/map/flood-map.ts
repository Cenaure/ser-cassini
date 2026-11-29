import { Component, ElementRef, afterNextRender, effect, inject, signal, untracked, viewChild } from '@angular/core';
import * as L from 'leaflet';

import { ApiService } from '../api/api.service';
import { Bbox, District, EvacResult, Station } from '../api/types';
import { DashboardStore } from '../state/dashboard.store';
import { fmtInt, utilColor } from '../shared/format';

const toBounds = (b: Bbox) => L.latLngBounds([b[1], b[0]], [b[3], b[2]]);

/** 2D map: basemap, city box, flood state raster, districts, assignments, stations. */
@Component({
  selector: 'app-flood-map',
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
  private stationMarkers = new Map<string, L.CircleMarker>();
  private selLabel?: L.Tooltip;
  private fittedCity: string | null = null;

  protected legend = signal(true);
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
      L.rectangle(toBounds(c.bbox), { color: '#9aa0a6', weight: 1, dashArray: '4 4', fill: false, interactive: false })
        .addTo(this.cityBox);
      if (this.fittedCity !== c.slug) {
        this.fittedCity = c.slug;
        this.map!.fitBounds(toBounds(c.bbox), { padding: [24, 24] });
      }
    });

    // Result layers
    effect(() => {
      const r = this.store.result();
      if (!this.ready()) return;
      untracked(() => this.drawResult(r));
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
          style: { color: '#6aa6ff', weight: 0.6, fillColor: '#1f4e9c', fillOpacity: 0.55 },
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
    L.control.zoom({ position: 'topright' }).addTo(map);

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
    [this.cityBox, this.flood, this.assignments, this.districts, this.stations].forEach(l => l.addTo(map));
    const waterLabel = 'Sentinel-1 water (reference)';
    L.control
      .layers(
        bases,
        {
          'Flood state': this.flood,
          'Evacuation stations': this.stations,
          'People → station': this.assignments,
          Districts: this.districts,
          'Unavailable sites': this.unavailable,
          [waterLabel]: this.water,
        },
        { position: 'topright' },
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
      const [a, b] = (f.geometry as GeoJSON.LineString).coordinates;
      const p = f.properties;
      L.polyline(
        [
          [a[1], a[0]],
          [b[1], b[0]],
        ],
        {
          renderer: this.renderer,
          interactive: false,
          color: p.late ? '#e8833a' : '#8fbaff',
          weight: 0.6 + 2.4 * Math.sqrt(p.people / maxPeople),
          opacity: 0.45,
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
        color: s.new ? '#e8eaed' : '#0d0f12',
        weight: s.new ? 1.5 : 1,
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

  private focusStation(id: string | null, fly = true): void {
    if (this.selLabel) this.map!.removeLayer(this.selLabel);
    this.selLabel = undefined;
    const s = id ? this.store.result()?.stations.find(x => x.id === id) : undefined;
    if (!s) return;
    this.selLabel = L.tooltip({ permanent: true, direction: 'top', className: 'tip', offset: [0, -8] })
      .setLatLng([s.lat, s.lon])
      .setContent(stationTip(s))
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
