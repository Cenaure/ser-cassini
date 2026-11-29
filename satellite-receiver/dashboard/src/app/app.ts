import { Component, ElementRef, HostListener, computed, inject, signal } from '@angular/core';

import { ApiService } from './api/api.service';
import { FloodMap } from './map/flood-map';
import { CityPanel } from './panels/city-panel';
import { FloodBar } from './panels/flood-bar';
import { ResultsPanel } from './panels/results-panel';
import { Logo } from './shared/logo';
import { DashboardStore } from './state/dashboard.store';

export type PanelId = 'city' | 'params' | 'runs' | 'results';

/** Hover grace before a panel closes, so the pointer can cross the gap rail → panel. */
const CLOSE_DELAY_MS = 260;

/**
 * Full-screen map with floating panels. A panel opens while its rail button or the panel
 * itself is hovered; a click pins it open (click again or Esc to release).
 */
@Component({
  selector: 'app-root',
  imports: [CityPanel, FloodMap, FloodBar, Logo, ResultsPanel],
  templateUrl: './app.html',
})
export class App {
  protected store = inject(DashboardStore);
  protected api = inject(ApiService);
  private host = inject<ElementRef<HTMLElement>>(ElementRef);

  protected open = signal<PanelId | null>(null);
  protected pinned = signal(false);
  private closeTimer?: ReturnType<typeof setTimeout>;

  protected leftTabs: { id: PanelId; icon: string; label: string }[] = [
    { id: 'city', icon: 'ph-map-trifold', label: 'City & data' },
    { id: 'params', icon: 'ph-sliders-horizontal', label: 'Scenario' },
    { id: 'runs', icon: 'ph-clock-counter-clockwise', label: 'Runs' },
  ];

  protected provenance = computed(() => {
    const p = this.store.result()?.provenance;
    if (!p) return null;
    return { population: p.population, flood: p.flood_map, grid: p.grid_m };
  });
  protected readiness = computed(() => {
    const s = this.store.status();
    if (!s) return { cls: '', text: 'No city' };
    if (s.evacuation_ready) return { cls: 'ok', text: 'Ready' };
    if (s.preparing) return { cls: 'busy', text: 'Preparing' };
    return { cls: '', text: 'Not prepared' };
  });
  protected resultsTitle = computed(() =>
    this.store.mode() === 'sites' ? 'Evacuation sites' : this.store.result() ? 'Evacuation plan' : 'Flood projection',
  );

  protected enter(id: PanelId): void {
    clearTimeout(this.closeTimer);
    if (this.pinned() && this.open() !== id) return;
    this.open.set(id);
  }

  protected leave(): void {
    if (this.pinned()) return;
    clearTimeout(this.closeTimer);
    this.closeTimer = setTimeout(() => {
      // A native <select> popup sits outside the panel: keep it open while one is focused
      const a = document.activeElement;
      if (a instanceof HTMLSelectElement && this.host.nativeElement.querySelector('.fp.open')?.contains(a)) return;
      if (this.host.nativeElement.querySelector('.fp.open:hover, .rail-btn:hover')) return;
      this.open.set(null);
    }, CLOSE_DELAY_MS);
  }

  protected toggle(id: PanelId): void {
    clearTimeout(this.closeTimer);
    if (this.pinned() && this.open() === id) {
      this.pinned.set(false);
      this.open.set(null);
    } else {
      this.open.set(id);
      this.pinned.set(true);
    }
  }

  protected close(): void {
    this.pinned.set(false);
    this.open.set(null);
  }

  @HostListener('document:keydown.escape')
  protected onEscape(): void {
    this.close();
  }
}
