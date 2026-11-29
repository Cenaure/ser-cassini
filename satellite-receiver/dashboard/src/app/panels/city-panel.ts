import { Component, computed, inject, input } from '@angular/core';

import { LayerState, ScenarioType } from '../api/types';
import type { PanelId } from '../app';
import { DashboardStore, FloodSource, Run, SCENARIOS } from '../state/dashboard.store';
import { fmtInt } from '../shared/format';

interface LayerRow {
  label: string;
  ok: boolean;
  detail: string;
  /** Building it downloads from Copernicus (CDSE). */
  cdse: boolean;
}

const show = (v: LayerState) => (v === true ? 'cached' : v === false ? 'missing' : v);

/** Left floating panels: `city` (city, data readiness, prepare), `params` (view, flood
 *  scenario, run parameters) and `runs` (run history). */
@Component({
  selector: 'app-city-panel',
  templateUrl: './city-panel.html',
})
export class CityPanel {
  protected store = inject(DashboardStore);
  readonly section = input.required<PanelId>();
  protected cells = [100, 200, 400, 800];
  protected scenarios = SCENARIOS;
  /** Trend extrapolation is capped at 6 h; forecasts and rain go to 5 days. */
  protected horizons = computed(() =>
    this.store.scenario() === 'live_trend' ? [30, 60, 120, 180, 360] : [60, 180, 360, 720, 1440, 2880, 4320, 7200],
  );
  protected stormHours = [6, 12, 24, 48, 72];

  protected layers = computed<LayerRow[]>(() => {
    const l = this.store.status()?.layers;
    if (!l) return [];
    return [
      { label: 'Terrain (Copernicus DEM)', ok: l.terrain, detail: show(l.terrain), cdse: true },
      { label: 'Water (OSM + Sentinel-1)', ok: l.water, detail: show(l.water), cdse: true },
      { label: 'Buildings (OSM)', ok: l.buildings === true, detail: show(l.buildings), cdse: false },
      { label: 'Walk network (OSM)', ok: l.walk_network === true, detail: show(l.walk_network), cdse: false },
      { label: 'Site candidates (OSM)', ok: l.sites === true, detail: show(l.sites), cdse: false },
      {
        label: 'Rivers (OSM)',
        ok: !!l.rivers,
        detail: l.rivers ? 'cached' : 'on first prediction',
        cdse: false,
      },
      {
        label: 'Terrain for prediction',
        ok: true,
        detail: l.gedtm30 ? 'GEDTM30' : 'Copernicus DEM',
        cdse: false,
      },
      {
        label: 'Population',
        ok: l.population !== false,
        detail: l.population === false ? 'missing (GHSL)' : l.population === 'ghsl' ? 'GHSL' : 'OSM estimate',
        cdse: false,
      },
    ];
  });
  /** Layers the server would still have to download from Copernicus. */
  protected cdseMissing = computed(() => this.layers().filter(l => l.cdse && !l.ok).length);
  protected allCached = computed(() => this.layers().every(l => l.ok));

  protected computeLabel = computed(() => {
    const r = this.store.currentRun();
    if (!this.store.ready()) return 'Prepare the city first';
    if (this.store.floodSource() === 'prediction' && !this.store.prediction()) return 'Predict the flood first';
    if (!r || r.state === 'failed') return 'Compute evacuation points';
    if (r.state === 'running' || r.state === 'submitting') return `Computing… ${r.elapsedS ?? 0} s`;
    return this.store.activeKey() === r.key ? 'Shown (cached result)' : 'Show cached result';
  });
  protected computing = computed(() => {
    const s = this.store.currentRun()?.state;
    return s === 'running' || s === 'submitting';
  });
  protected computeDisabled = computed(() => {
    const r = this.store.currentRun();
    const noPrediction = this.store.floodSource() === 'prediction' && !this.store.prediction();
    return !this.store.ready() || noPrediction || r?.state === 'running' || r?.state === 'submitting';
  });

  protected predictLabel = computed(() => {
    if (this.store.predictionState()?.state === 'loading') return 'Predicting…';
    return this.store.prediction() ? 'Predict again' : 'Predict flood';
  });
  protected predictDisabled = computed(() => !this.store.ready() || this.store.predictionState()?.state === 'loading');

  protected setSource(s: FloodSource): void {
    this.store.floodSource.set(s);
    this.store.saveParams();
  }

  protected setScenario(s: ScenarioType | 'custom'): void {
    this.store.scenario.set(s);
    // Rain reaches a large river in days; a trend only holds for hours.
    if (s === 'rainfall' && this.store.horizonMin() < 1440) this.store.horizonMin.set(4320);
    if (s === 'live_trend' && this.store.horizonMin() > 360) this.store.horizonMin.set(60);
    this.store.saveParams();
  }

  protected setRain(which: 'scale' | 'extra' | 'hours' | 'cn', v: string): void {
    const n = Number(v);
    if (!Number.isFinite(n)) return;
    if (which === 'scale') this.store.rainScale.set(Math.min(10, Math.max(0, n)));
    if (which === 'extra') this.store.rainExtraMm.set(Math.min(1000, Math.max(0, Math.round(n))));
    if (which === 'hours') this.store.rainHours.set(n);
    if (which === 'cn') this.store.curveNumber.set(Math.min(98, Math.max(30, Math.round(n))));
    this.store.saveParams();
  }

  protected fmtHorizon(h: number): string {
    return h < 60 ? `${h} min` : h < 1440 || h % 1440 ? `${h / 60} h` : `${h / 1440} d`;
  }

  protected fmtInt = fmtInt;
  protected rules = computed(() => this.store.catalogue()?.rules ?? null);
  protected catalogueStatus = computed(() => {
    if (!this.store.ready()) return 'unprepared';
    const c = this.store.catalogueState();
    if (c === 'loading' || c === undefined) return 'loading';
    return 'error' in c ? 'error' : 'ready';
  });
  protected catalogueError = computed(() => {
    const c = this.store.catalogueState();
    return c && c !== 'loading' && 'error' in c ? c.error : '';
  });

  protected onCity(slug: string): void {
    this.store.selectCity(slug);
  }

  protected num(v: string, min: number, max: number, fallback: number): number {
    const n = Math.round(Number(v));
    return Number.isFinite(n) ? Math.min(max, Math.max(min, n)) : fallback;
  }

  protected setModules(v: string): void {
    this.store.modules.set(this.num(v, 0, 5000, this.store.modules()));
    this.store.saveParams();
  }

  /** Empty or 0 = no limit. */
  protected setMaxStations(v: string): void {
    const n = this.num(v, 0, 100_000, 0);
    this.store.maxStations.set(v.trim() === '' || n === 0 ? null : n);
    this.store.saveParams();
  }

  protected runLabel(r: Run): string {
    const p = r.params;
    const flood = p.source === 'prediction' ? `Gauges ${p.prediction?.label ?? '?'}` : `+${p.riseM?.toFixed(1)} m`;
    const max = p.maxStations != null ? ` · ≤${p.maxStations} st` : '';
    return `${flood} · ${p.modules} mod${max} · ${p.districtCellM} m${p.aoi ? ' · view' : ''}`;
  }

  protected runState(r: Run): string {
    switch (r.state) {
      case 'done':
        return `${r.result!.status.toLowerCase()} · ${r.result!.seconds} s`;
      case 'stored':
        return 'saved';
      case 'running':
      case 'submitting':
        return `running ${r.elapsedS ?? 0} s`;
      case 'failed':
        return 'failed';
    }
  }
}
