import { act, fireEvent, render, screen } from '@testing-library/react';
import { StrictMode } from 'react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { matches, type Peaks } from './peaks';
import { TimelinePanel } from './TimelinePanel';
import type { Timeline, TimeWindow } from './timeline';

const digest = 'sha256:' + 'b'.repeat(64);
const runId = 'run_' + '0'.repeat(32);
const request = vi.fn<typeof fetch>();

function window(first: number, last: number, readings: number, min: number, max: number): TimeWindow {
  return {
    first_ms: first, last_ms: last, ticks: readings, first_cycle: null, last_cycle: null, cycle_ticks: 0,
    cpu_busy_pct: { n: readings, min, max }, cpu_external_busy_pct: { n: readings, min, max },
    partial_margin_ticks: 0, cpu_temp_c: null, cpu_steal_pct: null, cpu_freq_mhz: null,
    cpu_critical_margin_c: null, agent_rss_mib: null,
  };
}

function fixture() {
  const t: Timeline = {
    duration_ms: 10000, window_ms: 5000, ticks: 4, longest_gap: { start_ms: 5000, end_ms: 10000 },
    windows: [window(500, 3000, 2, 4, 6), {
      ...window(5000, 10000, 2, 2, 7), cycle_ticks: 2, first_cycle: 5, last_cycle: 6,
    }],
  };
  const peaks: Peaks = {
    schema: 'darcbench.peaks/1', run_id: runId, bundle_digest: digest, ticks: 4, duration_ms: 10000,
    external_cpu: {
      above_pct: 3, available_ticks: 4, above_ticks: 3, total_groups: 2,
      groups: [
        { first_tick: 0, first_ms: 500, last_tick: 1, last_ms: 3000, max_gap_ms: 2500,
          peak_tick: 1, peak_ms: 3000, peak_pct: 6, peak_cycle: null },
        { first_tick: 3, first_ms: 10000, last_tick: 3, last_ms: 10000, max_gap_ms: 0,
          peak_tick: 3, peak_ms: 10000, peak_pct: 7, peak_cycle: 6 },
      ],
    },
  };
  return { t, peaks };
}

function longRecording() {
  const { t, peaks } = fixture();
  t.windows = [window(0, 511, 512, 0, 7), window(5000, 5008, 9, 0, 9)];
  t.ticks = peaks.ticks = 521;
  t.duration_ms = peaks.duration_ms = 5008;
  t.longest_gap = { start_ms: 511, end_ms: 5000 };
  peaks.external_cpu = {
    above_pct: 3, available_ticks: 521, above_ticks: 261, total_groups: 259,
    groups: Array.from({ length: 256 }, (_, i) => ({
      first_tick: 2*i, last_tick: 2*i, peak_tick: 2*i, peak_pct: 7, first_ms: 2*i, last_ms: 2*i,
      peak_ms: 2*i, peak_cycle: null, max_gap_ms: 0,
    })),
    unlisted_maximum: {
      group_number: 258, group: {
        first_tick: 514, last_tick: 516, peak_tick: 515, peak_pct: 9, first_ms: 5002, last_ms: 5004,
        peak_ms: 5003, peak_cycle: null, max_gap_ms: 1,
      },
    },
  };
  return { t, peaks };
}

describe('detail bound to the full recording', () => {
  it('checks the maximum against the original windows and space for skipped groups', () => {
    const { t, peaks } = longRecording();
    const valid = (p: Peaks) => matches(p, runId, digest, t, 3);
    expect(valid(peaks)).toBe(true);
    for (const edits of [
      { group_number: 256 }, { group_number: 259 }, { group_number: 258.1 },
      { group_number: 260 }, { group: null },
    ]) {
      const changed = structuredClone(peaks);
      Object.assign(changed.external_cpu.unlisted_maximum!, edits);
      expect(valid(changed)).toBe(false);
    }
    for (const edits of [
      { peak_pct: 8.999 }, { peak_pct: 9.001 }, { peak_tick: 516, peak_ms: 5005 },
      { peak_cycle: 0 }, { first_tick: 513 }, { last_tick: 521 }, { max_gap_ms: 0 },
    ]) {
      const changed = structuredClone(peaks);
      Object.assign(changed.external_cpu.unlisted_maximum!.group, edits);
      expect(valid(changed)).toBe(false);
    }
    const missing = structuredClone(peaks);
    delete missing.external_cpu.unlisted_maximum;
    expect(valid(missing)).toBe(false);
    // An equal earlier reading takes priority, including a tie at the cap.
    t.windows[0]!.cpu_external_busy_pct!.max = 9;
    peaks.external_cpu.groups[255]!.peak_pct = 9;
    expect(valid(peaks)).toBe(false);
    delete peaks.external_cpu.unlisted_maximum;
    expect(valid(peaks)).toBe(true);
  });

  it('rejects a mismatched recording, count, range, time, cycle or gap', () => {
    const { t, peaks } = fixture();
    const valid = (p: Peaks) => matches(p, runId, digest, t, 3);
    expect(valid(peaks)).toBe(true);
    for (const edits of [
      { schema: 'later' }, { run_id: 'elsewhere' }, { bundle_digest: 'other' }, { ticks: 8 },
      { duration_ms: 9999 }, { external_cpu: null },
    ]) expect(valid({ ...peaks, ...edits } as Peaks)).toBe(false);
    const e = peaks.external_cpu;
    for (const edits of [
      { above_pct: 0 }, { above_ticks: 4 }, { total_groups: -1 }, { available_ticks: 3 }, { groups: [] },
      { groups: [...e.groups].reverse() }, { groups: [null, null] },
      { groups: [e.groups[0]], total_groups: 1 },
    ]) expect(valid({ ...peaks, external_cpu: { ...e, ...edits } } as Peaks)).toBe(false);
    for (const edits of [
      { first_ms: 1000 }, { peak_tick: 0 }, { peak_tick: 1.1 }, { last_tick: 3 },
      { peak_cycle: 0 }, { peak_ms: 3001 }, { peak_pct: 3 }, { peak_pct: 6.00001 }, { peak_pct: NaN },
      { max_gap_ms: -1 }, { max_gap_ms: 0 }, { max_gap_ms: 2501 },
    ]) {
      const changed = structuredClone(peaks);
      Object.assign(changed.external_cpu.groups[0]!, edits);
      expect(valid(changed)).toBe(false);
    }
    for (const peak_cycle of [4, 7, 5.5, null]) {
      const changed = structuredClone(peaks);
      changed.external_cpu.groups[1]!.peak_cycle = peak_cycle;
      expect(valid(changed)).toBe(false);
    }
  });

  it('allows ties, groups across windows and missing observations', () => {
    const { t, peaks } = fixture();
    const w = t.windows[0]!;
    w.cpu_external_busy_pct = { n: 1, min: 7, max: 7 };
    const e = peaks.external_cpu;
    e.groups = [{ first_tick: 1, first_ms: 3000, last_tick: 2, last_ms: 5000, max_gap_ms: 2000,
      peak_tick: 1, peak_ms: 3000, peak_pct: 7, peak_cycle: null }];
    e.above_ticks = 2;
    e.available_ticks = 3;
    e.total_groups = 1;
    expect(matches(peaks, runId, digest, t, 3)).toBe(true);
    e.groups[0]!.peak_tick = 0;
    expect(matches(peaks, runId, digest, t, 3)).toBe(false);
  });

  it('does not allow a group to bridge unavailable readings in another window', () => {
    const { t, peaks } = fixture();
    t.windows = [window(1000, 1000, 1, 7, 7),
      { ...window(5500, 5500, 1, 0, 0), cpu_external_busy_pct: null }, window(11000, 14000, 4, 0, 5)];
    t.ticks = peaks.ticks = 6;
    t.duration_ms = peaks.duration_ms = 15000;
    t.longest_gap = { start_ms: 5500, end_ms: 11000 };
    const e = peaks.external_cpu;
    e.available_ticks = 5;
    e.above_ticks = 3;
    e.total_groups = 1;
    e.groups = [{ first_tick: 0, first_ms: 1000, last_tick: 2, last_ms: 11000,
      peak_tick: 0, peak_ms: 1000, peak_pct: 7, peak_cycle: null, max_gap_ms: 5500 }];
    expect(matches(peaks, runId, digest, t, 3)).toBe(false);
    t.windows[1]!.cpu_external_busy_pct = { n: 1, min: 6, max: 6 };
    e.available_ticks++;
    expect(matches(peaks, runId, digest, t, 3)).toBe(true);
  });

  it('requires enough unreported ticks to support a bounded prefix', () => {
    const { t, peaks } = fixture();
    t.windows = [window(0, 512, 513, 0, 7)];
    t.ticks = peaks.ticks = 513;
    t.duration_ms = peaks.duration_ms = 512;
    t.longest_gap = { start_ms: 0, end_ms: 1 };
    const e = peaks.external_cpu;
    e.available_ticks = 513;
    e.total_groups = e.above_ticks = 257;
    e.groups = Array.from({ length: 256 }, (_, i) => ({
      first_tick: 2*i, last_tick: 2*i, peak_tick: 2*i, peak_pct: 7, first_ms: 2*i, last_ms: 2*i,
      peak_ms: 2*i, peak_cycle: null, max_gap_ms: 0,
    }));
    expect(matches(peaks, runId, digest, t, 3)).toBe(true);
    e.above_ticks = 256;
    expect(matches(peaks, runId, digest, t, 3)).toBe(false);
  });
});

beforeEach(() => { vi.stubGlobal('fetch', request.mockReset()); });

function signal(value: string) {
  fireEvent.change(screen.getByLabelText('Signal'), { target: { value } });
}

function show(timeline: Timeline) {
  render(<StrictMode><TimelinePanel timeline={timeline} runId={runId} digest={digest} /></StrictMode>);
  signal('cpu_external_busy_pct');
}

function submit(value = '3') {
  fireEvent.input(screen.getByLabelText('Residual CPU above (%)'), { target: { value } });
  fireEvent.click(screen.getByRole('button', { name: 'Find peaks' }));
}

describe('residual CPU query', () => {
  it('jumps to a later maximum by its true group number without requesting more data', async () => {
    const { t, peaks } = longRecording();
    request.mockResolvedValueOnce(Response.json(peaks));
    show(t);
    submit();
    expect(await screen.findByText(/highest reading is in group 258/)).toBeTruthy();
    const peak = screen.getByLabelText('Peak group') as HTMLSelectElement;
    const position = screen.getByLabelText('Time window') as HTMLInputElement;
    expect(peak.options).toHaveLength(257);
    expect(position.value).toBe('0');
    fireEvent.click(screen.getByRole('button', { name: 'Highest peak' }));
    expect(screen.getByRole('status').textContent).toContain('Group 258');
    expect(screen.getByRole('status').textContent).toContain('3 readings from 5.002 to 5.004 s');
    expect(peak.value).toBe('257');
    expect(position.value).toBe('1');
    expect(screen.queryByRole('button', { name: 'Previous peak' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'First peak' }));
    expect(peak.value).toBe('0');
    expect(position.value).toBe('0');
    expect(request).toHaveBeenCalledTimes(1);
  });

  it('does not read until requested and navigates to the exact peak window', async () => {
    const { t, peaks } = fixture();
    request.mockResolvedValueOnce(Response.json(peaks));
    show(t);
    expect(request).not.toHaveBeenCalled();
    submit();
    expect(await screen.findByText(/3 of 4 available readings/)).toBeTruthy();
    expect(request).toHaveBeenCalledTimes(1);
    const [path, init] = request.mock.calls[0]!;
    expect(String(path)).toContain('/runs/' + runId + '/peaks?digest=' + encodeURIComponent(digest) + '&above=3');
    expect(init).toMatchObject({ credentials: 'same-origin', mode: 'same-origin', cache: 'no-store', redirect: 'error' });
    expect(screen.getByRole('status').textContent).toContain('Largest gap 2.5 s');
    fireEvent.click(screen.getByRole('button', { name: 'Next peak' }));
    expect(screen.getByRole('status').textContent).toContain('Cycle 6');
    expect((screen.getByLabelText('Time window') as HTMLInputElement).value).toBe('1');
    fireEvent.click(screen.getByRole('button', { name: 'Previous window' }));
    fireEvent.click(screen.getByRole('button', { name: 'Show peak window' }));
    expect((screen.getByLabelText('Time window') as HTMLInputElement).value).toBe('1');
    fireEvent.change(screen.getByLabelText('Peak group'), { target: { value: '0' } });
    expect((screen.getByLabelText('Time window') as HTMLInputElement).value).toBe('0');
    expect(request).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole('button', { name: 'Highest peak' }));
    expect((screen.getByLabelText('Time window') as HTMLInputElement).value).toBe('1');
    fireEvent.click(screen.getByRole('button', { name: 'Hide results' }));
    expect(screen.queryByText(/available readings/)).toBeNull();
  });

  it('fits a percentage axis without changing the data and clears the overlay when switching fields', async () => {
    const { t, peaks } = fixture();
    request.mockResolvedValueOnce(Response.json(peaks));
    show(t);
    expect(screen.getByText('Scale 0.00–100.00 %')).toBeTruthy();
    expect(screen.queryByText(/Dashed line at/)).toBeNull();
    fireEvent.click(screen.getByLabelText('Fit scale to peak'));
    expect(screen.getByText('Scale 0.000–7.000 %')).toBeTruthy();
    submit();
    expect(await screen.findByText(/Dashed line at 3%/)).toBeTruthy();
    fireEvent.click(screen.getByLabelText('Fit scale to peak'));
    expect(screen.getByText('Scale 0.00–100.00 %')).toBeTruthy();
    expect(screen.getByText(/Dashed line at 3%/)).toBeTruthy();
    fireEvent.click(screen.getByLabelText('Fit scale to peak'));
    signal('cpu_busy_pct');
    expect(screen.queryByText(/Dashed line at/)).toBeNull();
    expect(screen.getByText('Scale 0.00–100.00 %')).toBeTruthy();
    expect(request).toHaveBeenCalledTimes(1);
  });

  it('handles zero matches separately from an absent signal', async () => {
    const { t, peaks } = fixture();
    peaks.external_cpu = { ...peaks.external_cpu, above_pct: 7, above_ticks: 0, total_groups: 0, groups: [] };
    request.mockResolvedValueOnce(Response.json(peaks));
    show(t);
    submit('7');
    expect(await screen.findByText(/0 of 4 available readings/)).toBeTruthy();
    expect(screen.queryByLabelText('Peak group')).toBeNull();
    signal('cpu_temp_c');
    expect(screen.queryByText('Find peaks')).toBeNull();
  });

  it('does not offer a query without recorded residual CPU data', () => {
    const { t } = fixture();
    for (const w of t.windows) w.cpu_external_busy_pct = null;
    show(t);
    expect(screen.queryByText('Find peaks')).toBeNull();
    expect(request).not.toHaveBeenCalled();
  });

  it('drops late responses after an edit, a cancellation or a signal change', async () => {
    const { t, peaks } = fixture();
    show(t);
    for (const action of ['edit', 'cancel', 'switch']) {
      let finish!: (v: Response) => void;
      request.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
      submit();
      const options = request.mock.calls.at(-1)![1]!;
      if (action === 'edit') fireEvent.input(screen.getByLabelText('Residual CPU above (%)'), { target: { value: '4' } });
      if (action === 'cancel') fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
      if (action === 'switch') signal('cpu_busy_pct');
      expect(options.signal?.aborted).toBe(true);
      await act(async () => finish(Response.json(peaks)));
      expect(screen.queryByText(/available readings/)).toBeNull();
    }
  });

  it('keeps private error bodies out of the page and offers a retry', async () => {
    const { t } = fixture();
    show(t);
    for (const [code, expected] of [
      ['state_busy', /agent is busy/i], ['recording_changed', /recording has changed/i],
      ['review_unavailable', /peaks unavailable/i],
    ] as const) {
      request.mockResolvedValueOnce(Response.json({ code, message: 'private-marker' }, { status: 409 }));
      submit();
      expect(await screen.findByText(expected)).toBeTruthy();
      expect(screen.queryByText(/private-marker/)).toBeNull();
    }
  });
});
