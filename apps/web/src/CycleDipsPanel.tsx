import { useState } from 'react';
import type { CycleDips, DipSeries } from './cycleDips';
import { DiagnosticTable } from './DiagnosticTable';
import type { SavedReview } from './review';
import { SamplesDialog } from './SamplesDialog';
import type { MetricRow } from './useRunStream';

function low(ratio: number) {
  if (ratio < 0.0001) return '<0.01%';
  return ratio * 100 >= 94.995 ? '<95.00%' : (ratio * 100).toFixed(2) + '%';
}

function streak({ longest }: DipSeries) {
  if (!longest) return '—';
  const { first, last } = longest;
  return first === last ? '1 at cycle ' + first : (1 + last - first) + ' at cycles ' + first + '–' + last;
}

export function CycleDipsPanel({ review, dips }: { review: SavedReview; dips: CycleDips }) {
  const [selected, inspect] = useState<MetricRow | null>(null);
  const rows = dips.rows.filter(row => row.below > 0);
  function open(row: DipSeries) {
    const [module, key] = row.key.split('/');
    const result = review.results.find(r => r.module.id === module && r.cycle === row.worst_cycle);
    const metric = result?.metrics.find(m => m.key === key);
    if (result && metric) inspect({ ...metric, module: result.module.id, cycle: row.worst_cycle });
  }
  return (
    <section className="panel" aria-labelledby="cycle-dips-heading">
      <h2 id="cycle-dips-heading">Performance dips by cycle</h2>
      <p>{rows.length} of {dips.rows.length} checked series fell below 95% of their opening level at least once.</p>
      <p className="muted">
        The baseline is the median of the first {dips.opening_cycles} complete cycles.
        Each of the {dips.later_cycles} later complete cycles is checked separately when a value is available.
        Missing cycles and absent values end a streak. The score stays unchanged.
      </p>
      {rows.length > 0 && <>
        <p className="muted">
          Each count refers to cycles. Compare the median with how often any or all measured repetitions
          fell below the same threshold. Warm-ups are excluded. Lower-is-better ratios are inverted.
          Select the lowest cycle to inspect its repetitions.
        </p>
        <DiagnosticTable title="Later cycles below the opening level" heading="Metric"
          rows={rows} label={r => <><code>{r.key}</code>
            {r.includes_degraded && <span className="sample-flag">Includes degraded cycles</span>}</>}
          columns={[
            ['Median below / checked', r => r.below + ' / ' + r.checked],
            ['Any rep below', r => r.any_rep_below],
            ['All reps below', r => r.all_reps_below],
            ['Lowest performance', r => low(r.worst_ratio)],
            ['Cycle at low', r => <button type="button" className="sample-trigger" aria-haspopup="dialog"
              aria-label={`Inspect lowest performance for ${r.key} cycle ${r.worst_cycle}`} onClick={() => open(r)}>
              {r.worst_cycle}
            </button>],
            ['Longest streak', streak],
          ]} />
      </>}
      {selected && <SamplesDialog review={review} row={selected} dismiss={() => inspect(null)} />}
    </section>
  );
}
