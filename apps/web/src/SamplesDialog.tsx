import { useEffect, useRef, useState } from 'react';
import { formatMeasurements } from './format';
import type { SavedReview } from './review';
import { readSamples, type Result, type Series } from './samples';
import type { MetricRow } from './useRunStream';

function Repetitions({ data }: { data: Series }) {
  const { samples, median, n, unit } = data;
  const warm = samples.filter(s => s.role === 'warmup').length;
  const failed = samples.filter(s => s.role === 'unsuccessful').length;
  const flags = samples.filter(s => s.mad_flag).length;
  const max = Math.max(median, ...samples.map(s => s.value));
  const percent = (value: number) => max > 0 ? `${100 * (value / max)}%` : '0%';
  const without = samples.map(s => s.median_without ?? NaN);
  const values = formatMeasurements(median, ...samples.map(s => s.value), ...without);
  const durations = formatMeasurements(...samples.map(s => s.duration_ms));
  return (
    <>
      {(data.state !== 'completed' || data.local_verdict === 'invalid') && (
        <p className="banner banner-error">Interrupted or invalid run. For diagnosis only.</p>
      )}
      <p className="sample-median">
        Median <strong title={String(median)}>{values[0]} {unit}</strong>
        {' · '}{data.direction === 'higher_is_better' ? 'Higher' : 'Lower'} is better
        {data.module_status === 'degraded' && <span className="sample-flag"> · Degraded module</span>}
      </p>
      {data.summary_only ? (
        <p>Summary only (n = {n}). No individual repetitions were retained.</p>
      ) : (
        <>
          <p className="muted">
            {n} measured · {warm} warm-up · {failed} unsuccessful · {flags} flagged.
            {' '}The vertical line marks the median.
          </p>
          <details className="sample-help">
            <summary>How to read these values</summary>
            <p className="muted">
              Bars start at zero. Only measured rows count, including any flagged for unusual
              deviation (MAD). The last column recalculates the median without that row.
              The recorded result stays unchanged.
            </p>
          </details>
          <div className="diagnostic-table sample-values">
            <table aria-label="Recorded repetitions">
              <thead>
                <tr>
                  <th scope="col">Role and index</th>
                  <th scope="col" className="num">Value ({unit})</th>
                  <th scope="col" className="num">Duration (ms)</th>
                  <th scope="col" className="num">Median if omitted ({unit})</th>
                </tr>
              </thead>
              <tbody>
                {samples.map((s, i) => (
                  <tr key={i} className={s.role}>
                    <th scope="row">
                      {s.role === 'warmup' ? 'Warm-up' : s.role === 'measured' ? 'Measured' : 'Unsuccessful'}
                      {' '}{s.rep}{s.mad_flag && <span className="sample-flag"> · MAD flag</span>}
                    </th>
                    <td className="num" title={String(s.value)}>
                      <span className="diagnostic-field" aria-hidden="true">Value ({unit})</span>
                      {values[i + 1]}
                      <span aria-hidden="true" className="sample-track">
                        <span style={{ width: percent(s.value) }} />
                        <i style={{ left: percent(median) }} />
                      </span>
                    </td>
                    <td className="num" title={String(s.duration_ms)}>
                      <span className="diagnostic-field" aria-hidden="true">Duration (ms)</span>
                      {durations[i]}
                    </td>
                    <td className="num" title={s.median_without === null ? undefined : String(s.median_without)}>
                      <span className="diagnostic-field" aria-hidden="true">Median if omitted ({unit})</span>
                      {values[i + samples.length + 1]}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          <p className="muted">Indices follow the recording and can restart after warm-up.</p>
        </>
      )}
    </>
  );
}

export function SamplesDialog({ review, row, dismiss }: {
  review: SavedReview; row: MetricRow; dismiss: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [attempt, retry] = useState(0);
  const [result, setResult] = useState<Result | null>(null);
  useEffect(() => {
    const node = dialog.current!;
    const trigger = document.activeElement;
    if (node.showModal) node.showModal();
    else node.open = true;
    return () => {
      node.close?.();
      // React can unmount the dialog before the native close event.
      if (trigger instanceof HTMLElement && trigger.isConnected) trigger.focus({ preventScroll: true });
    };
  }, []);
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    // Strict Mode may mount and unmount before the browser has painted.
    // Avoid scheduling a second expensive check for the same click.
    queueMicrotask(() => {
      if (signal.aborted) return;
      void readSamples(review, row, signal).then(reply => {
        if (!signal.aborted) setResult(reply);
      });
    });
    return () => controller.abort();
  }, [review, row, attempt]);

  return (
    <dialog ref={dialog} aria-labelledby="samples-title" className="samples-dialog" onCancel={dismiss}>
      <div className="samples-head">
        <h2 id="samples-title">Repetitions</h2>
        <button type="button" onClick={dismiss}>Close</button>
      </div>
      <p><code>{row.module}/{row.key}</code> · Cycle {row.cycle}</p>
      {!result && <p role="status">Checking the saved recording…</p>}
      {result?.state === 'ready' && <Repetitions data={result.data} />}
      {result?.state === 'changed' && <p role="alert">The recording has changed. Reopen the saved result.</p>}
      {result?.state === 'busy' && <p role="status">The agent is busy. Retry after the run or cleanup finishes.</p>}
      {result?.state === 'failed' && <p role="alert">Repetitions unavailable. Check your session and the saved recording.</p>}
      {(result?.state === 'busy' || result?.state === 'failed') && (
        <button type="button" onClick={() => { setResult(null); retry(n => n + 1); }}>Retry</button>
      )}
    </dialog>
  );
}
