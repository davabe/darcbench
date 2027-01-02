import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

import { api, ApiError } from './api';
import { RunComparisonPanel } from './comparison';
import type { MetricDelta, RunComparison, RunListEntry } from './types';

vi.mock('./api', async (importOriginal) => {
  const original = await importOriginal<typeof import('./api')>();
  return { ...original, api: { ...original.api, savedRuns: vi.fn(), compare: vi.fn() } };
});

const runs = vi.mocked(api.savedRuns);
const page = (runs: RunListEntry[], next: string | null = null, skipped = 0) => ({ runs, next, skipped });
const compare = vi.mocked(api.compare);

function run(id: string, finishedAt: string, overrides: Partial<RunListEntry> = {}): RunListEntry {
  return {
    run_id: id,
    profile: 'standard',
    state: 'completed',
    created_at: finishedAt,
    finished_at: finishedAt,
    modules: ['cpu.mixed'],
    progress: 1,
    total_score: 900,
    result_state: 'local',
    ...overrides,
  };
}

function delta(metric_key: string, ratio: number, baseline = 100, candidate = 100): MetricDelta {
  return { module: 'cpu.mixed', metric_key, unit: 'MB/s', baseline, candidate, ratio, change_available: true };
}

function comparison(overrides: Partial<RunComparison> = {}): RunComparison {
  const base = {
    profile: 'standard',
    workload_profile: 'standard',
    cycle_target_minutes: null,
    uncalibrated: true,
    total_is_standard: true,
    scoring_model: 'dbs/0.2.0-dev',
    result_state: 'self_reported' as const,
  };
  return {
    baseline: { ...base, run_id: 'run_old', finished_at: '2026-10-01T00:00:00Z', total_score: 1000 },
    candidate: { ...base, run_id: 'run_new', finished_at: '2026-10-02T00:00:00Z', total_score: 900 },
    comparable: true,
    comparability_status: 'comparable',
    incomparable_reasons: [],
    comparability_unknown_reasons: [],
    web_latency: { baseline: null, candidate: null },
    metrics: [],
    unmatched: [],
    ...overrides,
  };
}

const HISTORY = [
  run('run_old', '2026-10-01T00:00:00Z'),
  run('run_new', '2026-10-02T00:00:00Z'),
  run('run_live', '2026-10-03T00:00:00Z', { state: 'running', finished_at: null }),
];

function select(label: string) {
  return screen.getByLabelText(label) as HTMLSelectElement;
}

async function renderWithHistory(history: RunListEntry[] = HISTORY) {
  runs.mockResolvedValue(page(history));
  render(<RunComparisonPanel completedRunId={null} />);
  await waitFor(() => expect(screen.queryByText(/Reading the run history/)).toBeNull());
  // The history arriving starts a chain: default selection, then the effect
  // that clears any comparison for the old pair. A browser runs that chain
  // before it dispatches the next click; a test has to let it finish.
  await act(async () => {});
}

beforeEach(() => {
  runs.mockReset();
  compare.mockReset();
});

describe('the run picker', () => {
  it('explains that a comparison needs two finished runs', async () => {
    await renderWithHistory([]);
    expect(screen.getByText(/No finished runs recorded yet/)).toBeTruthy();
    expect(screen.queryByRole('link', { name: /Review/ })).toBeNull();
  });

  it('names the one run there is', async () => {
    await renderWithHistory([run('run_only', '2026-10-01T00:00:00Z')]);
    expect(screen.getByText(/One finished run recorded/).textContent).toContain('run_only');
    const link = screen.getByRole('link', { name: 'Review recording' });
    expect(link.getAttribute('href')).toBe('./#recording=run_only');
    expect(link.getAttribute('target')).toBe('_blank');
    expect(link.getAttribute('rel')).toBe('noreferrer');
  });

  it('defaults to the newest run as candidate and the one before as baseline', async () => {
    await renderWithHistory();

    expect(select('Candidate').value).toBe('run_new');
    expect(select('Baseline').value).toBe('run_old');
    expect(screen.getByRole('link', { name: 'Review baseline' }).getAttribute('href')).toBe('./#recording=run_old');
    expect(screen.getByRole('link', { name: 'Review candidate' }).getAttribute('href')).toBe('./#recording=run_new');
  });

  it('offers only runs that have finished', async () => {
    await renderWithHistory();

    const offered = Array.from(select('Baseline').options).map((option) => option.value);
    expect(offered).toEqual(['run_new', 'run_old']);
  });

  it('will not compare a run with itself', async () => {
    await renderWithHistory();

    fireEvent.change(select('Baseline'), { target: { value: 'run_new' } });

    expect((screen.getByRole('button', { name: 'Compare' }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByText(/the same run/)).toBeTruthy();
    expect(screen.getByRole('link', { name: /Review/ }).getAttribute('href')).toBe('./#recording=run_new');
  });

  it('shows the history failure and lets the operator retry', async () => {
    runs.mockRejectedValueOnce(new ApiError('boom', 'internal', 500)).mockResolvedValueOnce(page(HISTORY));
    render(<RunComparisonPanel completedRunId={null} />);

    await screen.findByText(/could not be read/);
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));

    await waitFor(() => expect(select('Candidate').value).toBe('run_new'));
    expect(runs).toHaveBeenCalledTimes(2);
  });

  it('refetches the history when a run completes, and not otherwise', async () => {
    runs.mockResolvedValue(page(HISTORY));
    const { rerender } = render(<RunComparisonPanel completedRunId={null} />);
    await waitFor(() => expect(runs).toHaveBeenCalledTimes(1));

    rerender(<RunComparisonPanel completedRunId={null} />);
    rerender(<RunComparisonPanel completedRunId="run_new" />);

    await waitFor(() => expect(runs).toHaveBeenCalledTimes(2));
  });
});

describe('saved history pages', () => {
  const latest = [run('run_5', '2026-10-05T00:00:00Z'), run('run_4', '2026-10-04T00:00:00Z')];
  const middle = [run('run_3', '2026-10-03T00:00:00Z'), run('run_2', '2026-10-02T00:00:00Z')];
  const oldest = [run('run_1', '2026-10-01T00:00:00Z')];

  it('distinguishes IDs even when both ends and all other labels coincide', async () => {
    const ids = ['1' + '0'.repeat(15) + '2', '2' + '0'.repeat(15) + '2', '3' + '0'.repeat(15) + '3']
      .map(s => 'run_' + '0'.repeat(15) + s);
    await renderWithHistory(ids.map(id => run(id, '2026-10-01T00:00:00Z')));
    const options = Array.from(select('Baseline').options);
    expect(options.map(o => o.title)).toEqual(ids);
    expect(options[0]?.textContent).toMatch(/^#1 · run_/);
    expect(options[1]?.textContent).toMatch(/^#2 · run_/);
    expect(options[2]?.textContent).toMatch(/^…00000003/);
    fireEvent.change(select('Candidate'), { target: { value: ids[2] } });
    expect(screen.getByText('Selected run IDs').parentElement?.textContent).toContain(ids[2]);
    expect(screen.getByRole('link', { name: 'Review candidate' }).getAttribute('href')).toBe('./#recording=' + ids[2]);
  });

  it('keeps a pair across pages with only the two extra choices and can drop both', async () => {
    runs.mockResolvedValueOnce(page(latest, 'first')).mockResolvedValueOnce(page(middle, 'second'))
      .mockResolvedValueOnce(page(oldest)).mockResolvedValueOnce(page(middle, 'second'));
    render(<RunComparisonPanel completedRunId={null} />);
    const next = await screen.findByRole('button', { name: 'Older runs' });
    const previous = screen.getByRole<HTMLButtonElement>('button', { name: 'Newer runs' });
    expect(previous.disabled).toBe(true);
    fireEvent.click(next);
    await screen.findByText(/Page 2 · 2/);
    expect(runs).toHaveBeenLastCalledWith('first');
    expect(select('Candidate').value).toBe('run_5');
    expect(select('Baseline').value).toBe('run_4');
    expect(select('Baseline').options).toHaveLength(4);
    fireEvent.change(select('Baseline'), { target: { value: 'run_2' } });
    fireEvent.click(next);
    await screen.findByText(/Page 3 · 1/);
    expect(runs).toHaveBeenLastCalledWith('second');
    expect(select('Baseline').options).toHaveLength(3);
    expect(select('Baseline').value).toBe('run_2');
    expect(select('Candidate').value).toBe('run_5');
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'Older runs' }).disabled).toBe(true);
    fireEvent.change(select('Baseline'), { target: { value: 'run_1' } });
    expect(screen.getByRole('link', { name: 'Review baseline' }).getAttribute('href')).toBe('./#recording=run_1');
    compare.mockResolvedValue(comparison());
    fireEvent.click(screen.getByRole('button', { name: 'Compare' }));
    await waitFor(() => expect(compare).toHaveBeenCalledWith('run_1', 'run_5'));
    fireEvent.click(previous);
    await screen.findByText(/Page 2 · 2/);
    expect(runs).toHaveBeenLastCalledWith('first');
    fireEvent.click(screen.getByRole('button', { name: 'Use this page only' }));
    await waitFor(() => expect(select('Baseline').value).toBe('run_2'));
    expect(select('Candidate').value).toBe('run_3');
    expect(select('Baseline').options).toHaveLength(2);
  });

  it('allows an empty page and a single selection to lead to a usable pair', async () => {
    runs.mockResolvedValueOnce(page([], 'one', 3)).mockResolvedValueOnce(page(oldest, 'two'))
      .mockResolvedValueOnce(page([run('run_0', '2026-09-30T00:00:00Z', { durability_unconfirmed: true })]));
    render(<RunComparisonPanel completedRunId={null} />);
    await screen.findByText(/Skipped 3 unavailable entries/);
    expect(screen.queryByText(/No finished runs recorded yet/)).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Older runs' }));
    await screen.findByText(/One run available here/);
    fireEvent.click(screen.getByRole('button', { name: 'Older runs' }));
    await waitFor(() => expect(select('Candidate').value).toBe('run_1'));
    expect(select('Baseline').value).toBe('run_0');
    expect(screen.getByRole('alert').textContent).toContain('storage sync');
    expect(select('Baseline').selectedOptions[0]!.textContent).toContain('storage sync unconfirmed');
  });

  it('retains the last good page on failure and ignores a stale response after refresh', async () => {
    let resolve!: (result: ReturnType<typeof page>) => void;
    runs.mockResolvedValueOnce(page(latest, 'first')).mockRejectedValueOnce(new Error('Page unavailable'))
      .mockReturnValueOnce(new Promise(done => { resolve = done; })).mockResolvedValueOnce(page(oldest));
    render(<RunComparisonPanel completedRunId={null} />);
    const next = await screen.findByRole('button', { name: 'Older runs' });
    fireEvent.click(next);
    expect((await screen.findByRole('alert')).textContent).toContain('Page unavailable');
    expect(select('Candidate').value).toBe('run_5');
    fireEvent.click(next);
    expect(select('Candidate').disabled).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Refresh history' }));
    await screen.findByText(/One finished run recorded/);
    await act(async () => { resolve(page(middle)); });
    expect(screen.getByRole('link', { name: 'Review recording' }).getAttribute('href')).toBe('./#recording=run_1');
    expect(screen.queryByRole('navigation')).toBeNull();
  });

  it('refuses a repeated cursor without discarding the current selection', async () => {
    runs.mockResolvedValueOnce(page(latest, 'first')).mockResolvedValueOnce(page(middle, 'first'));
    render(<RunComparisonPanel completedRunId={null} />);
    fireEvent.click(await screen.findByRole('button', { name: 'Older runs' }));
    await screen.findByText(/restart navigation/);
    expect(select('Candidate').value).toBe('run_5');
  });
});

describe('defaults after another run finishes', () => {
  const first = run('run_1', '2026-10-01T00:00:00Z');
  const second = run('run_2', '2026-10-02T00:00:00Z');
  const third = run('run_3', '2026-10-03T00:00:00Z');

  async function finish(before: RunListEntry[], after: RunListEntry[], choose?: () => void) {
    runs.mockResolvedValue(page(before));
    const { rerender } = render(<RunComparisonPanel completedRunId={null} />);
    await waitFor(() => expect(screen.queryByText(/Reading the run history/)).toBeNull());
    await act(async () => {});
    choose?.();
    runs.mockResolvedValue(page(after));
    rerender(<RunComparisonPanel completedRunId={after.at(-1)!.run_id} />);
    await waitFor(() => expect(select('Candidate').options).toHaveLength(after.length));
    await act(async () => {});
  }

  it('offers the first possible pair instead of one run twice', async () => {
    await finish([first], [first, second]);
    expect([select('Baseline').value, select('Candidate').value]).toEqual(['run_1', 'run_2']);
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'Compare' }).disabled).toBe(false);
  });

  it('moves an automatic pair on to the run that just finished', async () => {
    await finish([first, second], [first, second, third]);
    expect([select('Baseline').value, select('Candidate').value]).toEqual(['run_2', 'run_3']);
  });

  it('keeps the half the operator chose and never pairs it with itself', async () => {
    await finish([first, second], [first, second, third], () => {
      fireEvent.change(select('Baseline'), { target: { value: 'run_1' } });
    });
    expect([select('Baseline').value, select('Candidate').value]).toEqual(['run_1', 'run_3']);
  });
});

describe('a comparison', () => {
  async function compareWith(result: RunComparison) {
    await renderWithHistory();
    compare.mockResolvedValueOnce(result);
    fireEvent.click(screen.getByRole('button', { name: 'Compare' }));
    await screen.findByText(/compared$/);
  }

  it('asks for baseline then candidate', async () => {
    await compareWith(comparison());
    expect(compare).toHaveBeenCalledWith('run_old', 'run_new');
    expect(screen.getAllByText('Agent SHA-256 unavailable')).toHaveLength(2);
  });

  it('shows complete executable claims even when their prefixes match', async () => {
    const result = comparison({
      comparable: false,
      comparability_status: 'incomparable',
      incomparable_reasons: ['The signed agent executable hashes differ.'],
      metrics: [delta('cpu', 1.04)],
    });
    const common = 'sha256:' + 'a'.repeat(63);
    result.baseline.agent_build_hash = common + '0';
    result.candidate.agent_build_hash = common + '1';
    await compareWith(result);
    const labels = screen.getAllByText('Agent SHA-256 · aaaaaaaaaaaa…');
    expect(labels).toHaveLength(2);
    for (const [i, label] of labels.entries()) {
      fireEvent.click(label);
      expect(within(label.closest('details')!).getByText(common + i)).toBeTruthy();
    }
    expect(screen.queryByText('+4.0%')).toBeNull();
  });

  it('puts the largest regression first and counts each direction', async () => {
    await compareWith(
      comparison({
        metrics: [delta('a.better', 1.2), delta('b.worst', 0.5), delta('c.worse', 0.9), delta('d.same', 1)],
      }),
    );

    const rows = within(screen.getByRole('table')).getAllByRole('row').slice(1);
    expect(rows.map((row) => row.querySelector('code')?.textContent)).toEqual([
      'cpu.mixed/b.worst',
      'cpu.mixed/c.worse',
      'cpu.mixed/d.same',
      'cpu.mixed/a.better',
    ]);
    expect(rows[0]?.textContent).toContain('-50.0%');
    expect(rows[0]?.textContent).toContain('worse');
    expect(screen.getByText(/1 better/).textContent).toContain('4 metrics lined up — 1 better, 2 worse, 1 unchanged');
    expect(screen.queryByText(/same machine/i)).toBeNull();
    expect(screen.getByText(/without testing statistical significance/)).toBeTruthy();
  });

  it('keeps unequal Web offers out of the ranking and the tally', async () => {
    const load = { offered_rate_per_s: 500, load_share: 0.25, successes_min: 148, successes_max: 150 };
    await compareWith(comparison({
      web_latency: {
        baseline: load,
        candidate: { ...load, offered_rate_per_s: 625, successes_min: 187, successes_max: 187 },
      },
      metrics: [
        { ...delta('latency.small_p99', 0.25, 1, 4), module: 'web.static', unit: 'ms', change_available: false },
        { ...delta('requests.small_keepalive', 1.25, 2000, 2500), module: 'web.static', unit: 'req/s' },
      ],
    }));
    expect(screen.getByText(/500.00 requests\/s/).textContent).toContain('148–150 successes');
    expect(screen.getByText(/625.00 requests\/s/).textContent).toContain('187 successes');
    expect(screen.getByText(/matching offered rates/i)).toBeTruthy();
    expect(screen.getByText(/Local HTTP traffic/)).toBeTruthy();
    expect(screen.getByText(/1 better/).textContent).toContain('0 worse, 0 unchanged');
    const rows = within(screen.getByRole('table')).getAllByRole('row').slice(1);
    expect(rows[0]?.textContent).toContain('+25.0%');
    expect(rows[1]?.textContent).toContain('latency.small_p99');
    expect(rows[1]?.textContent).toContain('—');
    expect(rows[1]?.textContent).not.toContain('-75.0%');
  });

  it('does not round distinct offers to the same displayed rate', async () => {
    const load = { offered_rate_per_s: 500.001, load_share: 0.25, successes_min: 150, successes_max: 150 };
    await compareWith(comparison({
      web_latency: { baseline: load, candidate: { ...load, offered_rate_per_s: 500.002 } },
      metrics: [{ ...delta('latency.small_mean', 0.7), module: 'web.static', change_available: false }],
    }));
    expect(screen.getByText(/500\.001 requests\/s/)).toBeTruthy();
    expect(screen.getByText(/500\.002 requests\/s/)).toBeTruthy();
  });

  it('keeps an unverified Web offer unknown instead of inferring it from capacity', async () => {
    await compareWith(comparison({
      metrics: [{ ...delta('latency.small_mean', 1.5), module: 'web.static', change_available: false }],
    }));
    expect(screen.getByText(/Baseline offer unavailable/)).toBeTruthy();
    expect(screen.getByText(/Candidate offer unavailable/)).toBeTruthy();
    expect(screen.queryByText('+50.0%')).toBeNull();
  });

  it('shows an eligible latency change at the same verified offer', async () => {
    const load = { offered_rate_per_s: 500, load_share: 0.25, successes_min: 149, successes_max: 150 };
    await compareWith(comparison({
      web_latency: { baseline: load, candidate: load },
      metrics: [{ ...delta('latency.small_p99', 1.5, 3, 2), module: 'web.static', unit: 'ms' }],
    }));
    expect(screen.getAllByText(/500.00 requests\/s/)).toHaveLength(2);
    expect(screen.getByText('+50.0%')).toBeTruthy();
  });

  // A change that displays as 0.0% must not be captioned as a finding.
  it('calls float noise no change', async () => {
    await compareWith(comparison({ metrics: [delta('noise', 1.00004)] }));

    const row = within(screen.getByRole('table')).getAllByRole('row')[1]!;
    expect(row.textContent).toContain('0.0%');
    expect(row.textContent).toContain('no change');
    expect(row.textContent).not.toContain('better');
  });

  it('prints each measurement at a precision that suits it', async () => {
    await compareWith(
      comparison({ metrics: [delta('small', 1, 0.41, 0.41), delta('large', 1, 12400, 12400), delta('tiny', 1, 1.5e-5, 1.5e-5)] }),
    );

    const table = screen.getByRole('table');
    expect(within(table).getAllByText('0.4100')).toHaveLength(2);
    expect(within(table).getAllByText('12400.0')).toHaveLength(2);
    expect(within(table).getAllByText('1.500e-5')).toHaveLength(2);
  });

  it('keeps the raw difference visible when ordinary rounding would hide it', async () => {
    await compareWith(comparison({ metrics: [delta('tight', 1.003, 1, 1.003)] }));
    const row = within(screen.getByRole('table')).getAllByRole('row')[1]!;
    expect(row.textContent).toContain('+0.3%');
    expect(within(row).getByText('1.003')).toBeTruthy();
  });

  it('states why two runs are not directly comparable, above the numbers', async () => {
    await compareWith(
      comparison({
        comparable: false,
        comparability_status: 'incomparable',
        incomparable_reasons: ['different scoring model'],
        comparability_unknown_reasons: ['missing path family'],
        candidate: {
          ...comparison().candidate,
          profile: 'custom',
          workload_profile: 'endurance',
          cycle_target_minutes: 12,
          scoring_model: 'dbs/0.1.0-dev',
          result_state: 'custom',
          total_is_standard: false,
        },
        metrics: [delta('a', 1.1)],
      }),
    );

    const banner = screen.getByRole('note');
    expect(banner.textContent).toContain('Not directly comparable');
    expect(banner.textContent).toContain('different scoring model');
    expect(banner.textContent).toContain('missing path family');
    expect(screen.getByText(/endurance · 12 min/)).toBeTruthy();
    expect(screen.getByText(/dbs\/0\.1\.0-dev/).textContent).toContain('provisional');
    expect(screen.queryByText('+10.0%')).toBeNull();
    expect(screen.getByText(/A score change requires comparable runs/)).toBeTruthy();
    expect(screen.queryByText('better')).toBeNull();
    expect(screen.queryByText('-10.0%')).toBeNull();
    expect(banner.compareDocumentPosition(screen.getByRole('table')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it('does not claim comparability or a total change without shared metrics', async () => {
    await compareWith(comparison());
    expect(screen.getByText('Comparability unknown.')).toBeTruthy();
    expect(screen.queryByText('-10.0%')).toBeNull();
  });

  it('labels historical comparisons whose workload facts cannot be proven', async () => {
    await compareWith(
      comparison({
        comparable: false,
        comparability_status: 'unknown',
        comparability_unknown_reasons: ['cpu.mixed lacks a verified fingerprint'],
      }),
    );

    const banner = screen.getByRole('note');
    expect(banner.textContent).toContain('Comparability unknown');
    expect(banner.textContent).toContain('lacks a verified fingerprint');
  });

  it('names the metrics it could not line up instead of dropping them', async () => {
    await compareWith(comparison({ unmatched: ['storage.mixed/fsync.p99'] }));

    expect(screen.getByText(/Not compared · 1 metric/)).toBeTruthy();
    expect(screen.getByText('storage.mixed/fsync.p99')).toBeTruthy();
  });

  it('hides cached invalid totals from the picker, comparison and total change', async () => {
    await renderWithHistory(HISTORY.map(row => ({ ...row, result_state: 'invalid', total_score: 12345 })));
    expect(screen.queryAllByRole('option').some(o => o.textContent?.includes('12345'))).toBe(false);
    compare.mockResolvedValueOnce(comparison({
      baseline: { ...comparison().baseline, total_score: 12345, result_state: 'invalid' },
    }));
    fireEvent.click(screen.getByRole('button', { name: 'Compare' }));
    await screen.findByText(/no positive total score/);
    expect(screen.queryByText('12345')).toBeNull();
  });

  it('gives no total change when a run has no score', async () => {
    await compareWith(
      comparison({ baseline: { ...comparison().baseline, total_score: null } }),
    );

    expect(screen.getByText(/no positive total score/)).toBeTruthy();
  });

  it('explains a run that is not in the index', async () => {
    await renderWithHistory();
    compare.mockRejectedValueOnce(new ApiError('not found', 'unknown_run', 404));
    fireEvent.click(screen.getByRole('button', { name: 'Compare' }));

    expect((await screen.findByRole('alert')).textContent).toContain('added to the index when its result bundle is written');
  });

  // Two selects and a button can outrun a request on a busy machine.
  it.each(['complete', 'pending'])('invalidates a %s comparison on refresh even with the same IDs', async (stage) => {
    await renderWithHistory();
    let answer!: (value: RunComparison) => void;
    compare.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));
    fireEvent.click(screen.getByRole('button', { name: 'Compare' }));
    const result = comparison({ metrics: [delta('stale', 2)] });
    if (stage === 'complete') {
      await act(async () => answer(result));
      expect(screen.getByRole('table')).toBeTruthy();
    }

    runs.mockResolvedValueOnce(page(HISTORY.map((r) => ({ ...r, result_state: 'invalid', total_score: null }))));
    fireEvent.click(screen.getByRole('button', { name: 'Refresh history' }));
    await screen.findByRole('button', { name: 'Compare' });
    if (stage === 'pending') await act(async () => answer(result));
    expect(screen.queryByRole('table')).toBeNull();
    expect(screen.getByRole('status').textContent).toBe('not compared yet');
  });

  it('discards the answer for a pair that is no longer selected', async () => {
    await renderWithHistory([...HISTORY, run('run_third', '2026-09-30T00:00:00Z')]);
    let answer!: (value: RunComparison) => void;
    compare.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));

    fireEvent.click(screen.getByRole('button', { name: 'Compare' }));
    fireEvent.change(select('Baseline'), { target: { value: 'run_third' } });
    await act(async () => answer(comparison({ metrics: [delta('stale', 2)] })));

    expect(screen.queryByRole('table')).toBeNull();
    expect(screen.getByRole('status').textContent).toBe('not compared yet');
  });
});
