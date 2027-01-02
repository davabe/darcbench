import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest';

import type { AgentMeta, DarcEvent, PreflightCompleted, ProfileInfo } from './types';
import { category, metric, moduleCompleted, preflightCompleted, runCompleted, runCreated, sample, score, telemetry } from './test/events';
import fallbackHtml from '../../../crates/darcbench-agent/ui/fallback.html?raw';
import fallbackJs from '../../../crates/darcbench-agent/ui/fallback.js?raw';
import { liveReader, unsavedRunIds } from '../../../crates/darcbench-agent/ui/live.mjs';

const META: AgentMeta = {
  product: 'DARCBench',
  agent_version: '0.2.0',
  protocol: 'darcbench.events/1',
  bundle_schema: 'darcbench.bundle/1',
  scoring_model: 'dbs/0.2.0-dev',
  scoring_calibrated: false,
  authentication_required: true,
  loopback_only: true,
};

const PROFILES: ProfileInfo[] = [
  { key: 'web', standard: true, nominal_minutes: [8, 15], modules: [], available: false },
  { key: 'standard', standard: true, nominal_minutes: [10, 20], modules: ['cpu.mixed'], available: true },
  { key: 'quick', standard: true, nominal_minutes: [1, 2], modules: ['storage.mixed'], available: true },
];

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
}

/** The agent, as far as the dashboard's startup can see it. */
function agent({ sessionStatus = 200, active = false, activeProfile = 'quick', inventory = null as object | null,
  unsaved = undefined as unknown,
  capacity = undefined as object | undefined,
  preview = preflightCompleted(0) as PreflightCompleted,
  startStatus = 202, previewStatus = 200 } = {}) {
  return vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = new URL(String(input), window.location.href).pathname.replace(/^\/darcbench\//, '/');
    switch (path) {
      case '/api/v1/session':
        return sessionStatus === 200
          ? json({ ok: true })
          : json({ code: 'unauthorized', message: 'invalid token' }, sessionStatus);
      case '/api/v1/meta':
        return json(META);
      case '/api/v1/profiles':
        return json({ profiles: PROFILES });
      case '/api/v1/inventory':
        return json({ inventory, memory_capacity: capacity, redacted: true, performance_digest: '' });
      case '/api/v1/preflight':
        return previewStatus === 200 ? json(preview) : json({ message: 'Plan rejected' }, previewStatus);
      case '/api/v1/runs':
        if (init?.method === 'POST') {
          return startStatus === 202 ? json({ run_id: runCreated(0).run_id }, startStatus)
            : json({ message: 'Already running' }, startStatus);
        }
        if (new URL(String(input), window.location.href).searchParams.get('view') === 'saved') {
          return json({ runs: [], next: null, skipped: 0 });
        }
        return json({
          runs: active ? [{ run_id: runCreated(0).run_id, state: 'running', profile: activeProfile }] : [],
          unsaved_run_ids: unsaved,
        });
      default:
        return json({ code: 'not_found', message: path }, 404);
    }
  });
}

async function renderApp() {
  // `api.ts` holds the bearer token in module state; a fresh module per test.
  vi.resetModules();
  const { default: App } = await import('./App');
  return render(<App />);
}

beforeEach(() => {
  window.history.replaceState({}, '', '/');
});

describe('startup', () => {
  it('keeps RAID maintenance, coverage and reported mismatches distinct', async () => {
    vi.stubGlobal('fetch', agent({ inventory: {
      platform: { scope: 'bare_metal' }, cpu: { logical_cpus: 8 },
      memory: { total_bytes: 2 ** 30 }, software: { production_signals: [] }, gaps: [],
      storage: { md_raid: { arrays: 3, checking: 1, rebuilding: 0, degraded: 0, unknown: 1, mismatch_reports: 2 } },
    } }));
    await renderApp();
    const status = await screen.findByText(/Linux software RAID at inventory time/);
    expect(status.textContent).toMatch(/3 visible · 1 checking · 0 synchronising or repairing · 0 degraded/);
    expect(status.textContent).toMatch(/1 with incomplete coverage · 2 with reported mismatches/);
  });

  it.each([
    [0.001, [{ quota_us: 1000, period_us: 1000000 }], false, '0.001 CPU'],
    [null, [], false, 'No visible limit'],
    [null, undefined, true, 'Unresolved'],
    [null, undefined, false, 'Not recorded'],
  ] as const)('separates CPU workers, placement, counter scope and quota (%s, %j, %s)', async (quota, budgets, gap, label) => {
    vi.stubGlobal('fetch', agent({ inventory: {
      platform: { scope: 'container', cgroup_cpu_limit: quota, cgroup_cpu_budgets: budgets },
      cpu: { logical_cpus: 1, affinity_cpu_count: 8, proc_stat_cpu_count: 64, physical_cores: 4 },
      memory: { total_bytes: 2 ** 30 }, software: { production_signals: [] },
      gaps: gap ? [{ field: 'platform.cgroup_cpu_limit' }] : [],
    } }));
    await renderApp();
    await screen.findByText('This machine');
    const fact = (name: string) => screen.getByText(name).nextElementSibling?.textContent;
    expect(fact('Worker limit')).toBe('1');
    expect(fact('Allowed logical CPUs')).toBe('8');
    expect(fact('System CPU counters')).toBe('64');
    expect(fact('Physical cores')).toBe('4');
    expect(fact('cgroup CPU limit')).toBe(label);
    expect(fact('Visible RAM')).toBe('1.0 GiB');
    expect(fact('cgroup RAM cap')).toBe('Not recorded');
    expect(fact('RAM headroom')).toBe('Unavailable');
  });

  it.each([
    ['limited', 256 * 2 ** 20, 127 * 2 ** 20, '256.0 MiB', '127.0 MiB'],
    ['limited', 0, 0, '0 bytes', '0 bytes'],
    ['limited', 2 ** 20, null, '1.0 MiB', 'Unavailable'],
    ['unresolved', null, null, 'Unresolved', 'Unavailable'],
    ['no_visible_limit', null, 4 * 2 ** 30, 'No visible limit', '4.0 GiB'],
  ] as const)('separates visible RAM, cap and snapshot headroom (%s, %s)', async (status, cap, remaining, label, free) => {
    vi.stubGlobal('fetch', agent({
      inventory: { platform: { scope: 'container' }, cpu: { logical_cpus: 1 },
        memory: { total_bytes: 8 * 2 ** 30 }, software: { production_signals: [] }, gaps: [] },
      capacity: { visible_total_bytes: 8 * 2 ** 30, cgroup_status: status, cgroup_limit_bytes: cap, headroom_bytes: remaining },
    }));
    await renderApp();
    await screen.findByText('This machine');
    const fact = (name: string) => screen.getByText(name).nextElementSibling?.textContent;
    expect(fact('Visible RAM')).toBe('8.0 GiB');
    expect(fact('cgroup RAM cap')).toBe(label);
    expect(fact('RAM headroom')).toBe(free);
    expect(screen.getByText(/before benchmark reserves/)).toBeTruthy();
  });

  it('exchanges the token for a session before anything else, then scrubs it from the URL', async () => {
    window.history.replaceState({}, '', '/#token=s3cret');
    const fetchMock = agent();
    vi.stubGlobal('fetch', fetchMock);

    await renderApp();
    await screen.findByText('Run control');

    expect(String(fetchMock.mock.calls[0]?.[0])).toBe('./api/v1/session');
    expect(window.location.hash).toBe('');
    expect(window.location.search).toBe('');
  });

  it('keeps the token in the URL when the exchange fails, so the operator can retry', async () => {
    window.history.replaceState({}, '', '/?token=wrong');
    vi.stubGlobal('fetch', agent({ sessionStatus: 401 }));

    await renderApp();

    const message = (await screen.findByRole('alert')).textContent;
    expect(message).toContain('Not authenticated');
    expect(message).toContain('fixed token');
    expect(message).not.toContain('wrong');
    expect(window.location.search).toBe('?token=wrong');
  });

  it('selects the first profile this build can run, and says which ones it cannot', async () => {
    vi.stubGlobal('fetch', agent());

    await renderApp();
    const picker = (await screen.findByLabelText('Profile')) as HTMLSelectElement;

    expect(picker.value).toBe('standard');
    const web = Array.from(picker.options).find((option) => option.value === 'web')!;
    expect(web.disabled).toBe(true);
    expect(web.textContent).toContain('not implemented yet');
  });

  it('shows the calibration warning while the model is uncalibrated', async () => {
    vi.stubGlobal('fetch', agent());

    await renderApp();

    expect((await screen.findByText('Provisional scoring model.')).closest('[role="note"]')?.textContent).toContain(
      'dbs/0.2.0-dev',
    );
  });
});

// Exercise both consoles against the same protocol responses. The fallback
// script runs against an isolated DOM, never the live document or an agent.
describe.each(['dashboard', 'fallback'])('%s run control', (consoleName) => {
  let doc: Document;
  let streams: string[];
  let stream: EventTarget;
  const button = (name: string) => Array.from(doc.querySelectorAll('button')).find((b) => b.textContent === name)!;
  const check = () => button('Check preflight');
  const start = () => button('Start benchmark');
  const ack = () => doc.querySelector<HTMLInputElement>('input[type=checkbox]:not(:disabled)');
  const profile = () => doc.querySelector<HTMLSelectElement>('#profile')!;

  async function setup(options: Parameters<typeof agent>[0], token = true) {
    streams = [];
    vi.stubGlobal('EventSource', class extends EventTarget {
      static CLOSED = 2;
      constructor(url: string) {
        super();
        stream = this;
        streams.push(new URL(url, window.location.href).pathname);
      }
      close() {}
    });
    window.history.replaceState({}, '', '/darcbench/' + (token ? '?token=secret' : ''));
    const mock = agent(options);
    vi.stubGlobal('fetch', mock);
    if (consoleName === 'dashboard') {
      await renderApp();
      doc = document;
      await screen.findByText('Run control');
    } else {
      const frame = document.body.appendChild(document.createElement('iframe'));
      onTestFinished(() => frame.remove());
      doc = frame.contentDocument!;
      doc.body.innerHTML = new DOMParser().parseFromString(fallbackHtml, 'text/html').body.innerHTML;
      new Function('document', 'liveReader', 'unsavedRunIds', fallbackJs)(doc, liveReader, unsavedRunIds);
      doc.dispatchEvent(new Event('DOMContentLoaded'));
      expect(doc.querySelector('script')?.getAttribute('src')).toBe('./__darcbench/fallback.js');
    }
    await waitFor(() => expect(profile().value).toBe(options?.active ? options.activeProfile ?? 'quick' : 'standard'));
    const plans = (name: string) => mock.mock.calls.filter(([url, init]) =>
      String(url).endsWith('/' + name) && init?.method === 'POST',
    ).map(([, init]) => JSON.parse(String(init?.body)));
    return plans;
  }

  it('recovers failed results after reload with no bearer token or history entry', async () => {
    const one = runCreated(0).run_id;
    const two = 'run_' + 'c'.repeat(32);
    await setup({ unsaved: [one, null, '../elsewhere', two, one, [two]] }, false);
    await waitFor(() => expect(doc.querySelectorAll('a[download]')).toHaveLength(2));
    const links = Array.from(doc.querySelectorAll<HTMLAnchorElement>('a[download]'));
    expect(links.map(a => a.download)).toEqual([one + '.json', two + '.json']);
    expect(links.map(a => a.getAttribute('href'))).toEqual([one, two].map(id => `./api/v1/runs/${id}/bundle`));
    expect(doc.querySelector('[aria-label="Unsaved results"]:not([hidden])')).not.toBeNull();
    expect(start().disabled).toBe(true);
    expect(streams).toEqual([]);
  });

  it.each([true, false])('refreshes unsaved results when a run fails (save failure %s)', async lost => {
    const ids: string[] = [];
    await setup({ active: true, unsaved: ids });
    await waitFor(() => expect(streams.length).toBe(1));
    const event = runCompleted(0);
    event.state = 'failed';
    event.verdict.state = 'invalid';
    if (lost) ids.push(event.run_id);
    act(() => { stream.dispatchEvent(new MessageEvent(event.type, { data: JSON.stringify(event) })); });
    await waitFor(() => expect(doc.body.textContent).toContain('Scores withheld.'));
    await waitFor(() => expect(doc.querySelectorAll('a[download]')).toHaveLength(lost ? 1 : 0));
    expect(Boolean(doc.querySelector('[aria-label="Unsaved results"]:not([hidden])'))).toBe(lost);
  });

  it('keeps unsaved downloads out of the way while a measurement runs', async () => {
    await setup({ active: true, unsaved: ['run_' + 'd'.repeat(32)] });
    await waitFor(() => expect(streams.length).toBe(1));
    await waitFor(() => expect(doc.body.textContent).toContain('Downloads resume after the current run.'));
    expect(doc.querySelector('a[download]')).toBeNull();
    const event = runCompleted(0);
    act(() => { stream.dispatchEvent(new MessageEvent(event.type, { data: JSON.stringify(event) })); });
    await waitFor(() => expect(doc.querySelectorAll('a[download]')).toHaveLength(1));
  });

  it.each(['provisional', 'gap before final', 'gap after final', 'complete'] as const)(
    'requires a continuous final score and a terminal verdict (%s)', async scenario => {
      await setup({ active: true });
      await waitFor(() => expect(streams.length).toBeGreaterThan(0));
      const send = (event: { type: string }) => {
        act(() => { stream.dispatchEvent(new MessageEvent(event.type, { data: JSON.stringify(event) })); });
      };
      const points = [category('compute', 7531)];
      send(score(0, false, points, 8642));
      await waitFor(() => expect(doc.body.textContent).toContain('8642'));
      if (scenario !== 'provisional') {
        send(score(scenario === 'gap before final' ? 2 : 1, true, points, 9167));
        if (scenario === 'gap before final') {
          await waitFor(() => expect(doc.body.textContent).toContain('Live scores unavailable'));
          expect(doc.body.textContent).not.toContain('9167');
        } else {
          await waitFor(() => expect(doc.body.textContent).toContain('9167'));
          expect(doc.body.textContent).toContain('Total (provisional)');
        }
      }
      send(runCompleted(scenario === 'provisional' ? 1 : scenario === 'complete' ? 2 : 3));
      if (scenario === 'complete') {
        await waitFor(() => expect(doc.body.textContent).toContain('Total (uncalibrated)'));
        expect(doc.body.textContent).not.toContain('Total (provisional)');
        expect(doc.body.textContent).toContain('9167');
        expect(doc.body.textContent).toContain('7531');
      } else {
        await waitFor(() => expect(doc.body.textContent).toContain('Live scores unavailable'));
        for (const value of ['8642', '9167', '7531']) expect(doc.body.textContent).not.toContain(value);
      }
    },
  );

  it.each(['cancelled', 'invalid', 'invalidated'] as const)('withdraws visible scores after %s', async (reason) => {
    await setup({ active: true });
    await waitFor(() => expect(streams.length).toBeGreaterThan(0));
    const send = (event: { type: string }) => {
      act(() => { stream.dispatchEvent(new MessageEvent(event.type, { data: JSON.stringify(event) })); });
    };
    send(score(0, true, [category('compute', 7531)], 8642));
    await waitFor(() => expect(doc.body.textContent).toContain('8642'));
    expect(doc.body.textContent).toContain('7531');
    const event = runCompleted(1);
    if (reason === 'cancelled') event.state = 'cancelled';
    else event.verdict.state = 'invalid';
    send(reason === 'invalidated' ? { ...event, type: 'run.invalidated' } : event);
    await waitFor(() => expect(doc.body.textContent).toContain('Scores withheld.'));
    expect(doc.body.textContent).not.toContain('8642');
    expect(doc.body.textContent).not.toContain('7531');
  });

  it('keeps missing CPU, memory and load separate from real zeroes', async () => {
    await setup({ active: true });
    await waitFor(() => expect(streams.length).toBeGreaterThan(0));
    const show = (data: ReturnType<typeof telemetry>) => {
      act(() => {
        stream.dispatchEvent(new MessageEvent('module.telemetry', { data: JSON.stringify(data) }));
      });
    };
    const value = (name: string) => {
      const label = Array.from(doc.querySelectorAll('.tile-label, .tile .k')).find(e => e.textContent === name);
      return label?.nextElementSibling?.textContent?.replace(/\s/g, '');
    };
    show({ ...telemetry(0, 0), cpu_unavailable: true });
    await waitFor(() => expect(value('CPU busy')).toBe('—'));
    expect(value('Residual CPU')).toBe('—');
    expect(value('CPU steal')).toBe('—');
    show({ ...telemetry(1, 97), cpu_external_unavailable: true });
    await waitFor(() => expect(value('CPU busy')).toBe('97.0%'));
    expect(value('Residual CPU')).toBe('—');
    show(telemetry(2, 45));
    await waitFor(() => expect(value('Residual CPU')).toBe('0.0%'));
    show({ ...telemetry(3), load1: 0, mem_total_bytes: 0, mem_used_bytes: 0,
      procfs: { load1: false, memory: false, swap: true } });
    await waitFor(() => expect(value('Load 1m')).toBe('—'));
    expect(value('Visible memory used')).toBe('—');
    show({ ...telemetry(4), load1: 0, mem_total_bytes: 2 ** 30, mem_used_bytes: 0,
      procfs: { load1: true, memory: true, swap: false } });
    await waitFor(() => expect(value('Load 1m')).toBe('0.00'));
    expect(value('Visible memory used')).toMatch(/^0\.0GiB/);
    show({ ...telemetry(5), mem_total_bytes: 2 ** 30, mem_used_bytes: 4096 });
    await waitFor(() => expect(value('Visible memory used')).toMatch(/^<0\.1GiB/));
  });

  const warning: PreflightCompleted = {
    ...preflightCompleted(0, false),
    findings: [{ check: 'production', message: 'Live traffic detected', severity: 'warning', blocking: false }],
  };

  it('presents resource estimates before starting and never forces a passing check', async () => {
    const plans = await setup({ preview: {
      ...preflightCompleted(0), estimated_bytes_written: 8 * 2 ** 20,
      estimated_write_volume_bytes: 64 * 2 ** 20, estimated_network_bytes: 5 * 2 ** 20,
      estimated_peak_memory_bytes: 16 * 2 ** 20,
    } });
    expect(start().disabled).toBe(true);
    fireEvent.click(check());
    await waitFor(() => expect(start().disabled).toBe(false));
    expect(plans('preflight')).toEqual([{ profile: 'standard', force: false }]);
    expect(plans('runs')).toEqual([]);
    for (const value of [8, 64, 5, 16]) expect(doc.body.textContent).toContain(`${value}.0 MiB`);
    expect(doc.body.textContent).not.toContain('Nothing is written');
    expect(ack()).toBeNull();
    fireEvent.click(start());
    await waitFor(() => expect(streams).toEqual([`/darcbench/api/v1/runs/${runCreated(0).run_id}/events`]));
    expect(plans('runs')).toEqual([{ profile: 'standard', force: false }]);
  });

  it('limits consent to one checked plan and consumes it even on a failed start', async () => {
    const plans = await setup({ preview: warning, startStatus: 409 });
    fireEvent.click(check());
    await waitFor(() => expect(ack()?.checked).toBe(false));
    expect(start().disabled).toBe(true);
    fireEvent.click(ack()!);
    expect(start().disabled).toBe(false);
    fireEvent.change(profile(), { target: { value: 'quick' } });
    expect(start().disabled).toBe(true);
    fireEvent.click(check());
    await waitFor(() => expect(ack()?.checked).toBe(false));
    expect(plans('preflight').at(-1)).toEqual({ profile: 'quick', force: false });
    fireEvent.click(ack()!);
    fireEvent.click(start());
    await waitFor(() => expect(check().disabled).toBe(false));
    expect(plans('runs')).toEqual([{ profile: 'quick', force: true }]);
    expect(start().disabled).toBe(true);
    fireEvent.click(check());
    await waitFor(() => expect(ack()?.checked).toBe(false));
  });

  it('never offers to override a blocker', async () => {
    const plans = await setup({ preview: { ...warning, findings: [
      ...warning.findings, { check: 'memory', message: 'Insufficient memory', severity: 'error', blocking: true },
    ] } });
    fireEvent.click(check());
    await waitFor(() => expect(doc.body.textContent).toContain('Insufficient memory'));
    expect(ack()).toBeNull();
    expect(start().disabled).toBe(true);
    expect(plans('runs')).toEqual([]);
  });

  it('fails closed when the plan is rejected', async () => {
    await setup({ previewStatus: 400 });
    fireEvent.click(check());
    await waitFor(() => expect(doc.body.textContent).toContain('Plan rejected'));
    expect(start().disabled).toBe(true);
  });

  it.each([false, true])('rejoins a run on reload, token present %s', async (token) => {
    await setup({ active: true }, token);
    await waitFor(() => expect(streams).toHaveLength(1));
    expect(start().disabled).toBe(true);
    expect(button('Cancel').disabled).toBe(!token);
    if (!token) expect(doc.body.textContent).toContain('Read-only session');
  });

  it('keeps two measured cycles plus live data and restores the picker after a custom run', async () => {
    await setup({ active: true, activeProfile: 'custom' });
    const send = (event: { type: string }) => {
      stream.dispatchEvent(new MessageEvent(event.type, { data: JSON.stringify(event) }));
    };
    let seq = 0;
    act(() => {
      for (const cycle of [0, 1, 4, 7, 9]) {
        const event = moduleCompleted(seq++, cycle === 9 ? [] : [metric('hash.single', cycle + 1)]);
        event.result.cycle = cycle;
        send(event);
      }
      const other = moduleCompleted(seq++, [metric('latency', 20)]);
      other.result.cycle = 9;
      other.result.module.id = 'memory.bandwidth';
      send(other);
      send(moduleCompleted(seq++, []));
      send(sample(seq++, { value: 12 }));
    });
    const cycles = () => Array.from(doc.querySelectorAll('[aria-label="Measurement values"] tbody tr'))
      .map(row => row.textContent?.includes('live') ? 'live' : row.children[1]?.textContent).sort();
    await waitFor(() => expect(cycles()).toEqual(['7', '9', 'live']));
    act(() => send(runCompleted(seq)));
    await waitFor(() => expect(cycles()).toEqual(['7', '9']));
    await waitFor(() => expect(profile().value).toBe('standard'));
    expect(profile().querySelector('option[value="custom"]')).toBeNull();
    expect(check().disabled).toBe(false);
  });

  it.each([false, true])('limits fresh replay after a malformed tail, recovered %s', async recovered => {
    await setup({ active: true });
    await waitFor(() => expect(streams).toHaveLength(1));
    const send = (event: DarcEvent) => {
      stream.dispatchEvent(new MessageEvent(event.type, { data: JSON.stringify(event) }));
    };
    const card = score(0, true, [category('compute', 7531)], 8642);
    const badEnd = () => {
      send({ ...runCompleted(1), final_seq: 2 });
      // A normal EOF would make the browser reconnect past this frame.
      const source = stream as EventTarget & { readyState: number; onerror: () => void };
      source.readyState = 0;
      source.onerror();
    };
    act(() => send(card));
    await waitFor(() => expect(doc.body.textContent).toContain('8642'));
    await act(async () => badEnd());
    await waitFor(() => expect(streams).toHaveLength(2));
    await act(async () => {
      send(card);
      if (recovered) send(runCompleted(1));
      else badEnd();
    });
    if (recovered) {
      await waitFor(() => expect(doc.body.textContent).toContain('Total (uncalibrated)'));
      expect(doc.body.textContent).toContain('8642');
    } else {
      await waitFor(() => expect(doc.body.textContent).toContain('disconnected'));
      expect(doc.body.textContent).toContain('Live scores unavailable');
      expect(doc.body.textContent).not.toContain('8642');
      expect(doc.body.textContent).not.toContain('7531');
    }
    expect(streams).toHaveLength(2);
  });

  it('renews an expired session once before replaying a closed stream', async () => {
    await setup({ active: true });
    await waitFor(() => expect(streams).toHaveLength(1));
    const sessions = () => vi.mocked(fetch).mock.calls.filter(([url]) => String(url).endsWith('/session')).length;
    expect(sessions()).toBe(1);
    for (let refusal = 0; refusal < 2; refusal++) {
      const source = stream as EventTarget & { readyState: number; onerror: () => void };
      source.readyState = 2;
      await act(async () => source.onerror());
      await act(async () => {});
    }
    await waitFor(() => expect(streams).toHaveLength(2));
    expect(sessions()).toBe(2);
    await waitFor(() => expect(doc.body.textContent).toContain('disconnected'));
  });
});

describe('joining a run the picker cannot offer', () => {
  async function joinCustom() {
    let source!: EventTarget;
    vi.stubGlobal('EventSource', class extends EventTarget {
      constructor() {
        super();
        source = this;
      }
      close() {}
    });
    window.history.replaceState({}, '', '/#token=secret');
    vi.stubGlobal('fetch', agent({ active: true, activeProfile: 'custom' }));
    await renderApp();
    const picker = await screen.findByLabelText<HTMLSelectElement>('Profile');
    await waitFor(() => expect(picker.value).toBe('custom'));
    return { source, picker };
  }

  it('returns to an available profile when it ends', async () => {
    const { source, picker } = await joinCustom();
    act(() => {
      const event = runCompleted(0);
      source.dispatchEvent(new MessageEvent(event.type, { data: JSON.stringify(event) }));
    });
    await waitFor(() => expect(picker.value).toBe('standard'));
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'Check preflight' }).disabled).toBe(false);
  });

  it('browses measured cycles without losing the live sample or moving a pinned pair', async () => {
    const { source } = await joinCustom();
    let seq = 0;
    function pass(cycle: number, empty = false) {
      const event = moduleCompleted(seq++, empty ? [] : [metric('rate', 100 + cycle)]);
      event.result.cycle = cycle;
      source.dispatchEvent(new MessageEvent(event.type, { data: JSON.stringify(event) }));
    }
    act(() => {
      pass(0);
      pass(1, true);
      pass(2);
      pass(10);
      pass(11);
    });
    const raw = within(screen.getByRole('region', { name: 'Raw measurements' }));
    const slider = await raw.findByRole('slider', { name: 'Browse measured cycles' });
    const cycles = () => raw.getAllByText('rate').map(cell => cell.closest('tr')!.cells[1]!.textContent);
    const button = (name: string) => raw.getByRole<HTMLButtonElement>('button', { name });
    expect(cycles()).toEqual(['10', '11']);
    expect(button('Latest').disabled).toBe(true);
    fireEvent.click(button('Older'));
    expect(cycles()).toEqual(['2', '10']);
    fireEvent.change(slider, { target: { value: '0' } });
    expect(slider.getAttribute('aria-valuetext')).toBe('Cycles 0 and 2');
    expect(button('Older').disabled).toBe(true);
    act(() => {
      pass(12);
      const live = sample(seq++);
      source.dispatchEvent(new MessageEvent(live.type, { data: JSON.stringify(live) }));
    });
    await raw.findByText('live');
    expect(cycles()).toEqual(['0', '2']);
    expect(screen.getByRole('region', { name: 'Cycle drift' }).textContent).toContain('0 to 12');
    fireEvent.click(button('Newer'));
    expect(cycles()).toEqual(['2', '10']);
    fireEvent.click(button('Latest'));
    expect(cycles()).toEqual(['11', '12']);
    act(() => pass(13));
    await waitFor(() => expect(cycles()).toEqual(['12', '13']));
    expect(raw.queryByText('live')).toBeNull();
  });

  it('keeps live samples separate from cycle medians and marks incomplete telemetry after a gap', async () => {
    const { source } = await joinCustom();
    const late = moduleCompleted(2, [metric('hash.single', 60)]);
    late.result.cycle = 1;
    act(() => {
      for (const event of [
        { ...runCreated(0, ['cpu.mixed']), profile: 'custom' }, moduleCompleted(1), late,
        sample(3, { value: 300 }), { ...telemetry(4), agent_rss_bytes: 2 ** 24 },
      ]) {
        source.dispatchEvent(new MessageEvent(event.type, { data: JSON.stringify(event) }));
      }
    });
    const panel = await screen.findByRole('region', { name: 'Cycle drift' });
    expect(within(panel).getByText('-50.0%')).toBeTruthy();
    const raw = within(screen.getByRole('region', { name: 'Raw measurements' }));
    expect(raw.getAllByText('hash.single')).toHaveLength(3);
    expect(raw.getByText('live')).toBeTruthy();
    expect(screen.getByText('Sampled peak 16.0 MiB')).toBeTruthy();
    act(() => {
      const event = runCompleted(6);
      source.dispatchEvent(new MessageEvent(event.type, { data: JSON.stringify(event) }));
    });
    expect(screen.queryByRole('region', { name: 'Cycle drift' })).toBeNull();
    expect(screen.getByText('Sampled peak 16.0 MiB · partial coverage')).toBeTruthy();
    expect(raw.getAllByText('hash.single')).toHaveLength(2);
  });
});
