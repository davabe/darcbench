import { render, screen, within } from '@testing-library/react';
import { describe, expect, it } from 'vitest';

import { EventLog, MetricTable, RiskPanel, ScoreBoard, Telemetry } from './components';
import { category, metric, preflightCompleted } from './test/events';
import type { TelemetryPoint } from './useRunStream';

describe('MetricTable', () => {
  it('says when there is nothing to show', () => {
    render(<MetricTable metrics={[]} />);
    expect(screen.getByText('No measurements yet.')).toBeTruthy();
  });

  it('preserves the ordering of a narrow median interval across a scale change', () => {
    const m = metric('probe', 1.00001);
    render(<MetricTable metrics={[{
      ...m, module: 'clock', cycle: 0,
      summary: { ...m.summary, min: 0.99999, max: 1.00002, ci95: [0.99999, 1.00002] },
    }]} />);
    expect(screen.getByText('1.00001')).toBeTruthy();
    expect(screen.getByText('0.99999 – 1.00002')).toBeTruthy();
  });

  it('shows module, cycle and precision without classifying stability from CV alone', () => {
    render(
      <MetricTable
        metrics={[
          { ...metric('startup.cold', 0.00001, 0.05), module: 'runtime.php', cycle: 0 },
          { ...metric('startup.cold', 100, 0.2), module: 'runtime.node', cycle: 1 },
          { module: 'runtime.node', cycle: null, key: 'live.one', value: 3, unit: 'ms' },
        ]}
      />,
    );

    const row = (key: string) => screen.getByText(key).closest('tr')!;
    expect(within(row('live.one')).getByText('live')).toBeTruthy();
    expect(screen.getAllByText('startup.cold')).toHaveLength(2);
    expect(within(row('runtime.php')).getByText('0')).toBeTruthy();
    expect(within(row('runtime.php')).getByText('1.000e-5')).toBeTruthy();
    expect(within(row('20.0%')).getByText('1')).toBeTruthy();
    expect(screen.getByText('20.0%').className).not.toContain('alert');
    expect(screen.getByText(/descriptive for adaptive sampling/)).toBeTruthy();
  });
});

describe('ScoreBoard', () => {
  it('exposes the final number to assistive technology, not the animation', () => {
    render(
      <ScoreBoard total={1234.4} categories={[category('compute', 812.6)]} provisional verdict="self_reported" />,
    );

    expect(screen.getByText('Total score 1234')).toBeTruthy();
    expect(screen.getByText('Compute 813')).toBeTruthy();
    expect(screen.getByText(/DARCBench Total/).textContent).toContain('(provisional)');
    expect(screen.getByText('Result state: self reported')).toBeTruthy();
  });

  it('says there is no score yet rather than showing zero', () => {
    render(<ScoreBoard total={null} categories={[]} provisional={false} verdict={null} />);

    expect(screen.getByText('No total score yet')).toBeTruthy();
    expect(screen.getByText('No scores yet.')).toBeTruthy();
  });

  it('shows a category weight only when it carries one', () => {
    render(
      <ScoreBoard
        total={1}
        categories={[category('compute', 1, 0.3), category('single_core', 1, 0)]}
        provisional={false}
        verdict={null}
      />,
    );

    expect(screen.getAllByText(/mean weight/)).toHaveLength(1);
    expect(screen.getByText('Nominal 30% · mean weight 100.00%')).toBeTruthy();
  });

  it('keeps network diagnostics out of both scored weights and facets', () => {
    render(<ScoreBoard total={500} provisional={false} verdict="partial"
      categories={[category('network', 12, 0), category('compute', 500, 0.26)]} />);
    expect(screen.getByText(/Diagnostic only · excluded from Total/)).toBeTruthy();
    expect(screen.getByText('Nominal 26% · mean weight 100.00%')).toBeTruthy();
  });

  it('renormalizes over scored categories as a provisional basket changes', () => {
    const quick = [
      category('compute', 400, 0.26), category('memory', 800, 0.12),
      category('storage', 500, 0.2), category('multi_core', 1500, 0),
    ];
    const { rerender } = render(
      <ScoreBoard total={500} categories={quick} provisional verdict={null} />,
    );
    expect(screen.getByText('Nominal 26% · mean weight 44.83%')).toBeTruthy();
    const full = [...quick, category('web', 800, 0.18), category('network', 500, 0.08)];
    rerender(<ScoreBoard total={600} categories={full} provisional={false} verdict="partial" />);
    expect(screen.queryByText(/44.83%/)).toBeNull();
    expect(screen.getByText('Nominal 26% · mean weight 30.95%')).toBeTruthy();
    expect(screen.getByText('Nominal 18% · mean weight 21.43%')).toBeTruthy();
    expect(screen.getByText('Nominal 8% · mean weight 9.52%')).toBeTruthy();
  });
});

describe('RiskPanel', () => {
  it('names the risk in words and marks blocking findings', () => {
    render(
      <RiskPanel
        heading="Preflight"
        check={{
          ...preflightCompleted(0, false),
          findings: [{ check: 'web.listeners', severity: 'error', message: 'nginx is serving', blocking: true }],
          estimated_duration_s: 90,
        }}
      />,
    );

    expect(screen.getByText('Production risk')).toBeTruthy();
    expect(screen.getByText(/about 90s/)).toBeTruthy();
    const finding = screen.getByText('nginx is serving').closest('li')!;
    expect(within(finding).getByText('ERROR')).toBeTruthy();
    expect(within(finding).getByText('blocking')).toBeTruthy();
  });
});

describe('Telemetry', () => {
  const point = (overrides: Partial<TelemetryPoint> = {}): TelemetryPoint => ({
    monoMs: 0,
    cpuBusy: 99,
    cpuExternal: 0,
    cpuSteal: 0,
    load1: 1,
    memUsed: 2 * 1024 ** 3,
    memTotal: 8 * 1024 ** 3,
    freqMhz: null,
    tempC: null,
    ...overrides,
  });

  it('distinguishes a large residual from evidence of another workload', () => {
    render(<Telemetry latest={point({ cpuBusy: 100, cpuExternal: 100 })} history={[point()]} />);
    const tile = screen.getByText('Residual CPU').parentElement!;
    expect(within(tile).getByText('100.0%').classList.contains('alert')).toBe(false);
    expect(within(tile).getByText(/benchmark containers/)).toBeTruthy();
    expect(screen.queryByText('Other work')).toBeNull();
  });

  it('keeps the residual label even on quiet intervals', () => {
    render(<Telemetry latest={point({ cpuExternal: 2 })} history={[point()]} />);
    expect(screen.getByText('Residual CPU')).toBeTruthy();
    expect(screen.queryByText(/benchmark containers/)).toBeNull();
    expect(screen.queryByText(/elevated CPU steal/)).toBeNull();
  });

  it('distinguishes current agent RSS, an earlier sampled peak and unknown readings', () => {
    const agent = () => within(screen.getByText('Agent RSS').parentElement!);
    const { rerender } = render(<Telemetry latest={point()} history={[]} />);
    expect(agent().getByText('Unavailable')).toBeTruthy();
    expect(agent().queryByText(/peak/)).toBeNull();
    rerender(<Telemetry latest={point({ agentRssBytes: 2 ** 23 })} history={[]} agentRssPeakBytes={2 ** 24} />);
    expect(agent().getByText('8.0 MiB')).toBeTruthy();
    expect(agent().getByText('Sampled peak 16.0 MiB')).toBeTruthy();
    rerender(<Telemetry latest={point()} history={[]} agentRssPeakBytes={2 ** 24} agentRssPartial />);
    expect(agent().getByText('Unavailable')).toBeTruthy();
    expect(agent().getByText('Sampled peak 16.0 MiB · partial coverage')).toBeTruthy();
  });

  it('shows the core-only source and keeps lost coverage visible without a margin', () => {
    const coreCoverage = { channels: 12, alarm: false, at_max: false };
    const { rerender } = render(
      <Telemetry latest={point({ tempC: 36, criticalMarginC: 60, coreCoverage })} history={[]} />,
    );
    expect(screen.getByText('Hottest core')).toBeTruthy();
    expect(screen.getByText('12 core sensors · no package reading')).toBeTruthy();
    expect(screen.getByText('60.0 °C to critical')).toBeTruthy();
    rerender(<Telemetry latest={point({ coreCoverage, partialThermals: true })} history={[]} />);
    expect(screen.getByText('Incomplete sensor coverage')).toBeTruthy();
    expect(screen.queryByText(/to critical/)).toBeNull();
    rerender(
      <Telemetry latest={point({ coreCoverage: { ...coreCoverage, alarm: true, at_max: true } })} history={[]} />,
    );
    expect(screen.getByText('Critical alarm reported')).toBeTruthy();
    expect(screen.getByText('Core cooling limit reached')).toBeTruthy();
    rerender(<Telemetry latest={point({ tempC: 41 })} history={[]} />);
    expect(screen.getByText('Temperature')).toBeTruthy();
    expect(screen.queryByText('Hottest core')).toBeNull();
  });

  it('flags steal above 1%', () => {
    render(<Telemetry latest={point({ cpuSteal: 3 })} history={[point()]} />);
    expect(screen.getByText(/elevated CPU steal/)).toBeTruthy();
  });

  it('shows missing CPU samples as gaps and cgroup consumption independently', () => {
    const missing = point({ cpuBusy: null, cpuExternal: null, cpuSteal: null, cgroupCpus: 1.25, throttledPeriods: 0 });
    const { container } = render(<Telemetry latest={missing} history={[point(), missing, point()]} />);
    expect(screen.getAllByText('—')).toHaveLength(3);
    expect(screen.getByText('1.25 CPUs')).toBeTruthy();
    expect(screen.getByText('0 throttled periods')).toBeTruthy();
    expect(container.querySelector('svg path')?.getAttribute('d')).toMatch(/^M[^L]+M/);
  });

  it('says n/a for what the host does not expose', () => {
    render(<Telemetry latest={point()} history={[]} />);
    expect(screen.getAllByText('n/a')).toHaveLength(2);
    expect(screen.getByText('2.0 GiB')).toBeTruthy();
  });
});

describe('EventLog', () => {
  it('shows each line with its sequence number and severity', () => {
    render(<EventLog lines={[{ seq: 7, kind: 'module.warning', text: 'wide', severity: 'warning' }]} />);

    const line = screen.getByText('wide').closest('.log-line')!;
    expect(line.className).toContain('log-warning');
    expect(line.textContent).toContain('7');
  });
});
