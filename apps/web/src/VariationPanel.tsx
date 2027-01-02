import { useState } from 'react';
import { DiagnosticTable } from './DiagnosticTable';
import { SamplesDialog } from './SamplesDialog';
import type { SavedReview } from './review';
import type { MetricRow } from './useRunStream';
import type { Peak, Variation } from './variation';

function pct(cv: number | null) {
  if (cv === null) return 'Unavailable';
  return cv > 0 && cv < 0.0001 ? '<0.01%' : (cv * 100).toFixed(2) + '%';
}

export function VariationPanel({ review, variation }: { review: SavedReview; variation: Variation }) {
  const [selected, inspect] = useState<MetricRow | null>(null);
  const rows = variation.categories.map(r => ({ ...r, key: r.category }));
  function open(peak: Peak) {
    const [id, key] = peak.key.split('/');
    const result = review.results.find(r => r.module.id === id && r.cycle === peak.cycle);
    const metric = result?.metrics.find(m => m.key === key);
    if (result && metric) inspect({ ...metric, module: result.module.id, cycle: peak.cycle });
  }
  function link(peak: Peak | null) {
    if (!peak) return '—';
    return (
      <>
        <button type="button" className="sample-trigger" aria-haspopup="dialog"
          aria-label={`Inspect peak CV for ${peak.key} cycle ${peak.cycle}`} onClick={() => open(peak)}>
          <code>{peak.key}</code>
        </button>
        {peak.degraded && <span className="sample-flag">Degraded module</span>}
        {peak.summary_only && <span className="muted"> Summary only</span>}
      </>
    );
  }
  return (
    <section className="panel variation" aria-labelledby="variation-heading">
      <h2 id="variation-heading">Variation by category</h2>
      <p>
        Cycle {variation.scored_cycle} · Overall median CV {pct(variation.median_cv)}
      </p>
      <p className="muted">
        Each coefficient of variation (CV) describes one series of repetitions.
        Stability uses each eligible CV in the selected cycle once.
        Peak CV includes all cycles, even partial ones. Select its metric to inspect the series.
      </p>
      <DiagnosticTable title="Variation within recorded series" heading="Category"
        rows={rows} label={r => r.category[0]!.toUpperCase() + r.category.slice(1)}
        columns={[
          ['Used for stability', r => !r.included_in_stability ? 'Excluded' : r.with_cv ? 'Yes' : 'No observations'],
          ['CVs / present', r => r.with_cv + '/' + r.present],
          ['Median CV', r => pct(r.median_cv)],
          ['Peak CV', r => pct(r.peak?.cv ?? null)],
          ['Cycle at peak', r => r.peak?.cycle ?? '—'],
          ['Metric at peak', r => link(r.peak)],
        ]} />
      {selected && <SamplesDialog review={review} row={selected} dismiss={() => inspect(null)} />}
    </section>
  );
}
