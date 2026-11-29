import { Component, computed, inject } from '@angular/core';

import { LayerState } from '../api/types';
import { DashboardStore, Run } from '../state/dashboard.store';

interface LayerRow {
  label: string;
  ok: boolean;
  detail: string;
  /** Building it downloads from Copernicus (CDSE). */
  cdse: boolean;
}

const show = (v: LayerState) => (v === true ? 'cached' : v === false ? 'missing' : v);

/** Left column: city, data readiness, run parameters and the run history. */
@Component({
  selector: 'app-city-panel',
  templateUrl: './city-panel.html',
})
export class CityPanel {
  protected store = inject(DashboardStore);
  protected cells = [100, 200, 400, 800];

  protected layers = computed<LayerRow[]>(() => {
    const l = this.store.status()?.layers;
    if (!l) return [];
    return [
      { label: 'Terrain (Copernicus DEM)', ok: l.terrain, detail: show(l.terrain), cdse: true },
      { label: 'Water (Sentinel-1)', ok: l.water, detail: show(l.water), cdse: true },
      { label: 'Buildings (OSM)', ok: l.buildings === true, detail: show(l.buildings), cdse: false },
      { label: 'Walk network (OSM)', ok: l.walk_network === true, detail: show(l.walk_network), cdse: false },
      { label: 'Site candidates (OSM)', ok: l.sites === true, detail: show(l.sites), cdse: false },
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
    if (!r || r.state === 'failed') return 'Compute evacuation points';
    if (r.state === 'running' || r.state === 'submitting') return `Computing… ${r.elapsedS ?? 0} s`;
    return this.store.activeKey() === r.key ? 'Shown (cached result)' : 'Show cached result';
  });
  protected computeDisabled = computed(() => {
    const r = this.store.currentRun();
    return !this.store.ready() || r?.state === 'running' || r?.state === 'submitting';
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

  protected runLabel(r: Run): string {
    const p = r.params;
    const flood = p.mode === 'respond' ? `+${p.riseM?.toFixed(1)} m` : 'plan';
    return `${flood} · ${p.modules} mod · ${p.districtCellM} m${p.aoi ? ' · view' : ''}`;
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
