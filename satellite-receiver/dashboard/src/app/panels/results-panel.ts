import { DatePipe, DecimalPipe, TitleCasePipe } from '@angular/common';
import { Component, computed, inject, signal } from '@angular/core';

import { FloodLevel, ScenarioType, Station } from '../api/types';
import { DashboardStore, SCENARIOS } from '../state/dashboard.store';
import { fmtInt, fmtMin, fmtPct, heightColor, utilColor } from '../shared/format';

const LIST_STEP = 50;

/** Right column: run summary and the evacuation stations. */
@Component({
  selector: 'app-results-panel',
  imports: [DecimalPipe, DatePipe, TitleCasePipe],
  templateUrl: './results-panel.html',
})
export class ResultsPanel {
  protected store = inject(DashboardStore);
  protected fmtInt = fmtInt;
  protected fmtPct = fmtPct;
  protected fmtMin = fmtMin;
  protected utilColor = utilColor;
  protected heightColor = heightColor;
  protected limit = signal(LIST_STEP);

  protected stations = computed(() =>
    [...(this.store.result()?.stations ?? [])].sort((a, b) => b.assigned - a.assigned),
  );
  protected shown = computed(() => this.stations().slice(0, this.limit()));
  protected sites = computed(() => [...(this.store.catalogue()?.sites ?? [])].sort((a, b) => b.capacity - a.capacity));
  protected shownSites = computed(() => this.sites().slice(0, this.limit()));

  protected gaugeStatus = computed(() => {
    const g = this.store.gaugeState();
    if (g === 'loading' || g === undefined) return 'loading';
    return 'error' in g ? 'error' : 'ready';
  });
  protected gaugeError = computed(() => {
    const g = this.store.gaugeState();
    return g && g !== 'loading' && 'error' in g ? g.error : '';
  });

  /** Live gauges joined with the stage the shown prediction used. */
  protected gaugeRows = computed(() => {
    const used = new Map((this.store.prediction()?.gauges ?? []).map(g => [g.station_id, g]));
    const custom = this.store.customStages();
    return this.store
      .liveGauges()
      .map(g => {
        const u = used.get(g.station_id);
        const stage = u ? u.stage_m : null;
        const level = floodLevel(g.flood_levels, stage ?? g.latest_stage_m);
        return {
          id: g.station_id,
          name: g.name ?? g.station_id,
          river: g.river,
          latest: g.latest_stage_m,
          trend: g.trend_m_per_h,
          stage,
          custom: custom[g.station_id] ?? null,
          used: u ? u.usable : null,
          flags: u ? u.flags.filter(f => !f.startsWith('WHAT_IF')) : g.flags,
          level: level?.name ?? null,
          color: level ? levelColor(level.rank) : u?.usable ? '#3ccf91' : '#5f6368',
        };
      })
      .sort((a, b) => Number(b.used ?? 0) - Number(a.used ?? 0) || (a.river ?? '').localeCompare(b.river ?? ''));
  });

  protected scenarioName(t: ScenarioType): string {
    if (t === 'prescribed_stage') return 'Custom stages';
    return SCENARIOS.find(s => s.type === t)?.title ?? t;
  }

  protected setStage(id: string, v: string): void {
    const n = Number(v);
    if (v.trim() !== '' && Number.isFinite(n)) this.store.setCustomStage(id, n);
  }

  protected selectSite(id: string): void {
    this.store.selectedStation.set(this.store.selectedStation() === id ? null : id);
  }

  protected more(): void {
    this.limit.update(n => n + LIST_STEP);
  }

  protected select(s: Station): void {
    this.store.selectedStation.set(this.store.selectedStation() === s.id ? null : s.id);
  }

  protected text(v: unknown): string {
    return typeof v === 'string' ? v : JSON.stringify(v);
  }
}

/** Highest flood level a stage reaches (ČHMÚ flood degrees, PEGELONLINE MHW/HHW). */
function floodLevel(levels: FloodLevel[], stage: number | null): { name: string; rank: number } | null {
  if (stage == null) return null;
  const reached = [...levels].sort((a, b) => a.stage_m - b.stage_m).filter(l => stage >= l.stage_m);
  if (!reached.length) return null;
  return { name: reached[reached.length - 1].name, rank: reached.length / levels.length };
}

function levelColor(rank: number): string {
  return rank > 0.7 ? '#ff4438' : rank > 0.4 ? '#e8833a' : '#d8b43a';
}
