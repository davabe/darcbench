import { api } from './api';
import { type CpuScaling, validScaling } from './cpuScaling';
import { type CycleDips, validCycleDips } from './cycleDips';
import { type InterruptedAttempt, type InterruptedStream, validInterruptions, validStreams } from './interrupted';
import { type RunConditions, validConditions } from './runConditions';
import { type Timeline, validTimeline } from './timeline';
import { type Variation, validVariation } from './variation';
import { validCapacity } from './webCapacity';
import { validTiming } from './pgbench';
import { type MemoryPlan, validMemoryPlan } from './memoryPlan';
import type { CycleResult, Measurement } from './measurements';
import { PROTOCOL_VERSION, type DarcEvent, type PreflightCompleted, type ResultState } from './types';
import {
  initialRunView, LOG_LIMIT, logLine, type Milestone, type RunView, TELEMETRY_WINDOW, telemetryPoint,
} from './useRunStream';

// A local display projection. Only the agent has the signed bundle and the
// full recording. The two checked windows can legitimately have sequence gaps.
export interface SavedReview {
  schema: 'darcbench.review/1';
  run_id: string;
  protocol: string;
  profile: string;
  agent_version: string;
  scoring_model: string;
  started_at: string;
  state: 'completed' | 'failed' | 'cancelled';
  duration_ms: number;
  conditions?: RunConditions;
  timeline?: Timeline;
  recorded_verdict: ResultState;
  local_verdict: ResultState;
  evidence: {
    sampled_metrics: number;
    summary_only_metrics: number;
    incomplete_modules?: number;
  };
  comparison_facts_checked: boolean;
  score_reproduced: boolean;
  telemetry_recomputed: boolean;
  events: number;
  metrics: number;
  bundle_digest: string;
  preflight: PreflightCompleted | null;
  agent_rss_peak: number | null;
  agent_rss_missing: boolean;
  telemetry: Extract<DarcEvent, { type: 'module.telemetry' }>[];
  milestones: Milestone[];
  cpu_scaling?: CpuScaling;
  cycle_dips?: CycleDips;
  memory_plan?: MemoryPlan;
  variation?: Variation;
  interrupted_attempts?: InterruptedAttempt[];
  interrupted_streams?: InterruptedStream[];
  results: CycleResult[];
}

export interface Review {
  view: RunView;
  data: SavedReview;
}

function check(ok: unknown): asserts ok {
  if (!ok) throw new Error('Invalid recording review');
}

function count(n: number) {
  return Number.isSafeInteger(n) && n >= 0;
}

function text(t: string) {
  return typeof t === 'string' && t.length > 0;
}

function estimate({ key, direction, unit, value, summary }: Measurement) {
  return text(key) && text(unit) && Number.isFinite(value) && value >= 0
    && (direction === 'higher_is_better' || direction === 'lower_is_better')
    && count(summary.n) && summary.n > 0
    && (summary.cv === null || Number.isFinite(summary.cv))
    && (summary.ci95 === null || (summary.ci95.length === 2 && summary.ci95.every(Number.isFinite)));
}

function decode(data: SavedReview, runId: string): Review {
  check(data.schema === 'darcbench.review/1' && data.run_id === runId && data.protocol === PROTOCOL_VERSION
    && count(data.events) && data.events >= 3 && count(data.duration_ms)
    && /^sha256:[0-9a-f]{64}$/.test(data.bundle_digest) && data.score_reproduced === true
    && [data.profile, data.agent_version, data.scoring_model, data.local_verdict, data.recorded_verdict].every(text)
    && text(data.started_at) && Number.isFinite(Date.parse(data.started_at))
    && ['completed', 'failed', 'cancelled'].includes(data.state)
    && count(data.evidence.sampled_metrics) && count(data.evidence.summary_only_metrics)
    && typeof data.comparison_facts_checked === 'boolean' && typeof data.telemetry_recomputed === 'boolean'
    && typeof data.agent_rss_missing === 'boolean'
    && (data.agent_rss_peak === null || (count(data.agent_rss_peak)
      && data.agent_rss_peak > 0 && data.agent_rss_peak % 1024 === 0)));
  if (data.conditions !== undefined) {
    check(validConditions(data.conditions, data.profile, data.state, data.duration_ms));
  }
  const { milestones, telemetry, preflight, results } = data;
  check(milestones.length <= LOG_LIMIT && telemetry.length <= TELEMETRY_WINDOW && Array.isArray(results));
  if (data.timeline !== undefined) check(validTimeline(data.timeline, data));
  for (const list of [milestones, telemetry]) {
    let last = -1;
    for (const item of list) {
      check(item.run_id === runId && item.protocol === PROTOCOL_VERSION &&
        count(item.seq) && item.seq > last && item.seq < data.events);
      last = item.seq;
    }
  }
  const end = milestones.at(-1);
  const report = milestones.at(-2);
  check(end?.type === 'run.completed' && end.state === data.state && end.verdict.state === data.recorded_verdict
    && end.seq === data.events - 1 && end.final_seq === end.seq && end.modules_completed === results.length
    && report?.type === 'report.generated' && report.seq === end.seq - 1
    && report.bundle_sha256 === data.bundle_digest);
  check(preflight === null || (typeof preflight.passed === 'boolean'
    && ['safe', 'moderate_load', 'heavy_load', 'production_risk', 'unsupported'].includes(preflight.risk)
    && preflight.findings.every(f => text(f.check) && text(f.severity) && typeof f.message === 'string')));
  let metrics = 0;
  for (const result of results) {
    check(text(result.module.id) && text(result.module.version) && count(result.cycle ?? -1)
      && ['completed', 'degraded'].includes(result.status) && ['initial', 'changed'].includes(result.settings)
      && result.metrics.every(estimate));
    if (result.web_capacity !== undefined) {
      check(result.module.id === 'web.static' && result.module.version === '2.2.0'
        && validCapacity(result.web_capacity));
    }
    if (result.pgbench_timing !== undefined) check(validTiming(result.pgbench_timing, result));
    metrics += result.metrics.length;
  }
  check(metrics === data.metrics);
  if (data.interrupted_attempts !== undefined) {
    check(validInterruptions(data.interrupted_attempts, data.evidence.incomplete_modules, results));
  }
  if (data.interrupted_streams !== undefined) {
    check(data.telemetry_recomputed && validStreams(data.interrupted_streams, data.events,
      data.evidence.incomplete_modules, data.interrupted_attempts ?? [], results));
  }
  if (data.memory_plan !== undefined) check(validMemoryPlan(data.memory_plan, results));
  if (data.cycle_dips !== undefined) check(validCycleDips(data.cycle_dips, results));
  if (data.variation !== undefined) {
    check(validVariation(data.variation, results, data.scoring_model));
  }
  if (data.cpu_scaling !== undefined) {
    check(validScaling(data.cpu_scaling, results));
    // Older review responses can omit the count. Keep their warnings visible.
    if (data.cpu_scaling.degraded_cycles === undefined) {
      data.cpu_scaling.degraded_cycles = results.reduce((n, r) =>
        r.module.id === 'cpu.mixed' && r.status === 'degraded' ? n + 1 : n, 0);
    }
  }
  const history = telemetry.map(item => {
    check(item.type === 'module.telemetry' && item.seq < report.seq);
    return telemetryPoint(item);
  });
  const log = milestones.map(item => {
    const line = logLine(item);
    check(line);
    return line;
  });
  return {
    data,
    view: {
      ...initialRunView, runId, results, preflight, log,
      bundleDigest: data.bundle_digest, telemetry: history, latest: history.at(-1) ?? null,
      agentRssPeakBytes: data.agent_rss_peak, agentRssMissing: data.agent_rss_missing,
    },
  };
}

export class ReviewBusy extends Error {}

export async function readReview(runId: string, signal: AbortSignal): Promise<Review> {
  // Never attach a bearer or follow a redirect to another resource.
  const response = await fetch(api.reviewUrl(runId), {
    credentials: 'same-origin', mode: 'same-origin', cache: 'no-store', redirect: 'error', signal,
  });
  if (response.status === 409) {
    const error: unknown = await response.json();
    if (typeof error === 'object' && error !== null && 'code' in error && error.code === 'state_busy') {
      throw new ReviewBusy();
    }
  }
  if (!response.ok) throw new Error('Recording unavailable');
  return decode(await response.json(), runId);
}
