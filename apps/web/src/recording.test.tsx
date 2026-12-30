import { act, fireEvent, render, screen } from '@testing-library/react';
import { StrictMode } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import App from './App';
import { cycleResult } from './measurements';
import type { SavedReview } from './review';
import { FakeEventSource } from './test/eventSource';
import { moduleCompleted, runCompleted, runCreated, telemetry } from './test/events';

const start = runCreated(0);
const id = start.run_id;
const digest = `sha256:${'8'.repeat(64)}`;

function saved(state: SavedReview['state'] = 'completed'): SavedReview {
  const done = state === 'completed';
  const n = done ? 4 : 0;
  const terminal = { ...runCompleted(599), state, modules_completed: n };
  return {
    schema: 'darcbench.review/1', protocol: start.protocol, run_id: id,
    agent_version: start.agent_version, scoring_model: start.scoring_model, profile: start.profile,
    duration_ms: 60000, started_at: start.ts, state,
    local_verdict: done ? 'custom' : 'invalid', recorded_verdict: terminal.verdict.state,
    events: 600, score_reproduced: true, telemetry_recomputed: true, comparison_facts_checked: false,
    metrics: n, evidence: { sampled_metrics: n, summary_only_metrics: 0 },
    bundle_digest: digest, agent_rss_peak: done ? 32 * 1024 * 1024 : null, agent_rss_missing: done,
    preflight: null,
    results: Array.from({ length: n }, (_, cycle) => ({
      ...cycleResult(moduleCompleted(30).result), cycle, settings: 'initial',
    })),
    telemetry: done ? [{ ...telemetry(57), agent_rss_bytes: 1024 }] : [],
    milestones: [
      start,
      { ...moduleCompleted(82), result: { module: moduleCompleted(82).result.module, status: 'completed' } },
      { ...runCreated(598), type: 'report.generated', formats: ['json', 'html'], bytes: 10, bundle_sha256: digest },
      terminal,
    ],
  };
}

const response = (data: SavedReview) => new Response(JSON.stringify(data));
const request = vi.fn<typeof fetch>();

beforeEach(() => {
  FakeEventSource.instances = [];
  vi.stubGlobal('EventSource', FakeEventSource);
  vi.stubGlobal('fetch', request.mockReset());
  window.history.replaceState({}, '', `/team/lab/#recording=${id}`);
});

afterEach(() => {
  window.history.replaceState({}, '', '/');
});

describe('saved recording', () => {
  it('uses only the cookie and publishes the checked projection at once', async () => {
    let finish!: (v: Response) => void;
    request.mockImplementation(() => new Promise(resolve => { finish = resolve; }));
    render(<StrictMode><App /></StrictMode>);
    expect(screen.queryByText('Start benchmark')).toBeNull();
    expect(request).toHaveBeenCalledTimes(2);
    expect(request.mock.calls[0]![1]!.signal!.aborted).toBe(true);
    const [url, init] = request.mock.calls[1]!;
    expect(url).toBe(`./api/v1/runs/${id}/review`);
    expect(init).toMatchObject({ cache: 'no-store', credentials: 'same-origin', mode: 'same-origin', redirect: 'error' });
    expect(init!.headers).toBeUndefined();
    expect(screen.queryByText('Raw measurements')).toBeNull();
    expect(screen.queryByText('Recorded telemetry')).toBeNull();
    await act(async () => finish(response(saved())));
    expect(screen.getByText('Events').nextElementSibling?.textContent).toBe('600');
    expect(screen.getByText('Recorded verdict').nextElementSibling?.textContent).toBe('local');
    expect(screen.getByText('Local recheck').nextElementSibling?.textContent).toBe('custom');
    expect(screen.getByText('2026-10-13 12:00:00 UTC')).toBeTruthy();
    expect(screen.getByText(digest)).toBeTruthy();
    expect(screen.getByText(/Limited comparison coverage/)).toBeTruthy();
    expect(screen.getByText('Recorded telemetry')).toBeTruthy();
    expect(screen.getByText('Cycle drift')).toBeTruthy();
    expect(screen.queryByText(/Live values/)).toBeNull();
    expect(screen.getByRole('slider').getAttribute('aria-valuetext')).toBe('Cycles 2 and 3');
    fireEvent.click(screen.getByText('Older'));
    expect(screen.getByRole('slider').getAttribute('aria-valuetext')).toBe('Cycles 1 and 2');
    expect(request).toHaveBeenCalledTimes(2);
    expect(FakeEventSource.instances).toHaveLength(0);
  });

  it.each(['failed', 'cancelled'] as const)('shows %s without manufacturing measurements', async state => {
    request.mockResolvedValue(response(saved(state)));
    render(<App />);
    expect((await screen.findByText('Run state')).nextElementSibling?.textContent).toBe(state);
    expect(screen.getByText('No measurements recorded.')).toBeTruthy();
    expect(screen.queryByText('Recorded telemetry')).toBeNull();
  });

  const changes: [string, (data: SavedReview) => void][] = [
    ['wrong run', d => { d.run_id += 'a'; }],
    ['unknown version', d => { d.schema = 'next' as SavedReview['schema']; }],
    ['missing events', d => { d.events--; }],
    ['unknown protocol', d => { d.protocol = 'other'; }],
    ['incomplete results', d => { d.results.pop(); }],
    ['incomplete metrics', d => { d.results[0]!.metrics.pop(); }],
    ['score mismatch', d => { d.score_reproduced = false; }],
    ['different run in chart', d => { d.telemetry[0]!.run_id += 'a'; }],
    ['missing report', d => { d.milestones.splice(-2, 1); }],
    ['bad digest', d => { d.bundle_digest = 'other'; }],
    ['duplicate sequence', d => { d.milestones[1]!.seq = 0; }],
    ['invalid kind', d => { Object.assign(d.milestones[1]!, { type: 'stream.heartbeat' }); }],
    ['incorrect final sequence', d => { Object.assign(d.milestones.at(-1)!, { final_seq: 12 }); }],
    ['missing peak', d => { d.agent_rss_peak = 0; }],
    ['bad estimate', d => { d.results[0]!.metrics[0]!.summary.n = 0; }],
    ['invalid risk', d => { Object.assign(d, { preflight: { risk: 'other' } }); }],
  ];

  it.each(changes)('rejects %s without a partial result or a stream fallback', async (_, induce) => {
    const data = saved();
    induce(data);
    request.mockResolvedValue(response(data));
    render(<App />);
    expect((await screen.findByRole('alert')).textContent).toMatch(/Recording unavailable/);
    expect(screen.queryByText('Raw measurements')).toBeNull();
    expect(request).toHaveBeenCalledTimes(1);
    expect(FakeEventSource.instances).toHaveLength(0);
    expect(screen.getByRole('link', { name: 'Open HTML report' }).getAttribute('href')).toBe(`./api/v1/runs/${id}/report`);
  });

  it('distinguishes a busy agent from a damaged file and waits for an explicit retry', async () => {
    const busy = { code: 'state_busy', message: 'private path' };
    request.mockResolvedValueOnce(new Response(JSON.stringify(busy), { status: 409 }))
      .mockResolvedValueOnce(response(saved()));
    render(<App />);
    expect(await screen.findByText(/The agent is busy/)).toBeTruthy();
    expect(screen.queryByText(/private path|Recording unavailable/)).toBeNull();
    expect(screen.queryByRole('link', { name: 'Open HTML report' })).toBeNull();
    expect(screen.queryByRole('link', { name: 'Download JSON bundle' })).toBeNull();
    expect(request).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByText('Retry recording'));
    expect(await screen.findByText('Recorded result')).toBeTruthy();
    expect(screen.getByRole('link', { name: 'Open HTML report' })).toBeTruthy();
    expect(request).toHaveBeenCalledTimes(2);
    expect(FakeEventSource.instances).toHaveLength(0);
  });

  it('does not accept a response after unmount and retries only by hand', async () => {
    request.mockResolvedValueOnce(new Response('invalid', { status: 409 }))
      .mockResolvedValueOnce(new Response('{')).mockResolvedValueOnce(response(saved()));
    const app = render(<App />);
    fireEvent.click(await screen.findByText('Retry recording'));
    expect(request.mock.calls[0]![1]!.signal!.aborted).toBe(true);
    fireEvent.click(await screen.findByText('Retry recording'));
    expect(await screen.findByText('Recorded result')).toBeTruthy();
    app.unmount();
    expect(request.mock.calls[2]![1]!.signal!.aborted).toBe(true);
    expect(FakeEventSource.instances).toHaveLength(0);
  });

  it.each(['', id.toUpperCase(), id + 'f', '../runs', 'run_123%0A'])('rejects an invalid id %s before any request', value => {
    window.history.replaceState({}, '', `/team/lab/#recording=${value}`);
    render(<App />);
    expect(screen.getByRole('alert').textContent).toContain('Invalid run ID');
    expect(FakeEventSource.instances).toHaveLength(0);
    expect(request).not.toHaveBeenCalled();
  });
});
