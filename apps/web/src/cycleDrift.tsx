import { memo } from 'react';
import { ChangeCell, readChange } from './comparison';
import { formatMeasurements } from './format';
import type { CycleResult, Measurement } from './measurements';

interface Series {
  id: string;
  name: string;
  unit: string;
  direction: Measurement['direction'];
  start?: Measurement;
  end?: Measurement;
  seen: number;
  consistent: boolean;
}

function comparable(result: CycleResult) {
  const cycle = result.cycle ?? 0;
  return (result.status === 'completed' || result.status === 'degraded')
    && Number.isSafeInteger(cycle) && cycle >= 0;
}

function usable(metric: Measurement | undefined): metric is Measurement {
  return !!metric && Number.isFinite(metric.value) && metric.value > 0
    && Number.isSafeInteger(metric.summary?.n) && metric.summary.n > 0;
}

function cycleDrift(results: readonly CycleResult[]) {
  if (results.every(r => (r.cycle ?? 0) === 0)) return null;

  // Match sustained::complete_cycles. A module that recovers later counts
  // towards completeness even if it was missing from the opening cycle.
  const modules = new Map<string, string | null>();
  const cycles = new Map<number, Set<string>>();
  for (const result of results) {
    if (!comparable(result)) continue;
    const { id, version } = result.module;
    const cycle = result.cycle ?? 0;
    const present = cycles.get(cycle) ?? new Set<string>();
    const current = result.settings;
    const changed = modules.has(id) && modules.get(id) !== current;
    modules.set(id, !version || present.has(id) || changed ? null : current);
    present.add(id);
    cycles.set(cycle, present);
  }
  let first = Infinity;
  let last = -Infinity;
  for (const [cycle, present] of cycles) {
    if (present.size === modules.size) {
      first = Math.min(first, cycle);
      last = Math.max(last, cycle);
    }
  }
  if (first >= last) return null;

  // Keep only the two endpoints. Still check every middle observation
  // for changed units, direction or duplicate keys. A repeated module in
  // the same cycle already invalidated its settings in the first pass.
  const series: Series[] = [];
  const byModule = new Map<string, Map<string, Series>>();
  for (const [i, result] of results.entries()) {
    if (!comparable(result)) continue;
    const id = result.module.id;
    const cycle = result.cycle ?? 0;
    let metrics = byModule.get(id);
    if (!metrics) {
      metrics = new Map();
      byModule.set(id, metrics);
    }
    for (const metric of result.metrics) {
      let row = metrics.get(metric.key);
      if (!row) {
        row = {
          id, name: `${id}/${metric.key}`, unit: metric.unit, direction: metric.direction,
          seen: -1, consistent: true,
        };
        metrics.set(metric.key, row);
        series.push(row);
      }
      if (row.seen === i || row.unit !== metric.unit || row.direction !== metric.direction) {
        row.consistent = false;
      }
      row.seen = i;
      if (cycle === first) row.start = metric;
      if (cycle === last) row.end = metric;
    }
  }

  const skipped: string[] = [];
  const rows = [];
  for (const row of series) {
    // A missing endpoint must stay missing, even if the metric appears
    // in two or more other cycles.
    const { start, end } = row;
    const lower = row.direction === 'lower_is_better';
    if (!row.consistent || !modules.get(row.id)
      || (!lower && row.direction !== 'higher_is_better') || !row.unit
      || !usable(start) || !usable(end)) {
      skipped.push(row.name);
      continue;
    }
    const ratio = lower ? start.value / end.value : end.value / start.value;
    const reading = readChange(ratio);
    if (ratio <= 0 || !Number.isFinite(reading.percent)) {
      skipped.push(row.name);
      continue;
    }
    rows.push({
      name: row.name, unit: row.unit, lower, start, end,
      values: formatMeasurements(start.value, end.value), reading,
    });
  }
  rows.sort((a, b) => a.reading.percent - b.reading.percent || a.name.localeCompare(b.name));
  return { first, last, rows, skipped };
}

// The reducer keeps the results array stable through samples and telemetry.
// Keep this work off the hot path and never use a live sample as an endpoint.
export const CycleDriftPanel = memo(function CycleDriftPanel({
  results, incomplete,
}: {
  results: readonly CycleResult[];
  incomplete: boolean;
}) {
  if (incomplete) return null;
  const drift = cycleDrift(results);
  if (!drift) return null;
  const { first, last, rows, skipped } = drift;
  return (
    <section className="panel" aria-labelledby="drift-heading">
      <h2 id="drift-heading">Cycle drift</h2>
      <p className="muted" aria-live="polite" aria-atomic="true">
        First and last complete cycles so far · {first} to {last} · {rows.length} of{' '}
        {rows.length + skipped.length} metrics compared
      </p>
      <p className="muted">
        Complete cycles include every module that completed or degraded at least once.
        Changes compare medians, largest declines first. We invert the ratio when lower is better.
        Temporary load can affect either cycle. Check the final report for sustained performance.
      </p>
      {rows.length > 0 && (
        <dl className="drift-list">
          {rows.map(({ name, unit, lower, start, end, values, reading }) => (
            <div key={name}>
              <dt>
                <code>{name}</code>
                <span>{unit} · {lower ? 'Lower' : 'Higher'} is better</span>
              </dt>
              <dd>
                <span>Cycle {first} · n={start.summary.n}</span>
                {values[0]}
              </dd>
              <dd>
                <span>Cycle {last} · n={end.summary.n}</span>
                {values[1]}
              </dd>
              <dd className="drift-change"><ChangeCell reading={reading} /></dd>
            </div>
          ))}
        </dl>
      )}
      {skipped.length > 0 && (
        <details className="muted">
          <summary>{skipped.length} unavailable</summary>
          A comparison needs positive medians at both endpoints and consistent settings, units
          and direction, with one result per module and metric in each cycle.
          <ul className="reasons">
            {skipped.map(name => <li key={name}><code>{name}</code></li>)}
          </ul>
        </details>
      )}
    </section>
  );
});
