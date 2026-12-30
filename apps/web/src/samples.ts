import { api } from './api';
import type { SavedReview } from './review';
import type { MetricRow } from './useRunStream';

export interface Observation {
  rep: number;
  role: 'warmup' | 'unsuccessful' | 'measured';
  value: number;
  duration_ms: number;
  mad_flag: boolean;
  median_without: number | null;
}

export interface Series {
  schema: 'darcbench.samples/1';
  run_id: string;
  bundle_digest: string;
  events: number;
  state: string;
  local_verdict: string;
  module: string;
  module_status: 'completed' | 'degraded';
  cycle: number;
  metric: string;
  direction: 'higher_is_better' | 'lower_is_better';
  unit: string;
  median: number;
  n: number;
  summary_only: boolean;
  samples: Observation[];
}

export type Result = { state: 'ready'; data: Series } | { state: 'busy' | 'changed' | 'failed' };

function positiveOrZero(n: number) {
  return Number.isFinite(n) && n >= 0;
}

// A second request can reach a different recording even with the same
// run ID. Check the digest, the exact row and the estimate first.
function matches(data: Series, review: SavedReview, row: MetricRow): boolean {
  const result = review.results.find(m => m.module.id === row.module && (m.cycle ?? 0) === row.cycle);
  const metric = result?.metrics.find(m => m.key === row.key);
  if (!metric || !result || data.schema !== 'darcbench.samples/1'
    || data.run_id !== review.run_id || data.bundle_digest !== review.bundle_digest
    || data.events !== review.events || data.state !== review.state || data.local_verdict !== review.local_verdict
    || data.module !== row.module || data.cycle !== row.cycle || data.metric !== row.key
    || data.module_status !== result.status || !['degraded', 'completed'].includes(data.module_status)
    || data.direction !== metric.direction || data.unit !== row.unit || data.median !== row.value
    || data.n !== row.summary?.n || !Number.isSafeInteger(data.n) || data.n < 1
    || !Array.isArray(data.samples) || data.samples.length > 512
    || data.summary_only !== (data.samples.length === 0)) return false;

  let included = 0;
  for (const sample of data.samples) {
    if (!sample || !Number.isSafeInteger(sample.rep) || sample.rep < 0 || sample.rep > 0xffff_ffff
      || !positiveOrZero(sample.value) || !positiveOrZero(sample.duration_ms)
      || typeof sample.mad_flag !== 'boolean') return false;
    if (sample.role === 'measured') {
      included++;
      if (data.n === 1 ? sample.median_without !== null :
        sample.median_without === null || !positiveOrZero(sample.median_without)) return false;
    } else if ((sample.role !== 'warmup' && sample.role !== 'unsuccessful')
      || (sample.role === 'unsuccessful' && sample.value !== 0)
      || sample.mad_flag || sample.median_without !== null) return false;
  }
  return data.summary_only || included === data.n;
}

export async function readSamples(
  review: SavedReview, row: MetricRow, signal: AbortSignal,
): Promise<Result> {
  if (row.cycle === null || !row.summary) return { state: 'failed' };
  try {
    const response = await fetch(api.samplesUrl(review.run_id, row.module, row.key, row.cycle, review.bundle_digest), {
      credentials: 'same-origin', mode: 'same-origin', cache: 'no-store', redirect: 'error', signal,
    });
    if (response.status === 409) {
      const code = (await response.json()).code;
      if (code === 'state_busy') return { state: 'busy' };
      if (code === 'recording_changed') return { state: 'changed' };
    }
    if (response.ok) {
      const data: Series = await response.json();
      if (matches(data, review, row)) return { state: 'ready', data };
    }
  } catch { /* Show a local error without echoing response or exception text. */ }
  return { state: 'failed' };
}
