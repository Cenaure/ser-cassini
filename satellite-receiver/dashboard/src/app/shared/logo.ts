import { Component, input } from '@angular/core';

let nextId = 0;

/**
 * S.E.R. mark: the letters (`public/ser-letters.png`, white on transparent, cut from the
 * logo artwork) over the dashed V, drawn as SVG so the dashes stay crisp at any size.
 * Coordinates are the original 1254 px artwork's. `animated`: the dashes flow into the V
 * and a light sweeps across the letters (loading overlay).
 */
@Component({
  selector: 'app-logo',
  template: `
    <svg viewBox="262 342 728 580" [class.lg]="size() === 'lg'" role="img" aria-label="S.E.R.">
      <defs>
        <mask [attr.id]="id + 'm'" maskUnits="userSpaceOnUse" x="262" y="342" width="728" height="580">
          <image href="ser-letters.png" x="321" y="528" width="644" height="203" />
        </mask>
        <linearGradient [attr.id]="id + 'g'" gradientUnits="userSpaceOnUse" x1="321" y1="0" x2="965" y2="0">
          <stop offset="0" style="stop-color: var(--logo-ink)" />
          @if (animated()) {
            <stop offset="0.42" style="stop-color: var(--logo-ink)" />
            <stop offset="0.5" stop-color="#fff" />
            <stop offset="0.58" style="stop-color: var(--logo-ink)" />
            <animateTransform attributeName="gradientTransform" type="translate" from="-700 0" to="700 0"
                              dur="2.8s" repeatCount="indefinite" />
          }
          <stop offset="1" style="stop-color: var(--logo-ink)" />
        </linearGradient>
      </defs>
      <path class="v" [class.flow]="animated()" d="M272 352 L625 912 L980 352" />
      <rect x="262" y="342" width="728" height="580" [attr.fill]="'url(#' + id + 'g)'" [attr.mask]="'url(#' + id + 'm)'" />
    </svg>
  `,
  styles: `
    :host { display: inline-block; line-height: 0; --logo-ink: var(--ink); --logo-v: var(--muted); }
    svg { width: 100%; height: auto; overflow: visible; }
    .v { fill: none; stroke: var(--logo-v); stroke-width: 9; stroke-dasharray: 30 22; stroke-linejoin: miter; }
    .lg .v { stroke-width: 4.5; stroke-dasharray: 16 11; }
    .v.flow { animation: flow 1.1s linear infinite; }
    @keyframes flow { to { stroke-dashoffset: -27; } }
  `,
})
export class Logo {
  readonly size = input<'sm' | 'lg'>('sm');
  readonly animated = input(false);
  protected id = `ser-logo-${nextId++}-`;
}
