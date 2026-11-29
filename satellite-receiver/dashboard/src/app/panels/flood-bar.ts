import { DecimalPipe } from '@angular/common';
import { Component, computed, inject } from '@angular/core';

import { DashboardStore, RISE_MAX, RISE_MIN, RISE_STEP, WHAT_IF_MAX } from '../state/dashboard.store';

/** Mini chart of the timeline: rain bars and the main gauge's stage line, 0–100 viewBox units. */
interface TimelineChart {
  bars: { x: number; w: number; h: number }[];
  line: string;
  maxRain: number;
  stageMin: number;
  stageMax: number;
}

/**
 * Flood projection bar under the map: picks the river rise for `respond` runs and
 * replays the rises computed so far. Moving the slider never sends a request by itself;
 * a cached rise is shown at once (a rise saved in an earlier session costs one GET).
 * With a time-varying prediction it plays the prediction's frames instead.
 */
@Component({
  selector: 'app-flood-bar',
  imports: [DecimalPipe],
  templateUrl: './flood-bar.html',
})
export class FloodBar {
  protected store = inject(DashboardStore);
  protected min = RISE_MIN;
  protected max = RISE_MAX;
  protected step = RISE_STEP;
  protected whatIfMax = WHAT_IF_MAX;
  protected areas = computed(() => this.store.prediction()?.areas_km2 ?? null);

  protected ticks = computed(() =>
    this.store.series().map(r => ({
      key: r.key,
      pos: ((r.params.riseM ?? 0) - RISE_MIN) / (RISE_MAX - RISE_MIN),
      state: r.state,
      rise: r.params.riseM ?? 0,
    })),
  );
  protected playable = computed(() => this.store.series().filter(r => r.state === 'done' || r.state === 'stored').length >= 2);
  protected flooded = computed(() => {
    const a = this.store.result()?.flood.area_km2;
    return a ? a.flooded + a.flooded_inferred : null;
  });

  protected onRise(v: string): void {
    this.store.stop();
    this.store.riseM.set(+v);
    this.store.saveParams();
    const r = this.store.currentRun();
    if (r && r.state !== 'failed') void this.store.show(r.key);
  }

  /** Only sets the offset; the prediction runs on ▲ Predict. */
  protected onWhatIf(v: string): void {
    this.store.whatIfM.set(+v);
  }

  protected timeline = this.store.timeline;
  protected frame = this.store.frame;

  /** The main gauge's stage (and rain) at every frame. */
  protected chart = computed<TimelineChart | null>(() => {
    const t = this.timeline();
    const g = this.store.mainGauge();
    if (!t || !g) return null;
    const n = t.frames.length;
    const stages = t.frames.map(f => f.stages_m[g.station_id] ?? g.stage_m ?? 0);
    const rain = t.frames.map((_, k) => g.series?.[k]?.rain_mm ?? 0);
    const lo = Math.min(...stages);
    const hi = Math.max(...stages);
    const span = hi - lo || 1;
    const maxRain = Math.max(...rain);
    const x = (k: number) => (n > 1 ? (k / (n - 1)) * 100 : 50);
    const w = 100 / Math.max(1, n - 1);
    return {
      bars: maxRain > 0 ? rain.map((r, k) => ({ x: x(k) - w * 0.8, w: w * 0.7, h: (r / maxRain) * 60 })).filter(b => b.h > 0) : [],
      line: stages.map((v, k) => `${k ? 'L' : 'M'}${x(k).toFixed(2)},${(92 - ((v - lo) / span) * 80).toFixed(2)}`).join(' '),
      maxRain,
      stageMin: lo,
      stageMax: hi,
    };
  });
  protected cursor = computed(() => {
    const t = this.timeline();
    const k = this.store.frameIndex();
    return t && k != null ? (k / Math.max(1, t.frames.length - 1)) * 100 : null;
  });

  protected frameTime = computed(() => {
    const f = this.frame();
    if (!f) return null;
    if (f.fraction != null) return { big: `${Math.round(f.fraction * 100)} %`, small: 'of the rise' };
    const h = f.hours ?? 0;
    const when = f.time ? new Date(f.time).toLocaleString(undefined, { weekday: 'short', hour: '2-digit', minute: '2-digit' }) : '';
    return { big: h === 0 ? 'now' : `+${h < 10 && h % 1 ? h.toFixed(1) : Math.round(h)} h`, small: when };
  });
  protected frameStage = computed(() => {
    const f = this.frame();
    const g = this.store.mainGauge();
    if (!g) return null;
    const v = f ? f.stages_m[g.station_id] : g.stage_m;
    return v == null ? null : { v, name: g.name ?? g.station_id };
  });
  /** Rain over the main gauge's catchment up to the frame (rainfall scenario). */
  protected rainSoFar = computed(() => {
    const f = this.frame();
    const g = this.store.mainGauge();
    if (!g?.series?.some(p => p.rain_mm != null)) return null;
    const k = f ? f.index : g.series.length - 1;
    return g.series.slice(0, k + 1).reduce((s, p) => s + (p.rain_mm ?? 0), 0);
  });

  protected frameFlooded = computed(() => {
    const f = this.frame();
    return f ? f.areas_km2.v5_additional : (this.areas()?.v5_additional ?? null);
  });

  protected onFrame(v: string): void {
    this.store.showFrame(+v);
  }

  protected toggleFrames(): void {
    if (this.store.framePlaying()) this.store.stopFrames();
    else void this.store.playFrames();
  }

  protected toggle(): void {
    if (this.store.playing()) this.store.stop();
    else void this.store.play();
  }
}
