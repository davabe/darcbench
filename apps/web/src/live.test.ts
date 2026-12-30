import { describe, expect, it } from 'vitest';
import { liveReader, readLiveFrame } from '../../../crates/darcbench-agent/ui/live.mjs';
import { EVENT_KINDS, type DarcEvent } from './types';
import {
  category, moduleCompleted, moduleStarted, moduleWarning, preflightCompleted,
  runCompleted, runCreated, sample, score, telemetry,
} from './test/events';

const run = runCreated(0);
const started = moduleStarted(3);
const done = runCompleted(42);
const points = [category('compute', 850)];
const card = score(40, true, points, 850);
const cases: DarcEvent[] = [
  run,
  { ...run, type: 'run.preflight.started', checks: ['modules.selected'] },
  preflightCompleted(2),
  { ...started, type: 'module.queued' },
  { ...started, type: 'module.preparing' },
  { ...started, type: 'module.warmup' },
  started, sample(4), telemetry(5), moduleWarning(6), moduleCompleted(7),
  { ...started, type: 'module.failed', error: 'Stopped', fatal: false },
  { ...started, type: 'module.cancelled' },
  score(8, false, [], null), card,
  { ...done, type: 'report.generated', formats: ['json'], bundle_sha256: 'sha256:' + '0'.repeat(64), bytes: 12 },
  done,
  { ...done, type: 'run.invalidated' },
  { ...done, type: 'stream.heartbeat', last_seq: 41 },
];

function message(event: DarcEvent, fields = {}) {
  return { type: event.type, lastEventId: String(event.seq), data: JSON.stringify({ ...event, ...fields }) };
}

describe('live frames', () => {
  it('allows a native resume and stops repeated opens without progress', () => {
    const reader = liveReader(run.run_id);
    reader.opened();
    reader.read(message(run));
    reader.opened();
    expect(reader.needsFreshReplay()).toBe(false);
    reader.read(message(started));
    reader.opened();
    reader.read(message(started));
    expect(reader.needsFreshReplay()).toBe(false);
    reader.opened();
    expect(reader.needsFreshReplay()).toBe(true);
  });

  it('accepts every known event, additive fields and the unnamed message fallback', () => {
    expect(cases.map(c => c.type).sort()).toEqual([...EVENT_KINDS].sort());
    for (const event of cases) {
      const raw = message(event, { future: true });
      expect(readLiveFrame(raw, run.run_id)).toEqual({ ...event, future: true });
      expect(readLiveFrame({ ...raw, type: 'message' }, run.run_id)?.seq).toBe(event.seq);
    }
  });

  it('matches the event name and resume ID against the envelope', () => {
    const raw = message(done);
    for (const change of [
      { type: 'module.started' }, { lastEventId: '41' }, { lastEventId: '042' },
      { data: 'null' }, { data: '{' }, { data: '{}' },
    ]) {
      expect(readLiveFrame({ ...raw, ...change }, run.run_id)).toBeNull();
    }
    expect(readLiveFrame(message(run), 'another')).toBeNull();
  });

  it('discards unusable payloads before the event fold or a DOM update', () => {
    for (const raw of [
      message(run, { modules: null }), message(run, { protocol: 'future' }),
      message(preflightCompleted(1), { findings: [null] }),
      message(started, { module: {} }), message(started, { phase: {} }),
      message(sample(4), { value: null }), message(sample(4), { metric_key: false }),
      message(telemetry(5), { cpu_temp_c: 'none' }),
      message(moduleWarning(6), { message: {} }),
      message(moduleCompleted(7), { result: null }),
      message(moduleCompleted(7), { result: { ...moduleCompleted(7).result, metrics: [null] } }),
      message(card, { provisional: true }), message(card, { categories: null }),
      message(card, { total: -1 }), message(card, { categories: [...points, ...points] }),
      message(done, { state: 'running' }), message(done, { final_seq: 43 }),
      message(done, { verdict: {} }), message(done, { verdict: { state: 'future', reasons: [] } }),
    ]) {
      expect(readLiveFrame(raw, run.run_id)).toBeNull();
    }
  });
});
