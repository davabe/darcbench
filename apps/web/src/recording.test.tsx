import { act, fireEvent, render, screen } from '@testing-library/react';
import { StrictMode } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import App from './App';
import { FakeEventSource } from './test/eventSource';
import { moduleCompleted, runCompleted, runCreated, sample, score, telemetry } from './test/events';
import type { DarcEvent } from './types';
import { MAX_PENDING } from './useRunStream';

const id = runCreated(0).run_id;
const digest = `sha256:${'8'.repeat(64)}`;
function report(seq: number): DarcEvent {
  return { ...runCreated(seq), type: 'report.generated', formats: ['json', 'html'], bytes: 10, bundle_sha256: digest };
}

const source = () => FakeEventSource.instances.at(-1)!;

beforeEach(() => {
  FakeEventSource.instances = [];
  vi.stubGlobal('EventSource', FakeEventSource);
  vi.stubGlobal('fetch', vi.fn());
  window.history.replaceState({}, '', `/team/lab/#recording=${id}`);
});

afterEach(() => {
  window.history.replaceState({}, '', '/');
});

describe('saved recording', () => {
  it('keeps the review separate from live controls and publishes the entire run at once', () => {
    render(<StrictMode><App /></StrictMode>);
    expect(fetch).not.toHaveBeenCalled();
    expect(screen.queryByText('Start benchmark')).toBeNull();
    expect(FakeEventSource.instances[0]?.closed).toBe(true);
    const stream = source();
    expect(new URL(stream.url, location.href).pathname).toBe(`/team/lab/api/v1/runs/${id}/recording`);
    expect(stream.url).not.toContain('?');
    let n = 0;
    act(() => {
      stream.emit(runCreated(n++));
      stream.emit(telemetry(n++));
      for (let cycle = 0; cycle < 4; cycle++) {
        const done = moduleCompleted(n++);
        done.result.cycle = cycle;
        stream.emit(done);
      }
      for (let i = 0; i < MAX_PENDING; ++i) stream.emit(sample(n++));
      stream.emit(score(n++, true, [], null));
      stream.emit(report(n++));
    });
    expect(screen.queryByText('Raw measurements')).toBeNull();
    expect(screen.queryByText('Recorded telemetry')).toBeNull();
    act(() => stream.emit(runCompleted(n++)));
    expect(stream.closed).toBe(true);
    expect(screen.getByText('Events').nextElementSibling?.textContent).toBe(String(n));
    expect(screen.getByText(digest)).toBeTruthy();
    expect(screen.getByText('Recorded telemetry')).toBeTruthy();
    expect(screen.getByText('Cycle drift')).toBeTruthy();
    expect(screen.queryByText(/Live values/)).toBeNull();
    expect(screen.getByRole('slider').getAttribute('aria-valuetext')).toBe('Cycles 2 and 3');
    fireEvent.click(screen.getByText('Older'));
    expect(screen.getByRole('slider').getAttribute('aria-valuetext')).toBe('Cycles 1 and 2');
    expect(fetch).not.toHaveBeenCalled();
    expect(FakeEventSource.instances).toHaveLength(2);
  });

  it.each(['failed', 'cancelled'] as const)('shows %s as recorded even without measurements', state => {
    render(<App />);
    act(() => {
      source().emit(runCreated(0));
      source().emit(score(1, true, [], null));
      source().emit(report(2));
      source().emit({ ...runCompleted(3), state });
    });
    expect(screen.getByText('Run state').nextElementSibling?.textContent).toBe(state);
    expect(screen.getByText('No measurements recorded.')).toBeTruthy();
    expect(screen.queryByText('Recorded telemetry')).toBeNull();
  });

  it.each([
    ['gap', () => source().emit(sample(2))],
    ['duplicate', () => source().emit(runCreated(0))],
    ['second start', () => source().emit(runCreated(1))],
    ['unknown protocol', () => source().emit({ ...sample(1), protocol: 'next' })],
    ['different run', () => source().emit({ ...sample(1), run_id: id + 'a' })],
    ['bad id', () => source().emitRaw('module.sample', JSON.stringify(sample(1)), '2')],
    ['bad kind', () => source().emitRaw('module.completed', JSON.stringify(sample(1)), '1')],
    ['invalid JSON', () => source().emitRaw('module.completed', '{', '1')],
    ['missing report', () => source().emit(runCompleted(1))],
    ['missing score', () => source().emit(report(1))],
    ['incorrect final sequence', () => {
      source().emit(score(1, true, [], null));
      source().emit(report(2));
      source().emit({ ...runCompleted(3), final_seq: 5 });
    }],
    ['disconnected', () => source().onerror!()],
  ] as const)('stops on %s and does not automatically subscribe again', (_, induce) => {
    render(<App />);
    act(() => {
      source().emit(runCreated(0));
      induce();
    });
    expect(screen.getByRole('alert').textContent).toMatch(/Recording unavailable/);
    expect(screen.queryByText('Raw measurements')).toBeNull();
    expect(source().closed).toBe(true);
    expect(FakeEventSource.instances).toHaveLength(1);
    expect(screen.getByRole('link', { name: 'Open HTML report' }).getAttribute('href')).toBe(`./api/v1/runs/${id}/report`);
  });

  it('resets on manual retry and ignores late messages on the previous stream', () => {
    const app = render(<App />);
    const stale = source();
    act(() => {
      stale.emit(runCreated(0));
      stale.onerror!();
    });
    fireEvent.click(screen.getByText('Retry recording'));
    act(() => {
      stale.emit(runCompleted(3));
      stale.onerror!();
      source().emit(runCreated(0));
    });
    expect(source().closed).toBe(false);
    expect(screen.queryByRole('alert')).toBeNull();
    expect(screen.queryByText('Recorded result')).toBeNull();
    app.unmount();
    expect(source().closed).toBe(true);
    expect(fetch).not.toHaveBeenCalled();
  });

  it.each(['', id.toUpperCase(), id + 'f', '../runs', 'run_123%0A'])('rejects an invalid id %s before any request', value => {
    window.history.replaceState({}, '', `/team/lab/#recording=${value}`);
    render(<App />);
    expect(screen.getByRole('alert').textContent).toContain('Invalid run ID');
    expect(FakeEventSource.instances).toHaveLength(0);
    expect(fetch).not.toHaveBeenCalled();
  });
});
