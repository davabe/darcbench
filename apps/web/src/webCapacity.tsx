/** Process counters cover both sides of loopback. Keep these aggregates
 * separate from the per-window medians in the measurement table. */
const shapes = {
  'requests.small_keepalive': ['1 KiB · Keep-alive', 1024],
  'connections.plaintext': ['1 KiB · New TCP', 1024],
  'connections.tls': ['1 KiB · New TLS', 1024],
  'throughput.medium': ['64 KiB · Keep-alive', 65_536],
  'throughput.large': ['1 MiB · Keep-alive', 1_048_576],
} as const;

interface Shape {
  key: keyof typeof shapes;
  object_bytes: number;
  repetitions: number;
  completed: number;
  errors: number;
  empty_windows: number;
  body_bytes: number;
  cpu_windows: number;
  process_cpu_pct: number | null;
  cpu_us_per_success: number | null;
}

export interface WebCapacity {
  connections: number;
  shapes: Shape[];
}

export interface CycleCapacity {
  cycle: number;
  web: WebCapacity;
}

const count = (n: number) => Number.isSafeInteger(n) && n >= 0;

export function validCapacity(web: WebCapacity) {
  if (!web || !count(web.connections) || web.connections < 1 || !Array.isArray(web.shapes)
    || web.shapes.length !== Object.keys(shapes).length) return false;
  const seen = new Set<string>();
  return web.shapes.every(s => {
    if (!s || typeof s.key !== 'string' || !Object.hasOwn(shapes, s.key) || seen.has(s.key)) return false;
    seen.add(s.key);
    const covered = s.cpu_windows === s.repetitions;
    return s.object_bytes === shapes[s.key][1]
      && [s.completed, s.repetitions, s.errors, s.empty_windows, s.cpu_windows, s.body_bytes].every(count)
      && s.repetitions > 0 && s.cpu_windows <= s.repetitions && s.empty_windows <= s.repetitions
      && s.body_bytes === s.object_bytes * s.completed
      && (covered ? s.process_cpu_pct !== null && Number.isFinite(s.process_cpu_pct) && s.process_cpu_pct >= 0
        : s.process_cpu_pct === null)
      && (s.cpu_us_per_success === null || (covered && s.completed > 0 && s.errors === 0 && s.empty_windows === 0
        && s.process_cpu_pct !== null && s.process_cpu_pct > 0
        && Number.isFinite(s.cpu_us_per_success) && s.cpu_us_per_success > 0));
  });
}

export function LoopbackNote() {
  return (
    <p className="muted">
      <strong>Local HTTP traffic.</strong> The client and server share CPU and memory.
      Large transfers include local copying. Use a separate network test to measure the link.
    </p>
  );
}

const decimal = (value: number | null) =>
  value === null ? 'Unavailable' : value > 0 && value < 0.01 ? '<0.01' : value.toFixed(2);

const columns: [string, (s: Shape) => string | number][] = [
  ['CPU µs/response', s => decimal(s.cpu_us_per_success)],
  ['CPU %', s => decimal(s.process_cpu_pct)],
  ['CPU windows', s => `${s.cpu_windows}/${s.repetitions}`],
  ['Responses', s => s.completed.toLocaleString('en-US')],
  ['Body MiB', s => decimal(s.body_bytes / 1_048_576)],
  ['Errors', s => s.errors],
  ['Idle windows', s => s.empty_windows],
];

export function WebCapacityDetails({ cycle, web }: CycleCapacity) {
  return (
    <details className="web-capacity">
      <summary>HTTP work per response · Cycle {cycle} · {web.connections} {web.connections === 1 ? 'connection' : 'connections'}</summary>
      <p className="muted">
        CPU time includes the client, server and other agent threads. One fully used core equals 100%.
        For waiting time, see the latency measurements. Body volume includes successful responses
        across timed windows, excluding headers and warm-ups.
      </p>
      <div className="table-scroll" tabIndex={0} role="region" aria-label={`HTTP capacity in cycle ${cycle}`}>
        <table>
          <thead>
            <tr>
              <th scope="col">Workload</th>
              {columns.map(([label]) => <th key={label} scope="col" className="num">{label}</th>)}
            </tr>
          </thead>
          <tbody>
            {web.shapes.map(s => (
              <tr key={s.key}>
                <th scope="row">{shapes[s.key][0]}</th>
                {columns.map(([label, value]) => (
                  <td className="num" key={label}>
                    <span className="web-field" aria-hidden="true">{label}</span>
                    <span>{value(s)}</span>
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {web.shapes.some(s => s.cpu_us_per_success === null) && (
        <p className="muted">Cost per response requires a positive CPU reading and successful requests in every window, with no errors.</p>
      )}
    </details>
  );
}
