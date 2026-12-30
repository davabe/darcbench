import { DiagnosticTable, type Column } from './DiagnosticTable';
import type { CycleResult } from './measurements';

interface Times {
  scheduled_us: number;
  lag_us: number;
  after_dispatch_us: number;
}

// Integer sums over the same clients. The three nearest ranks can describe
// different transactions, so summing those ranks would be incorrect.
export interface PgbenchTiming extends Times {
  phase: 'read' | 'write';
  clients: number;
  offered_tps: number;
  transactions: number;
  reported_lag_ms: number;
  tolerance_ms: number;
  generator_saturated: boolean;
  p95: Times | null;
}

export interface CycleTiming {
  cycle: number;
  phases: PgbenchTiming[];
}

const limit = 300_000_000;
const us = (value: number, max: number) => Number.isSafeInteger(value) && value >= 0 && value <= max;

function possibleRank(p: number, sum: number, n: number, min: number) {
  const above = Math.floor(n / 20);
  const rank = n - above;
  return us(p, limit) && p >= min && sum >= (rank - 1) * min + (above + 1) * p
    && sum <= rank * p + above * limit;
}

/** Check the compact projection against the recorded metrics. Only the
 * agent has the signed transaction rows needed to reproduce these ranks. */
export function validTiming(rows: PgbenchTiming[], result: CycleResult) {
  if (!Array.isArray(rows) || rows.length < 1 || rows.length > 2
    || result.module.id !== 'database.oltp' || !['2.0.0', '2.1.0'].includes(result.module.version)) return false;
  const means = ['read', 'write'].filter(k => result.metrics.some(m => m.key === k + '.latency_mean'));
  if (means.length !== rows.length) return false;
  return rows.every((row, i) => {
    if (!row || row.phase !== means[i] || row.clients !== 4 || row.offered_tps !== 200 || row.tolerance_ms !== 5
      || !us(row.transactions, 8192) || row.transactions < 4) return false;
    const { transactions: n, scheduled_us: total, lag_us: lag, after_dispatch_us: after, p95 } = row;
    const metric = (key: string) => result.metrics.filter(m => m.key === row.phase + '.latency_' + key);
    const mean = metric('mean');
    const tail = metric('p95');
    if (![...mean, ...tail].every(m => m.direction === 'lower_is_better' && m.unit === 'ms')
      || mean.length !== 1 || !us(total, limit * n) || total < n || !us(lag, total)
      || !us(after, total) || total !== lag + after || !Number.isFinite(row.reported_lag_ms)
      || row.reported_lag_ms < 0 || Math.abs(lag / n - row.reported_lag_ms * 1000) > 0.501
      || Math.abs(total / n - mean[0]!.value * 1000) > 0.501 + (total / n) * 1e-12
      || row.generator_saturated !== (row.reported_lag_ms > row.tolerance_ms)
      || (row.generator_saturated && result.status !== 'degraded')) return false;
    if (n < 20) return p95 === null && tail.length === 0;
    return !!p95 && tail.length === 1 && possibleRank(p95.scheduled_us, total, n, 1)
      && possibleRank(p95.lag_us, lag, n, 0) && possibleRank(p95.after_dispatch_us, after, n, 0)
      && p95.lag_us <= p95.scheduled_us && p95.after_dispatch_us <= p95.scheduled_us
      && Math.abs(tail[0]!.value - p95.scheduled_us / 1000) <= (p95.scheduled_us / 1000) * 1e-12;
  });
}

function times(row: PgbenchTiming, key: keyof Times) {
  const ms = row[key] / (row.transactions * 1000);
  const mean = ms > 0 && ms < 0.001 ? '<0.001' : ms.toFixed(3);
  const tail = row.p95 ? (row.p95[key] / 1000).toFixed(3) : '—';
  return <>{mean} / {tail}</>;
}

function share(row: PgbenchTiming) {
  const fraction = row.lag_us / row.scheduled_us;
  if (fraction > 0 && fraction < 0.0001) return '<0.01%';
  if (fraction < 1 && fraction > 0.9999) return '>99.99%';
  return (100 * fraction).toFixed(2) + '%';
}

const columns: Column<PgbenchTiming & { key: string }>[] = [
  ['Transactions', r => r.transactions.toLocaleString('en-US')],
  ['Scheduled', r => times(r, 'scheduled_us')],
  ['Dispatch lag', r => times(r, 'lag_us')],
  ['After dispatch', r => times(r, 'after_dispatch_us')],
  ['Lag share', share],
];

export function PgbenchDetails({ cycle, phases }: CycleTiming) {
  const saturated = phases.filter(row => row.generator_saturated);
  const title = 'PostgreSQL dispatch delay';
  const { clients, offered_tps: target } = phases[0]!;
  return (
    <details className="phase-timing" open={saturated.length > 0}>
      <summary>{title} · Cycle {cycle} · {target} offered tx/s
        {saturated.length > 0 && ' · Generator saturated'}</summary>
      {saturated.map(row => (
        <p className="score-caution" key={row.phase}>
          {row.phase === 'read' ? 'Read-only' : 'Read/write'} mean lag was {row.reported_lag_ms.toFixed(3)} ms,
          above the {row.tolerance_ms} ms limit. Clients can fall behind while earlier transactions finish.
        </p>
      ))}
      <p className="muted">
        Times show mean / observed p95 in ms. Scheduled latency includes dispatch lag.
        Lag share is the fraction of total scheduled latency spent waiting to start.
        After dispatch includes client and database work.
        {' '}With {clients} clients the target allows {1000 * clients / target} ms on average after dispatch.
      </p>
      <DiagnosticTable title={`${title} in cycle ${cycle}`} heading="Phase"
        rows={phases.map(p => ({ ...p, key: p.phase }))}
        label={p => p.phase === 'read' ? 'Read-only' : 'Read/write'} columns={columns} />
      <p className="muted">
        Each p95 ranks its own observations. Percentiles do not add.
        {phases.some(p => !p.p95) && ' A dash means fewer than 20 transactions.'}
        {' '}The score uses the original metrics.
      </p>
    </details>
  );
}
