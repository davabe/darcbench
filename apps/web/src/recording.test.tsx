import { act, fireEvent, render, screen } from '@testing-library/react';
import { StrictMode } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import App from './App';
import { cycleResult } from './measurements';
import { validCycleDips, type CycleDips } from './cycleDips';
import { type MemoryPlan, validMemoryPlan } from './memoryPlan';
import type { PgbenchTiming } from './pgbench';
import type { SavedReview } from './review';
import type { Series } from './samples';
import { readScore, type Breakdown } from './score';
import { validTimeline, type Timeline, type TimeWindow } from './timeline';
import type { Variation } from './variation';
import type { WebCapacity } from './webCapacity';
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

function withTimeline(): SavedReview & { timeline: Timeline } {
  const empty: TimeWindow = {
    ticks: 0, first_ms: null, last_ms: null, cycle_ticks: 0, first_cycle: null, last_cycle: null,
    partial_margin_ticks: 0, cpu_busy_pct: null, cpu_steal_pct: null, cpu_external_busy_pct: null,
    cpu_freq_mhz: null, cpu_temp_c: null, cpu_critical_margin_c: null, agent_rss_mib: null,
  };
  const zero = { n: 1, min: 0, max: 0 };
  return {
    ...saved(), duration_ms: 15_000,
    telemetry: [
      { ...telemetry(10, 0), mono_ms: 1000, agent_rss_bytes: 32 * 1_048_576 },
      { ...telemetry(20, 65), mono_ms: 10_000, cpu_temp_c: 50, cpu_critical_margin_c: -1, cpu_critical_margin_partial: true },
      { ...telemetry(30, 80), mono_ms: 15_000, cpu_temp_c: 60, cpu_critical_margin_c: 2 },
    ],
    timeline: {
      ticks: 3, duration_ms: 15_000, window_ms: 5000, longest_gap: { start_ms: 1000, end_ms: 10_000 },
      windows: [
        { ...empty, ticks: 1, first_ms: 1000, last_ms: 1000, cpu_busy_pct: zero, cpu_steal_pct: zero,
          cpu_external_busy_pct: zero, agent_rss_mib: { n: 1, min: 32, max: 32 } },
        empty,
        { ...empty, ticks: 2, first_ms: 10_000, last_ms: 15_000, first_cycle: 1, last_cycle: 3, cycle_ticks: 2,
          cpu_busy_pct: { n: 2, min: 65, max: 80 }, cpu_steal_pct: { ...zero, n: 2 },
          cpu_external_busy_pct: { ...zero, n: 2 }, cpu_temp_c: { n: 2, min: 50, max: 60 },
          cpu_critical_margin_c: { n: 2, min: -1, max: 2 }, partial_margin_ticks: 1 },
      ],
    },
  };
}

beforeEach(() => {
  FakeEventSource.instances = [];
  vi.stubGlobal('EventSource', FakeEventSource);
  vi.stubGlobal('fetch', request.mockReset());
  window.history.replaceState({}, '', `/team/lab/#recording=${id}`);
});

afterEach(() => {
  window.history.replaceState({}, '', '/');
});

function savedPostgres() {
  const data = saved();
  const work = data.results[2]!;
  work.module = { id: 'database.oltp', version: '2.1.0' };
  work.status = 'degraded';
  work.metrics = ['read.latency_mean', 'read.latency_p95', 'write.latency_mean'].map(key => ({
    ...work.metrics[0]!, key, value: 12, unit: 'ms', direction: 'lower_is_better',
  }));
  data.metrics += 2;
  const read: PgbenchTiming = {
    phase: 'read', clients: 4, offered_tps: 200, transactions: 100,
    scheduled_us: 1_200_000, lag_us: 500_040, after_dispatch_us: 699_960,
    reported_lag_ms: 5, tolerance_ms: 5, generator_saturated: false,
    p95: { scheduled_us: 12000, lag_us: 10000, after_dispatch_us: 12000 },
  };
  const write: PgbenchTiming = {
    ...read, phase: 'write', transactions: 19, p95: null, generator_saturated: true,
    scheduled_us: 228_000, lag_us: 227_999, after_dispatch_us: 1, reported_lag_ms: 12,
  };
  work.pgbench_timing = [read, write];
  return { data, work, read, write };
}

function savedWeb() {
  const data = saved();
  const work = data.results[2]!;
  work.module = { id: 'web.static', version: '2.2.0' };
  work.metrics[0]!.key = 'throughput.large';
  work.metrics[0]!.unit = 'MiB/s';
  const sizes = [
    ['requests.small_keepalive', 1024], ['connections.plaintext', 1024], ['connections.tls', 1024],
    ['throughput.medium', 65_536], ['throughput.large', 1_048_576],
  ] as const;
  const web: WebCapacity = {
    connections: 8,
    shapes: sizes.map(([key, bytes]) => ({
      key, object_bytes: bytes, repetitions: 7, completed: 1000, errors: 0, empty_windows: 0,
      body_bytes: 1000 * bytes, cpu_windows: 7, process_cpu_pct: 300, cpu_us_per_success: 123.5,
    })),
  };
  work.web_capacity = web;
  return { data, web };
}

function savedCpu() {
  const data = saved();
  const keys = ['crypto_sha256', 'compress_deflate', 'json_roundtrip', 'integer_sort', 'float_matmul'] as const;
  const cpu = data.cpu_scaling = {
    workers: 8, cycles: data.results.length,
    kernels: keys.map(key => ({
      key, speedup: 6, efficiency: 0.75, min_speedup: 5, max_speedup: 7,
      speedup_after_one_replacement: [4.9, 6.5] as [number, number],
    })),
  };
  for (const row of data.results) {
    row.module = { id: 'cpu.mixed', version: '4.0.0' };
    row.metrics = keys.flatMap(key => ['single', 'multi'].map(shape => ({
      ...row.metrics[0]!, key: `${key}.${shape}`, value: shape === 'single' ? 1 : [5, 6, 6, 7][row.cycle!]!,
    })));
  }
  data.metrics = data.evidence.sampled_metrics = data.results.length * 10;
  return { data, cpu };
}

function series(cycle = 2): Series {
  return {
    schema: 'darcbench.samples/1', run_id: id, bundle_digest: digest,
    state: 'completed', local_verdict: 'custom', events: 600, cycle,
    module: 'cpu.mixed', metric: 'hash.single', module_status: 'completed', median: 120,
    direction: 'higher_is_better', unit: 'MB/s', n: 7, summary_only: false,
    samples: [
      { role: 'warmup', rep: 0, value: 380, duration_ms: 17, mad_flag: false, median_without: null },
      ...[118, 120, 119, 121, 120, 119, 900].map((value, rep) => ({
        role: 'measured' as const, rep, value, duration_ms: 10.2, mad_flag: value === 900,
        median_without: value < 120 ? 120 : 119.5,
      })),
    ],
  };
}

function withVariation(): SavedReview & { variation: Variation } {
  const data = saved();
  const net = data.results[1]!;
  net.module = { id: 'network.transfer', version: '1.0.0' };
  net.cycle = 0;
  net.metrics[0]!.key = 'download.single';
  net.metrics[0]!.summary.cv = 0.85;
  data.results[2]!.status = 'degraded';
  data.results[2]!.metrics[0]!.summary.cv = 0.42;
  // The same peak was seen again. Report its first occurrence.
  data.results[3]!.metrics[0]!.summary.cv = 0.42;
  return {
    ...data, scoring_model: 'dbs/0.3.0-dev', variation: {
      scored_cycle: 0, median_cv: 0.01,
      categories: [
        { category: 'compute', included_in_stability: true, keys: ['cpu.mixed/hash.single'],
          present: 1, with_cv: 1, median_cv: 0.01,
          peak: { cycle: 2, key: 'cpu.mixed/hash.single', cv: 0.42, degraded: true, summary_only: false } },
        { category: 'network', included_in_stability: false, keys: ['network.transfer/download.single'],
          present: 1, with_cv: 1, median_cv: 0.85,
          peak: { cycle: 0, key: 'network.transfer/download.single', cv: 0.85, degraded: false, summary_only: true } },
      ],
    },
  };
}

function scoreDocument() {
  const data = withVariation();
  const { run_id, local_verdict, profile, state, bundle_digest, events, evidence, telemetry_recomputed } = data;
  const breakdown: Breakdown = {
    scoring_model: data.scoring_model, uncalibrated: true, reference_anchor: 1000,
    reference_profile: 'DARC-REF-1', scored_cycle: 0, total_is_standard: false,
    missing_required_categories: ['memory', 'storage', 'web'], unreferenced: 0,
    categories: data.variation.categories.map((g, i) => ({
      category: g.category, score: 1200, nominal_weight: i ? 0 : 0.26, mean_weight: i ? 0 : 1,
      metrics: [{
        key: g.keys[0]!, value: 120, reference: 100, ratio: 1.2, direction: 'higher_is_better',
        unit: null, weight: 1, category_share: 1, mean_weight: i ? 0 : 1, cv: g.median_cv,
        degraded: false, summary_only: i === 1,
      }],
    })),
    stability: { cv_count: 1, median_cv: 0.01, stability_only: [], index: 0.95, multiplier: 0.995,
      cv_ceiling: 0.2, penalty_span: 0.1 },
    before_stability: 1200, uncapped_total: 1194, total: 1194,
    cap: { category: 'compute', score: 1200, factor: 4, limit: 4800, applied: false },
    applications: (['wordpress_hosting', 'database_server', 'static_media_server', 'build_server',
      'general_purpose_vps'] as const).map(key => ({
      key, direct_modules: true, score: null,
      inputs: [{ source: 'storage.mixed', availability: 'missing', weight: 1, ratio: null, mean_weight: null }],
    })),
  };
  return { schema: 'darcbench.score-breakdown/1', run_id, local_verdict, profile, state, bundle_digest,
    events, evidence, telemetry_recomputed, breakdown };
}

describe('checked score inputs', () => {
  const explain = () => screen.getByRole('button', { name: 'Explain score' });
  const reply = (body: unknown) => new Response(JSON.stringify(body));
  const ready = () => screen.findByText(/Uncalibrated · DARC-REF-1/);

  it('checks only on demand, keeps the scored cycle and opens the exact series', async () => {
    request.mockResolvedValueOnce(response(withVariation())).mockResolvedValueOnce(reply(scoreDocument()))
      .mockResolvedValueOnce(reply(series(0)));
    render(<App />);
    await screen.findByText('Raw measurements');
    expect(request).toHaveBeenCalledTimes(1);
    fireEvent.click(explain());
    expect(await ready()).toBeTruthy();
    const [url, init] = request.mock.calls[1]!;
    expect(url).toBe(`./api/v1/runs/${id}/score?digest=${encodeURIComponent(digest)}`);
    const sheet = screen.getByRole('link', { name: 'Printable score sheet' });
    expect(sheet.getAttribute('href')).toBe(`./api/v1/runs/${id}/sheet?digest=${encodeURIComponent(digest)}`);
    expect(sheet.getAttribute('rel')).toBe('noopener noreferrer');
    expect(sheet.getAttribute('target')).toBe('_blank');
    expect(init).toMatchObject({ credentials: 'same-origin', mode: 'same-origin', redirect: 'error', cache: 'no-store' });
    expect(init!.headers).toBeUndefined();
    expect(screen.getByText('Diagnostic only')).toBeTruthy();
    expect(screen.getAllByText('1194.0')).toHaveLength(2);
    expect(screen.getByText(/WordPress Hosting · Withheld/)).toBeTruthy();
    fireEvent.click(screen.getByText('Compute', { selector: '.score-bar > span' }));
    const input = screen.getByRole('button', { name: 'Inspect score input cpu.mixed/hash.single cycle 0' });
    input.focus();
    fireEvent.click(input);
    expect(await screen.findByRole('table', { name: 'Recorded repetitions' })).toBeTruthy();
    expect(request.mock.calls[2]![0]).toContain('metric=hash.single&cycle=0&digest=');
    fireEvent.click(screen.getByRole('button', { name: 'Close' }));
    expect(document.activeElement).toBe(input);
    fireEvent.click(screen.getByRole('button', { name: 'Hide score breakdown' }));
    expect(screen.queryByText(/Uncalibrated · DARC-REF-1/)).toBeNull();
  });

  it.each(['local_verdict', 'recorded_verdict'] as const)('withholds scores on an invalid %s', async field => {
    const data = saved();
    data[field] = 'invalid';
    const last = data.milestones.at(-1);
    if (last?.type === 'run.completed') last.verdict = { ...last.verdict, state: data.recorded_verdict };
    request.mockResolvedValueOnce(response(data));
    render(<App />);
    await screen.findByText('Raw measurements');
    expect(screen.getByText(/Scores withheld/)).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Explain score' })).toBeNull();
    expect(screen.queryByRole('link', { name: 'Printable score sheet' })).toBeNull();
  });

  it('rechecks after a busy response and discards a changed recording', async () => {
    const conflict = (code: string) => new Response(JSON.stringify({ code, detail: 'private' }), { status: 409 });
    request.mockResolvedValueOnce(response(withVariation())).mockResolvedValueOnce(conflict('state_busy'))
      .mockResolvedValueOnce(reply(scoreDocument())).mockResolvedValueOnce(conflict('recording_changed'));
    render(<App />);
    await screen.findByText('Raw measurements');
    fireEvent.click(explain());
    fireEvent.click(await screen.findByRole('button', { name: 'Retry' }));
    await ready();
    fireEvent.click(screen.getByRole('button', { name: 'Hide score breakdown' }));
    fireEvent.click(explain());
    expect(await screen.findByText(/This recording changed/)).toBeTruthy();
    expect(screen.queryByText('1194.0')).toBeNull();
    expect(screen.queryByText('private')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull();
  });

  it('cancels a pending check when closed and ignores late data', async () => {
    let done!: (value: Response) => void;
    request.mockResolvedValueOnce(response(withVariation())).mockReturnValueOnce(new Promise(r => { done = r; }));
    render(<App />);
    await screen.findByText('Raw measurements');
    fireEvent.click(explain());
    const signal = request.mock.calls[1]![1]!.signal;
    fireEvent.click(screen.getByRole('button', { name: 'Hide score breakdown' }));
    expect(signal?.aborted).toBe(true);
    await act(async () => { done(reply(scoreDocument())); });
    expect(screen.queryByText('1194.0')).toBeNull();
  });

  it('keeps a diagnostic-only network result without suggesting a Total', async () => {
    const data = withVariation();
    data.results = [data.results[1]!];
    data.variation.categories = [data.variation.categories[1]!];
    data.variation.median_cv = null;
    const response = scoreDocument();
    const d = response.breakdown;
    d.categories.shift();
    d.missing_required_categories.unshift('compute');
    d.total = d.uncapped_total = d.before_stability = d.cap = null;
    d.stability = { ...d.stability, cv_count: 0, median_cv: null, index: 0.5, multiplier: 0.95 };
    const check = async () => {
      request.mockResolvedValueOnce(reply(response));
      return (await readScore(data, new AbortController().signal)).state;
    };
    expect(await check()).toBe('ready');
    d.total = 1200;
    expect(await check()).toBe('failed');
  });

  it('calls out a degraded input before opening its category and keeps measurements available', async () => {
    const data = withVariation();
    data.results[0]!.status = 'degraded';
    const score = scoreDocument();
    score.breakdown.categories[0]!.metrics[0]!.degraded = true;
    request.mockResolvedValueOnce(response(data)).mockResolvedValueOnce(reply(score));
    render(<App />);
    await screen.findByText('Raw measurements');
    fireEvent.click(explain());
    expect(await screen.findByText(/Degraded measurements included from cpu.mixed/)).toBeTruthy();
    expect(screen.getAllByText('1194.0')).toHaveLength(2);
  });

  it('rejects changed identity, observations, weights and adjustments', async () => {
    type Doc = ReturnType<typeof scoreDocument>;
    const bad: ((d: Doc) => void)[] = [
      d => { d.schema = 'different'; },
      d => { d.events++; },
      d => { d.run_id += '-different'; },
      d => { d.bundle_digest += '0'; },
      d => { d.state = 'failed'; },
      d => { d.local_verdict = 'invalid'; },
      d => { d.breakdown.uncalibrated = false; },
      d => { d.breakdown.scored_cycle = 2; },
      d => { d.breakdown.total_is_standard = true; },
      d => { d.breakdown.categories[0]!.metrics[0]!.value++; },
      d => { d.breakdown.categories[0]!.metrics[0]!.reference++; },
      d => { d.breakdown.categories[0]!.metrics[0]!.unit = 'private'; },
      d => { d.breakdown.categories[0]!.metrics[0]!.key = 'unknown/metric'; },
      d => { d.breakdown.categories[0]!.metrics.push(d.breakdown.categories[0]!.metrics[0]!); },
      d => { d.breakdown.categories[1]!.metrics[0]!.mean_weight = 0.1; },
      d => { d.breakdown.stability.median_cv = null; },
      d => { d.breakdown.stability.multiplier = 1; },
      d => { d.breakdown.total = null; },
      d => { d.breakdown.cap!.category = 'network'; },
      d => { d.breakdown.applications[0]!.score = 900; },
      d => { d.breakdown.applications[0]!.inputs[0]!.source = 'private'; },
      d => { d.breakdown.applications.length = 0; },
    ];
    for (const edit of bad) {
      const d = scoreDocument();
      edit(d);
      request.mockResolvedValueOnce(reply(d));
      expect(await readScore(withVariation(), new AbortController().signal)).toEqual({ state: 'failed' });
    }
  });
});

function withDips(): SavedReview & { cycle_dips: CycleDips } {
  const data = saved();
  const results = [150, 151, 145, 142.5, 128, 120, 150, 120, 150].map((value, cycle) => {
    const result = structuredClone(data.results[0]!);
    result.module = { id: 'memory.bandwidth', version: '4.0.0' };
    result.cycle = cycle;
    result.metrics[0]!.key = 'cache_read.multi';
    result.metrics[0]!.value = value;
    return result;
  });
  const terminal = data.milestones.at(-1)!;
  if (terminal.type === 'run.completed') terminal.modules_completed = results.length;
  data.metrics = data.evidence.sampled_metrics = results.length;
  const cycle_dips = {
    threshold: 0.95, opening_cycles: 3, later_cycles: 6,
    rows: [{
      key: 'memory.bandwidth/cache_read.multi', opening_median: 150, checked: 6, below: 3,
      any_rep_below: 5, all_reps_below: 1,
      worst_cycle: 5, worst_ratio: 0.8, longest: { first: 4, last: 5 }, includes_degraded: false,
    }],
  };
  return { ...data, results, cycle_dips };
}

function memoryPlan(): MemoryPlan {
  return {
    threads: 8, single_bytes: 32 << 20, multi_bytes_per_thread: 4 << 20,
    multi_bytes_aggregate: 32 << 20, cache_bytes: 512 << 10, domain_check_supported: true,
    cache_review: {
      last_level_domains: 1, largest_llc_bytes: 8 << 20, concurrent_llc_bytes: 8 << 20,
      largest_l2_bytes: 1 << 20, shared_l2_bytes_per_worker: 512 << 10,
      single_small: false, multi_small: false, cache_may_spill: false,
    },
  };
}

describe('recorded memory working sets', () => {
  it('shows the recorded equality separately from actual residency', async () => {
    request.mockResolvedValueOnce(response({ ...withDips(), memory_plan: memoryPlan() }));
    render(<App />);
    const panel = await screen.findByRole('region', { name: 'Memory working sets' });
    expect(panel.textContent).toContain('Cache probe per worker512 KiB');
    expect(panel.textContent).toContain('Modeled L2 per worker512 KiB');
    expect(panel.textContent).toContain('equals the modeled L2 share');
    expect(panel.textContent).toContain('8 × 4 MiB = 32 MiB');
    expect(panel.textContent).toContain('cache residency are unknown');
  });

  it('keeps the original probe size when domain coverage was incomplete', async () => {
    const data = saved();
    for (const r of data.results) {
      r.module = { id: 'memory.bandwidth', version: '3.1.2' };
      r.status = 'degraded';
    }
    request.mockResolvedValueOnce(response({ ...data, memory_plan: { ...memoryPlan(), cache_review: null } }));
    render(<App />);
    const panel = await screen.findByRole('region', { name: 'Memory working sets' });
    expect(panel.textContent).toContain('Cache probe per worker512 KiB');
    expect(panel.textContent).toContain('Modeled L2 per workerUnknown');
    expect(panel.textContent).toContain('coverage was incomplete');
  });

  it('checks counts, sizes, settings and the exact flag thresholds before display', () => {
    const { results } = withDips();
    const plan = memoryPlan();
    expect(validMemoryPlan(plan, results)).toBe(true);
    expect(validMemoryPlan(plan, saved().results)).toBe(false);
    expect(validMemoryPlan(plan, [...results, ...results])).toBe(false);
    expect(validMemoryPlan({ ...plan, cache_review: null }, results)).toBe(false);
    for (const edit of [
      { threads: 7 }, { cache_bytes: 1 }, { cache_bytes: 5 << 20 },
      { multi_bytes_per_thread: 0 }, { single_bytes: 1 << 20 }, { multi_bytes_aggregate: 32 },
    ]) expect(validMemoryPlan({ ...plan, ...edit }, results)).toBe(false);
    for (const edit of [
      { last_level_domains: 0 }, { concurrent_llc_bytes: 9 << 20 },
      { shared_l2_bytes_per_worker: 2 << 20 }, { single_small: true }, { multi_small: true },
      { cache_may_spill: true }, { largest_l2_bytes: 0 },
    ]) expect(validMemoryPlan({ ...plan, cache_review: { ...plan.cache_review!, ...edit } }, results)).toBe(false);
    plan.cache_review!.shared_l2_bytes_per_worker--;
    expect(validMemoryPlan(plan, results)).toBe(false);
    plan.cache_review!.cache_may_spill = true;
    expect(validMemoryPlan(plan, results)).toBe(false);
    results.forEach(r => { r.status = 'degraded'; });
    expect(validMemoryPlan(plan, results)).toBe(true);
    plan.cache_review!.single_small = true;
    expect(validMemoryPlan(plan, results)).toBe(false);
    plan.single_bytes = 8 << 20;
    expect(validMemoryPlan(plan, results)).toBe(true);
    results[1]!.module.version = '3.1.2';
    expect(validMemoryPlan(plan, results)).toBe(false);
    results[1]!.module.version = '4.0.0';
    results[2]!.settings = 'changed';
    expect(validMemoryPlan(plan, results)).toBe(false);
  });

  it('rejects a malformed plan before opening the recording', async () => {
    request.mockResolvedValueOnce(response({ ...withDips(), memory_plan: { ...memoryPlan(), threads: 0 } }));
    render(<App />);
    expect(await screen.findByRole('alert')).toBeTruthy();
    expect(screen.queryByText('Raw measurements')).toBeNull();
  });
});

describe('performance dips by cycle', () => {
  it('opens the earliest low with the matching digest, including after a recovery', async () => {
    request.mockResolvedValueOnce(response(withDips()))
      .mockResolvedValueOnce(new Response(JSON.stringify({
        ...series(5), module: 'memory.bandwidth', metric: 'cache_read.multi',
      })));
    render(<App />);
    const panel = await screen.findByRole('region', { name: 'Performance dips by cycle' });
    expect(panel.textContent).toContain('3 / 6');
    expect(panel.textContent).toContain('80.00%');
    expect(panel.textContent).toContain('2 at cycles 4–5');
    expect(panel.textContent).toContain('Any rep below5');
    expect(panel.textContent).toContain('All reps below1');
    expect(request).toHaveBeenCalledTimes(1);
    const button = screen.getByRole('button', {
      name: 'Inspect lowest performance for memory.bandwidth/cache_read.multi cycle 5',
    });
    button.focus();
    fireEvent.click(button);
    expect(await screen.findByRole('table', { name: 'Recorded repetitions' })).toBeTruthy();
    expect(request.mock.calls[1]![0]).toContain('metric=cache_read.multi&cycle=5&digest=');
    fireEvent.click(screen.getByRole('button', { name: 'Close' }));
    expect(document.activeElement).toBe(button);
  });

  it('inverts latency and ends streaks across incomplete cycles and missing points', () => {
    const { cycle_dips: dips, results } = withDips();
    const row = dips.rows[0]!;
    for (const r of results) {
      const m = r.metrics[0]!;
      m.direction = 'lower_is_better';
      m.value = m.value < 142.5 ? 2 : 1;
      if (r.cycle !== undefined && r.cycle >= 5) r.cycle++;
    }
    results[7]!.metrics.length = 0;
    results[2]!.status = 'degraded';
    Object.assign(row, { opening_median: 1, worst_cycle: 4, worst_ratio: 0.5, below: 2,
      checked: 5, longest: { first: 4, last: 4 }, includes_degraded: true });
    expect(validCycleDips(dips, results.reverse())).toBe(true);
    row.longest = { first: 4, last: 6 };
    expect(validCycleDips(dips, results)).toBe(false);
  });

  it('presents stable series without a misleading link or a rounded-up low', async () => {
    const data = withDips();
    for (const r of data.results) r.metrics[0]!.value = 150;
    Object.assign(data.cycle_dips.rows[0]!, { below: 0, all_reps_below: 0, worst_cycle: 3, worst_ratio: 1, longest: null });
    request.mockResolvedValueOnce(response(data));
    render(<App />);
    expect(await screen.findByText(/0 of 1 checked series/)).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Inspect lowest performance/ })).toBeNull();
  });

  it('refuses unsupported counts, coordinates, settings, order and detached projections', () => {
    const { cycle_dips: dips, results } = withDips();
    const original = dips.rows[0]!;
    const errors = [
      { all_reps_below: -1 }, { all_reps_below: 4 }, { all_reps_below: 1.01 },
      { any_rep_below: 2 }, { any_rep_below: 7 }, { any_rep_below: Number.NaN },
      { checked: 5 }, { below: 4 }, { worst_ratio: 0.799999 }, { worst_cycle: 7 },
      { longest: null }, { longest: { first: 5, last: 7 } }, { opening_median: 145 },
      { key: 'network.transfer/key' }, { key: 'cpu.mixed/missing' }, { includes_degraded: true },
    ];
    for (const edit of errors) {
      expect(validCycleDips({ ...dips, rows: [{ ...original, ...edit }] }, results)).toBe(false);
    }
    expect(validCycleDips({ ...dips, threshold: 0.96 }, results)).toBe(false);
    expect(validCycleDips({ ...dips, rows: [original, original] }, results)).toBe(false);
    expect(validCycleDips(dips, [...results, results[0]!])).toBe(false);
    const twin = { ...original, key: 'memory.bandwidth/z' };
    for (const r of results) r.metrics.push({ ...r.metrics[0]!, key: 'z' });
    expect(validCycleDips({ ...dips, rows: [original, twin] }, results)).toBe(true);
    expect(validCycleDips({ ...dips, rows: [twin, original] }, results)).toBe(false);
    results[2]!.settings = 'changed';
    expect(validCycleDips(dips, results)).toBe(false);
  });

  it('requires both counts to match the median when there is one observation per cycle', () => {
    const { cycle_dips: dips, results } = withDips();
    for (const result of results) result.metrics[0]!.summary.n = 1;
    const row = dips.rows[0]!;
    expect(validCycleDips(dips, results)).toBe(false);
    row.all_reps_below = row.below;
    expect(validCycleDips(dips, results)).toBe(false);
    row.any_rep_below = row.below;
    expect(validCycleDips(dips, results)).toBe(true);
  });

  it('rejects a mismatched cycle count before displaying any of the report', async () => {
    const data = withDips();
    data.cycle_dips.later_cycles++;
    request.mockResolvedValueOnce(response(data));
    render(<App />);
    expect(await screen.findByRole('alert')).toBeTruthy();
    expect(screen.queryByText('Raw measurements')).toBeNull();
  });
});

describe('recorded variation', () => {
  it('opens the first peak cycle even after an incomplete pass, without selecting a different score', async () => {
    request.mockResolvedValueOnce(response(withVariation()))
      .mockResolvedValueOnce(new Response(JSON.stringify({ ...series(), module_status: 'degraded' })));
    render(<App />);
    expect(await screen.findByText(/Cycle 0 · Overall median CV 1.00%/)).toBeTruthy();
    expect(screen.getByText('Excluded')).toBeTruthy();
    expect(screen.getByText('42.00%')).toBeTruthy();
    expect(screen.getByText('Summary only')).toBeTruthy();
    expect(request).toHaveBeenCalledTimes(1);
    const button = screen.getByRole('button', { name: 'Inspect peak CV for cpu.mixed/hash.single cycle 2' });
    button.focus();
    fireEvent.click(button);
    expect(await screen.findByRole('table', { name: 'Recorded repetitions' })).toBeTruthy();
    expect(request.mock.calls[1]![0]).toContain('metric=hash.single&cycle=2&digest=');
    fireEvent.click(screen.getByRole('button', { name: 'Close' }));
    expect(document.activeElement).toBe(button);
  });

  it('distinguishes a missing CV from zero and follows the earlier network policy', async () => {
    const data = withVariation();
    data.scoring_model = 'dbs/0.2.0-dev';
    data.results[0]!.metrics[0]!.summary.cv = null;
    data.results[1]!.metrics[0]!.summary.cv = 0;
    const [compute, network] = data.variation.categories;
    compute!.median_cv = null;
    compute!.with_cv = 0;
    network!.included_in_stability = true;
    network!.median_cv = network!.peak!.cv = data.variation.median_cv = 0;
    request.mockResolvedValueOnce(response(data));
    render(<App />);
    expect(await screen.findByText(/Overall median CV 0.00%/)).toBeTruthy();
    expect(screen.getByText('No observations')).toBeTruthy();
    expect(screen.queryByText('Excluded')).toBeNull();
  });

  const invalid: [string, (v: Variation) => void][] = [
    ['cycle', v => { v.scored_cycle = 3; }],
    ['overall median', v => { v.median_cv = 0.85; }],
    ['category median', v => { v.categories[0]!.median_cv = 0; }],
    ['missing CV', v => { v.categories[0]!.with_cv = 0; }],
    ['coverage', v => { v.categories[0]!.present++; }],
    ['network rule', v => { v.categories[1]!.included_in_stability = true; }],
    ['duplicate metric', v => { v.categories[1]!.keys.push(v.categories[0]!.keys[0]!); }],
    ['unknown key', v => { v.categories[0]!.keys.push('cpu.mixed/missing'); }],
    ['missing peak', v => { v.categories[0]!.peak = null; }],
    ['different peak', v => { v.categories[0]!.peak!.cv = 0; }],
    ['wrong peak key', v => { v.categories[0]!.peak!.key = 'unrelated'; }],
    ['later peak', v => { v.categories[0]!.peak!.cycle = 3; v.categories[0]!.peak!.degraded = false; }],
    ['status', v => { v.categories[0]!.peak!.degraded = false; }],
  ];
  it.each(invalid)('refuses a conflicting %s without rendering any result', async (_, edit) => {
    const data = withVariation();
    edit(data.variation);
    request.mockResolvedValueOnce(response(data));
    render(<App />);
    expect(await screen.findByRole('alert')).toBeTruthy();
    expect(screen.queryByText('Raw measurements')).toBeNull();
  });
});

describe('recorded repetitions', () => {
  const show = (cycle = 2) => screen.getByRole('button', {
    name: `Inspect repetitions for cpu.mixed hash.single cycle ${cycle}`,
  });
  const reply = (data: unknown, status = 200) => new Response(JSON.stringify(data), { status });

  it('fetches one row only on demand, even in Strict Mode, without a bearer', async () => {
    request.mockImplementation(async () => response(saved()));
    render(<StrictMode><App /></StrictMode>);
    await screen.findByText('Raw measurements');
    request.mockReset().mockResolvedValueOnce(reply(series()));
    fireEvent.click(show());
    expect(await screen.findByRole('table', { name: 'Recorded repetitions' })).toBeTruthy();
    expect(request).toHaveBeenCalledTimes(1);
    const [url, init] = request.mock.calls[0]!;
    expect(url).toBe(`./api/v1/runs/${id}/samples?module=cpu.mixed&metric=hash.single&cycle=2&digest=${encodeURIComponent(digest)}`);
    expect(init).toMatchObject({ credentials: 'same-origin', mode: 'same-origin', redirect: 'error', cache: 'no-store' });
    expect(init!.headers).toBeUndefined();
    expect(screen.getByText('Warm-up 0')).toBeTruthy();
    expect(screen.getByText('Measured 0')).toBeTruthy();
    expect(screen.getByText(/MAD flag/)).toBeTruthy();
    expect(screen.getByText(/7 measured · 1 warm-up · 0 unsuccessful · 1 flagged/)).toBeTruthy();
    expect(screen.getAllByTitle('119.5').length).toBe(4);
    fireEvent.click(screen.getByRole('button', { name: 'Close' }));
    expect(screen.queryByRole('dialog')).toBeNull();
    expect(FakeEventSource.instances).toHaveLength(0);
  });

  it('aborts a closed view, ignores a late reply and distinguishes a summary from zero', async () => {
    let finish!: (v: Response) => void;
    request.mockResolvedValueOnce(response(saved()))
      .mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }))
      .mockResolvedValueOnce(reply({ ...series(3), samples: [], summary_only: true }));
    render(<App />);
    await screen.findByText('Raw measurements');
    await act(async () => { fireEvent.click(show()); });
    expect(screen.getByText('Checking the saved recording…')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Close' }));
    expect(request.mock.calls[1]![1]!.signal!.aborted).toBe(true);
    fireEvent.click(show(3));
    await screen.findByText(/Summary only \(n = 7\)/);
    await act(async () => finish(reply(series())));
    expect(screen.queryByText('Measured 0')).toBeNull();
    expect(screen.getByText(/No individual repetitions/)).toBeTruthy();
  });

  it('handles a busy agent without polling and withholds a replacement recording', async () => {
    request.mockResolvedValueOnce(response(saved()))
      .mockResolvedValueOnce(reply({ code: 'state_busy' }, 409))
      .mockResolvedValueOnce(reply({ code: 'recording_changed' }, 409));
    render(<App />);
    await screen.findByText('Raw measurements');
    fireEvent.click(show());
    await screen.findByText(/The agent is busy/);
    expect(request).toHaveBeenCalledTimes(2);
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await screen.findByText(/The recording has changed/);
    expect(screen.queryByText('Measured 0')).toBeNull();
    expect(screen.queryByText('Retry')).toBeNull();
  });

  it.each([
    { cycle: 1 }, { module: 'other' }, { module_status: 'degraded' }, { metric: 'hash.multi' },
    { median: 121 }, { unit: 'ms' }, { events: 599 }, { local_verdict: 'valid' },
    { bundle_digest: 'other' }, { run_id: 'other' }, { summary_only: true },
    { samples: [] }, { samples: Array(513).fill(series().samples[0]) },
    { samples: [{ ...series().samples[0], mad_flag: true }, ...series().samples.slice(1)] },
    { samples: [{ ...series().samples[0], role: 'unsuccessful' }, ...series().samples.slice(1)] },
    { samples: [...series().samples.slice(0, -1), { ...series().samples.at(-1), median_without: null }] },
  ])('does not display mismatched or incomplete observations %#', async patch => {
    request.mockResolvedValueOnce(response(saved())).mockResolvedValueOnce(reply({ ...series(), ...patch }));
    render(<App />);
    await screen.findByText('Raw measurements');
    fireEvent.click(show());
    await screen.findByText(/Repetitions unavailable/);
    expect(screen.queryByText('Measured 0')).toBeNull();
  });
});

describe('saved recording', () => {
  it('keeps pgbench dispatch lag and paired p95s in the selected cycle', async () => {
    const { data, read } = savedPostgres();
    Object.assign(read, { private: 'PRIVATE' });
    request.mockResolvedValue(response(data));
    render(<App />);
    const region = await screen.findByRole('region', { name: 'PostgreSQL dispatch delay in cycle 2' });
    expect(region.closest('details')?.open).toBe(true);
    for (const text of ['Read-only', 'Read/write', '5.000 / 10.000', '7.000 / 12.000',
      '<0.001 / —', '41.67%', '>99.99%']) {
      expect(region.textContent).toContain(text);
    }
    expect(document.body.textContent).toContain('Read/write mean lag was 12.000 ms');
    expect(document.body.textContent).toContain('With 4 clients the target allows 20 ms');
    expect(document.body.textContent).not.toContain('Read-only mean lag');
    expect(document.body.textContent).not.toContain('PRIVATE');
    fireEvent.click(screen.getByText('Older'));
    expect(screen.getByText(/PostgreSQL dispatch delay/)).toBeTruthy();
    fireEvent.click(screen.getByText('Older'));
    expect(screen.queryByText(/PostgreSQL dispatch delay/)).toBeNull();
    expect(request).toHaveBeenCalledTimes(1);
  });

  it('shows one supported phase on a legacy run without inventing the other', async () => {
    const { data, work, read } = savedPostgres();
    work.module.version = '2.0.0';
    work.pgbench_timing = [read];
    work.metrics.pop();
    data.metrics--;
    request.mockResolvedValue(response(data));
    render(<App />);
    const summary = await screen.findByText(/PostgreSQL dispatch delay/);
    expect(summary.closest('details')?.open).toBe(false);
    fireEvent.click(summary);
    expect(document.body.textContent).not.toContain('Read/write');
    expect(document.body.textContent).not.toContain('Generator saturated');
    expect(document.body.textContent).not.toContain('fewer than 20 transactions');
  });

  it.each(['module', 'version', 'order', 'missing', 'repeat', 'units', 'direction', 'status',
    'total', 'negative', 'lag', 'limit', 'saturated', 'rate', 'clients', 'fraction', 'zero', 'extra',
    'short', 'rank', 'unpaired', 'marginal', 'missing tail', 'missing p95', 'mean'] as const)(
    'rejects inconsistent PostgreSQL timing (%s)', async issue => {
      const { data, work, read, write } = savedPostgres();
      switch (issue) {
        case 'module': work.module.id = 'database.cache'; break;
        case 'version': work.module.version = '1.0.2'; break;
        case 'order': work.pgbench_timing!.reverse(); break;
        case 'missing': work.pgbench_timing!.pop(); break;
        case 'repeat': work.pgbench_timing = [read, read]; break;
        case 'units': work.metrics[0]!.unit = 's'; break;
        case 'direction': work.metrics[0]!.direction = 'higher_is_better'; break;
        case 'status': work.status = 'completed'; break;
        case 'total': read.after_dispatch_us++; break;
        case 'negative': write.lag_us = -1; break;
        case 'lag': read.reported_lag_ms = 4.999; break;
        case 'limit': read.tolerance_ms = 6; break;
        case 'saturated': read.generator_saturated = true; break;
        case 'rate': read.offered_tps = 201; break;
        case 'clients': read.clients = 5; break;
        case 'fraction': read.transactions += 0.1; break;
        case 'zero': read.transactions = 0; break;
        case 'extra': read.transactions = 8193; break;
        case 'short': write.p95 = read.p95; break;
        case 'rank': read.p95!.scheduled_us++; break;
        case 'unpaired': read.p95!.after_dispatch_us++; break;
        case 'marginal':
          read.lag_us = 1;
          read.after_dispatch_us = read.scheduled_us - 1;
          read.reported_lag_ms = 0;
          read.p95!.lag_us = 1;
          break;
        case 'missing tail': read.p95 = null; break;
        case 'missing p95': work.metrics[1]!.key = 'read.latency_estimated_p95'; break;
        case 'mean': work.metrics[0]!.value += 0.001; break;
      }
      request.mockResolvedValue(response(data));
      render(<App />);
      expect((await screen.findByRole('alert')).textContent).toMatch(/Recording unavailable/);
      expect(screen.queryByText(/PostgreSQL dispatch delay/)).toBeNull();
    },
  );

  const prefix = {
    module: 'memory.bandwidth', cycle: 0, status: 'failed' as const, warmup_events: 4, measured_events: 20,
    zero_values: 0, last_seq: 37, last_metric: 'sequential_write.multi', last_rep: 5, last_warmup: false,
  };

  it('identifies the last signed sample without publishing a performance estimate', async () => {
    const data = saved('cancelled');
    data.evidence.incomplete_modules = 1;
    data.interrupted_streams = [{ ...prefix }];
    Object.assign(data.interrupted_streams[0]!, { value: 99999, raw: 'PRIVATE' });
    request.mockResolvedValue(response(data));
    render(<App />);
    const panel = await screen.findByRole('region', { name: 'Interrupted samples' });
    expect(panel.textContent).toContain('4 warmup · 20 measured');
    expect(panel.textContent).toContain('Last sample #37 · sequential_write.multi · rep 5 (measured)');
    expect(panel.textContent).toContain('do not count toward scores');
    expect(panel.textContent).not.toMatch(/99999|PRIVATE/);
    expect(panel.querySelector('button')).toBeNull();
  });

  it('keeps partial transport records and sample counts for the same attempt distinct', async () => {
    const data = saved('failed');
    data.evidence.incomplete_modules = 1;
    data.interrupted_attempts = [{ module: 'network.transfer', status: 'failed', cycle: 0,
      bytes_spent: 348, ceiling_bytes: 536870912, refused_status: 429 }];
    data.interrupted_streams = [{ ...prefix, module: 'network.transfer', last_metric: 'tcp_connect.mean',
      warmup_events: 1, measured_events: 0, last_rep: 0, last_warmup: true, zero_values: 1 }];
    request.mockResolvedValue(response(data));
    render(<App />);
    const panel = await screen.findByRole('region', { name: 'Interrupted samples' });
    expect(panel.textContent).toContain('zero values');
    expect(panel.textContent).toContain('rep 0 (warmup)');
    expect(screen.getByRole('region', { name: 'Interrupted attempts' }).textContent).toContain('429');
  });

  it.each([
    { warmup_events: -1 }, { measured_events: 0 }, { measured_events: 20.125 }, { zero_values: 25 },
    { cycle: -1 }, { last_seq: 12 }, { last_seq: 596 }, { last_metric: 'path/PRIVATE' },
    { last_rep: 24 }, { last_warmup: 1 }, { status: 'completed' }, { module: 'unknown' },
    { duplicate: true }, { legacy: true }, { contradicts: true }, { overlap: true },
  ])('refuses invalid interrupted samples %j', async issue => {
    const data = saved('failed');
    data.evidence.incomplete_modules = 2;
    data.interrupted_streams = [{ ...prefix }];
    Object.assign(data.interrupted_streams[0]!, issue);
    if ('duplicate' in issue) data.interrupted_streams.push({ ...prefix, last_seq: 111 });
    if ('legacy' in issue) data.telemetry_recomputed = false;
    if ('contradicts' in issue) {
      data.interrupted_streams[0]!.module = 'network.transfer';
      data.interrupted_attempts = [{ module: 'network.transfer', status: 'cancelled', cycle: 0,
        bytes_spent: 348, ceiling_bytes: 536870912, refused_status: 429 }];
    }
    if ('overlap' in issue) data.interrupted_streams.push({ ...prefix, cycle: 1, last_seq: 42 });
    request.mockResolvedValue(response(data));
    render(<App />);
    expect((await screen.findByRole('alert')).textContent).toMatch(/Recording unavailable/);
    expect(screen.queryByText('Interrupted samples')).toBeNull();
  });

  it('separates partial work from measured results and never renders raw context', async () => {
    const data = saved('failed');
    data.evidence.incomplete_modules = 4;
    data.interrupted_attempts = [
      { module: 'database.oltp', cycle: 0, status: 'failed',
        phases: [{ key: 'read.tps', transactions: 120, value: 6 }],
        stop: { stage: 'write.tps', exit: 2, no_space_reported: true } },
      { module: 'database.cache', cycle: 0, status: 'cancelled', rate_windows: 2, latency_probe: false },
      { module: 'deployment.container', cycle: 0, status: 'cancelled',
        builds: 2, save: true, load: false, starts: 0, health_attempts: 0 },
      { module: 'network.transfer', cycle: 0, status: 'failed',
        bytes_spent: 348, ceiling_bytes: 536870912, refused_status: 429 },
    ];
    Object.assign(data.interrupted_attempts[0]!, { error: 'PRIVATE', context: { query: 'PRIVATE' } });
    request.mockResolvedValue(response(data));
    render(<App />);
    const panel = await screen.findByRole('region', { name: 'Interrupted attempts' });
    for (const fragment of ['no metrics or scores', 'pgbench stopped during write.tps (exit 2)',
      'no space left', '6 tx/s', '120 transactions', '2 of 4 rate windows', 'builds 2',
      '348 of', 'Rejected HTTP response 429']) {
      expect(panel.textContent).toContain(fragment);
    }
    expect(document.body.textContent).not.toContain('PRIVATE');
    expect(panel.querySelector('button')).toBeNull();
  });

  it.each([
    ['unknown phase', { phases: [{ key: 'private', transactions: 2, value: 10 }] }],
    ['fractional transactions', { phases: [{ key: 'read.tps', transactions: 1.5, value: 10 }] }],
    ['zero measurement', { phases: [{ key: 'read.tps', transactions: 8, value: 0 }] }],
    ['phase at the failure', { phases: [{ key: 'write.tps', transactions: 8, value: 10 }] }],
    ['wrong status', { status: 'completed' }],
    ['unidentified module', { module: 'unknown' }],
    ['raw stop text', { stop: { stage: 'private', exit: 1, no_space_reported: true } }],
    ['unrecorded error', { stop: { stage: 'write.tps', exit: 0, no_space_reported: false } }],
    ['duplicate attempt', { duplicate: true }],
    ['no incomplete evidence', { unaccounted: true }],
  ])('rejects a contradictory interrupted attempt with %s', async (_, issue) => {
    const data = saved('failed');
    data.evidence.incomplete_modules = 'unaccounted' in issue ? 0 : 2;
    data.interrupted_attempts = [{
      module: 'database.oltp', cycle: 0, status: 'failed',
      phases: [{ key: 'read.tps', transactions: 120, value: 6 }],
      stop: { stage: 'write.tps', exit: 2, no_space_reported: true },
    }];
    Object.assign(data.interrupted_attempts[0]!, issue);
    if ('duplicate' in issue) data.interrupted_attempts.push(data.interrupted_attempts[0]!);
    request.mockResolvedValue(response(data));
    render(<App />);
    expect((await screen.findByRole('alert')).textContent).toMatch(/Recording unavailable/);
    expect(screen.queryByText('Interrupted attempts')).toBeNull();
  });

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
    expect(screen.queryByText(/Local HTTP traffic/)).toBeNull();
    expect(screen.queryByText(/Live values/)).toBeNull();
    expect(screen.getByRole('slider').getAttribute('aria-valuetext')).toBe('Cycles 2 and 3');
    fireEvent.click(screen.getByText('Older'));
    expect(screen.getByRole('slider').getAttribute('aria-valuetext')).toBe('Cycles 1 and 2');
    expect(request).toHaveBeenCalledTimes(2);
    expect(FakeEventSource.instances).toHaveLength(0);
  });

  it('shows missing guards and separates the workload, request and elapsed time', async () => {
    const data = saved();
    data.profile = 'custom';
    data.duration_ms = 168447;
    data.conditions = {
      workload_profile: 'endurance', cycle_target_minutes: 3, duration_ms: data.duration_ms,
      guard_messages: 3, guard_limits: ['external_load', 'other'], stop_notice: null,
    };
    request.mockResolvedValue(response(data));
    render(<App />);
    const region = await screen.findByRole('region', { name: 'Recorded result' });
    expect(region.textContent).toContain('Workloadendurance');
    expect(region.textContent).toContain('3 min');
    expect(region.textContent).toContain('11.553 s below target');
    expect(region.textContent).toContain('external load ceiling was unavailable');
    expect(region.textContent).toContain('another guard limitation');
    expect(region.textContent).not.toContain('early stop');
  });

  it('reports a write budget stop separately from exceeding a short target', async () => {
    const data = saved();
    data.profile = 'custom';
    data.duration_ms = 120001;
    data.conditions = {
      workload_profile: 'endurance', cycle_target_minutes: 2, duration_ms: data.duration_ms,
      guard_messages: 0, guard_limits: [], stop_notice: 'write_allowance',
    };
    request.mockResolvedValue(response(data));
    render(<App />);
    const region = await screen.findByRole('region', { name: 'Recorded result' });
    expect(region.textContent).toContain('0.001 s above target');
    expect(region.textContent).toContain('stay within the write budget');
    expect(region.textContent).not.toContain('Guard limitations');
  });

  it.each(['target', 'profile', 'duration', 'count', 'empty', 'duplicate', 'unknown', 'stop'] as const)(
    'rejects inconsistent run conditions (%s)', async issue => {
      const data = saved();
      data.profile = 'custom';
      data.conditions = {
        workload_profile: 'endurance', cycle_target_minutes: 2, duration_ms: data.duration_ms,
        guard_messages: 2, guard_limits: ['container_load', 'md_raid'], stop_notice: null,
      };
      switch (issue) {
        case 'target': data.conditions.cycle_target_minutes = 1441; break;
        case 'profile': data.conditions.workload_profile = 'quick'; break;
        case 'duration': data.conditions.duration_ms++; break;
        case 'count': data.conditions.guard_messages = 1; break;
        case 'empty': data.conditions.guard_limits = []; break;
        case 'duplicate': data.conditions.guard_limits = ['md_raid', 'md_raid']; break;
        case 'unknown': Object.assign(data.conditions, { guard_limits: ['constructor'] }); break;
        case 'stop': Object.assign(data.conditions, { stop_notice: 'PRIVATE' }); break;
      }
      request.mockResolvedValue(response(data));
      render(<App />);
      expect((await screen.findByRole('alert')).textContent).toMatch(/Recording unavailable/);
      expect(screen.queryByText(/PRIVATE|Guard limitations/)).toBeNull();
    },
  );

  it('keeps the CPU speedup summary over all matched cycles when moving the window', async () => {
    const { data } = savedCpu();
    data.cpu_scaling!.affinity_topology = { allowed_cpus: 8, reported_cores: 4, includes_siblings: true };
    data.cpu_scaling!.degraded_cycles = 1;
    data.results[0]!.status = 'degraded';
    request.mockResolvedValue(response(data));
    render(<App />);
    const section = await screen.findByRole('region', { name: 'CPU parallel scaling' });
    expect(section.textContent).toContain('8 logical workers versus one · 4 matched cycles');
    expect(section.textContent).toContain('8 logical CPUs on 4 reported cores');
    expect(section.textContent).toContain('Some allowed logical CPUs share a core.');
    expect(section.textContent).toContain('Includes 1 degraded CPU cycle.');
    const table = screen.getByRole('region', { name: 'Speedup by CPU kernel' });
    expect(table.textContent).toContain('Integer sort');
    expect(table.textContent).toContain('6.000×');
    expect(table.textContent).toContain('75.0%');
    expect(table.textContent).toContain('5.000–7.000×');
    expect(table.textContent).toContain('4.900–6.500×');
    const all = section.textContent;
    fireEvent.click(screen.getByText('Older'));
    expect(section.textContent).toEqual(all);
    expect(request).toHaveBeenCalledTimes(1);
  });

  it('distinguishes one logical CPU per core from an unknown topology', async () => {
    const { data } = savedCpu();
    data.cpu_scaling!.affinity_topology = { allowed_cpus: 8, reported_cores: 8, includes_siblings: false };
    request.mockResolvedValue(response(data));
    render(<App />);
    const section = await screen.findByRole('region', { name: 'CPU parallel scaling' });
    expect(section.textContent).toContain('The set allows one logical CPU per core.');
    expect(section.textContent).toContain('Actual worker placement is unknown.');
    expect(section.textContent).not.toContain('degraded CPU');
  });

  it('keeps warnings on older CPU reviews without guessing the topology', async () => {
    const { data } = savedCpu();
    data.results[1]!.status = data.results[2]!.status = 'degraded';
    request.mockResolvedValue(response(data));
    render(<App />);
    const section = await screen.findByRole('region', { name: 'CPU parallel scaling' });
    expect(section.textContent).toContain('Includes 2 degraded CPU cycles.');
    expect(section.textContent).not.toContain('CPU affinity');
  });

  it.each(['workers', 'efficiency', 'count', 'cycle', 'version', 'duplicate', 'unknown', 'range', 'bounds',
    'degraded', 'affinity', 'cores', 'siblings'] as const)(
    'rejects inconsistent CPU scaling (%s)', async issue => {
      const { data, cpu } = savedCpu();
      const first = cpu.kernels[0]!;
      switch (issue) {
        case 'workers': cpu.workers = 1; break;
        case 'efficiency': first.efficiency = 1; break;
        case 'count': cpu.cycles--; break;
        case 'cycle': data.results[2]!.cycle = 1; break;
        case 'version': data.results[1]!.module.version = '3.0.0'; break;
        case 'duplicate': cpu.kernels[2] = first; break;
        case 'unknown': Object.assign(first, { key: 'unlisted' }); break;
        case 'range': first.min_speedup = 10; break;
        case 'bounds': first.speedup_after_one_replacement[1] = 4; break;
        case 'degraded': data.cpu_scaling!.degraded_cycles = 3; break;
        case 'affinity': case 'cores': case 'siblings':
          data.cpu_scaling!.affinity_topology = {
            allowed_cpus: issue === 'affinity' ? 6 : 8,
            reported_cores: issue === 'cores' ? 9 : 4, includes_siblings: issue !== 'siblings',
          };
          break;
      }
      request.mockResolvedValue(response(data));
      render(<App />);
      expect((await screen.findByRole('alert')).textContent).toMatch(/Recording unavailable/);
      expect(screen.queryByText(/CPU parallel scaling/)).toBeNull();
    },
  );

  it('keeps process CPU and transfer counts with their original cycle', async () => {
    const { data, web } = savedWeb();
    Object.assign(web.shapes[0]!, { errors: 1, cpu_us_per_success: null });
    Object.assign(web.shapes[1]!, { cpu_windows: 6, process_cpu_pct: null, cpu_us_per_success: null });
    request.mockResolvedValue(response(data));
    render(<App />);
    const summary = await screen.findByText(/HTTP work per response/);
    expect(summary.textContent).toMatch(/Cycle 2 .*8 connections/);
    expect(screen.getByText(/Local HTTP traffic/)).toBeTruthy();
    fireEvent.click(summary);
    const costs = screen.getByRole('region', { name: 'HTTP capacity in cycle 2' });
    expect(costs.textContent).toContain('6/7');
    expect(costs.textContent).toContain('1000.00');
    expect(costs.textContent).toContain('123.50');
    expect(costs.textContent?.match(/Unavailable/g)).toHaveLength(3);
    fireEvent.click(screen.getByText('Older'));
    expect(screen.getByText(/HTTP work per response/)).toBeTruthy();
    fireEvent.click(screen.getByText('Older'));
    expect(screen.queryByText(/HTTP work per response/)).toBeNull();
    expect(screen.queryByText(/Local HTTP traffic/)).toBeNull();
    expect(request).toHaveBeenCalledTimes(1);
  });

  it.each(['errors', 'clock', 'bytes', 'repeat', 'negative', 'version'] as const)(
    'rejects inconsistent web capacity (%s)', async issue => {
      const { data, web } = savedWeb();
      const shape = web.shapes[0]!;
      switch (issue) {
        case 'errors': shape.errors++; break;
        case 'clock': shape.cpu_windows--; break;
        case 'bytes': shape.body_bytes++; break;
        case 'repeat': web.shapes[1] = shape; break;
        case 'negative': shape.cpu_us_per_success = -1; break;
        case 'version': data.results[2]!.module.version = '2.1.0'; break;
      }
      request.mockResolvedValue(response(data));
      render(<App />);
      expect((await screen.findByRole('alert')).textContent).toMatch(/Recording unavailable/);
      expect(screen.queryByText(/HTTP work per response/)).toBeNull();
    },
  );

  it.each(['failed', 'cancelled'] as const)('shows %s without manufacturing measurements', async state => {
    request.mockResolvedValue(response(saved(state)));
    render(<App />);
    expect((await screen.findByText('Run state')).nextElementSibling?.textContent).toBe(state);
    expect(screen.getByText('No measurements recorded.')).toBeTruthy();
    expect(screen.queryByText('Recorded telemetry')).toBeNull();
  });

  it('explores the full recording and distinguishes gaps, measured zeros and missing sensors', async () => {
    request.mockResolvedValue(response(withTimeline()));
    render(<App />);
    expect(await screen.findByText('Whole recording timeline')).toBeTruthy();
    expect(screen.getByText(/Longest interval between ticks was 9 s/)).toBeTruthy();
    const panel = screen.getByRole('region', { name: 'Whole recording timeline' });
    const selected = () => panel.querySelector('[aria-live]')?.textContent;
    expect(selected()).toContain('0 % · 1 of 1 tick');
    expect(selected()).toContain('No recorded cycle assignment');
    fireEvent.click(screen.getByRole('button', { name: 'Next window' }));
    expect(selected()).toContain('No telemetry in this window');
    fireEvent.click(screen.getByRole('button', { name: 'First maximum' }));
    expect(selected()).toContain('65.00–80.00 %');
    expect(selected()).toContain('cycles 1 through 3');
    const choose = (value: string) => fireEvent.change(screen.getByLabelText('Signal'), { target: { value } });
    choose('cpu_critical_margin_c');
    expect(selected()).toContain('-1.000–2.000 °C · 2 of 2 ticks · Partial coverage');
    choose('cpu_freq_mhz');
    expect(selected()).toContain('No reading for this field');
    expect(panel.querySelector('svg')).toBeNull();
    choose('agent_rss_mib');
    fireEvent.click(screen.getByRole('button', { name: 'First minimum' }));
    expect(selected()).toContain('32 MiB');
    fireEvent.change(screen.getByLabelText('Time window'), { target: { value: '2' } });
    expect(selected()).toContain('10–15 s');
    expect(request).toHaveBeenCalledTimes(1);
    expect(FakeEventSource.instances).toHaveLength(0);
  });

  function withCycleMemory() {
    const data = withTimeline();
    data.metrics = 9;
    data.evidence.sampled_metrics = 9;
    data.agent_rss_missing = false;
    data.results = Array.from({ length: 9 }, (_, cycle) => ({ ...data.results[0]!, cycle }));
    const end = data.milestones.at(-1)!;
    if (end.type === 'run.completed') end.modules_completed = 9;
    const t = data.timeline;
    const blank = t.windows[1]!;
    t.cycle_rss = { cycles: 9, group_cycles: 3, min_ticks: 3, max_ticks: 3,
      opening_mib: 10.25, closing_mib: 25.75 };
    t.ticks = 27;
    t.longest_gap = { start_ms: 4100, end_ms: 5100 };
    t.windows = [0, 1, 2].map(i => ({
      ...blank, ticks: 9, first_ms: i * 5000 + 100, last_ms: i * 5000 + 4100,
      cycle_ticks: 9, first_cycle: i * 3, last_cycle: i * 3 + 2,
      agent_rss_mib: { n: 9, min: 10 + 5 * i, max: 12 + 10 * i },
    }));
    data.telemetry = Array.from({ length: 27 }, (_, i) => ({
      ...telemetry(i + 1), mono_ms: 100 + Math.floor(i / 9) * 5000 + (i % 9) * 500,
      agent_rss_bytes: (i % 3 === 2 ? 12 + 10 * Math.floor(i / 9)
        : [10, 10.25, 11, 15, 16, 17, 20, 25.75, 26][Math.floor(i / 3)]!) * 1_048_576,
    }));
    return data;
  }

  it('compares per-cycle minimum RSS only when the agent memory signal is selected', async () => {
    request.mockResolvedValue(response(withCycleMemory()));
    render(<App />);
    const panel = await screen.findByRole('region', { name: 'Whole recording timeline' });
    expect(panel.textContent).not.toContain('Median of cycle minima');
    fireEvent.change(screen.getByLabelText('Signal'), { target: { value: 'agent_rss_mib' } });
    expect(panel.textContent).toContain('First 3 cycles 10.25 MiB');
    expect(panel.textContent).toContain('Last 3 cycles 25.75 MiB');
    expect(panel.textContent).toContain('Each of the 9 cycles had 3 readings');
    expect(panel.textContent).toContain('Agent RSS excludes child processes');
    fireEvent.change(screen.getByLabelText('Signal'), { target: { value: 'cpu_busy_pct' } });
    expect(panel.textContent).not.toContain('Median of cycle minima');
  });

  it('checks cycle minima against the full timeline and the ordered attempts', () => {
    for (const change of [
      { cycles: 3 }, { group_cycles: 4 }, { min_ticks: 1 }, { max_ticks: 4 },
      { opening_mib: 10.2501 }, { opening_mib: 22 }, { closing_mib: 11 }, { closing_mib: NaN },
    ]) {
      const data = withCycleMemory();
      Object.assign(data.timeline.cycle_rss!, change);
      expect(validTimeline(data.timeline, data)).toBe(false);
    }
    const data = withCycleMemory();
    expect(validTimeline(data.timeline, data)).toBe(true);
    data.results[4]!.status = 'degraded';
    expect(validTimeline(data.timeline, data)).toBe(false);
    data.results[4]!.status = 'completed';
    data.agent_rss_missing = true;
    data.timeline.windows[1]!.agent_rss_mib!.n = 8;
    expect(validTimeline(data.timeline, data)).toBe(false);
    // A missing reading strictly between two cycles is outside the comparison.
    data.timeline.windows[1]!.agent_rss_mib!.n = 9;
    data.timeline.windows[1]!.ticks++;
    data.timeline.ticks++;
    expect(validTimeline(data.timeline, data)).toBe(true);
    data.results.pop();
    expect(validTimeline(data.timeline, data)).toBe(false);
  });

  const timelineChanges: [string, (t: Timeline, data: SavedReview) => void][] = [
    ['retained-only telemetry', (_, data) => { data.telemetry_recomputed = false; }],
    ['incorrect duration', t => { t.duration_ms++; }],
    ['incorrect interval', t => { t.window_ms--; }],
    ['omitted window', t => { t.windows.splice(1, 1); }],
    ['lost tick', t => { t.ticks++; }],
    ['gap outside the recording', t => { t.longest_gap!.end_ms = 20_000; }],
    ['hidden gap', t => { t.longest_gap!.end_ms--; }],
    ['invented gap endpoint', t => { t.longest_gap!.start_ms = 0; }],
    ['tick in the wrong window', t => { t.windows[2]!.first_ms = 9999; }],
    ['absent cycle', t => { t.windows[2]!.cycle_ticks = 0; }],
    ['reversed cycles', t => { t.windows[2]!.first_cycle = 4; }],
    ['invented minimum', t => { t.windows[0]!.cpu_freq_mhz = { n: 1, min: 0, max: 1 }; }],
    ['outside CPU capacity', t => { t.windows[2]!.cpu_busy_pct!.max = 101; }],
    ['too many readings', t => { t.windows[2]!.cpu_temp_c!.n = 3; }],
    ['mismatched agent peak', (_, data) => { data.agent_rss_peak = 1024; }],
    ['missing RSS flag', (_, data) => { data.agent_rss_missing = false; }],
  ];

  it.each(timelineChanges)('rejects a timeline with %s', async (_, change) => {
    const data = withTimeline();
    change(data.timeline, data);
    request.mockResolvedValue(response(data));
    render(<App />);
    expect((await screen.findByRole('alert')).textContent).toMatch(/Recording unavailable/);
    expect(screen.queryByText('Whole recording timeline')).toBeNull();
    expect(screen.queryByText('Raw measurements')).toBeNull();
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
