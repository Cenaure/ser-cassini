import { HttpClient, HttpResponse } from '@angular/common/http';
import { Injectable, InjectionToken, inject, signal } from '@angular/core';
import { Observable, defer } from 'rxjs';

import {
  CitiesResponse,
  CityStatus,
  EvacRequest,
  EvacResult,
  GaugesResponse,
  JobRunning,
  PredictionRequest,
  PredictionResult,
  SiteCatalogue,
} from './types';

/** Origin of central-api; '' = same origin (the dev server proxies /api to :8080). */
export const API_BASE = new InjectionToken<string>('API_BASE', { factory: () => '' });

/**
 * Thin wrapper over central-api. Only `prepare()` can make the server download
 * Copernicus (CDSE) data; everything else reads the server's cache or runs the
 * detector locally on the server. Callers decide when to call; nothing here polls.
 */
@Injectable({ providedIn: 'root' })
export class ApiService {
  private http = inject(HttpClient);
  readonly base = inject(API_BASE);

  /** Requests sent this session, shown in the footer so quota use stays visible. */
  readonly requestCount = signal(0);

  url(path: string): string {
    return path.startsWith('http') ? path : this.base + path;
  }

  private count<T>(o: Observable<T>): Observable<T> {
    return defer(() => {
      this.requestCount.update(n => n + 1);
      return o;
    });
  }

  cities(): Observable<CitiesResponse> {
    return this.count(this.http.get<CitiesResponse>(this.url('/api/cities')));
  }

  /** Starts downloading every detector input for a city (DEM + Sentinel-1 from CDSE, OSM). */
  prepare(city: string): Observable<CityStatus> {
    return this.count(this.http.post<CityStatus>(this.url('/api/prepare'), null, { params: { city } }));
  }

  /** Submits a run without waiting: 202 {id} while it solves, 200 when it is already done. */
  submitEvacuation(city: string, body: EvacRequest): Observable<HttpResponse<JobRunning | EvacResult>> {
    return this.count(
      this.http.post<JobRunning | EvacResult>(this.url('/api/evacuation'), body, { params: { city }, observe: 'response' }),
    );
  }

  evacuationJob(id: string): Observable<HttpResponse<JobRunning | EvacResult>> {
    return this.count(
      this.http.get<JobRunning | EvacResult>(this.url(`/api/evacuation/${id}`), { observe: 'response' }),
    );
  }

  /** Usable evacuation sites of a prepared city (no solve; call only when `evacuation_ready`). */
  sites(city: string): Observable<SiteCatalogue> {
    return this.count(this.http.get<SiteCatalogue>(this.url('/api/evacuation/sites'), { params: { city } }));
  }

  /** Live river gauges in and around the city (ČHMÚ / PEGELONLINE through the API; no CDSE). */
  gauges(city: string): Observable<GaugesResponse> {
    return this.count(this.http.get<GaugesResponse>(this.url('/api/prediction/gauges'), { params: { city } }));
  }

  /** Runs the V4/V5 flood prediction on the server (seconds; reads cached terrain, no CDSE). */
  predict(city: string, body: PredictionRequest): Observable<PredictionResult> {
    return this.count(this.http.post<PredictionResult>(this.url('/api/prediction'), body, { params: { city } }));
  }

  /** Water polygons (`source`: osm | sentinel-1); only call when the city's `layers.water` is true (else it downloads). */
  water(city: string): Observable<GeoJSON.FeatureCollection> {
    return this.count(this.http.get<GeoJSON.FeatureCollection>(this.url('/api/layers/water'), { params: { city } }));
  }

  /** DEM contours; only call when `layers.terrain` is true. */
  contours(city: string, interval: number): Observable<GeoJSON.FeatureCollection> {
    return this.count(
      this.http.get<GeoJSON.FeatureCollection>(this.url('/api/layers/contours'), {
        params: { city, interval },
      }),
    );
  }

  /** Image URLs are loaded by Leaflet, not HttpClient; count them when they are added. */
  imageUrl(path: string): string {
    this.requestCount.update(n => n + 1);
    return this.url(path);
  }
}
