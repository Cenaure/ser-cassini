import { DecimalPipe } from '@angular/common';
import { Component, computed, inject } from '@angular/core';

import { DashboardStore, RISE_MAX, RISE_MIN, RISE_STEP } from '../state/dashboard.store';

/**
 * Flood projection bar under the map: picks the river rise for `respond` runs and
 * replays the rises computed so far. Moving the slider never sends a request by itself;
 * a cached rise is shown at once (a rise saved in an earlier session costs one GET).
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

  protected toggle(): void {
    if (this.store.playing()) this.store.stop();
    else void this.store.play();
  }
}
