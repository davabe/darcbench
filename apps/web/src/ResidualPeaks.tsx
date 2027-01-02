import { useEffect, useRef, useState } from 'react';
import { formatMeasurements } from './format';
import { highestIndex, readPeaks, windowAt, type Peaks } from './peaks';
import type { Projection } from './projection';
import type { Timeline } from './timeline';

interface Props {
  runId: string;
  digest: string;
  timeline: Timeline;
  index: number;
  seek: (index: number) => void;
  mark: (threshold: number | null) => void;
}

const messages = {
  loading: 'Checking the full recording…',
  changed: 'The recording has changed. Reopen the saved result.',
  busy: 'The agent is busy. Retry after the active operation finishes.',
  failed: 'Peaks unavailable. Try again or check the recording with the local agent.',
};

export function ResidualPeaks({ runId, digest, timeline, index, seek, mark }: Props) {
  const [result, setResult] = useState<Projection<Peaks> | { state: 'loading' } | null>(null);
  const [cursor, setCursor] = useState(0);
  const request = useRef<AbortController | null>(null);
  useEffect(() => () => request.current?.abort(), []);

  function clear() {
    request.current?.abort();
    request.current = null;
    setResult(null);
    setCursor(0);
    mark(null);
  }

  async function find(above: number) {
    clear();
    if (!Number.isFinite(above) || above < 0 || above > 100) return;
    const controller = new AbortController();
    request.current = controller;
    setResult({ state: 'loading' });
    const next = await readPeaks(runId, digest, timeline, above, controller.signal);
    if (controller.signal.aborted) return;
    setResult(next);
    if (next.state === 'ready') mark(above);
    const first = next.state === 'ready' && next.data.external_cpu.groups[0];
    if (first) seek(windowAt(timeline, first.peak_ms));
  }

  const data = result?.state === 'ready' ? result.data.external_cpu : null;
  const extra = data?.unlisted_maximum;
  const highest = data?.groups.length ? highestIndex(data) : 0;
  function at(position: number) {
    return extra && extra.group_number === position + 1 ? extra.group : data?.groups[position];
  }
  const group = at(cursor);
  function move(to: number) {
    const next = at(to);
    if (!next) return;
    setCursor(to);
    seek(windowAt(timeline, next.peak_ms));
  }

  return (
    <div className="residual-peaks">
      <form className="controls" onSubmit={e => {
        e.preventDefault();
        const field = e.currentTarget.elements.namedItem('above') as HTMLInputElement;
        void find(field.valueAsNumber);
      }}>
        <label htmlFor="peak-above">Residual CPU above (%)</label>
        <input type="number" id="peak-above" name="above" required min="0" max="100" step="any"
          onInput={clear} aria-describedby="peak-help" />
        <button type="submit" disabled={result?.state === 'loading'}>Find peaks</button>
        {result && <button type="button" onClick={clear}>
          {result.state === 'loading' ? 'Cancel' : 'Hide results'}
        </button>}
      </form>
      <p id="peak-help" className="muted">
        Choose 0 to 100. The agent checks the complete recording and groups consecutive readings
        strictly above this percentage of host CPU. Scores stay unchanged.
      </p>
      <div role="status" aria-atomic="true">
        {result && result.state !== 'ready' && messages[result.state]}
        {data && <p>
          {data.above_ticks.toLocaleString()} of {data.available_ticks.toLocaleString()} available readings above {data.above_pct}% ·{' '}
          {data.total_groups.toLocaleString()} {data.total_groups === 1 ? 'group' : 'groups'}.
          {data.total_groups > data.groups.length && ' Showing the first 256 groups.'}
          {extra && <> The highest reading is in group {extra.group_number}.</>}
        </p>}
        {data && group && <p>
          <strong>Group {cursor + 1} · Peak {formatMeasurements(data.above_pct, group.peak_pct)[1]}%
            at {group.peak_ms / 1000} s</strong> ·{' '}
          {group.peak_cycle === null ? 'No recorded cycle' : `Cycle ${group.peak_cycle}`}
          <br />
          {group.first_tick === group.last_tick ? 'One reading.' : <>
            {group.last_tick - group.first_tick + 1} readings from {group.first_ms / 1000} to {group.last_ms / 1000} s.
            Largest gap {group.max_gap_ms / 1000} s. Activity between readings is unknown.
          </>}
        </p>}
      </div>
      {data && group && <div className="controls">
        {data.groups.length > 1 && <>
          <button onClick={() => move(highest)}>Highest peak</button>
          {cursor >= data.groups.length
            ? <button onClick={() => move(0)}>First peak</button>
            : <button disabled={cursor === 0} onClick={() => move(cursor - 1)}>Previous peak</button>}
          <select aria-label="Peak group" value={cursor} onChange={e => move(Number(e.target.value))}>
            {data.groups.map((g, i) =>
              <option key={g.first_tick} value={i}>{i + 1} · {g.peak_ms / 1000} s</option>)}
            {extra && <option value={highest}>{extra.group_number} · {extra.group.peak_ms / 1000} s (highest)</option>}
          </select>
          {cursor < data.groups.length &&
            <button disabled={cursor === data.groups.length - 1} onClick={() => move(cursor + 1)}>Next peak</button>}
        </>}
        {index !== windowAt(timeline, group.peak_ms) && <button onClick={() => move(cursor)}>Show peak window</button>}
      </div>}
    </div>
  );
}
