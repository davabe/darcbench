import { memo } from 'react';
import { ChangeCell, readChange } from './comparison';
import { formatMeasurements } from './format';
import type { Metric, ModuleResult } from './types';

interface Series {
  id: string;
  name: string;
  unit: string;
  direction: Metric['direction'];
  observations: Map<number, Metric>;
  consistent: boolean;
}

// Only compare settings exposed by the cycling modules. The final report
// also checks the signed environment, which is unavailable on the live stream.
function settings({ module, context }: ModuleResult) {
  const plan = context.plan as Record<string, unknown> | undefined;
  return JSON.stringify([
    module.version, context.threads, context.calibration_policy, context.isa_dispatch,
    context.cache_domains, plan?.single_bytes, plan?.multi_bytes_per_thread, plan?.cache_bytes,
    plan?.llc_bytes, plan?.llc_assumed, plan?.l2_bytes, plan?.l2_assumed,
    context.filesystem, context.scratch_mount, plan?.fixture_bytes, plan?.direct_io,
  ]);
}

function usable(metric: Metric | undefined): metric is Metric {
  return !!metric && Number.isFinite(metric.value) && metric.value > 0
    && Number.isSafeInteger(metric.summary?.n) && metric.summary.n > 0;
}

function cycleDrift(results: readonly ModuleResult[]) {
  if (results.every(r => (r.cycle ?? 0) === 0)) return null;

  // Match sustained::complete_cycles. A module that recovers later counts
  // towards completeness even if it was missing from the opening cycle.
  const modules = new Map<string, string | null>();
  const cycles = new Map<number, Set<string>>();
  const series = new Map<string, Series>();
  for (const result of results) {
    if (result.status !== 'completed' && result.status !== 'degraded') continue;
    const { id, version } = result.module;
    const cycle = result.cycle ?? 0;
    if (!Number.isSafeInteger(cycle) || cycle < 0) continue;
    const present = cycles.get(cycle) ?? new Set<string>();
    const current = settings(result);
    const changed = modules.has(id) && modules.get(id) !== current;
    modules.set(id, !version || present.has(id) || changed ? null : current);
    present.add(id);
    cycles.set(cycle, present);

    for (const metric of result.metrics) {
      const key = JSON.stringify([id, metric.key]);
      const row = series.get(key) ?? {
        id, name: `${id}/${metric.key}`, unit: metric.unit, direction: metric.direction,
        observations: new Map<number, Metric>(), consistent: true,
      };
      if (row.observations.has(cycle) || row.unit !== metric.unit || row.direction !== metric.direction) {
        row.consistent = false;
      }
      row.observations.set(cycle, metric);
      series.set(key, row);
    }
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

  const skipped: string[] = [];
  const rows = [];
  for (const row of series.values()) {
    // A missing endpoint must stay missing, even if the metric appears
    // in two or more other cycles.
    const start = row.observations.get(first);
    const end = row.observations.get(last);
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
  results: readonly ModuleResult[];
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
