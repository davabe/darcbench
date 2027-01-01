import type { CycleResult } from './measurements';

const phaseKeys = ['read.tps', 'write.tps', 'read.latency_mean', 'write.latency_mean'] as const;
type PhaseKey = typeof phaseKeys[number];
type PgbenchPhase = { key: PhaseKey; transactions: number; value: number };
type Stop = { stage: 'dataset setup' | PhaseKey; exit: number | null; no_space_reported: boolean };

export type InterruptedAttempt = { cycle: number; status: 'failed' | 'cancelled' } & (
  | { module: 'database.oltp'; phases: PgbenchPhase[]; stop: Stop | null }
  | { module: 'database.cache'; rate_windows: number; latency_probe: boolean }
  | { module: 'deployment.container'; builds: number; save: boolean; load: boolean;
      starts: number; health_attempts: number }
  | { module: 'network.transfer'; bytes_spent: number; ceiling_bytes: number; refused_status: number | null }
);

function count(n: number, max: number = Number.MAX_SAFE_INTEGER) {
  return Number.isSafeInteger(n) && n >= 0 && n <= max;
}

export interface InterruptedStream {
  module: string;
  cycle: number;
  status: 'failed' | 'cancelled';
  warmup_events: number;
  measured_events: number;
  zero_values: number;
  last_seq: number;
  last_metric: string;
  last_rep: number;
  last_warmup: boolean;
}

export function validStreams(rows: InterruptedStream[], events: number, incomplete: number | undefined,
  details: InterruptedAttempt[], results: CycleResult[]) {
  if (!Array.isArray(rows) || !rows.length || incomplete === undefined || !count(incomplete)
    || rows.length > incomplete) return false;
  const taken = new Set(results.map(result => result.module.id + '/' + result.cycle));
  const attempts = new Map(details.map(d => [d.module + '/' + d.cycle, d.status]));
  // Each prefix follows admission and the four lifecycle events. At
  // least the terminal attempt, final score and both notifications follow.
  let lower = 7;
  for (const row of rows) {
    const key = row.module + '/' + row.cycle;
    const total = row.warmup_events + row.measured_events;
    if (taken.has(key) || !count(row.cycle, 0xffff_ffff) || !['failed', 'cancelled'].includes(row.status)
      || (attempts.has(key) && attempts.get(key) !== row.status)
      || !['cpu.mixed', 'memory.bandwidth', 'storage.mixed', 'web.static', 'network.transfer',
        'php.runtime', 'node.runtime'].includes(row.module)
      || !count(row.warmup_events) || !count(row.measured_events) || !count(total, events) || total === 0
      || !count(row.zero_values, total) || typeof row.last_warmup !== 'boolean'
      || (row.last_warmup ? row.warmup_events : row.measured_events) === 0
      || !count(row.last_rep, total - 1) || !count(row.last_seq, events - 5)
      || row.last_seq < lower + total - 1 || typeof row.last_metric !== 'string'
      || !/^[a-z0-9][a-z0-9_.-]{0,95}$/i.test(row.last_metric)) return false;
    taken.add(key);
    attempts.set(key, row.status);
    lower = row.last_seq + 6;
  }
  return attempts.size <= incomplete;
}

export function StreamPanel({ rows }: { rows: InterruptedStream[] }) {
  return (
    <section className="panel interrupted" aria-labelledby="interrupted-stream-heading">
      <h2 id="interrupted-stream-heading">Interrupted samples</h2>
      <p className="muted">The signed event log shows where sampling stopped. These events do not count toward scores.</p>
      {rows.map(row => (
        <div key={row.module + '/' + row.cycle}>
          <h3>{row.module} · cycle {row.cycle} · {row.status}</h3>
          <p>{row.warmup_events} warmup · {row.measured_events} measured
            {row.zero_values > 0 && <> · {row.zero_values} zero values, which can indicate failed attempts</>}</p>
          <p>Last sample #{row.last_seq} · <strong>{row.last_metric}</strong> · rep {row.last_rep}
            {row.last_warmup ? ' (warmup)' : ' (measured)'}</p>
        </div>
      ))}
    </section>
  );
}

function validDetail(row: InterruptedAttempt) {
  switch (row.module) {
    case 'database.oltp': {
      if (!Array.isArray(row.phases) || row.phases.length > phaseKeys.length) return false;
      let previous = -1;
      for (const phase of row.phases) {
        const key = phaseKeys.indexOf(phase.key);
        if (key <= previous || !count(phase.transactions) || phase.transactions === 0
          || !Number.isFinite(phase.value) || phase.value <= 0
          || (key >= 2 && (phase.transactions < 4 || phase.transactions > 8192))) return false;
        previous = key;
      }
      const stop = row.stop;
      if (stop === null) return row.phases.length > 0;
      return row.status === 'failed' && typeof stop.no_space_reported === 'boolean'
        && (stop.exit === null || (count(stop.exit, 255) && (stop.exit > 0 || stop.no_space_reported)))
        && (stop.stage === 'dataset setup' ? previous < 0 : phaseKeys.indexOf(stop.stage) > previous);
    }
    case 'database.cache':
      return count(row.rate_windows, 4) && typeof row.latency_probe === 'boolean'
        && (!row.latency_probe || row.rate_windows === 4);
    case 'deployment.container':
      return count(row.builds, 2) && count(row.starts, 7) && count(row.health_attempts, 5)
        && typeof row.save === 'boolean' && typeof row.load === 'boolean'
        && (!row.save || row.builds === 2) && (!row.load || row.save)
        && (row.health_attempts === 0 || row.starts === 7);
    case 'network.transfer':
      return row.ceiling_bytes === 512 * 1024 ** 2 && count(row.bytes_spent, row.ceiling_bytes)
        && (row.refused_status === null || (row.bytes_spent > 13 && count(row.refused_status, 599)
          && row.refused_status >= 100 && row.refused_status !== 200));
    default: return false;
  }
}

export function validInterruptions(rows: InterruptedAttempt[], incomplete: number | undefined,
  results: CycleResult[]) {
  if (!Array.isArray(rows) || !rows.length || incomplete === undefined || !count(incomplete)
    || rows.length > incomplete) return false;
  const seen = new Set(results.map(result => result.module.id + '/' + result.cycle));
  for (const row of rows) {
    const key = row.module + '/' + row.cycle;
    if (seen.has(key) || !count(row.cycle, 0xffff_ffff) || !['failed', 'cancelled'].includes(row.status)
      || !validDetail(row)) return false;
    seen.add(key);
  }
  return true;
}

function Evidence({ row }: { row: InterruptedAttempt }) {
  switch (row.module) {
    case 'database.oltp':
      return <>
        {row.stop && <p>pgbench stopped during <strong>{row.stop.stage}</strong>
          {row.stop.exit === null ? ' (no exit code).' : ` (exit ${row.stop.exit}).`}
          {row.stop.no_space_reported && ' pgbench reported no space left on device.'}</p>}
        {row.phases.length > 0 && <dl className="kv">{row.phases.map(phase => (
          <div key={phase.key}>
            <dt>{phase.key}</dt>
            <dd>{phase.value.toLocaleString(undefined, { maximumSignificantDigits: 6 })}
              {phase.key.endsWith('.tps') ? ' tx/s' : ' ms'}
              <br />{phase.transactions.toLocaleString()} transactions</dd>
          </div>
        ))}</dl>}
      </>;
    case 'network.transfer':
      return <p>HTTP response budget used {row.bytes_spent.toLocaleString()} of {row.ceiling_bytes.toLocaleString()} bytes.
        {row.refused_status !== null && ` Rejected HTTP response ${row.refused_status}.`}</p>;
    case 'database.cache':
      return <p>Recorded {row.rate_windows} of 4 rate windows.
        {row.latency_probe ? ' Latency probe recorded.' : ' No latency probe recorded.'}</p>;
    case 'deployment.container':
      return <p>Recorded attempts · builds {row.builds} · starts {row.starts} · health checks {row.health_attempts}.
        {' '}Archive operations recorded · save {row.save ? 'yes' : 'no'} · load {row.load ? 'yes' : 'no'}.</p>;
  }
}

export function InterruptedPanel({ rows }: { rows: InterruptedAttempt[] }) {
  return (
    <section className="panel interrupted" aria-labelledby="interrupted-heading">
      <h2 id="interrupted-heading">Interrupted attempts</h2>
      <p className="muted">These observations can help diagnose an interruption. They contribute no metrics or scores.</p>
      {rows.map(row => (
        <div key={row.module + '/' + row.cycle}>
          <h3>{row.module} · cycle {row.cycle} · {row.status}</h3>
          <Evidence row={row} />
        </div>
      ))}
    </section>
  );
}
