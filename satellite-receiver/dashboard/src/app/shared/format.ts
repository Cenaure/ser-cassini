export const fmtInt = (n: number | null | undefined) => (n == null ? '—' : Math.round(n).toLocaleString('en-US'));
export const fmtPct = (r: number | null | undefined) => (r == null ? '—' : Math.round(r * 1000) / 10 + '%');
export const fmtMin = (s: number | null | undefined) => (s == null ? '—' : (s / 60).toFixed(1) + ' min');

/** Station fill by utilisation: spare capacity green, nearly full yellow, full red. */
export function utilColor(u: number | null): string {
  if (u == null) return '#6b7178';
  if (u < 0.7) return '#3ccf91';
  if (u < 0.95) return '#d8b43a';
  return '#ff4438';
}
