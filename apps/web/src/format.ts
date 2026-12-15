/** Compare the same units at a shared precision. Keep distinct observations
 * visible even at a scale boundary or on a very narrow median interval.
 * Mirrors darcbench_report::measurement::format_row.
 */
export function formatMeasurements(...values: number[]): string[] {
  const magnitudes = values.filter(Number.isFinite).map(Math.abs);
  const nonzero = magnitudes.filter((v) => v > 0);
  const smallest = nonzero.length ? Math.min(...nonzero) : 0;
  const scientific = (smallest > 0 && smallest < 0.001) || magnitudes.some((v) => v >= 1e7);
  let digits = 6;
  if (scientific) digits = 3;
  else if (smallest >= 100_000) digits = 0;
  else if (smallest >= 1000) digits = 1;
  else if (smallest >= 10) digits = 2;
  else if (smallest >= 1) digits = 3;
  else if (smallest >= 0.1 || smallest === 0) digits = 4;
  else if (smallest >= 0.01) digits = 5;

  const distinct = new Set(values.filter(Number.isFinite)).size;
  for (;;) {
    const text = values.map((value) => {
      if (!Number.isFinite(value)) return '—';
      return scientific ? value.toExponential(digits) : value.toFixed(digits);
    });
    if (digits >= 19 || new Set(text.filter((s) => s !== '—')).size === distinct) return text;
    digits++;
  }
}
