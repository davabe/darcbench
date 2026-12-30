import { DiagnosticTable, type Column } from './DiagnosticTable';
import { formatMeasurements } from './format';
import type { CycleResult } from './measurements';

const labels = {
  crypto_sha256: 'SHA-256',
  compress_deflate: 'Deflate',
  json_roundtrip: 'JSON round trip',
  integer_sort: 'Integer sort',
  float_matmul: 'Matrix multiply',
} as const;

interface Kernel {
  key: keyof typeof labels;
  speedup: number;
  efficiency: number;
  min_speedup: number;
  max_speedup: number;
  speedup_after_one_replacement: [number, number];
}

export interface CpuScaling {
  workers: number;
  cycles: number;
  degraded_cycles?: number;
  affinity_topology?: {
    allowed_cpus: number;
    reported_cores: number;
    includes_siblings: boolean;
  };
  kernels: Kernel[];
}

const positive = (n: number) => Number.isFinite(n) && n > 0;

export function validScaling(cpu: CpuScaling, results: CycleResult[]) {
  if (!cpu || !Number.isSafeInteger(cpu.workers) || cpu.workers < 2
    || !Number.isSafeInteger(cpu.cycles) || cpu.cycles < 1
    || !Array.isArray(cpu.kernels) || cpu.kernels.length !== Object.keys(labels).length) return false;
  const topology = cpu.affinity_topology;
  if (topology !== undefined && (!topology || !Number.isSafeInteger(topology.allowed_cpus)
    || topology.allowed_cpus < cpu.workers || !Number.isSafeInteger(topology.reported_cores)
    || topology.reported_cores < 1 || topology.reported_cores > topology.allowed_cpus
    || topology.includes_siblings !== (topology.allowed_cpus > topology.reported_cores))) return false;
  const cycles = new Set<number>();
  let degraded = 0;
  for (const { module, cycle, metrics, status } of results) {
    if (cycle === undefined || cycle >= cpu.cycles) return false;
    if (module.id !== 'cpu.mixed') continue;
    if (module.version !== '4.0.0' || cycles.has(cycle) || metrics.length !== 10) return false;
    if (status === 'degraded') degraded++;
    cycles.add(cycle);
  }
  if (cycles.size !== cpu.cycles || (cpu.degraded_cycles !== undefined && cpu.degraded_cycles !== degraded)) return false;
  const seen = new Set<string>();
  return cpu.kernels.every(k => {
    if (!k || typeof k.key !== 'string' || !Object.hasOwn(labels, k.key) || seen.has(k.key)) return false;
    seen.add(k.key);
    const bounds = k.speedup_after_one_replacement;
    return Array.isArray(bounds) && bounds.length === 2
      && [k.speedup, k.min_speedup, k.max_speedup, k.efficiency, ...bounds].every(positive)
      && k.min_speedup <= k.speedup && k.speedup <= k.max_speedup
      && bounds[0] <= k.speedup && k.speedup <= bounds[1]
      && (cpu.cycles !== 1 || k.min_speedup === k.max_speedup)
      && Math.abs(k.efficiency - k.speedup / cpu.workers) <= 1e-12 * k.efficiency;
  });
}

const range = (a: string, b: string) => a === b ? `${a}×` : `${a}–${b}×`;

function display(k: Kernel) {
  // Match the HTML report and distinguish narrow bounds from break-even.
  const [speedup, min, max, lo, hi] = formatMeasurements(
    k.speedup, k.min_speedup, k.max_speedup, ...k.speedup_after_one_replacement, 1,
  );
  return {
    key: k.key, speedup: `${speedup}×`, efficiency: `${(100 * k.efficiency).toFixed(1)}%`,
    observed: range(min!, max!), sensitivity: range(lo!, hi!),
  };
}

const columns: Column<ReturnType<typeof display>>[] = [
  ['Speedup', k => k.speedup],
  ['Efficiency', k => k.efficiency],
  ['Observed range', k => k.observed],
  ['One replacement per series', k => k.sensitivity],
];

export function CpuScalingPanel({ cpu }: { cpu: CpuScaling }) {
  const topology = cpu.affinity_topology;
  return (
    <section className="panel" aria-labelledby="cpu-scaling">
      <h2 id="cpu-scaling">CPU parallel scaling</h2>
      {!!cpu.degraded_cycles && (
        <p><strong>Includes {cpu.degraded_cycles} degraded CPU {cpu.degraded_cycles === 1 ? 'cycle' : 'cycles'}.</strong>{' '}
          Review the warnings in the HTML report before interpreting these ratios.</p>
      )}
      {topology && (
        <p className="muted">
          CPU affinity allowed {topology.allowed_cpus} logical CPUs on {topology.reported_cores}{' '}
          reported {topology.reported_cores === 1 ? 'core' : 'cores'}.{' '}
          {topology.includes_siblings
            ? 'Some allowed logical CPUs share a core.'
            : 'The set allows one logical CPU per core.'}{' '}
          Actual worker placement is unknown.
        </p>
      )}
      <p className="muted">
        {cpu.workers} logical workers versus one · {cpu.cycles} matched {cpu.cycles === 1 ? 'cycle' : 'cycles'}.
        Each cycle compares the two median rates. Speedup is the median of those ratios.
        Efficiency divides speedup by the number of workers. It can exceed 100% and does not measure CPU utilization.
      </p>
      <DiagnosticTable title="Speedup by CPU kernel" heading="Kernel"
        rows={cpu.kernels.map(display)} label={k => labels[k.key]} columns={columns} />
      <p className="muted">
        The last column shows how far speedup could move if one timed reading changed
        in each series in every cycle. This sensitivity check has no confidence level
        and leaves the score unchanged.
      </p>
    </section>
  );
}
