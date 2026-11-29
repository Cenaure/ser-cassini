import { Component, computed, inject } from '@angular/core';

import { ApiService } from './api/api.service';
import { FloodMap } from './map/flood-map';
import { CityPanel } from './panels/city-panel';
import { FloodBar } from './panels/flood-bar';
import { ResultsPanel } from './panels/results-panel';
import { DashboardStore } from './state/dashboard.store';

@Component({
  selector: 'app-root',
  imports: [CityPanel, FloodMap, FloodBar, ResultsPanel],
  templateUrl: './app.html',
})
export class App {
  protected store = inject(DashboardStore);
  protected api = inject(ApiService);
  protected provenance = computed(() => {
    const p = this.store.result()?.provenance;
    if (!p) return null;
    return { population: p.population, flood: p.flood_map, grid: p.grid_m };
  });
}
