import { useState } from 'react';
import { formatMeasurements } from './format';
import { ResidualPeaks } from './ResidualPeaks';
import { fields, keys, type CycleRssComparison, type Field, type Timeline, type TimeWindow } from './timeline';

function seconds(ms: number) {
  return String(ms / 1000);
}

function span(t: Timeline, i: number) {
  const start = i * t.window_ms;
  return `${seconds(start)}–${seconds(Math.min(t.duration_ms, start + t.window_ms))} s`;
}

function interval(lo: number, hi: number, unit: string) {
  if (lo === hi && Number.isSafeInteger(lo)) return lo + ' ' + unit;
  const [a, b] = formatMeasurements(lo, hi);
  return (lo === hi ? a : `${a}–${b}`) + ' ' + unit;
}

function partial(w: TimeWindow, field: Field) {
  return (w[field]?.n ?? 0) < w.ticks || (field === 'cpu_critical_margin_c' && w.partial_margin_ticks > 0);
}

function detail(w: TimeWindow, field: Field) {
  const v = w[field];
  if (!w.ticks) return 'No telemetry in this window';
  const ticks = w.ticks === 1 ? '1 tick' : `${w.ticks} ticks`;
  if (!v) return `No reading for this field in ${ticks}`;
  const coverage = partial(w, field) ? ' · Partial coverage' : '';
  return `${interval(v.min, v.max, fields[field][1])} · ${v.n} of ${ticks}${coverage}`;
}

function attribution(w: TimeWindow) {
  if (!w.ticks) return null;
  if (!w.cycle_ticks) return 'No recorded cycle assignment.';
  const cycles = w.first_cycle === w.last_cycle
    ? `cycle ${w.first_cycle}`
    : `cycles ${w.first_cycle} through ${w.last_cycle}`;
  return `${w.cycle_ticks} of ${w.ticks} ${w.ticks === 1 ? 'tick' : 'ticks'} in ${cycles}. Cycle numbers start at zero.`;
}

function CycleMemory({ comparison: c }: { comparison: CycleRssComparison }) {
  const [first, last] = formatMeasurements(c.opening_mib, c.closing_mib);
  const readings = c.min_ticks === c.max_ticks ? c.min_ticks : c.min_ticks + '–' + c.max_ticks;
  return <p>
    <strong>Median of cycle minima</strong> · First {c.group_cycles} cycles {first} MiB ·{' '}
    Last {c.group_cycles} cycles {last} MiB.{' '}
    <span className="muted">
      Each of the {c.cycles} cycles had {readings} readings.
      Retained results and allocator reuse can both raise the minimum.
    </span>
  </p>;
}

export function TimelinePanel({ timeline: t, runId, digest }: {
  timeline: Timeline;
  runId: string;
  digest: string;
}) {
  const { windows, longest_gap: gap } = t;
  const [field, select] = useState<Field>('cpu_busy_pct');
  const [index, seek] = useState(0);
  const [fit, scale] = useState(false);
  const [threshold, mark] = useState<number | null>(null);
  const [label, unit] = fields[field];
  const w = windows[index]!;
  const values = windows.flatMap(q => q[field] ?? []);
  const lo = Math.min(...values.map(v => v.min));
  const hi = Math.max(...values.map(v => v.max));
  const floor = unit === '%' ? 0 : lo;
  const canFit = unit === '%' && hi > 0 && hi < 100;
  const ceiling = unit === '%' && !(fit && canFit) ? 100 : hi;
  const marked = threshold !== null && threshold > floor && threshold < ceiling;
  // Halve before subtracting if observations cover both finite extremes.
  const divisor = Number.isFinite(ceiling - floor) ? 1 : 2;
  const y = (v: number) => ceiling > floor
    ? 3 + 94 * ((ceiling / divisor - v / divisor) / (ceiling / divisor - floor / divisor)) : 50;
  const step = 1000 / windows.length;
  const total = values.reduce((n, v) => n + v.n, 0);
  return (
    <section className="panel timeline" aria-labelledby="timeline-heading">
      <h2 id="timeline-heading">Whole recording timeline</h2>
      <div className="controls">
        <label htmlFor="timeline-field">Signal</label>
        <select id="timeline-field" value={field} onChange={e => {
          select(e.target.value as Field);
          scale(false);
          mark(null);
        }}>
          {keys.map(key => <option key={key} value={key}>{fields[key][0]}</option>)}
        </select>
        <span>{total ? interval(lo, hi, unit) : 'No readings'} · {total.toLocaleString()} of {t.ticks.toLocaleString()}{' '}
          {t.ticks === 1 ? 'tick' : 'ticks'}</span>
      </div>
      {field === 'agent_rss_mib' && t.cycle_rss && <CycleMemory comparison={t.cycle_rss} />}
      {total > 0 && <>
        <div className="timeline-scale">
          <span>Scale {interval(floor, ceiling, unit)}</span>
          {canFit && <label className="timeline-fit">
            <input type="checkbox" checked={fit} onChange={e => scale(e.target.checked)} />
            Fit scale to peak
          </label>}
          <span>{windows.length} {windows.length === 1 ? 'window' : 'windows'} of up to {t.window_ms / 1000} s</span>
        </div>
        {/* Every action on this plot also has a native keyboard control below. */}
        <div className="timeline-chart">
          <svg viewBox="0 0 1000 100" preserveAspectRatio="none" role="img"
            aria-label={`${label} by time window. Choose a window for exact ranges.`}>
            {windows.map((q, i) => {
              const v = q[field];
              const mid = step * (i + 0.5);
              const width = Math.min(step * 0.72, 36);
              const limited = v && partial(q, field);
              return (
                <g key={i} onClick={() => seek(i)}>
                  <title>{span(t, i)} · {detail(q, field)}</title>
                  <rect x={step * i} width={step} height={100} fill={i === index ? 'var(--blue)' : 'transparent'}
                    fillOpacity={0.22} />
                  {v ? (
                    <rect x={mid - width / 2} width={width} y={y(v.max) - 1} height={y(v.min) - y(v.max) + 2}
                      fill={limited ? 'var(--warn)' : 'var(--cyan)'} />
                  ) : (
                    <path d={`M${mid} 25v50`} stroke="var(--dim)" strokeWidth={2} strokeDasharray="2 5" />
                  )}
                  {limited && <path d={`M${mid - width / 2} 1h${width}`} stroke="var(--warn)" strokeWidth={2} />}
                </g>
              );
            })}
            {marked && <line x1="0" x2="1000" y1={y(threshold)} y2={y(threshold)}
              stroke="var(--fg)" vectorEffect="non-scaling-stroke" strokeDasharray="6 4" pointerEvents="none" />}
          </svg>
          <span aria-hidden="true" className="timeline-cursor"
            style={{ left: `${100 * (index + 0.5) / windows.length}%` }} />
        </div>
        <div className="timeline-scale timeline-key">
          <span>0 s</span>
          <span>
            Min to max · Pointer at selected window · Top mark for partial coverage · Dotted for missing
            {marked && <> · Dashed line at {threshold}%</>}
          </span>
          <span>{seconds(t.duration_ms)} s</span>
        </div>
      </>}
      <div className="controls">
        <label htmlFor="timeline-window">Time window</label>
        <select id="timeline-window" value={index} onChange={e => seek(Number(e.target.value))}>
          {windows.map((_, i) => <option key={i} value={i}>{span(t, i)}</option>)}
        </select>
        <button disabled={!index} onClick={() => seek(index - 1)}>Previous window</button>
        <button disabled={index + 1 >= windows.length} onClick={() => seek(index + 1)}>Next window</button>
        {total > 0 && <>
          <button onClick={() => seek(windows.findIndex(q => q[field]?.min === lo))}>First minimum</button>
          <button onClick={() => seek(windows.findIndex(q => q[field]?.max === hi))}>First maximum</button>
        </>}
      </div>
      <div aria-live="polite" aria-atomic="true">
        <strong>{span(t, index)} · {label}</strong> · {detail(w, field)}
        {w.ticks > 0 && <p className="muted">
          {w.ticks === 1 ? `Tick at ${seconds(w.first_ms!)} s.` :
            `Ticks from ${seconds(w.first_ms!)} to ${seconds(w.last_ms!)} s.`}{' '}{attribution(w)}
        </p>}
      </div>
      <p className="muted">
        {gap && <>Longest interval between ticks was {seconds(gap.end_ms - gap.start_ms)} s,
          from {seconds(gap.start_ms)} to {seconds(gap.end_ms)} s. </>}
        Windows use event times. Gaps can hide peaks. CPU deltas can span multiple intervals.
        {field === 'cpu_external_busy_pct' && ' Residual CPU includes work across the host, even outside the load guard.'}
        {field === 'agent_rss_mib' && ' Agent RSS excludes child processes.'}
        {field === 'cpu_critical_margin_c' && ' A partial reading can miss the hottest sensor.'}
      </p>
      {field === 'cpu_external_busy_pct' && total > 0 &&
        <ResidualPeaks key={runId + digest} runId={runId} digest={digest} timeline={t}
          index={index} seek={seek} mark={mark} />}
    </section>
  );
}
