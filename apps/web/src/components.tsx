/**
 * Presentation components for the command centre.
 *
 * Accessibility rules applied throughout:
 *  - No meaning conveyed by colour alone: every state also carries a word.
 *  - `aria-live` on the regions that update during a run.
 *  - Sparklines are decorative (`aria-hidden`) and always accompanied by the
 *    numeric value they depict.
 *  - Motion is opt-out via `prefers-reduced-motion` in the stylesheet.
 */

import { memo, useEffect, useRef, useState } from 'react';

import type { CategoryScore, PreflightCompleted, RiskClass } from './types';
import { metricId, type CycleWindow, type LogLine, type MetricRow, type TelemetryPoint } from './useRunStream';
import { formatMeasurements } from './format';
import { SamplesDialog } from './SamplesDialog';
import type { SavedReview } from './review';
import { LoopbackNote, WebCapacityDetails, type CycleCapacity } from './webCapacity';
import { PgbenchDetails, type CycleTiming } from './pgbench';

/**
 * Whether this dashboard may spend anything on decoration right now.
 *
 * Two conditions, and the second is the unusual one:
 *
 *  - `prefers-reduced-motion` is honoured, as everywhere.
 *  - Animation is suppressed **while a run is in flight**. This page is open on
 *    the machine being measured. The stylesheet already refuses to animate the
 *    radar on exactly this ground - "CPU spent on decoration by a page whose
 *    whole job is not to disturb the machine under it" - and an eased score
 *    counter during the measurement window would be the same mistake with a
 *    nicer name. Once the run is over the machine is idle again, the numbers
 *    are final, and a reveal costs the operator nothing that matters.
 *
 * So the animation appears precisely where it is free, which is also where it
 * is useful: the moment a result lands.
 */
export function useMotionAllowed(runActive: boolean): boolean {
  const [reduced, setReduced] = useState(() =>
    typeof window === 'undefined'
      ? true
      : window.matchMedia('(prefers-reduced-motion: reduce)').matches,
  );

  useEffect(() => {
    const query = window.matchMedia('(prefers-reduced-motion: reduce)');
    const onChange = () => setReduced(query.matches);
    query.addEventListener('change', onChange);
    return () => query.removeEventListener('change', onChange);
  }, []);

  return !reduced && !runActive;
}

/** Cubic ease-out: fast to start, settling rather than stopping. */
function easeOut(t: number): number {
  return 1 - Math.pow(1 - t, 3);
}

const COUNT_UP_MS = 620;

/**
 * Eases a number toward `target`, or snaps to it when motion is not allowed.
 *
 * The animation is driven by `requestAnimationFrame` and stops as soon as it
 * arrives - it is a one-shot reveal, not a loop, so an idle dashboard is doing
 * nothing at all rather than repainting forever.
 */
export function useCountUp(target: number | null, allowed: boolean): number | null {
  const [shown, setShown] = useState(target);
  const shownRef = useRef<number>(target ?? 0);

  useEffect(() => {
    if (target === null) {
      setShown(null);
      return;
    }
    if (!allowed) {
      shownRef.current = target;
      setShown(target);
      return;
    }

    const from = shownRef.current;
    if (from === target) {
      // The same score again after a gap. Nothing to animate, but the gap
      // blanked the display.
      setShown(target);
      return;
    }

    let frame = 0;
    const start = performance.now();
    const step = (now: number) => {
      const progress = Math.min(1, (now - start) / COUNT_UP_MS);
      const value = from + (target - from) * easeOut(progress);
      shownRef.current = value;
      setShown(value);
      if (progress < 1) frame = requestAnimationFrame(step);
    };
    frame = requestAnimationFrame(step);
    return () => cancelAnimationFrame(frame);
  }, [target, allowed]);

  return shown;
}

export function Brand({ meta }: { meta: { agent_version: string; scoring_model: string } | null }) {
  return (
    <header className="brand-bar">
      <div>
        <h1 className="brand">DARC//BENCH</h1>
        <p className="brand-sub">Deployment · Application · Runtime · Compute</p>
      </div>
      {meta && (
        <dl className="brand-meta">
          <div>
            <dt>Agent</dt>
            <dd>{meta.agent_version}</dd>
          </div>
          <div>
            <dt>Scoring</dt>
            <dd>{meta.scoring_model}</dd>
          </div>
        </dl>
      )}
    </header>
  );
}

export function CalibrationBanner({ model }: { model: string }) {
  return (
    <div className="banner" role="note">
      <strong>Provisional scoring model.</strong> <code>{model}</code> has not been calibrated
      against a physical DARC-REF-1 reference machine. Its reference values are declared targets.
      Scores are development output and cannot be compared with a future calibrated release.
    </div>
  );
}

const RISK_COPY: Record<RiskClass, { label: string; tone: string; detail: string }> = {
  safe: { label: 'Safe', tone: 'ok', detail: 'The selected workloads are expected to have low impact.' },
  moderate_load: {
    label: 'Moderate load',
    tone: 'ok',
    detail: 'Workloads can compete with other processes for resources.',
  },
  heavy_load: {
    label: 'Heavy load',
    tone: 'warn',
    detail: 'Workloads can saturate the CPU and slow down other services.',
  },
  production_risk: {
    label: 'Production risk',
    tone: 'bad',
    detail: 'Running can disrupt live services or compete with maintenance. Review the findings before proceeding.',
  },
  unsupported: { label: 'Unsupported', tone: 'bad', detail: 'This environment cannot be measured.' },
};

function byteEstimate(bytes: number) {
  if (!Number.isFinite(bytes)) return 'unknown';
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(2)} GiB`;
  if (bytes >= 1024 ** 2) return `${(bytes / 1024 ** 2).toFixed(1)} MiB`;
  return `${bytes.toLocaleString()} B`;
}

export function RiskPanel({ check, heading }: { check: PreflightCompleted; heading: string }) {
  const { risk, findings } = check;
  const copy = RISK_COPY[risk];
  return (
    <section className="panel" aria-labelledby="risk-heading">
      <h2 id="risk-heading">{heading}</h2>
      <p className={`risk risk-${copy.tone}`}>
        <span className="risk-label">{copy.label}</span>
        <span className="risk-eta"> · about {check.estimated_duration_s}s</span>
      </p>
      <p className="muted">{copy.detail}</p>
      <dl className="kv" aria-label="Estimated resource use">
        <div><dt>Peak memory</dt><dd>{byteEstimate(check.estimated_peak_memory_bytes)}</dd></div>
        <div><dt>Disk space</dt><dd>{byteEstimate(check.estimated_bytes_written)}</dd></div>
        <div><dt>Total writes</dt><dd>{byteEstimate(check.estimated_write_volume_bytes)}</dd></div>
        <div><dt>HTTP response limit</dt><dd>{byteEstimate(check.estimated_network_bytes)}</dd></div>
      </dl>
      {findings.length > 0 && (
        <ul className="findings">
          {findings.map((finding, index) => (
            <li key={`${finding.check}-${index}`} className={`finding finding-${finding.severity}`}>
              <span className="finding-severity">{finding.severity.toUpperCase()}</span>
              <code>{finding.check}</code>
              <span>{finding.message}</span>
              {finding.blocking && <span className="finding-blocking">blocking</span>}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

export function ScoreBoard({
  total,
  categories,
  provisional,
  uncalibrated = false,
  verdict,
  runActive = false,
}: {
  total: number | null;
  categories: CategoryScore[];
  provisional: boolean;
  uncalibrated?: boolean;
  verdict: string | null;
  runActive?: boolean;
}) {
  const motion = useMotionAllowed(runActive);
  const shownTotal = useCountUp(total, motion);
  const presentWeight = categories.reduce(
    (sum, { weight }) => (weight > 0 ? sum + weight : sum),
    0,
  );

  return (
    <section className="panel" aria-labelledby="scores-heading" aria-live="polite">
      <h2 id="scores-heading">Scores</h2>
      <div className={`total-card${motion && total !== null ? ' is-revealed' : ''}`}>
        <div className="tile-label">
          DARCBench Total {provisional ? '(provisional)' : uncalibrated ? '(uncalibrated)' : ''}
        </div>
        {/*
          The animated value is hidden from assistive technology and a plain,
          final number is exposed instead. A screen reader announcing an
          `aria-live` region that ticks through six hundred intermediate values
          is worse than useless, and the count-up is decoration by definition.
        */}
        <div className="total-value" aria-hidden="true">
          {shownTotal === null ? '—' : Math.round(shownTotal)}
        </div>
        <span className="sr-only">
          {total === null ? 'No total score yet' : `Total score ${Math.round(total)}`}
        </span>
        {verdict && <div className="muted">Result state: {verdict.replace(/_/g, ' ')}</div>}
      </div>
      <div className="tile-grid">
        {categories.map((category, index) => (
          <CategoryTile
            key={category.key}
            category={category}
            presentWeight={presentWeight}
            motion={motion}
            index={index}
          />
        ))}
        {categories.length === 0 && <p className="muted">No scores yet.</p>}
      </div>
      {presentWeight > 0 && (
        <p className="muted">
          Mean weights cover the scored categories before stability and the weak-link cap.
          Derived facets carry no extra weight.
        </p>
      )}
    </section>
  );
}

function CategoryTile({
  category,
  presentWeight,
  motion,
  index,
}: {
  category: CategoryScore;
  presentWeight: number;
  motion: boolean;
  index: number;
}) {
  const shown = useCountUp(category.score, motion);
  return (
    <div
      className={`tile${motion ? ' is-revealed' : ''}`}
      // Staggered so the grid resolves left to right instead of flashing as one
      // block. Capped, because a machine with many categories should not make
      // the last tile wait half a second for its turn.
      style={motion ? { animationDelay: `${Math.min(index, 6) * 45}ms` } : undefined}
    >
      <div className="tile-label">{category.label}</div>
      <div className="tile-value" aria-hidden="true">
        {Math.round(shown ?? category.score)}
      </div>
      <span className="sr-only">{`${category.label} ${Math.round(category.score)}`}</span>
      {category.key === 'network' && category.weight === 0 && (
        <div className="muted">Diagnostic only · excluded from Total, stability and cap</div>
      )}
      {category.weight > 0 && presentWeight > 0 && Number.isFinite(presentWeight) && (
        <div className="muted">
          Nominal {Math.round(category.weight * 100)}% · mean weight{' '}
          {((category.weight / presentWeight) * 100).toFixed(2)}%
        </div>
      )}
    </div>
  );
}

/** A tiny inline sparkline. Decorative: the number is always shown beside it. */
function Sparkline({ points, max }: { points: (number | null)[]; max: number }) {
  if (points.length < 2) return null;
  const width = 100;
  const height = 24;
  const step = width / (points.length - 1);
  const path = points
    .map((value, index) => {
      if (value === null) return '';
      const x = index * step;
      const y = height - Math.min(value / (max || 1), 1) * height;
      return `${index === 0 || points[index - 1] === null ? 'M' : 'L'}${x.toFixed(1)},${y.toFixed(1)}`;
    })
    .join(' ');
  return (
    <svg className="spark" viewBox={`0 0 ${width} ${height}`} preserveAspectRatio="none" aria-hidden="true">
      <path d={path} fill="none" stroke="currentColor" strokeWidth="1.5" vectorEffect="non-scaling-stroke" />
    </svg>
  );
}

const gib = (bytes: number) => bytes > 0 && bytes < 0.05 * 1024 ** 3 ? '<0.1' : (bytes / 1024 ** 3).toFixed(1);

export function Telemetry({
  latest,
  history,
  agentRssPeakBytes,
  agentRssPartial,
  recorded = false,
}: {
  latest: TelemetryPoint | null;
  history: TelemetryPoint[];
  agentRssPeakBytes?: number | null;
  agentRssPartial?: boolean;
  recorded?: boolean;
}) {
  return (
    <section className="panel" aria-labelledby="telemetry-heading" aria-live="off">
      <h2 id="telemetry-heading">{recorded ? 'Recorded' : 'Live'} telemetry</h2>
      {recorded && (
        <p className="muted">
          Charts show the last {history.length} {history.length === 1 ? 'reading' : 'readings'}.
          The sampled agent peak uses all available readings.
        </p>
      )}
      <div className="tile-grid">
        <div className="tile">
          <div className="tile-label">CPU busy</div>
          <div className="tile-value">{latest?.cpuBusy != null ? `${latest.cpuBusy.toFixed(1)}%` : '—'}</div>
          <Sparkline points={history.map((p) => p.cpuBusy)} max={100} />
        </div>
        <div className="tile">
          <div className="tile-label">Residual CPU</div>
          <div className="tile-value">
            {latest?.cpuExternal != null ? `${latest.cpuExternal.toFixed(1)}%` : '—'}
          </div>
          <Sparkline
            points={history.map((p) => p.cpuExternal)}
            max={Math.max(20, ...history.map((p) => p.cpuExternal ?? 0))}
          />
          {latest?.cpuExternal != null && latest.cpuExternal >= 10 && (
            <div className="muted">
              May include benchmark containers, child processes, kernel work or other workloads
              anywhere on the host.
            </div>
          )}
        </div>
        <div className="tile">
          <div className="tile-label">CPU steal</div>
          <div className={`tile-value ${latest?.cpuSteal != null && latest.cpuSteal > 1 ? 'alert' : ''}`}>
            {latest?.cpuSteal != null ? `${latest.cpuSteal.toFixed(2)}%` : '—'}
          </div>
          <Sparkline points={history.map((p) => p.cpuSteal)} max={Math.max(5, ...history.map((p) => p.cpuSteal ?? 0))} />
          {latest?.cpuSteal != null && latest.cpuSteal > 1 && (
            <div className="muted">The guest reports elevated CPU steal time.</div>
          )}
        </div>
        {latest?.cgroupCpus != null && (
          <div className="tile">
            <div className="tile-label">Cgroup CPU</div>
            <div className="tile-value">{latest.cgroupCpus.toFixed(2)} CPUs</div>
            <div className="muted">
              {latest.throttledPeriods == null ? 'Throttle data unavailable' : `${latest.throttledPeriods} throttled periods`}
            </div>
          </div>
        )}
        <div className="tile">
          <div className="tile-label">Load 1m</div>
          <div className="tile-value">{latest?.load1 != null ? latest.load1.toFixed(2) : '—'}</div>
          <Sparkline points={history.map((p) => p.load1)} max={Math.max(4, ...history.map((p) => p.load1 ?? 0))} />
        </div>
        <div className="tile">
          <div className="tile-label">Visible memory used</div>
          <div className="tile-value">{latest?.memUsed != null ? `${gib(latest.memUsed)} GiB` : '—'}</div>
          {latest?.memTotal != null && <div className="muted">of {gib(latest.memTotal)} GiB in /proc/meminfo</div>}
        </div>
        {latest && (
          <div className="tile">
            <div className="tile-label">Agent RSS</div>
            <div className="tile-value">
              {latest.agentRssBytes == null ? 'Unavailable' : byteEstimate(latest.agentRssBytes)}
            </div>
            {agentRssPeakBytes != null && (
              <div className="muted">
                Sampled peak {byteEstimate(agentRssPeakBytes)}{agentRssPartial && ' · partial coverage'}
              </div>
            )}
          </div>
        )}
        <div className="tile">
          <div className="tile-label">CPU clock</div>
          <div className="tile-value">{latest?.freqMhz ? `${Math.round(latest.freqMhz)} MHz` : 'n/a'}</div>
          <Sparkline
            points={history.map((p) => p.freqMhz)}
            max={Math.max(1, ...history.map((p) => p.freqMhz ?? 0))}
          />
        </div>
        <div className="tile">
          <div className="tile-label">{latest?.coreCoverage ? 'Hottest core' : 'Temperature'}</div>
          <div className="tile-value">{latest?.tempC ? `${latest.tempC.toFixed(0)} °C` : 'n/a'}</div>
          {latest?.coreCoverage && (
            <div className="muted">
              {latest.coreCoverage.channels} core sensors · no package reading
            </div>
          )}
          {latest?.criticalMarginC != null && <small>{latest.criticalMarginC.toFixed(1)} °C to critical</small>}
          {latest?.partialThermals && <div className="alert">Incomplete sensor coverage</div>}
          {latest?.coreCoverage?.alarm && <div className="alert">Critical alarm reported</div>}
          {latest?.coreCoverage?.at_max && <div className="alert">Core cooling limit reached</div>}
        </div>
      </div>
    </section>
  );
}

function CycleBrowser({ first, second, index, latestIndex, select, recorded }: CycleWindow & { recorded: boolean }) {
  const label = `Cycles ${first} and ${second}`;
  const latest = index === latestIndex;
  return (
    <div className="controls cycle-browser" role="group" aria-label="Finished measurements">
      <span aria-live="polite" aria-atomic="true">
        {label} · {latest ? (recorded ? 'latest pair' : 'following latest') : 'browsing history'}
      </span>
      <input
        type="range" min={0} max={latestIndex} value={index}
        aria-label="Browse measured cycles" aria-valuetext={label}
        onChange={event => select(event.currentTarget.valueAsNumber)}
      />
      <button disabled={index === 0} onClick={() => select(index - 1)}>Older</button>
      <button disabled={latest} onClick={() => select(index + 1)}>Newer</button>
      <button disabled={latest} onClick={() => select(latestIndex)}>Latest</button>
    </div>
  );
}

// A new sample changes only its own row. Leave finished intervals formatted.
const MeasurementRow = memo(function MeasurementRow({ metric, inspect }: {
  metric: MetricRow; inspect?: (row: MetricRow) => void;
}) {
  const { summary } = metric;
  const cv = summary?.cv ?? null;
  const [value, low, high] = formatMeasurements(metric.value, ...(summary?.ci95 ?? []));
  return (
    <tr>
      <td><code>{metric.module}</code></td>
      <td>{metric.cycle ?? '—'}</td>
      <td>
        {inspect && summary && metric.cycle !== null ? (
          <button type="button" className="sample-trigger" aria-haspopup="dialog"
            aria-label={`Inspect repetitions for ${metric.module} ${metric.key} cycle ${metric.cycle}`}
            onClick={() => inspect(metric)}>
            <code>{metric.key}</code>
          </button>
        ) : <code>{metric.key}</code>}
        {!summary && <span className="pill">live</span>}
      </td>
      <td className="num">{value}</td>
      <td>{metric.unit}</td>
      <td className="num">{summary?.n ?? '—'}</td>
      <td className="num">{cv === null ? '—' : `${(cv * 100).toFixed(1)}%`}</td>
      <td className="num">{summary?.ci95 ? `${low} – ${high}` : '—'}</td>
    </tr>
  );
});

export const MetricTable = memo(function MetricTable({
  metrics, cycleWindow, webCapacity, pgbench, recorded = false, review,
}: {
  metrics: MetricRow[]; cycleWindow?: CycleWindow; webCapacity?: CycleCapacity[];
  recorded?: boolean; review?: SavedReview; pgbench?: CycleTiming[];
}) {
  const [selected, inspect] = useState<MetricRow | null>(null);
  return (
    <section className="panel" aria-labelledby="metrics-heading">
      <h2 id="metrics-heading">Raw measurements</h2>
      <p className="muted">
        {!recorded && 'Live values show the latest sample. '}Finished rows show the median. Median intervals assume
        independent observations and are descriptive for adaptive sampling. Serial dependence
        can reduce coverage substantially.
        Cycle numbers start at zero.
        {review && metrics.length > 0 && ' Select a metric name to check its individual repetitions.'}
      </p>
      {review && selected && (
        <SamplesDialog review={review} row={selected} dismiss={() => inspect(null)} />
      )}
      {cycleWindow && <CycleBrowser {...cycleWindow} recorded={recorded} />}
      {(!!webCapacity?.length || metrics.some(m => m.module === 'web.static')) && <LoopbackNote />}
      {webCapacity?.map(item => <WebCapacityDetails key={item.cycle} {...item} />)}
      {pgbench?.map(item => <PgbenchDetails key={item.cycle} {...item} />)}
      <div className="table-scroll raw-measurements" role="region" aria-label="Measurement values" tabIndex={0}>
        <table>
          <thead>
            <tr>
              <th scope="col">Module</th>
              <th scope="col">Cycle</th>
              <th scope="col">Metric</th>
              <th scope="col" className="num">Value</th>
              <th scope="col">Unit</th>
              <th scope="col" className="num">n</th>
              <th scope="col" className="num">CV</th>
              <th scope="col" className="num">Median interval</th>
            </tr>
          </thead>
          <tbody>
            {metrics.length === 0 && (
              <tr>
                <td colSpan={8} className="muted">
                  {recorded ? 'No measurements recorded.' : 'No measurements yet.'}
                </td>
              </tr>
            )}
            {metrics.map(metric => <MeasurementRow key={metricId(metric)} metric={metric}
              inspect={review ? inspect : undefined} />)}
          </tbody>
        </table>
      </div>
    </section>
  );
});

export function EventLog({ lines, recordedLimit }: { lines: LogLine[]; recordedLimit?: number }) {
  return (
    <section className="panel" aria-labelledby="log-heading">
      <h2 id="log-heading">Event log</h2>
      {recordedLimit && <p className="muted">Up to {recordedLimit} recent milestones and warnings.</p>}
      <div className="log" role="log" aria-live={recordedLimit ? 'off' : 'polite'}>
        {lines.length === 0 && <p className="muted">Nothing yet.</p>}
        {lines.map((line) => (
          <div key={line.seq} className={`log-line log-${line.severity}`}>
            <span className="log-seq">{line.seq}</span>
            <span className="log-kind">{line.kind}</span>
            <span>{line.text}</span>
          </div>
        ))}
      </div>
    </section>
  );
}
