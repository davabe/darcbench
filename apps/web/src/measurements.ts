import type { Metric, ModuleResult, Summary } from './types';
import type { WebCapacity } from './webCapacity';
import type { PgbenchTiming } from './pgbench';

/** The table and cycle comparison use the final estimates. All repetitions,
 * calibration attempts and diagnostics stay in the signed bundle. */
export type Measurement = Pick<Metric, 'key' | 'direction' | 'unit' | 'value'> & {
  summary: Pick<Summary, 'n' | 'cv' | 'ci95'>;
};

export type CycleResult = Pick<ModuleResult, 'module' | 'cycle' | 'status'> & {
  settings: string;
  metrics: Measurement[];
  web_capacity?: WebCapacity;
  pgbench_timing?: PgbenchTiming[];
};

// Only compare settings exposed by the cycling modules. The final report
// also checks the signed environment, which is unavailable on the live stream.
function settings({ module, context }: ModuleResult): string {
  const plan = context.plan as Record<string, unknown> | undefined;
  return JSON.stringify([
    module.version, context.threads, context.calibration_policy, context.isa_dispatch,
    context.cache_domains, plan?.single_bytes, plan?.multi_bytes_per_thread, plan?.cache_bytes,
    plan?.llc_bytes, plan?.llc_assumed, plan?.l2_bytes, plan?.l2_assumed,
    context.filesystem, context.scratch_mount, plan?.fixture_bytes, plan?.direct_io,
  ]);
}

export function cycleResult(result: ModuleResult): CycleResult {
  const { module, cycle, status } = result;
  // Project explicitly. Even a field omitted by TypeScript stays resident
  // if we keep a reference to the original object returned by JSON.parse.
  return {
    module: { id: module.id, version: module.version },
    cycle, status, settings: settings(result),
    metrics: result.metrics.map(({ key, direction, unit, value, summary }) => ({
      key, direction, unit, value,
      summary: summary && { n: summary.n, cv: summary.cv, ci95: summary.ci95 },
    })),
  };
}
