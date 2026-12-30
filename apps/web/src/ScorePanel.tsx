import { useEffect, useId, useState } from 'react';
import { api } from './api';
import { DiagnosticTable } from './DiagnosticTable';
import { formatMeasurements } from './format';
import { SamplesDialog } from './SamplesDialog';
import type { SavedReview } from './review';
import { applications, canShowScore, readScore, type Breakdown, type ScoreGroup, type ScoreMetric } from './score';
import type { MetricRow } from './useRunStream';

function pct(value: number) {
  return value > 0 && value < 0.0001 ? '<0.01%' : (value * 100).toFixed(2) + '%';
}

function title(key: string) {
  return key[0]!.toUpperCase() + key.slice(1);
}

function Adjustments({ data }: { data: Breakdown }) {
  const { before_stability: mean, stability: s, uncapped_total: adjusted, cap, total } = data;
  if (mean === null || adjusted === null || !cap || total === null) {
    return <p>No Total. No measured category contributed to the mean.</p>;
  }
  const numbers = formatMeasurements(mean, adjusted, total, cap.limit);
  return (
    <>
      <ol className="score-stages">
        <li>Geometric mean<strong>{numbers[0]}</strong></li>
        <li>After stability<strong>{numbers[1]}</strong></li>
        <li>Total<strong>{numbers[2]}</strong></li>
      </ol>
      <p>
        {s.median_cv === null
          ? 'No eligible series reported a CV. Default factor'
          : `Median CV ${pct(s.median_cv)} across ${s.cv_count} series. Stability factor`}
        {' '}×{s.multiplier.toFixed(4)}.
      </p>
      <p>
        {title(cap.category)} set the cap at {numbers[3]} ({cap.factor}× the lowest contributing score).
        {' '}{cap.applied ? 'The cap reduced the total.' : 'The cap had no effect.'}
      </p>
    </>
  );
}

function Category({ group, cycle, inspect }: {
  group: ScoreGroup; cycle: number; inspect: (key: string) => void;
}) {
  const { category, metrics, nominal_weight: nominal, mean_weight: weight } = group;
  function measured(m: ScoreMetric, column: 0 | 1) {
    const value = formatMeasurements(m.value, m.reference)[column];
    return <span title={String(column === 0 ? m.value : m.reference)}>{value} {m.unit ?? ''}</span>;
  }
  return (
    <details className="score-group">
      <summary>
        <span className="score-bar">
          <span>{title(category)}</span>
          <strong>{formatMeasurements(group.score)[0]}</strong>
          <span aria-hidden="true"><i style={{ width: weight * 100 + '%' }} /></span>
          <span>{weight ? pct(weight) + ' of mean' : 'Diagnostic only'}</span>
        </span>
      </summary>
      <p className="muted">
        {nominal ? `Nominal weight ${pct(nominal)}. Group is the share within ${category}.`
          : 'Excluded from the mean, stability and cap. Group is the share within Network.'}
        {' '}Select a measurement for the repetitions in cycle {cycle}.
      </p>
      <DiagnosticTable title={title(category) + ' score inputs'} heading="Measurement"
        rows={metrics} label={m => (
          <>
            <button type="button" className="sample-trigger" aria-haspopup="dialog"
              aria-label={`Inspect score input ${m.key} cycle ${cycle}`} onClick={() => inspect(m.key)}>
              <code>{m.key}</code>
            </button>
            <span className="score-direction">
              {m.direction === 'higher_is_better' ? 'Higher' : 'Lower'} is better
              {m.degraded && <span className="sample-flag"> · Degraded</span>}
              {m.summary_only && ' · Summary only'}
            </span>
          </>
        )} columns={[
          ['Measured', m => measured(m, 0)],
          ['Reference', m => measured(m, 1)],
          ['Ratio', m => <span title={String(m.ratio)}>{formatMeasurements(m.ratio, 1)[0]}×</span>],
          ['Group', m => pct(m.category_share)],
          ['Mean', m => pct(m.mean_weight)],
          ['CV', m => m.cv === null ? '—' : pct(m.cv)],
        ]} />
    </details>
  );
}

function Applications({ data }: { data: Breakdown }) {
  return (
    <details className="score-applications">
      <summary>Application scores and missing inputs</summary>
      <p className="muted">Separate from Total. {data.applications[0]?.direct_modules
        ? 'Each required module needs a complete measurement.'
        : 'This historical model requires at least 60% category coverage.'}</p>
      <dl>
        {data.applications.map(a => (
          <div key={a.key}>
            <dt>{applications[a.key]} · {a.score === null ? 'Withheld' : formatMeasurements(a.score)[0]}</dt>
            <dd>
              {a.inputs.map(i => (
                <span key={i.source}>
                  <code>{i.source}</code>{' '}
                  {i.ratio === null ? i.availability : i.mean_weight === null
                    ? 'ready' : formatMeasurements(i.ratio)[0] + '× at ' + pct(i.mean_weight)}
                </span>
              ))}
            </dd>
          </div>
        ))}
      </dl>
    </details>
  );
}

function Explanation({ review, data }: { review: SavedReview; data: Breakdown }) {
  const [selected, setSelected] = useState<MetricRow | null>(null);
  const cycle = data.scored_cycle;
  const degraded = new Set(data.categories.flatMap(g => g.metrics)
    .filter(m => m.degraded).map(m => m.key.split('/')[0]!));
  function inspect(fullKey: string) {
    const [id, key] = fullKey.split('/');
    const result = review.results.find(r => r.module.id === id && r.cycle === cycle);
    const row = result?.metrics.find(m => m.key === key);
    if (row && result) setSelected({ ...row, module: result.module.id, cycle });
  }
  return (
    <>
      <p className="score-notice">
        <span>Uncalibrated · {data.reference_profile} = {data.reference_anchor}</span>
        <span>Cycle {cycle}
          {data.total !== null && (data.total_is_standard ? ' · Standard total' : ' · Non-standard total')}
        </span>
        <a href={api.sheetUrl(review.run_id, review.bundle_digest)}
          target="_blank" rel="noopener noreferrer">Printable score sheet</a>
      </p>
      {degraded.size > 0 && (
        <p className="score-caution">
          Degraded measurements included from {[...degraded].join(', ')}. Review the warnings before comparing.
        </p>
      )}
      {data.missing_required_categories.length > 0 && (
        <p className="muted">Missing from Standard · {data.missing_required_categories.join(', ')}.</p>
      )}
      <Adjustments data={data} />
      {data.categories.length > 0 && (
        <p className="muted">
          Expand a category to see its measurements. Ratios above 1 beat the provisional reference.
          Weights apply to the geometric mean before stability and capping.
        </p>
      )}
      {data.categories.map(g => <Category key={g.category} group={g} cycle={cycle} inspect={inspect} />)}
      {data.unreferenced > 0 && (
        <p className="muted">{data.unreferenced} measurements without a usable reference ratio.</p>
      )}
      {data.stability.stability_only.map(m => (
        <p key={m.key}><code>{m.key}</code> contributed only to stability (CV {pct(m.cv)}).</p>
      ))}
      <Applications data={data} />
      {selected && <SamplesDialog review={review} row={selected} dismiss={() => setSelected(null)} />}
    </>
  );
}

type Result = Awaited<ReturnType<typeof readScore>>;

function LoadScore({ review }: { review: SavedReview }) {
  const [request, retry] = useState(0);
  const [result, setResult] = useState<Result | null>(null);
  useEffect(() => {
    const c = new AbortController();
    void readScore(review, c.signal).then(data => {
      if (!c.signal.aborted) setResult(data);
    });
    return () => c.abort();
  }, [review, request]);
  if (!result) return <p role="status">Checking the complete recording…</p>;
  if (result.state === 'ready') return <Explanation review={review} data={result.data.breakdown} />;
  return (
    <div role="alert">
      <p>{result.state === 'changed' ? 'This recording changed. Reopen the saved result.'
        : result.state === 'busy' ? 'A run is active. Try again when it finishes.'
        : 'The agent could not confirm the score breakdown.'}</p>
      {result.state !== 'changed' && (
        <button type="button" onClick={() => { setResult(null); retry(n => n + 1); }}>Retry</button>
      )}
    </div>
  );
}

export function ScorePanel({ review }: { review: SavedReview }) {
  const [open, show] = useState(false);
  const id = useId();
  if (!canShowScore(review)) {
    return <p className="banner banner-error">Scores withheld. Measurements are for diagnosis only.</p>;
  }
  return (
    <div className="saved-score">
      <button type="button" aria-controls={id} aria-expanded={open} onClick={() => show(!open)}>
        {open ? 'Hide score breakdown' : 'Explain score'}
      </button>
      <div id={id} hidden={!open}>
        {open && <LoadScore key={review.bundle_digest} review={review} />}
      </div>
    </div>
  );
}
