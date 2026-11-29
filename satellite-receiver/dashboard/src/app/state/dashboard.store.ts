import { HttpErrorResponse } from '@angular/common/http';
import { DestroyRef, Injectable, computed, effect, inject, signal, untracked } from '@angular/core';
import { firstValueFrom } from 'rxjs';

import { ApiService } from '../api/api.service';
import {
  Bbox,
  CityPreset,
  CityStatus,
  EvacRequest,
  EvacResult,
  GaugesResponse,
  JobRunning,
  Mode,
  NotReady,
  PredictionRequest,
  PredictionResult,
  ScenarioType,
  SiteCatalogue,
  ViewMode,
} from '../api/types';

/** Where a flood projection's flood comes from. */
export type FloodSource = 'prediction' | 'rise';

/** The prediction an evacuation run optimises against (its replay request: prescribed stages). */
export interface RunPrediction {
  /** Signature of the stages, part of the run key. */
  sig: string;
  label: string;
  request: PredictionRequest;
}

export interface PredictionState {
  state: 'loading' | 'done' | 'failed';
  result?: PredictionResult;
  error?: string;
}

/** What a run is computed from. Two runs with equal params are the same run. */
export interface RunParams {
  city: string;
  mode: Mode;
  modules: number;
  /** At most this many new stations; null = no limit. */
  maxStations: number | null;
  /** Synthetic flood: river + riseM metres (respond only); null for a predicted flood. */
  riseM: number | null;
  /** Missing in runs saved before predictions existed (= 'rise'). */
  source?: FloodSource;
  prediction?: RunPrediction | null;
  districtCellM: number;
  aoi: Bbox | null;
}

export interface Run {
  key: string;
  params: RunParams;
  /** stored = known job id from an earlier session, result not fetched yet */
  state: 'submitting' | 'running' | 'done' | 'failed' | 'stored';
  jobId?: string;
  elapsedS?: number;
  result?: EvacResult;
  error?: string;
  createdAt: number;
}

const CITY_POLL_MS = 20_000;
/** Job polling backoff: a run takes from a few seconds to a few minutes. */
const JOB_POLL_MS = [2000, 3000, 5000, 8000, 10_000];
const HIDDEN_POLL_MS = 30_000;
const MAX_RUNS = 30;
const STORE_KEY = 'flood-dashboard.v1';

export const WHAT_IF_MAX = 8;

export const SCENARIOS: { type: ScenarioType | 'custom'; label: string; title: string }[] = [
  { type: 'live', label: 'Now', title: 'Latest gauge readings' },
  { type: 'live_trend', label: 'Trend', title: 'Latest reading + its 30-min trend, extrapolated (rising only)' },
  { type: 'external_forecast', label: 'Forecast', title: 'Highest of the latest reading and the provider forecast (ČHMÚ H_F) within the horizon' },
  { type: 'rainfall', label: 'Rain', title: 'Catchment rain (past 3 days + forecast, Open-Meteo) → runoff → river stage, plus an optional what-if storm' },
  { type: 'custom', label: 'Custom', title: 'Your own stage per gauge (what-if, historical replay)' },
];

/** Short stable hash for run keys. */
function hash(s: string): string {
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) h = Math.imul(h ^ s.charCodeAt(i), 16777619);
  return (h >>> 0).toString(36);
}

export const RISE_MIN = 0.5;
export const RISE_MAX = 8;
export const RISE_STEP = 0.5;

export function runKey(p: RunParams): string {
  const aoi = p.aoi ? p.aoi.map(v => v.toFixed(3)).join(',') : 'city';
  const rise =
    p.mode !== 'respond' ? '-' : p.source === 'prediction' ? `pred:${p.prediction?.sig ?? 'none'}` : (p.riseM ?? 0).toFixed(1);
  const key = [p.city, p.mode, p.modules, rise, p.districtCellM, aoi];
  if (p.maxStations != null) key.push(`s${p.maxStations}`);
  return key.join('|');
}

/** Same scenario except the flood rise: runs that make up one flood projection series. */
function seriesKey(p: RunParams): string {
  return runKey({ ...p, riseM: 0 });
}

const sleep = (ms: number) => new Promise(r => setTimeout(r, ms));

/**
 * All dashboard state. Request policy (the API's Copernicus quota is limited):
 * - /api/cities is fetched once, then only while a city is preparing (every 20 s,
 *   paused while the tab is hidden) or on the refresh button.
 * - /api/prepare (the only call that downloads Copernicus data) runs on an explicit click.
 * - Evacuation runs are cached by their parameters; the same parameters never run twice.
 *   Job ids survive a reload (localStorage) and are re-fetched from the server on demand.
 * - Water polygons are fetched once per city, only when the layer is already cached server-side.
 */
@Injectable({ providedIn: 'root' })
export class DashboardStore {
  private api = inject(ApiService);

  readonly cities = signal<CityPreset[]>([]);
  readonly citiesError = signal<string | null>(null);
  readonly citiesLoading = signal(false);
  readonly selectedSlug = signal<string | null>(null);

  // run parameters
  /** 'sites': the city's evacuation sites; 'respond': flood projection runs (routes, assignments). */
  readonly mode = signal<ViewMode>('sites');
  readonly modules = signal(50);
  readonly maxStations = signal<number | null>(null);
  readonly riseM = signal(3);
  /** Flood projection source: gauge prediction (V4/V5) or the synthetic river + N m. */
  readonly floodSource = signal<FloodSource>('prediction');
  readonly scenario = signal<ScenarioType | 'custom'>('live_trend');
  readonly horizonMin = signal(60);
  /** What-if offset added to every gauge's scenario stage, m. */
  readonly whatIfM = signal(0);
  /** Rainfall scenario: multiplier on the forecast rain. */
  readonly rainScale = signal(1);
  /** Rainfall scenario: what-if storm, catchment-mean mm over `rainHours` from now. */
  readonly rainExtraMm = signal(0);
  readonly rainHours = signal(24);
  /** SCS curve number: wet soil ≈ 85, dry ≈ 60. */
  readonly curveNumber = signal(75);
  /** Animation frame shown instead of the zones (null = the zones of the whole scenario). */
  readonly frameIndex = signal<number | null>(null);
  readonly framePlaying = signal(false);
  /** Custom stage per station_id (m above gauge zero). */
  readonly customStages = signal<Record<string, number>>({});
  /** Live gauges per city (ČHMÚ / PEGELONLINE via the API). */
  readonly gauges = signal<Record<string, GaugesResponse | 'loading' | { error: string }>>({});
  /** Latest prediction per city. */
  readonly predictions = signal<Record<string, PredictionState>>({});
  readonly districtCellM = signal(200);
  readonly limitToView = signal(false);
  /** Current map view, set by the map. */
  readonly viewBounds = signal<Bbox | null>(null);

  readonly runs = signal<Record<string, Run>>({});
  readonly activeKey = signal<string | null>(null);
  readonly playing = signal(false);
  /** Station highlighted from the list or the map. */
  readonly selectedStation = signal<string | null>(null);

  readonly water = signal<Record<string, GeoJSON.FeatureCollection | 'loading' | 'error'>>({});
  /** Site catalogue per city, fetched once (cheap: no solve, no downloads). */
  readonly catalogues = signal<Record<string, SiteCatalogue | 'loading' | { error: string }>>({});
  readonly catalogueState = computed(() => {
    const slug = this.selectedSlug();
    return slug ? this.catalogues()[slug] : undefined;
  });
  readonly catalogue = computed(() => {
    const c = this.catalogueState();
    return c && c !== 'loading' && 'sites' in c ? c : null;
  });
  readonly prepareError = signal<string | null>(null);

  readonly city = computed(() => this.cities().find(c => c.slug === this.selectedSlug()) ?? null);
  readonly status = computed<CityStatus | null>(() => this.city()?.status ?? null);
  readonly ready = computed(() => !!this.status()?.evacuation_ready);

  readonly gaugeState = computed(() => {
    const slug = this.selectedSlug();
    return slug ? this.gauges()[slug] : undefined;
  });
  readonly liveGauges = computed(() => {
    const g = this.gaugeState();
    return g && g !== 'loading' && 'gauges' in g ? g.gauges : [];
  });
  readonly predictionState = computed(() => {
    const slug = this.selectedSlug();
    return slug ? (this.predictions()[slug] ?? null) : null;
  });
  /** The prediction shown in the flood projection view (gauge source only). */
  readonly prediction = computed(() =>
    this.mode() === 'respond' && this.floodSource() === 'prediction' ? (this.predictionState()?.result ?? null) : null,
  );

  readonly timeline = computed(() => {
    const t = this.prediction()?.timeline;
    return t && t.frames.length > 1 ? t : null;
  });
  readonly frame = computed(() => {
    const t = this.timeline();
    const k = this.frameIndex();
    return t && k != null ? (t.frames[k] ?? null) : null;
  });
  /** The gauge the timeline readouts follow: the usable one with the largest catchment, else the first usable. */
  readonly mainGauge = computed(() => {
    const used = (this.prediction()?.gauges ?? []).filter(g => g.usable);
    return [...used].sort((a, b) => (b.rain?.catchment_km2 ?? 0) - (a.rain?.catchment_km2 ?? 0) || (b.series?.length ?? 0) - (a.series?.length ?? 0))[0] ?? null;
  });

  readonly params = computed<RunParams | null>(() => {
    const c = this.city();
    if (!c) return null;
    const aoi = this.limitToView() ? clampBbox(this.viewBounds(), c.bbox) : null;
    const source = this.floodSource();
    const pred = source === 'prediction' ? this.prediction() : null;
    return {
      city: c.slug,
      mode: 'respond',
      modules: this.modules(),
      maxStations: this.maxStations(),
      riseM: source === 'rise' ? this.riseM() : null,
      source,
      prediction: pred ? runPrediction(pred) : null,
      districtCellM: this.districtCellM(),
      aoi,
    };
  });
  /** The run the current parameters map to, if it exists. */
  readonly currentRun = computed(() => {
    const p = this.params();
    return p ? (this.runs()[runKey(p)] ?? null) : null;
  });
  readonly activeRun = computed(() => {
    const k = this.activeKey();
    return k ? (this.runs()[k] ?? null) : null;
  });
  /** The run shown on the map and in the panels (only in the respond view). */
  readonly result = computed(() => (this.mode() === 'respond' ? (this.activeRun()?.result ?? null) : null));
  readonly cityRuns = computed(() =>
    Object.values(this.runs())
      .filter(r => r.params.city === this.selectedSlug())
      .sort((a, b) => b.createdAt - a.createdAt),
  );
  readonly runningCount = computed(
    () => Object.values(this.runs()).filter(r => r.state === 'running' || r.state === 'submitting').length,
  );
  /** Finished runs of the current scenario at each rise, for the flood projection bar. */
  readonly series = computed(() => {
    const p = this.params();
    if (!p || p.mode !== 'respond' || p.source === 'prediction') return [];
    const sk = seriesKey(p);
    return Object.values(this.runs())
      .filter(r => r.params.mode === 'respond' && r.params.source !== 'prediction' && seriesKey(r.params) === sk)
      .sort((a, b) => (a.params.riseM ?? 0) - (b.params.riseM ?? 0));
  });

  private cityTimer: ReturnType<typeof setTimeout> | null = null;
  private polling = new Set<string>();
  private destroyed = false;

  constructor() {
    this.restore();
    inject(DestroyRef).onDestroy(() => {
      this.destroyed = true;
      this.stopCityPoll();
      this.playing.set(false);
    });
    document.addEventListener('visibilitychange', () => {
      if (!document.hidden && this.anyPreparing() && !this.cityTimer) this.scheduleCityPoll(0);
    });
    void this.loadCities();
    // The sites view needs the catalogue; only for prepared cities (else the server would start preparing).
    effect(() => {
      if (this.mode() === 'sites' && this.ready()) untracked(() => void this.loadCatalogue());
    });
    // Gauges are fetched once per city when the prediction source is shown (no CDSE involved).
    effect(() => {
      if (this.mode() === 'respond' && this.floodSource() === 'prediction' && this.selectedSlug())
        untracked(() => void this.loadGauges());
    });
  }

  // ---------------- flood prediction ----------------

  async loadGauges(force = false): Promise<void> {
    const slug = this.selectedSlug();
    if (!slug) return;
    const cur = this.gauges()[slug];
    if (cur && !force && (cur === 'loading' || 'gauges' in cur)) return;
    this.gauges.update(m => ({ ...m, [slug]: 'loading' }));
    try {
      const g = await firstValueFrom(this.api.gauges(slug));
      this.gauges.update(m => ({ ...m, [slug]: g }));
      // Custom stages start from the latest readings.
      this.customStages.update(cs => {
        const out = { ...cs };
        for (const x of g.gauges) if (out[x.station_id] == null && x.latest_stage_m != null) out[x.station_id] = x.latest_stage_m;
        return out;
      });
    } catch (e) {
      this.gauges.update(m => ({ ...m, [slug]: { error: errorText(e) } }));
    }
  }

  setCustomStage(id: string, v: number): void {
    this.customStages.update(cs => ({ ...cs, [id]: v }));
  }

  /** The prediction request the controls describe. */
  predictionRequest(): PredictionRequest {
    const sc = this.scenario();
    const req: PredictionRequest = {
      scenario: {
        type: sc === 'custom' ? 'prescribed_stage' : sc,
        horizon_min: this.horizonMin(),
        what_if_rise_m: this.whatIfM(),
      },
      animate: true,
    };
    if (sc === 'rainfall') {
      req.scenario!.rainfall = {
        scale: this.rainScale(),
        extra_mm: this.rainExtraMm(),
        extra_hours: this.rainHours(),
        curve_number: this.curveNumber(),
      };
    }
    if (sc === 'custom') {
      const ids = new Set(this.liveGauges().map(g => g.station_id));
      req.stages = Object.fromEntries(Object.entries(this.customStages()).filter(([id]) => ids.has(id)));
    }
    return req;
  }

  /** Explicit action: runs V4/V5 on the server (a few seconds, no CDSE). */
  async predict(): Promise<void> {
    const c = this.city();
    if (!c?.status?.evacuation_ready) return;
    const slug = c.slug;
    this.stopFrames();
    this.predictions.update(m => ({ ...m, [slug]: { ...m[slug], state: 'loading', error: undefined } }));
    try {
      const result = await firstValueFrom(this.api.predict(slug, this.predictionRequest()));
      this.frameIndex.set(null);
      this.predictions.update(m => ({ ...m, [slug]: { state: 'done', result } }));
      // A time-varying scenario plays its animation once.
      if (this.timeline()) void this.playFrames();
      // Show the evacuation run for this map if one exists, else the prediction alone.
      const p = this.params();
      this.activeKey.set(p && this.runs()[runKey(p)] ? runKey(p) : null);
    } catch (e) {
      this.predictions.update(m => ({ ...m, [slug]: { ...m[slug], state: 'failed', error: errorText(e) } }));
    }
  }

  // ---------------- prediction animation ----------------

  private preloaded = new Set<string>();

  /** Loads every frame image once (they are swapped in place while playing). */
  private preloadFrames(): Promise<void> {
    const t = this.timeline();
    if (!t) return Promise.resolve();
    return Promise.all(
      t.frames
        .filter(f => !this.preloaded.has(f.url))
        .map(
          f =>
            new Promise<void>(done => {
              const img = new Image();
              img.onload = img.onerror = () => done();
              img.src = this.api.imageUrl(f.url);
              this.preloaded.add(f.url);
            }),
        ),
    ).then(() => undefined);
  }

  /** Steps through the frames; from the start when at the end or on the zones view. */
  async playFrames(stepMs = 650): Promise<void> {
    const t = this.timeline();
    if (!t || this.framePlaying()) return;
    this.framePlaying.set(true);
    await this.preloadFrames();
    let k = this.frameIndex();
    if (k == null || k >= t.frames.length - 1) k = -1;
    while (this.framePlaying() && this.timeline() === t && ++k < t.frames.length) {
      this.frameIndex.set(k);
      await sleep(stepMs);
    }
    this.framePlaying.set(false);
  }

  stopFrames(): void {
    this.framePlaying.set(false);
  }

  /** Shows frame k (null = the scenario's zones); stops playback. */
  showFrame(k: number | null): void {
    this.stopFrames();
    void this.preloadFrames();
    this.frameIndex.set(k);
  }

  // ---------------- cities ----------------

  async loadCities(): Promise<void> {
    this.citiesLoading.set(true);
    try {
      const r = await firstValueFrom(this.api.cities());
      this.cities.set(r.cities);
      this.citiesError.set(null);
      if (!this.selectedSlug() || !r.cities.some(c => c.slug === this.selectedSlug())) {
        this.selectCity(r.default);
      }
    } catch (e) {
      this.citiesError.set(errorText(e));
    } finally {
      this.citiesLoading.set(false);
    }
    if (this.anyPreparing()) this.scheduleCityPoll(CITY_POLL_MS);
    else this.stopCityPoll();
  }

  private anyPreparing(): boolean {
    return this.cities().some(c => c.status?.preparing);
  }

  private scheduleCityPoll(ms: number): void {
    this.stopCityPoll();
    if (this.destroyed) return;
    this.cityTimer = setTimeout(() => {
      this.cityTimer = null;
      if (document.hidden) return; // resumed by visibilitychange
      void this.loadCities();
    }, ms);
  }

  private stopCityPoll(): void {
    if (this.cityTimer) clearTimeout(this.cityTimer);
    this.cityTimer = null;
  }

  private setStatus(s: CityStatus): void {
    this.cities.update(list => list.map(c => (c.slug === s.city ? { ...c, status: s } : c)));
  }

  selectCity(slug: string): void {
    if (slug === this.selectedSlug()) return;
    this.selectedSlug.set(slug);
    this.playing.set(false);
    this.stopFrames();
    this.frameIndex.set(null);
    this.prepareError.set(null);
    this.selectedStation.set(null);
    const latest = this.cityRuns().find(r => r.state === 'done') ?? this.cityRuns()[0];
    this.activeKey.set(latest?.key ?? null);
    this.persist();
  }

  /** Explicit user action: downloads Copernicus + OSM inputs for the city on the server. */
  async prepare(): Promise<void> {
    const slug = this.selectedSlug();
    if (!slug) return;
    this.prepareError.set(null);
    try {
      this.setStatus(await firstValueFrom(this.api.prepare(slug)));
      this.scheduleCityPoll(CITY_POLL_MS);
    } catch (e) {
      this.prepareError.set(errorText(e));
    }
  }

  // ---------------- runs ----------------

  /** Shows the run for the current parameters, computing it only if it does not exist yet. */
  async compute(): Promise<void> {
    const p = this.params();
    if (!p) return;
    const key = runKey(p);
    const existing = this.runs()[key];
    this.activeKey.set(key);
    if (existing && existing.state !== 'failed') {
      if (existing.state === 'stored') await this.fetchStored(existing);
      return;
    }
    await this.submit(key, p);
  }

  /** Re-runs a failed or finished run (e.g. after the server restarted). */
  async recompute(key: string): Promise<void> {
    const r = this.runs()[key];
    if (!r || r.state === 'running' || r.state === 'submitting') return;
    this.activeKey.set(key);
    await this.submit(key, r.params);
  }

  async show(key: string): Promise<void> {
    const r = this.runs()[key];
    if (!r) return;
    this.activeKey.set(key);
    this.applyParams(r.params);
    if (r.state === 'stored') await this.fetchStored(r);
  }

  removeRun(key: string): void {
    this.runs.update(m => {
      const { [key]: _, ...rest } = m;
      return rest;
    });
    if (this.activeKey() === key) this.activeKey.set(null);
    this.persist();
  }

  private applyParams(p: RunParams): void {
    this.mode.set('respond');
    this.floodSource.set(p.source ?? 'rise');
    this.modules.set(p.modules);
    this.maxStations.set(p.maxStations ?? null);
    if (p.riseM != null) this.riseM.set(p.riseM);
    this.districtCellM.set(p.districtCellM);
    if (!p.aoi) this.limitToView.set(false);
  }

  private patch(key: string, change: Partial<Run>): void {
    this.runs.update(m => (m[key] ? { ...m, [key]: { ...m[key], ...change } } : m));
  }

  private async submit(key: string, p: RunParams): Promise<void> {
    this.runs.update(m => this.trim({ ...m, [key]: { key, params: p, state: 'submitting', createdAt: Date.now() } }));
    const body: EvacRequest = {
      config: { mode: p.mode, modules_available: p.modules, district_cell_m: p.districtCellM },
    };
    if (p.maxStations != null) body.config.max_new_stations = p.maxStations;
    if (p.mode === 'respond') {
      if (p.source === 'prediction') {
        if (!p.prediction) return this.fail(key, new Error('Predict the flood first'));
        body.flood = { prediction: p.prediction.request };
      } else body.flood = { synthetic_rise_m: p.riseM ?? 0 };
    }
    if (p.aoi) body.aoi = p.aoi;
    try {
      const res = await firstValueFrom(this.api.submitEvacuation(p.city, body));
      this.accept(key, res.body!);
    } catch (e) {
      this.fail(key, e);
    }
  }

  private async fetchStored(r: Run): Promise<void> {
    if (!r.jobId) return;
    this.patch(r.key, { state: 'running', error: undefined });
    try {
      const res = await firstValueFrom(this.api.evacuationJob(r.jobId));
      this.accept(r.key, res.body!);
    } catch (e) {
      this.fail(r.key, e);
    }
  }

  private accept(key: string, body: JobRunning | EvacResult): void {
    if ((body as JobRunning).status === 'running') {
      const job = body as JobRunning;
      this.patch(key, { state: 'running', jobId: job.id, elapsedS: job.elapsed_s });
      this.persist();
      void this.pollJob(key, job.id);
    } else {
      const result = body as EvacResult;
      this.patch(key, { state: 'done', jobId: result.id, result, error: undefined });
      this.persist();
    }
  }

  private fail(key: string, e: unknown): void {
    if (e instanceof HttpErrorResponse && e.status === 503 && (e.error as NotReady)?.status === 'preparing') {
      // The server started preparing on its own; follow its progress.
      this.setStatus((e.error as NotReady).progress);
      this.scheduleCityPoll(CITY_POLL_MS);
    }
    const lost = e instanceof HttpErrorResponse && e.status === 404;
    this.patch(key, {
      state: 'failed',
      error: lost ? 'The server no longer has this run (it keeps the last 50, in memory). Run it again.' : errorText(e),
    });
    this.persist();
  }

  private async pollJob(key: string, id: string): Promise<void> {
    if (this.polling.has(id)) return;
    this.polling.add(id);
    try {
      for (let i = 0; !this.destroyed; i++) {
        await sleep(document.hidden ? HIDDEN_POLL_MS : JOB_POLL_MS[Math.min(i, JOB_POLL_MS.length - 1)]);
        const run = this.runs()[key];
        if (!run || run.jobId !== id || run.state !== 'running') return; // removed or re-submitted
        try {
          const res = await firstValueFrom(this.api.evacuationJob(id));
          if (res.status === 202) {
            this.patch(key, { elapsedS: (res.body as JobRunning).elapsed_s });
            continue;
          }
          this.accept(key, res.body!);
        } catch (e) {
          this.fail(key, e);
        }
        return;
      }
    } finally {
      this.polling.delete(id);
    }
  }

  /** Keeps the newest MAX_RUNS runs; results are large (inline GeoJSON). */
  private trim(m: Record<string, Run>): Record<string, Run> {
    const list = Object.values(m).sort((a, b) => b.createdAt - a.createdAt);
    if (list.length <= MAX_RUNS) return m;
    const active = this.activeKey();
    return Object.fromEntries(
      list.filter((r, i) => i < MAX_RUNS || r.key === active || r.state === 'running').map(r => [r.key, r]),
    );
  }

  // ---------------- flood projection playback ----------------

  /** Steps through the computed rises of the current scenario; never starts new runs. */
  async play(stepMs = 900): Promise<void> {
    const steps = this.series().filter(r => r.state === 'done' || r.state === 'stored');
    if (steps.length < 2) return;
    this.playing.set(true);
    let i = Math.max(0, steps.findIndex(r => r.key === this.activeKey()));
    if (i >= steps.length - 1) i = -1;
    while (this.playing() && ++i < steps.length) {
      await this.show(steps[i].key);
      await sleep(stepMs);
    }
    this.playing.set(false);
  }

  stop(): void {
    this.playing.set(false);
  }

  // ---------------- static layers ----------------

  /** Water polygons, once per city. Never triggers a download: requires `layers.water`. */
  async loadCatalogue(force = false): Promise<void> {
    const c = this.city();
    if (!c?.status?.evacuation_ready) return;
    const cur = this.catalogues()[c.slug];
    if (cur && !force && (cur === 'loading' || 'sites' in cur)) return;
    this.catalogues.update(m => ({ ...m, [c.slug]: 'loading' }));
    try {
      const cat = await firstValueFrom(this.api.sites(c.slug));
      this.catalogues.update(m => ({ ...m, [c.slug]: cat }));
    } catch (e) {
      this.catalogues.update(m => ({ ...m, [c.slug]: { error: errorText(e) } }));
    }
  }

  async loadWater(): Promise<void> {
    const c = this.city();
    if (!c?.status?.layers.water || this.water()[c.slug]) return;
    this.water.update(w => ({ ...w, [c.slug]: 'loading' }));
    try {
      const fc = await firstValueFrom(this.api.water(c.slug));
      this.water.update(w => ({ ...w, [c.slug]: fc }));
    } catch {
      this.water.update(w => ({ ...w, [c.slug]: 'error' }));
    }
  }

  // ---------------- persistence (per-viewer convenience only) ----------------

  private persist(): void {
    try {
      const runs = Object.values(this.runs())
        .filter(r => r.jobId && (r.state === 'done' || r.state === 'running' || r.state === 'stored'))
        .map(r => ({ key: r.key, params: r.params, jobId: r.jobId, createdAt: r.createdAt }));
      localStorage.setItem(
        STORE_KEY,
        JSON.stringify({
          city: this.selectedSlug(),
          params: {
            mode: this.mode(),
            modules: this.modules(),
            maxStations: this.maxStations(),
            riseM: this.riseM(),
            cell: this.districtCellM(),
            source: this.floodSource(),
            scenario: this.scenario(),
            horizon: this.horizonMin(),
            rain: { scale: this.rainScale(), extraMm: this.rainExtraMm(), hours: this.rainHours(), cn: this.curveNumber() },
          },
          runs,
        }),
      );
    } catch {
      /* storage unavailable: nothing to keep */
    }
  }

  private restore(): void {
    try {
      const raw = localStorage.getItem(STORE_KEY);
      if (!raw) return;
      const s = JSON.parse(raw);
      if (s.params) {
        this.mode.set(s.params.mode === 'respond' ? 'respond' : 'sites');
        this.modules.set(+s.params.modules || 50);
        this.maxStations.set(s.params.maxStations > 0 ? +s.params.maxStations : null);
        this.riseM.set(+s.params.riseM || 3);
        this.districtCellM.set(+s.params.cell || 200);
        if (s.params.source === 'rise' || s.params.source === 'prediction') this.floodSource.set(s.params.source);
        if (SCENARIOS.some(x => x.type === s.params.scenario)) this.scenario.set(s.params.scenario);
        if (+s.params.horizon > 0) this.horizonMin.set(+s.params.horizon);
        const rain = s.params.rain;
        if (rain) {
          if (+rain.scale >= 0) this.rainScale.set(+rain.scale);
          if (+rain.extraMm >= 0) this.rainExtraMm.set(+rain.extraMm);
          if (+rain.hours >= 1) this.rainHours.set(+rain.hours);
          if (+rain.cn >= 30 && +rain.cn <= 98) this.curveNumber.set(+rain.cn);
        }
      }
      const runs: Record<string, Run> = {};
      // Plan runs are gone from the dashboard (the sites view replaced them).
      for (const r of s.runs ?? []) if (r.params?.mode === 'respond') runs[r.key] = { ...r, state: 'stored' };
      this.runs.set(runs);
      if (s.city) {
        this.selectedSlug.set(s.city);
        const latest = Object.values(runs)
          .filter(r => r.params.city === s.city)
          .sort((a, b) => b.createdAt - a.createdAt)[0];
        if (latest) {
          this.activeKey.set(latest.key);
          void this.fetchStored(latest);
        }
      }
    } catch {
      /* corrupt or unavailable storage: start fresh */
    }
  }

  /** Saves the parameter inputs; called by the controls. */
  saveParams(): void {
    this.persist();
  }
}

function fmtStage(v: number | null): string {
  return v == null ? '?' : v.toFixed(2);
}

/** Run identity of a prediction: the prescribed stages of its replay request. */
function runPrediction(p: PredictionResult): RunPrediction {
  const used = p.gauges.filter(g => g.usable);
  const sig = hash(used.map(g => `${g.station_id}=${fmtStage(g.stage_m)}`).join(';'));
  const main = used[0];
  const label = main ? `${main.name ?? main.station_id} ${fmtStage(main.stage_m)} m${used.length > 1 ? ` +${used.length - 1}` : ''}` : 'no gauge';
  return { sig, label, request: p.replay_request };
}

function clampBbox(view: Bbox | null, city: Bbox): Bbox | null {
  if (!view) return null;
  const b: Bbox = [
    Math.max(view[0], city[0]),
    Math.max(view[1], city[1]),
    Math.min(view[2], city[2]),
    Math.min(view[3], city[3]),
  ];
  return b[0] < b[2] && b[1] < b[3] ? b : null;
}

export function errorText(e: unknown): string {
  if (e instanceof HttpErrorResponse) {
    if (e.status === 0) return 'central-api is not reachable (is it running on :8080?)';
    const msg = typeof e.error === 'object' && e.error ? (e.error.error ?? JSON.stringify(e.error)) : e.message;
    return `HTTP ${e.status}: ${msg}`;
  }
  return e instanceof Error ? e.message : String(e);
}
