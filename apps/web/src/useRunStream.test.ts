import { FakeEventSource } from './test/eventSource';
import { act, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  FLUSH_MS,
  initialRunView,
  LOG_LIMIT,
  MAX_PENDING,
  reduceRunView,
  TELEMETRY_WINDOW,
  useRunStream,
} from './useRunStream';
import type { RunView } from './useRunStream';
import type { DarcEvent } from './types';
import { EVENT_KINDS } from './types';
import {
  category,
  metric,
  moduleCompleted,
  moduleStarted,
  moduleWarning,
  preflightCompleted,
  runCompleted,
  runCreated,
  sample,
  score,
  telemetry,
} from './test/events';

function fold(events: DarcEvent[], from: RunView = reduceRunView(initialRunView, { type: 'reset', runId: 'run_x' })) {
  return reduceRunView(from, { type: 'events', events });
}

describe('the event fold', () => {
  it('retains the measured estimates and comparison settings without keeping raw traces', () => {
    const wire = moduleCompleted(0);
    const metric = wire.result.metrics[0]!;
    const estimate = { ...metric.summary, ci95: [81, 103] as [number, number] };
    const reading = { ...metric, summary: estimate, samples: [{ value: 123 }], detail: 'raw measurements' };
    wire.result.metrics = [reading];
    wire.result.context = {
      threads: 8, plan: { l2_bytes: 123456, scratch: 'fixture data' },
      calibration_probes: { iterations: [123] },
    };
    const view = fold([wire]);
    const result = view.results[0]!;
    expect(result.metrics).toEqual([{
      key: metric.key, direction: metric.direction, unit: metric.unit, value: metric.value,
      summary: { n: estimate.n, cv: estimate.cv, ci95: estimate.ci95 },
    }]);
    expect(result.settings).toContain('123456');
    expect(result).not.toHaveProperty('context');
    expect(result.settings).not.toContain('fixture data');
    expect(wire.result.metrics[0]).toBe(reading);
    expect(wire.result.context).toHaveProperty('calibration_probes');
  });

  it('follows a run from creation to its verdict', () => {
    const view = fold([
      runCreated(0),
      preflightCompleted(1),
      moduleStarted(2),
      sample(3, { value: 110 }),
      moduleCompleted(4),
      score(5, true, [category('compute', 900)], 900),
      runCompleted(6),
    ]);

    expect(view.state).toBe('completed');
    expect(view.profile).toBe('quick');
    expect(view.moduleTotal).toBe(2);
    expect(view.preflight?.risk).toBe('heavy_load');
    expect(view.results).toHaveLength(1);
    expect(view.total).toBe(900);
    expect(view.scoresFinal).toBe(true);
    expect(view.verdict).toBe('local');
    expect(view.progress).toBe(1);
    expect(view.lastSeq).toBe(6);
  });

  it('keeps readings but withdraws final arithmetic on interruption or invalidation', () => {
    const state = fold([runCreated(0), moduleCompleted(1), score(2, true, [category('compute', 927)], 927)]);
    const done = runCompleted(3);
    const verdict = { ...done.verdict, state: 'invalid' as const };
    for (const last of [
      { ...done, state: 'cancelled' as const },
      { ...done, state: 'failed' as const },
      { ...done, verdict },
      { ...done, type: 'run.invalidated' as const, verdict },
    ]) {
      const final = fold([last], state);
      expect(final.total).toBeNull();
      expect(final.categories).toEqual([]);
      expect(final.scoresFinal).toBe(true);
      expect(final.results).toBe(state.results);
      expect(state.total).toBe(927);
    }
  });

  // The reconnect guarantee: EventSource resends from Last-Event-ID, and a
  // tail delivered twice must not count twice.
  it('ignores events it has already folded', () => {
    const events = [runCreated(0), moduleCompleted(1), moduleWarning(2)];
    const once = fold(events);
    const twice = reduceRunView(once, { type: 'events', events });

    expect(twice).toBe(once);
    expect(twice.results).toHaveLength(1);
    expect(twice.log).toHaveLength(once.log.length);
  });

  it('shows warm-up activity without charting it as a result', () => {
    const view = fold([sample(0, { warmup: true, progress: 0.2 })]);

    expect(view.liveMetrics.size).toBe(0);
    expect(view.progress).toBe(0.2);
  });

  it('keeps only the latest live value per metric', () => {
    const view = fold([sample(0, { value: 1 }), sample(1, { value: 2 }), sample(2, { key: 'other', value: 3 })]);

    expect(view.liveMetrics.size).toBe(2);
    expect([...view.liveMetrics.values()].find((row) => row.key === 'hash.single')?.value).toBe(2);
  });

  it('keeps listening for the terminal verdict when preflight blocks the run', () => {
    const view = fold([runCreated(0), preflightCompleted(1, false)]);

    expect(view.state).toBe('finalizing');
    expect(view.preflight?.passed).toBe(false);
    expect(view.log.at(-1)?.severity).toBe('error');
    expect(view.log.at(-1)?.text).toContain('BLOCKED');
  });

  it('marks provisional scores as provisional', () => {
    const view = fold([score(0, false, [category('compute', 500)], 500)]);

    expect(view.scoresFinal).toBe(false);
    expect(view.uncalibrated).toBe(true);
  });

  it('clears provisional scores when the final card is absent or the stream skips a frame', () => {
    const points = [category('compute', 850)];
    const provisional = fold([score(0, false, points, 800)]);
    const missing = fold([runCompleted(1)], provisional);
    expect(missing).toMatchObject({ total: null, categories: [], scoresFinal: false });
    const gap = fold([sample(2)], provisional);
    expect(gap).toMatchObject({ total: null, categories: [], incomplete: true });
    const final = fold([score(3, true, points, 950), runCompleted(4)], gap);
    expect(final).toMatchObject({ total: null, categories: [], incomplete: true, scoresFinal: true });
    expect(provisional.total).toBe(800);
  });

  it('keeps gaps in the visible memory and load series independent', () => {
    const missing = { load1: false, memory: false, swap: true };
    const view = fold([
      { ...telemetry(0), procfs: { ...missing, load1: true }, load1: 0 },
      { ...telemetry(1), procfs: { ...missing, memory: true }, mem_used_bytes: 0 },
    ]);
    expect(view.telemetry[0]).toMatchObject({ load1: 0, memTotal: null, memUsed: null });
    expect(view.latest).toMatchObject({ load1: null, memUsed: 0 });
  });

  it('separates missing host counters from cgroup usage', () => {
    const view = fold([{ ...telemetry(0), cpu_unavailable: true,
      cgroup_cpu: { usage_usec: 4200, elapsed_usec: 2000, throttled_periods: 3 } }]);
    expect(view.latest).toMatchObject({ cpuBusy: null, cpuExternal: null, cpuSteal: null,
      cgroupCpus: 2.1, throttledPeriods: 3 });
    const partial = fold([{ ...telemetry(1, 7), cpu_external_unavailable: true }]);
    expect(partial.latest).toMatchObject({ cpuBusy: 7, cpuExternal: null });
  });

  it('keeps agent RSS independent of host memory and preserves sampled peaks beyond the chart', () => {
    const first = { ...telemetry(0), agent_rss_bytes: 2048, procfs: { load1: true, memory: false, swap: false } };
    const view = fold([first]);
    expect(view.latest).toMatchObject({ memUsed: null, agentRssBytes: 2048 });
    const later = fold(Array.from({ length: TELEMETRY_WINDOW }, (_, i) =>
      ({ ...telemetry(i + 1), agent_rss_bytes: 1024 })), view);
    expect(later.telemetry[0]?.agentRssBytes).toBe(1024);
    expect(later).toMatchObject({ agentRssPeakBytes: 2048, agentRssMissing: false });
    const gap = fold([telemetry(TELEMETRY_WINDOW + 1)], later);
    expect(gap.latest?.agentRssBytes).toBeNull();
    expect(gap).toMatchObject({ agentRssPeakBytes: 2048, agentRssMissing: true });
    const next = reduceRunView(gap, { type: 'reset', runId: 'run_y' });
    expect(next).toMatchObject({ agentRssPeakBytes: null, agentRssMissing: false });
  });

  it.each([undefined, 0, -1024, 1025, 2 ** 53, NaN])('rejects unavailable or malformed agent RSS (%s)', rss => {
    const view = fold([{ ...telemetry(0), agent_rss_bytes: rss }]);
    expect(view.latest?.agentRssBytes).toBeNull();
    expect(view).toMatchObject({ agentRssPeakBytes: null, agentRssMissing: true });
    const later = fold([{ ...telemetry(1), agent_rss_bytes: 4096 }], view);
    expect(later).toMatchObject({ agentRssPeakBytes: 4096, agentRssMissing: true });
  });

  it('retains source and alarm flags only on the tick reporting them', () => {
    const coverage = { channels: 12, alarm: true, at_max: false };
    const view = fold([
      { ...telemetry(0), cpu_core_coverage: coverage, cpu_critical_margin_partial: true },
      telemetry(1),
    ]);
    expect(view.telemetry[0]).toMatchObject({ coreCoverage: coverage, partialThermals: true });
    expect(view.latest?.coreCoverage).toBeUndefined();
  });

  it(`bounds telemetry to the last ${TELEMETRY_WINDOW} points`, () => {
    const events = Array.from({ length: TELEMETRY_WINDOW + 20 }, (_, seq) => telemetry(seq, seq));
    const view = fold(events);

    expect(view.telemetry).toHaveLength(TELEMETRY_WINDOW);
    expect(view.telemetry[0]?.cpuBusy).toBe(20);
    expect(view.latest?.cpuBusy).toBe(TELEMETRY_WINDOW + 19);
  });

  it(`bounds the log to the last ${LOG_LIMIT} lines`, () => {
    const events = Array.from({ length: LOG_LIMIT + 50 }, (_, seq) => moduleWarning(seq));
    const view = fold(events);

    expect(view.log).toHaveLength(LOG_LIMIT);
    expect(view.log[0]?.seq).toBe(50);
    expect(view.log.at(-1)?.seq).toBe(LOG_LIMIT + 49);
  });

  it('starts every run from a clean slate', () => {
    const finished = fold([runCreated(0), moduleCompleted(1), runCompleted(2)]);
    const next = reduceRunView(finished, { type: 'reset', runId: 'run_y' });

    expect(next.runId).toBe('run_y');
    expect(next.state).toBe('created');
    expect(next.results).toHaveLength(0);
    expect(next.lastSeq).toBe(-1);
    // A shared Map would let one run's live values leak into the next.
    expect(next.liveMetrics).not.toBe(initialRunView.liveMetrics);
  });
});

describe('useRunStream', () => {
  beforeEach(() => {
    FakeEventSource.instances = [];
    vi.stubGlobal('EventSource', FakeEventSource);
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  function connected() {
    const hook = renderHook(() => useRunStream());
    act(() => hook.result.current.connect(runCreated(0).run_id));
    const source = FakeEventSource.instances.at(-1)!;
    return { hook, source };
  }

  it('subscribes to the run’s event URL and to every named event kind', () => {
    const { source } = connected();

    expect(source.url).toBe(`./api/v1/runs/${runCreated(0).run_id}/events`);
    expect([...source.listeners.keys()].sort()).toEqual([...EVENT_KINDS].sort());
  });

  // The observer-overhead rule: one render per window, not one per sample.
  it('pools events and applies them once per flush window', () => {
    const { hook, source } = connected();

    act(() => {
      source.emit(runCreated(0));
      source.emit(sample(1));
      source.emit(sample(2));
    });
    expect(hook.result.current.view.lastSeq).toBe(-1);

    act(() => vi.advanceTimersByTime(FLUSH_MS));
    expect(hook.result.current.view.lastSeq).toBe(2);
  });

  it(`flushes without waiting once ${MAX_PENDING} events are pooled`, () => {
    const { hook, source } = connected();

    act(() => {
      for (let seq = 0; seq < MAX_PENDING; seq += 1) source.emit(sample(seq));
    });
    expect(hook.result.current.view.lastSeq).toBe(MAX_PENDING - 1);
  });

  it('applies a terminal event at once and closes the stream', () => {
    const { hook, source } = connected();

    act(() => {
      source.emit(runCreated(0));
      source.emit(runCompleted(1));
    });

    expect(hook.result.current.view.state).toBe('completed');
    expect(source.closed).toBe(true);
    expect(hook.result.current.view.connected).toBe(false);
  });

  it('drops a malformed frame and keeps going', () => {
    const { hook, source } = connected();

    act(() => {
      source.emitRaw('module.sample', '{not json');
      source.emit(runCreated(0));
      vi.advanceTimersByTime(FLUSH_MS);
    });

    expect(hook.result.current.view.lastSeq).toBe(0);
    expect(hook.result.current.view.state).toBe('preflight');
  });

  it('reports the connection, and leaves reconnection to EventSource', () => {
    const { hook, source } = connected();

    act(() => source.onopen?.());
    expect(hook.result.current.view.connected).toBe(true);

    act(() => source.onerror?.());
    expect(hook.result.current.view.connected).toBe(false);
    // Closing on error would discard the Last-Event-ID recovery path.
    expect(source.closed).toBe(false);
  });

  it('replays a permanently closed cursor once and warns if a gap remains', async () => {
    const { hook, source } = connected();
    await act(async () => {
      source.emit(runCreated(0));
      source.readyState = FakeEventSource.CLOSED;
      source.onerror?.();
    });
    const replay = FakeEventSource.instances.at(-1)!;
    expect(replay).not.toBe(source);
    expect(replay.url).toBe(source.url);
    act(() => replay.emit(runCompleted(10)));
    expect(hook.result.current.view.state).toBe('completed');
    expect(hook.result.current.view.incomplete).toBe(true);
  });

  it('stops retrying a permanently unavailable stream', async () => {
    const { hook } = connected();
    for (let index = 0; index < 2; index++) {
      const current = FakeEventSource.instances.at(-1)!;
      current.readyState = FakeEventSource.CLOSED;
      await act(async () => current.onerror?.());
    }
    expect(FakeEventSource.instances).toHaveLength(2);
    expect(hook.result.current.view.streamClosed).toBe(true);
  });

  it('does not revive a stream replaced while the session was being renewed', async () => {
    const { hook, source } = connected();
    source.readyState = FakeEventSource.CLOSED;
    await act(async () => {
      source.onerror?.();
      hook.result.current.connect('run_other');
    });
    expect(FakeEventSource.instances.map((item) => item.url.includes('run_other'))).toEqual([false, true]);
    expect(FakeEventSource.instances.at(-1)?.closed).toBe(false);
  });

  it('replaces live values with final results, removing withheld measurements', () => {
    const { hook, source } = connected();

    act(() => {
      source.emit(sample(0, { key: 'hash.single', value: 99 }));
      source.emit(sample(1, { key: 'live.only', value: 5 }));
      source.emit(moduleCompleted(2));
      vi.advanceTimersByTime(FLUSH_MS);
    });

    const metrics = hook.result.current.metrics;
    expect(metrics.map((m) => m.key)).toEqual(['hash.single']);
    expect(metrics[0]?.value).toBe(120);
    expect('summary' in metrics[0]!).toBe(true);
  });

  it('preserves shared keys across modules and cycles, even during a new live sample', () => {
    const { hook, source } = connected();
    const completed = (seq: number, id: string, cycle: number) => {
      const event = moduleCompleted(seq, [metric('startup.cold', seq + 1)]);
      event.result.module.id = id;
      event.result.cycle = cycle;
      return event;
    };
    act(() => {
      source.emit(completed(0, 'runtime.node', 0));
      source.emit(completed(1, 'runtime.php', 0));
      source.emit({ ...sample(2, { key: 'startup.cold' }), module: 'runtime.node' });
      vi.advanceTimersByTime(FLUSH_MS);
    });
    expect(hook.result.current.metrics.map((row) => row.cycle)).toEqual([0, null, 0]);
    act(() => {
      source.emit(completed(3, 'runtime.node', 1));
      source.emit(sample(4));
      source.emit({ ...moduleStarted(5), type: 'module.failed', error: 'failed', fatal: false });
      vi.advanceTimersByTime(FLUSH_MS);
    });
    expect(hook.result.current.metrics.map((row) => [row.module, row.cycle, row.value])).toEqual([
      ['runtime.node', 0, 1], ['runtime.node', 1, 4], ['runtime.php', 0, 2],
    ]);
  });

  it('bounds the displayed history and reuses finished rows while samples arrive', () => {
    const { hook, source } = connected();
    const count = 1000;
    act(() => {
      for (let i = 0; i < count; i++) {
        const event = moduleCompleted(i);
        event.result.cycle = i;
        source.emit(event);
      }
      vi.advanceTimersByTime(FLUSH_MS);
    });
    const finished = hook.result.current.metrics;
    expect(finished).toHaveLength(2);
    expect(finished.map(row => row.cycle)).toEqual([count - 2, count - 1]);
    expect(hook.result.current.view.results).toHaveLength(count);
    act(() => {
      source.emit(sample(count));
      vi.advanceTimersByTime(FLUSH_MS);
    });
    const rows = hook.result.current.metrics;
    expect(rows.map(row => row.cycle)).toEqual([count - 2, count - 1, null]);
    expect(rows[0]).toBe(finished[0]);
    expect(rows[1]).toBe(finished[1]);
  });

  it('follows the latest measurements again when switching runs', () => {
    const { hook, source } = connected();
    function replay(stream: FakeEventSource, runId: string) {
      for (let cycle = 0; cycle < 3; cycle++) {
        const event = moduleCompleted(cycle);
        event.result.cycle = cycle;
        stream.emit({ ...event, run_id: runId });
      }
      vi.advanceTimersByTime(FLUSH_MS);
    }
    act(() => replay(source, runCreated(0).run_id));
    act(() => hook.result.current.cycleWindow!.select(0));
    expect(hook.result.current.metrics.map(row => row.cycle)).toEqual([0, 1]);
    act(() => hook.result.current.connect('run_other'));
    act(() => replay(FakeEventSource.instances.at(-1)!, 'run_other'));
    expect(hook.result.current.metrics.map(row => row.cycle)).toEqual([1, 2]);
  });

  it('ignores foreign frames and flags a missing sequence', () => {
    const { hook, source } = connected();
    act(() => {
      source.emit({ ...runCompleted(0), run_id: 'another' });
      source.emit({ ...runCompleted(0), protocol: 'future' });
      source.emit(runCreated(1));
      vi.advanceTimersByTime(FLUSH_MS);
    });
    expect(hook.result.current.view.incomplete).toBe(true);
    expect(hook.result.current.view.verdict).toBeNull();
    expect(source.closed).toBe(false);
  });

  it('waits for the final score and verdict after a failed preflight', () => {
    const { hook, source } = connected();
    act(() => {
      source.emit(runCreated(0));
      source.emit(preflightCompleted(1, false));
      vi.advanceTimersByTime(FLUSH_MS);
    });
    expect(source.closed).toBe(false);
    act(() => {
      source.emit(score(2, true, [], null));
      source.emit({ ...runCompleted(3), state: 'failed' });
    });
    expect(hook.result.current.view.state).toBe('failed');
    expect(hook.result.current.view.scoresFinal).toBe(true);
    expect(source.closed).toBe(true);
  });

  it('closes the stream on unmount', () => {
    const { hook, source } = connected();
    hook.unmount();
    expect(source.closed).toBe(true);
  });
});
