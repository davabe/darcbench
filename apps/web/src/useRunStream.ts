/**
 * Subscribes to a run's SSE stream and folds it into render state.
 *
 * # Why a reducer over a pile of `useState`
 *
 * The event stream is the source of truth and it is ordered. Folding it in one
 * place means a reconnect that replays events produces exactly the same state
 * as the original live delivery - there is no ordering-dependent side effect
 * hiding in a component.
 *
 * # Observer overhead
 *
 * A deep run emits thousands of `module.sample` events. Re-rendering the whole
 * dashboard for each one would make the browser a measurable load on the
 * machine being benchmarked, which would corrupt the very numbers on screen.
 * So: samples are coalesced into a per-metric latest value, telemetry is kept
 * to a bounded ring buffer, and the log is capped.
 */

import { useCallback, useEffect, useMemo, useReducer, useRef, useState } from 'react';
import { api } from './api';
import { cycleResult, type CycleResult, type Measurement } from './measurements';
import type { CycleCapacity } from './webCapacity';
import type { CycleTiming } from './pgbench';
import { EVENT_KINDS, PROTOCOL_VERSION } from './types';
import type {
  CategoryScore,
  CoreCoverage,
  DarcEvent,
  PreflightCompleted,
  ResultState,
  RunState,
} from './types';

/** Telemetry points retained for the sparklines. At 1 Hz this is ~3 minutes. */
const TELEMETRY_WINDOW = 180;
const LOG_LIMIT = 300;

/**
 * How long incoming events are pooled before one render.
 *
 * Caps re-renders at ~10/s however fast events arrive. Chosen rather than
 * `requestAnimationFrame` because rAF does not fire in a background tab: an
 * operator who switches away mid-run would accumulate an unbounded queue and
 * then pay for all of it at once on return. A timer keeps running, throttled,
 * and `MAX_PENDING` bounds the queue either way.
 */
const FLUSH_MS = 100;

/** Flush immediately past this many pooled events, whatever the timer is doing. */
const MAX_PENDING = 250;

export interface TelemetryPoint {
  monoMs: number;
  cpuBusy: number | null;
  cpuExternal: number | null;
  cpuSteal: number | null;
  cgroupCpus?: number;
  throttledPeriods?: number;
  load1: number | null;
  memUsed: number | null;
  memTotal: number | null;
  agentRssBytes?: number | null;
  freqMhz: number | null;
  tempC: number | null;
  criticalMarginC?: number;
  partialThermals?: boolean;
  coreCoverage?: CoreCoverage;
}

export interface LogLine {
  seq: number;
  kind: string;
  text: string;
  severity: 'info' | 'warning' | 'error';
}

export interface MetricRow {
  module: string;
  /** Samples omit cycle on the wire. Only a completed result can supply it. */
  cycle: number | null;
  key: string;
  value: number;
  unit: string;
  summary?: Measurement['summary'];
}

export function metricId(row: MetricRow): string {
  return JSON.stringify([row.module, row.cycle, row.key]);
}

export interface CycleWindow {
  first: number;
  second: number;
  index: number;
  latestIndex: number;
  select: (index: number) => void;
}

// Retain all results for drift and review, but only expand two measured
// cycles into table rows. A missing cycle or an empty result takes no slot.
function indexMeasurements(results: CycleResult[]) {
  const byCycle = new Map<number, CycleResult[]>();
  for (const result of results) {
    if (!result.metrics.length) continue;
    const cycle = result.cycle ?? 0;
    const group = byCycle.get(cycle) ?? [];
    group.push(result);
    byCycle.set(cycle, group);
  }
  return { byCycle, cycles: [...byCycle.keys()].sort((a, b) => a - b) };
}

function withoutModule(live: Map<string, MetricRow>, module: string) {
  return new Map([...live].filter(([, row]) => row.module !== module));
}

export interface RunView {
  runId: string | null;
  state: RunState | 'idle';
  connected: boolean;
  streamClosed: boolean;
  profile: string | null;
  scoringModel: string | null;
  uncalibrated: boolean;
  preflight: PreflightCompleted | null;
  incomplete: boolean;
  currentModule: string | null;
  currentPhase: string | null;
  moduleIndex: number;
  moduleTotal: number;
  progress: number;
  liveMetrics: Map<string, MetricRow>;
  results: CycleResult[];
  telemetry: TelemetryPoint[];
  latest: TelemetryPoint | null;
  agentRssPeakBytes: number | null;
  agentRssMissing: boolean;
  total: number | null;
  categories: CategoryScore[];
  /** A score.final event arrived, even if the verdict later withheld its figures. */
  scoresFinal: boolean;
  verdict: ResultState | null;
  bundleDigest: string | null;
  log: LogLine[];
  lastSeq: number;
}

const initial: RunView = {
  runId: null,
  state: 'idle',
  connected: false,
  streamClosed: false,
  profile: null,
  scoringModel: null,
  uncalibrated: true,
  preflight: null,
  incomplete: false,
  currentModule: null,
  currentPhase: null,
  moduleIndex: 0,
  moduleTotal: 0,
  progress: 0,
  liveMetrics: new Map(),
  results: [],
  telemetry: [],
  latest: null,
  agentRssPeakBytes: null,
  agentRssMissing: false,
  total: null,
  categories: [],
  scoresFinal: false,
  verdict: null,
  bundleDigest: null,
  log: [],
  lastSeq: -1,
};

type Action =
  | { type: 'reset'; runId: string }
  | { type: 'connection'; connected: boolean; closed?: boolean }
  | { type: 'events'; events: DarcEvent[] };

export type Milestone =
  | Extract<DarcEvent, { type: 'run.created' | 'run.preflight.completed' | 'module.warning'
    | 'module.failed' | 'report.generated' | 'run.completed' }>
  | { type: 'module.completed'; seq: number; protocol: string; run_id: string; result: Pick<CycleResult, 'module' | 'status'> };

// Live events and the saved projection use the same display rules. A
// completed module needs no samples or context to identify its log line.
export function logLine(event: Milestone): LogLine {
  const line = (text: string, severity: LogLine['severity'] = 'info'): LogLine =>
    ({ seq: event.seq, kind: event.type, text, severity });
  switch (event.type) {
    case 'run.created':
      return line(`${event.profile} · ${event.modules.length} module(s) · agent ${event.agent_version}`);
    case 'run.preflight.completed':
      return line(`${event.risk} · ${event.passed ? 'passed' : 'BLOCKED'} · ~${event.estimated_duration_s}s estimated`,
        event.passed ? 'info' : 'error');
    case 'module.warning':
      return line(`${event.code}: ${event.message}`, 'warning');
    case 'module.failed':
      return line(`${event.module.id}: ${event.error}`, 'error');
    case 'module.completed':
      return line(`${event.result.module.id} · ${event.result.status}`);
    case 'report.generated':
      return line(`${event.formats.join(', ')} · ${event.bytes} bytes`);
    case 'run.completed':
      return line(
        `${event.state} · verdict ${event.verdict.state} · ${event.modules_completed} completed, ${event.modules_failed} failed`,
        event.state === 'completed' ? 'info' : 'warning',
      );
  }
}

export function telemetryPoint(event: Extract<DarcEvent, { type: 'module.telemetry' }>): TelemetryPoint {
  const rss = event.agent_rss_bytes;
  const agentRssBytes = rss != null && Number.isSafeInteger(rss) && rss > 0 && rss % 1024 === 0
    ? rss : null;
  return {
    monoMs: event.mono_ms,
    cpuBusy: event.cpu_unavailable ? null : event.cpu_busy_pct,
    cpuExternal: event.cpu_unavailable || event.cpu_external_unavailable ? null : event.cpu_external_busy_pct,
    cpuSteal: event.cpu_unavailable ? null : event.cpu_steal_pct,
    ...(event.cgroup_cpu && event.cgroup_cpu.elapsed_usec > 0
      ? {
          cgroupCpus: event.cgroup_cpu.usage_usec / event.cgroup_cpu.elapsed_usec,
          throttledPeriods: event.cgroup_cpu.throttled_periods,
        }
      : {}),
    load1: event.procfs?.load1 === false ? null : event.load1,
    memUsed: event.procfs?.memory === false || !event.mem_total_bytes ? null : event.mem_used_bytes,
    memTotal: event.procfs?.memory === false || !event.mem_total_bytes ? null : event.mem_total_bytes,
    agentRssBytes,
    freqMhz: event.cpu_freq_mhz ?? null,
    tempC: event.cpu_temp_c ?? null,
    criticalMarginC: event.cpu_critical_margin_c,
    partialThermals: event.cpu_critical_margin_partial,
    coreCoverage: event.cpu_core_coverage,
  };
}

function log(state: RunView, event: Milestone): LogLine[] {
  const next = [...state.log, logLine(event)];
  return next.length > LOG_LIMIT ? next.slice(next.length - LOG_LIMIT) : next;
}

function reduce(state: RunView, action: Action): RunView {
  if (action.type === 'reset') {
    return { ...initial, runId: action.runId, liveMetrics: new Map(), state: 'created' };
  }
  if (action.type === 'connection') {
    return { ...state, connected: action.connected, streamClosed: action.closed ?? false };
  }

  // A batch is folded into one new state, which is the whole point of
  // `FLUSH_MS`: React re-renders once per batch rather than once per event.
  let next = state;
  for (const event of action.events) next = foldEvent(next, event);
  return next;
}

function foldEvent(state: RunView, event: DarcEvent): RunView {
  // Idempotent replay: an event already folded in is ignored, so a reconnect
  // that re-delivers the tail cannot double-count anything.
  if (event.seq <= state.lastSeq) return state;
  const gap = event.seq !== state.lastSeq + 1;
  const base = {
    ...state,
    lastSeq: event.seq,
    incomplete: state.incomplete || gap,
    liveMetrics: gap ? new Map<string, MetricRow>() : state.liveMetrics,
    // A missing frame could replace or withdraw the previous score.
    ...(gap && { total: null, categories: [] }),
  };

  switch (event.type) {
    case 'run.created':
      return {
        ...base,
        profile: event.profile,
        scoringModel: event.scoring_model,
        moduleTotal: event.modules.length,
        state: 'preflight',
        log: log(state, event),
      };

    case 'run.preflight.completed':
      return {
        ...base,
        preflight: event,
        // Even blocked runs still publish a report and a terminal verdict.
        state: event.passed ? 'running' : 'finalizing',
        log: log(state, event),
      };

    case 'module.queued':
    case 'module.preparing':
    case 'module.warmup':
    case 'module.started':
      return {
        ...base,
        currentModule: event.module.id,
        currentPhase: event.phase ?? null,
        progress: 0,
        moduleIndex: event.index,
        moduleTotal: event.total,
        state: 'running',
      };

    case 'module.sample': {
      // Warm-up samples are streamed so the UI shows activity, but they are
      // never charted as results.
      if (event.warmup) {
        return { ...base, progress: event.module_progress };
      }
      const liveMetrics = new Map(base.liveMetrics);
      const row: MetricRow = {
        module: event.module,
        cycle: null,
        key: event.metric_key,
        value: event.value,
        unit: event.unit,
      };
      liveMetrics.set(metricId(row), row);
      return { ...base, liveMetrics, progress: event.module_progress };
    }

    case 'module.telemetry': {
      const point = telemetryPoint(event);
      const agentRssBytes = point.agentRssBytes ?? null;
      const telemetry = [...state.telemetry, point];
      return {
        ...base,
        latest: point,
        // Preserve the sampled peak even after the oldest point leaves the chart.
        agentRssPeakBytes: agentRssBytes === null ? state.agentRssPeakBytes
          : Math.max(state.agentRssPeakBytes ?? agentRssBytes, agentRssBytes),
        agentRssMissing: state.agentRssMissing || agentRssBytes === null,
        telemetry: telemetry.length > TELEMETRY_WINDOW ? telemetry.slice(telemetry.length - TELEMETRY_WINDOW) : telemetry,
      };
    }

    case 'module.warning':
      return {
        ...base,
        log: log(state, event),
      };

    case 'module.completed':
      return {
        ...base,
        // A module can withhold a sample from the result. Retire all of its
        // live rows, including keys that did not make it into the result.
        liveMetrics: withoutModule(base.liveMetrics, event.result.module.id),
        results: [...state.results, cycleResult(event.result)],
        log: log(state, event),
      };

    case 'module.cancelled':
      return { ...base, liveMetrics: withoutModule(base.liveMetrics, event.module.id) };

    case 'module.failed':
      return {
        ...base,
        liveMetrics: withoutModule(base.liveMetrics, event.module.id),
        log: log(state, event),
      };

    case 'score.provisional':
    case 'score.final':
      return {
        ...base,
        total: base.incomplete ? null : event.total,
        categories: base.incomplete ? [] : event.categories,
        uncalibrated: event.uncalibrated,
        scoresFinal: event.type === 'score.final',
      };

    case 'report.generated':
      return {
        ...base,
        bundleDigest: event.bundle_sha256,
        log: log(state, event),
      };

    case 'run.completed': {
      // A score.final event describes the arithmetic. The subsequent
      // publication or validity decision can still fail.
      const withhold = base.incomplete || !state.scoresFinal
        || event.state !== 'completed' || event.verdict.state === 'invalid';
      return {
        ...base,
        ...(withhold && { total: null, categories: [] }),
        state: event.state,
        verdict: event.verdict.state,
        liveMetrics: new Map(),
        currentModule: null,
        progress: 1,
        log: log(state, event),
      };
    }

    case 'run.invalidated':
      return {
        ...base, state: 'failed', verdict: event.verdict.state, liveMetrics: new Map(), currentModule: null,
        total: null, categories: [],
      };

    default:
      return base;
  }
}

/**
 * The fold itself, exported for its tests. It is pure, and it is where the
 * replay, bounding and ordering rules above actually live - so it is tested
 * directly rather than only through an `EventSource`.
 */
export { reduce as reduceRunView, initial as initialRunView, LOG_LIMIT, TELEMETRY_WINDOW, FLUSH_MS, MAX_PENDING };

export function useRunStream() {
  const [view, dispatch] = useReducer(reduce, initial);
  const [pinnedCycle, setPinnedCycle] = useState<number | null>(null);
  const sourceRef = useRef<EventSource | null>(null);
  const pendingRef = useRef<DarcEvent[]>([]);
  const flushRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const flush = useCallback(() => {
    if (flushRef.current !== null) {
      clearTimeout(flushRef.current);
      flushRef.current = null;
    }
    if (pendingRef.current.length === 0) return;
    const batch = pendingRef.current;
    pendingRef.current = [];
    dispatch({ type: 'events', events: batch });
  }, []);

  const disconnect = useCallback(() => {
    sourceRef.current?.close();
    sourceRef.current = null;
    // Whatever arrived in the last window is still real and still ordered;
    // dropping it would leave the final view a few events short of the run
    // that actually happened.
    flush();
    dispatch({ type: 'connection', connected: false });
  }, [flush]);

  const connect = useCallback(
    function subscribe(runId: string, retry = true) {
      disconnect();
      pendingRef.current = [];
      if (retry) {
        setPinnedCycle(null);
        dispatch({ type: 'reset', runId });
      }

      const source = new EventSource(api.eventsUrl(runId));
      sourceRef.current = source;

      const handle = (raw: MessageEvent<string>) => {
        if (sourceRef.current !== source) return;
        let event: DarcEvent;
        try {
          event = JSON.parse(raw.data) as DarcEvent;
        } catch {
          // A malformed frame must not take down the dashboard; the sequence
          // gap will be visible and a reconnect can recover it.
          return;
        }
        if (event?.run_id !== runId || event.protocol !== PROTOCOL_VERSION || !Number.isSafeInteger(event.seq)) return;
        pendingRef.current.push(event);

        // A terminal event ends the stream, so there is no later flush to wait
        // for. Anything else is coalesced: the run emits samples as fast as the
        // machine produces them, and re-rendering per sample is what this
        // file's own docstring warns turns the observer into load on the
        // machine under test.
        if (event.type === 'run.completed' || event.type === 'run.invalidated') {
          flush();
          return;
        }
        if (pendingRef.current.length >= MAX_PENDING) {
          flush();
          return;
        }
        if (flushRef.current === null) {
          flushRef.current = setTimeout(flush, FLUSH_MS);
        }
      };

      source.onopen = () => {
        if (sourceRef.current === source) dispatch({ type: 'connection', connected: true });
      };
      source.onmessage = handle;
      // The agent names every event, so named listeners are what actually fire;
      // `onmessage` is the fallback for an unnamed frame.
      for (const kind of EVENT_KINDS) {
        source.addEventListener(kind, handle as EventListener);
      }
      source.onerror = () => {
        if (sourceRef.current !== source) return;
        // Ordinary disconnects resume automatically with Last-Event-ID. A
        // 410 for an evicted cursor permanently closes the browser stream.
        // An expired or replaced cookie closes it the same way, and the
        // browser does not say which. Renew the session, then retry once
        // without a cursor. The fold discards any replay overlap and flags
        // gaps. Never loop: a second refusal is final until the operator asks.
        const closed = source.readyState === EventSource.CLOSED;
        dispatch({ type: 'connection', connected: false, closed: closed && !retry });
        if (closed && retry) {
          void api.renewSession().then(() => {
            // Another run, or an unmount, can have replaced this stream.
            if (sourceRef.current === source) subscribe(runId, false);
          });
        }
      };
    },
    [disconnect, flush],
  );

  useEffect(() => () => disconnect(), [disconnect]);

  // Once the run reaches a terminal state there is nothing more to receive.
  useEffect(() => {
    if (view.state === 'completed' || view.state === 'failed' || view.state === 'cancelled') {
      disconnect();
    }
  }, [view.state, disconnect]);

  const measurements = useMeasurements(view, pinnedCycle, setPinnedCycle);
  return { view, ...measurements, connect, disconnect };
}

export function useMeasurements(
  view: RunView,
  pinnedCycle: number | null,
  setPinnedCycle: (cycle: number | null) => void,
) {
  const { byCycle, cycles } = useMemo(() => indexMeasurements(view.results), [view.results]);
  const { finished, cycleWindow, webCapacity, pgbench } = useMemo(() => {
    const latestIndex = Math.max(0, cycles.length - 2);
    const pinnedIndex = pinnedCycle === null ? -1 : cycles.indexOf(pinnedCycle);
    const index = pinnedIndex < 0 ? latestIndex : pinnedIndex;
    const rows = new Map<string, MetricRow>();
    const webCapacity: CycleCapacity[] = [];
    const pgbench: CycleTiming[] = [];
    for (const cycle of cycles.slice(index, index + 2)) {
      for (const result of byCycle.get(cycle)!) {
        if (result.web_capacity) webCapacity.push({ cycle, web: result.web_capacity });
        if (result.pgbench_timing) pgbench.push({ cycle, phases: result.pgbench_timing });
        for (const metric of result.metrics) {
          const row = { ...metric, module: result.module.id, cycle };
          rows.set(metricId(row), row);
        }
      }
    }
    const cycleWindow: CycleWindow | undefined = latestIndex > 0 ? {
      first: cycles[index]!, second: cycles[index + 1]!, index, latestIndex,
      select: next => setPinnedCycle(next === latestIndex ? null : cycles[next] ?? null),
    } : undefined;
    return { finished: [...rows.values()], cycleWindow, webCapacity, pgbench };
  }, [byCycle, cycles, pinnedCycle, setPinnedCycle]);

  // Samples have no cycle on the wire. Keep them visible while browsing,
  // and never visit the run's full history on a sample or telemetry tick.
  const metrics = useMemo(() =>
    [...finished, ...view.liveMetrics.values()].sort((a, b) =>
      a.module.localeCompare(b.module) || a.key.localeCompare(b.key) || (a.cycle ?? Infinity) - (b.cycle ?? Infinity),
    ), [view.liveMetrics, finished]);

  return { metrics, cycleWindow, webCapacity, pgbench };
}
