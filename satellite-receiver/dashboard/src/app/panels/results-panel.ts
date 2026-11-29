import { DecimalPipe } from '@angular/common';
import { Component, computed, inject, signal } from '@angular/core';

import { Station } from '../api/types';
import { DashboardStore } from '../state/dashboard.store';
import { fmtInt, fmtMin, fmtPct, utilColor } from '../shared/format';

const LIST_STEP = 50;

/** Right column: run summary and the evacuation stations. */
@Component({
  selector: 'app-results-panel',
  imports: [DecimalPipe],
  templateUrl: './results-panel.html',
})
export class ResultsPanel {
  protected store = inject(DashboardStore);
  protected fmtInt = fmtInt;
  protected fmtPct = fmtPct;
  protected fmtMin = fmtMin;
  protected utilColor = utilColor;
  protected limit = signal(LIST_STEP);

  protected stations = computed(() =>
    [...(this.store.result()?.stations ?? [])].sort((a, b) => b.assigned - a.assigned),
  );
  protected shown = computed(() => this.stations().slice(0, this.limit()));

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
