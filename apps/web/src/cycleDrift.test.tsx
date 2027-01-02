import { render, screen, within } from '@testing-library/react';
import { describe, expect, it } from 'vitest';

import { CycleDriftPanel } from './cycleDrift';
import { cycleResult } from './measurements';
import { metric, moduleCompleted } from './test/events';
import type { Metric, ModuleResult } from './types';

function pass(cycle: number, metrics: Metric[], id = 'cpu.mixed'): ModuleResult {
  const { result } = moduleCompleted(cycle, metrics);
  return { ...result, cycle, module: { ...result.module, id } };
}

function latency(value: number): Metric {
  return { ...metric('cost', value), unit: 'ms', direction: 'lower_is_better' };
}

describe('CycleDriftPanel', () => {
  it('uses only the first and last complete cycles, even with recovery and a partial final pass', () => {
    const cpu = (cycle: number, value: number) => pass(cycle, [metric('rate', value)]);
    const memory = (cycle: number, value: number) => pass(cycle, [metric('rate', value)], 'memory.bandwidth');
    const results = [
      cpu(0, 500), { ...memory(0, 1), status: 'failed' as const },
      memory(10, 110), cpu(10, 50),
      cpu(2, 100), { ...memory(2, 100), status: 'degraded' as const },
      cpu(11, 200), { ...memory(11, 1), status: 'cancelled' as const },
    ];
    render(<CycleDriftPanel results={results.map(cycleResult)} incomplete={false} />);

    const panel = screen.getByRole('region', { name: 'Cycle drift' });
    expect(panel.textContent).toContain('2 to 10');
    expect(panel.textContent).toContain('2 of 2 metrics compared');
    const row = (name: string) => within(screen.getByText(name).closest('div')!);
    expect(row('cpu.mixed/rate').getByText('-50.0%')).toBeTruthy();
    expect(row('memory.bandwidth/rate').getByText('+10.0%')).toBeTruthy();
    expect(screen.queryByText(/Cycle 11/)).toBeNull();
  });

  it('orders declines first and explains lower-is-better changes with both sample counts', () => {
    const last = latency(20);
    last.summary.n = 5;
    const results = [
      pass(0, [metric('near', 100), metric('gain', 120), latency(10)]),
      pass(1, [metric('near', 100.001), metric('gain', 150), last]),
    ];
    render(<CycleDriftPanel results={results.map(cycleResult)} incomplete={false} />);

    const terms = screen.getAllByRole('term');
    expect(terms.map(t => t.querySelector('code')?.textContent)).toEqual([
      'cpu.mixed/cost', 'cpu.mixed/near', 'cpu.mixed/gain',
    ]);
    const cost = within(terms[0]!.parentElement!);
    for (const text of ['ms · Lower is better', 'Cycle 0 · n=7', '10.00', 'Cycle 1 · n=5', '20.00', '-50.0%', 'worse']) {
      expect(cost.getByText(text)).toBeTruthy();
    }
    expect(screen.getByText('100.001')).toBeTruthy();
    expect(screen.getByText('no change')).toBeTruthy();
    expect(screen.getByText('+25.0%')).toBeTruthy();
    expect(screen.getByText('better')).toBeTruthy();
  });

  it('does not substitute intermediate measurements or mix incompatible and ambiguous series', () => {
    const measurements = () => ['steady', 'absent', 'unit', 'direction', 'repeat', 'empty', 'zero', 'invalid', 'overflow']
      .map(key => metric(key, 1));
    const middle = measurements();
    middle[2]!.unit = 'MiB/s';
    middle[3]!.direction = 'lower_is_better';
    middle.push(metric('repeat', 2));
    const last = measurements();
    last[5]!.summary.n = 0;
    last[6]!.value = 0;
    last[7]!.value = Infinity;
    last[8]!.value = Number.MAX_VALUE;
    const results = [
      pass(0, measurements()), pass(1, middle), pass(2, last.filter(m => m.key !== 'absent')),
    ];
    render(<CycleDriftPanel results={results.map(cycleResult)} incomplete={false} />);

    expect(screen.getByRole('term').textContent).toContain('cpu.mixed/steady');
    expect(screen.getByText('8 unavailable')).toBeTruthy();
    expect(screen.getAllByRole('listitem', { hidden: true })).toHaveLength(8);
    expect(screen.queryByText(/NaN|Infinity/)).toBeNull();
  });

  it.each(['version', 'settings', 'memory plan', 'cache', 'storage', 'duplicate'])('rejects a module with a conflicting %s in any cycle', (conflict) => {
    const results = [0, 1, 2].map(c => pass(c, [metric('rate', 100)]));
    if (conflict === 'version') results[1]!.module.version = '2.0.0';
    if (conflict === 'settings') results[1]!.context = { threads: 4 };
    if (conflict === 'memory plan') results[1]!.context = { plan: { cache_bytes: 8192 } };
    if (conflict === 'cache') results[1]!.context = { cache_domains: [{ shared_by: 2 }] };
    if (conflict === 'storage') results[1]!.context = { plan: { direct_io: false } };
    if (conflict === 'duplicate') results.push(pass(1, [metric('rate', 100)]));
    render(<CycleDriftPanel results={results.map(cycleResult)} incomplete={false} />);
    expect(screen.getByText('1 unavailable')).toBeTruthy();
    expect(screen.queryByText('no change')).toBeNull();
  });

  it('omits comparisons for a single pass, an incomplete second cycle or a stream gap', () => {
    const early = pass(0, [metric('rate', 100)]);
    const late = pass(1, [metric('rate', 90)]);
    const { container, rerender } = render(<CycleDriftPanel results={[early].map(cycleResult)} incomplete={false} />);
    expect(container.childElementCount).toBe(0);
    rerender(<CycleDriftPanel results={[early, pass(0, [], 'memory.bandwidth'), late].map(cycleResult)} incomplete={false} />);
    expect(container.childElementCount).toBe(0);
    rerender(<CycleDriftPanel results={[early, late].map(cycleResult)} incomplete />);
    expect(container.childElementCount).toBe(0);
  });
});
