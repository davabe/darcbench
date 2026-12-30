/**
 * Run-to-run comparison: two runs of this machine, lined up metric by metric.
 *
 * # Why this panel exists
 *
 * A single run answers "how fast is this machine". Almost every question an
 * operator actually has is a *difference*: is this kernel slower than the last
 * one, did the noisy neighbour move out, is the new instance type worth what it
 * costs. `docs/API.md` documents the endpoint that answers it and the CLI
 * already prints the answer; this is the same answer in the console, so it can
 * be reached without a shell on the machine under test.
 *
 * # Why it is fetched, not derived
 *
 * Nothing here comes out of the SSE reducer. The dashboard re-renders once a
 * second for the whole of a run, and a comparison recomputed on every telemetry
 * frame would make the browser a measurable load on the machine it is
 * measuring - the same reasoning that produced the coalescing in
 * `useRunStream.ts` and the `memo` boundary on the radar. So: one request when
 * the operator asks for one, a `memo` boundary whose only prop is a string that
 * changes at most twice per run, and no polling of any kind.
 *
 * # What it must never do
 *
 * Two failure modes are specific to comparisons and both are handled here as
 * first-class content rather than as edge cases:
 *
 *  - **Reading a changed measurement as a changed machine.** The agent labels a
 *    comparison `comparable: false` when the two runs disagree about the
 *    machine, the profile, the scoring model or the agent build. That label
 *    never withholds the comparison - comparing a run from before a kernel
 *    upgrade with one from after is a legitimate thing to do - so every reason
 *    is rendered above the numbers, where it is read before them.
 *  - **Describing a subset as if it were the whole.** Metrics the agent could
 *    not line up are named in `unmatched`, and are listed here for the same
 *    reason the agent bothers to name them: a comparison that quietly drops the
 *    module that failed looks complete while omitting the more interesting
 *    finding.
 */

import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { api, ApiError, AUTH_HELP } from './api';
import type { ComparedRun, MetricDelta, RunComparison, RunListEntry, RunState, WebOffer } from './types';
import { formatMeasurements } from './format';
import { LoopbackNote } from './webCapacity';

/**
 * Run states that can appear in the picker.
 *
 * The agent rereads both signed bundles. A failed or cancelled run can
 * still have a bundle with useful raw observations.
 */
const COMPARABLE_STATES: readonly RunState[] = ['completed', 'failed', 'cancelled'];

/** A fetch that has not been asked for, is in flight, failed, or produced a value. */
type Loadable<T> =
  | { readonly status: 'idle' }
  | { readonly status: 'loading' }
  | { readonly status: 'failed'; readonly message: string }
  | { readonly status: 'ready'; readonly value: T };

/**
 * Turns a thrown value into something worth putting on screen.
 *
 * `unknown_run` gets its own sentence because the generic message ("one or both
 * runs are not in this agent's state directory") is true but leaves the reader
 * without the one fact that explains it: the index is written when the bundle
 * is, so a run still in flight has no row yet and a pruned run no longer has
 * one. Everything else keeps the agent's own wording - `request()` in `api.ts`
 * has already folded `detail` into it - because inventing UI copy for an error
 * we have not anticipated is how a console starts lying about causes.
 */
function describeFailure(caught: unknown, fallback: string): string {
  if (caught instanceof ApiError && caught.code === 'unknown_run') {
    return (
      'One or both of these runs are not in this agent’s state directory. A run is added to the ' +
      'index when its result bundle is written, so a run that is still in flight cannot be ' +
      'compared yet, and one whose bundle has been pruned can no longer be compared at all.'
    );
  }
  if (caught instanceof ApiError && caught.status === 401) {
    return AUTH_HELP;
  }
  return caught instanceof Error ? caught.message : fallback;
}

function formatTimestamp(iso: string | null | undefined): string {
  if (!iso) return 'unknown';
  const parsed = new Date(iso);
  return Number.isNaN(parsed.getTime()) ? iso : parsed.toLocaleString();
}

/**
 * Enough of a run id to tell two runs apart in a dropdown.
 *
 * Twelve characters is `run_` plus eight hex digits. The full 32-hex id is
 * always shown against the comparison itself, so this is a label, never an
 * identifier: nothing is ever selected or requested by the short form.
 */
function shortRunId(runId: string): string {
  return runId.length > 12 ? `${runId.slice(0, 12)}…` : runId;
}

/**
 * One line of the picker.
 *
 * Carries the run's result state as well as its score, because `invalid` and
 * `partial` runs are offered here on purpose and a comparison against one of
 * them means something different. Choosing a run without being told what kind
 * of run it is would be the picker withholding the one fact that changes how
 * its answer should be read.
 */
function pickerLabel(run: RunListEntry): string {
  const when = formatTimestamp(run.finished_at ?? run.created_at);
  const score =
    run.total_score === null || run.total_score === undefined
      ? 'no score'
      : `${Math.round(run.total_score)}`;
  const state = (run.result_state ?? run.state).replace(/_/g, ' ');
  return `${shortRunId(run.run_id)} · ${run.profile} · ${when} · ${score} · ${state}`;
}

interface ChangeReading {
  /** Signed percentage change, rounded to exactly the precision it is shown at. */
  readonly percent: number;
  /** `+12.4%`, `-8.1%`, `0.0%`. */
  readonly text: string;
  readonly word: 'better' | 'worse' | 'no change';
  readonly toneClass: string;
}

/**
 * A ratio, read as a percentage change.
 *
 * Rendered as a percentage rather than as a bare ratio because "+12%" is read
 * correctly by everyone and "1.12" is not - the same call the CLI's `compare`
 * makes, and deliberately the same arithmetic, so the two agree to the digit.
 *
 * Both the agent's run comparison and the dashboard's cycle comparison
 * supply a direction-adjusted ratio. Above 1.0 means better performance
 * whether the metric counts throughput or latency.
 *
 * The word is derived from the *rounded* percentage rather than from the raw
 * ratio, so a change that displays as `0.0%` is never captioned "better". A
 * sixth-decimal-place difference between two runs of a benchmark is not a
 * finding, and printing it as one would be the UI manufacturing a signal out of
 * float noise.
 */
export function readChange(ratio: number): ChangeReading {
  const percent = Math.round((ratio - 1) * 1000) / 10;
  if (percent > 0) {
    return { percent, text: `+${percent.toFixed(1)}%`, word: 'better', toneClass: 'delta-better' };
  }
  if (percent < 0) {
    return { percent, text: `${percent.toFixed(1)}%`, word: 'worse', toneClass: 'delta-worse' };
  }
  return { percent, text: '0.0%', word: 'no change', toneClass: 'delta-flat' };
}

/**
 * The change cell: number, then word.
 *
 * The word is not decoration and it is not a tooltip. Colour on this cell is
 * redundant encoding - a regression has to be readable in monochrome, in print,
 * and to a reader who cannot distinguish `--ok` from `--bad` - so the sign and
 * the word carry the meaning and the colour only reinforces it.
 */
export function ChangeCell({ reading }: { reading: ChangeReading }) {
  return (
    <span className={`delta ${reading.toneClass}`}>
      <span className="delta-value">{reading.text}</span>
      <span className="delta-word">{reading.word}</span>
    </span>
  );
}

interface ComparisonTally {
  readonly rows: readonly (MetricDelta & {
    readonly reading: ChangeReading | null;
    readonly values: readonly string[];
  })[];
  readonly better: number;
  readonly worse: number;
  readonly unchanged: number;
}

/**
 * Show the largest eligible regression first. Keep the remaining raw
 * measurements in their original key order, outside the directional tally.
 */
function tally(metrics: MetricDelta[], comparable: boolean): ComparisonTally {
  const rows = metrics
    .map((metric) => ({
      ...metric,
      values: formatMeasurements(metric.baseline, metric.candidate),
      reading: comparable && metric.change_available ? readChange(metric.ratio) : null,
    }))
    .sort((a, b) => {
      if (!a.reading) return b.reading ? 1 : 0;
      return b.reading ? a.reading.percent - b.reading.percent : -1;
    });
  return {
    rows,
    better: rows.filter((row) => row.reading?.word === 'better').length,
    worse: rows.filter((row) => row.reading?.word === 'worse').length,
    unchanged: rows.filter((row) => row.reading?.word === 'no change').length,
  };
}

/** The tile describing the total score, when there is one to describe. */
function TotalChangeTile({ comparison }: { comparison: RunComparison }) {
  const baseline = comparison.baseline.total_score;
  const candidate = comparison.candidate.total_score;

  // A total is missing whenever a run produced no score - an invalid run, or one
  // whose modules all failed. Saying so is the finding; printing a change
  // against nothing would not be.
  if (baseline === null || candidate === null || baseline <= 0 || candidate <= 0) {
    return (
      <div className="tile">
        <div className="tile-label">Total score change</div>
        <div className="tile-value">—</div>
        <div className="muted">
          At least one run has no positive total score.
        </div>
      </div>
    );
  }

  if (!comparison.comparable || comparison.comparability_status !== 'comparable' || comparison.metrics.length === 0) {
    return (
      <div className="tile">
        <div className="tile-label">Total score change</div>
        <div className="tile-value">—</div>
        <div className="muted">A score change requires comparable runs with shared metrics.</div>
      </div>
    );
  }

  // The total is higher-is-better by construction, so the quotient needs no
  // direction adjustment - unlike the metric ratios, which arrive already
  // adjusted from the agent.
  const reading = readChange(candidate / baseline);
  return (
    <div className="tile">
      <div className="tile-label">Total score change</div>
      <div className={`tile-value ${reading.toneClass}`}>{reading.text}</div>
      <div className="muted">{reading.word}</div>
    </div>
  );
}

function RunTile({ role, run }: { role: string; run: ComparedRun }) {
  const workload = run.workload_profile && run.workload_profile !== run.profile;
  return (
    <div className="tile">
      <div className="tile-label">{role}</div>
      <div className="tile-value">{run.total_score === null ? '—' : Math.round(run.total_score)}</div>
      <div className="muted">
        {run.profile}{workload && ` · ${run.workload_profile}`}
        {run.cycle_target_minutes != null && ` · ${run.cycle_target_minutes} min target`}
        {' · '}{formatTimestamp(run.finished_at)}
      </div>
      <div className="muted">
        {run.scoring_model}{run.uncalibrated && ' · provisional'}
        {run.total_score !== null && !run.total_is_standard && ' · nonstandard total'}
      </div>
      <div className="muted">Offline verdict · {run.result_state}</div>
      {run.agent_build_hash ? (
        <details className="muted executable-digest">
          <summary>Agent SHA-256 · {run.agent_build_hash.slice(7, 19)}…</summary>
          <code>{run.agent_build_hash}</code>
        </details>
      ) : (
        <div className="muted">Agent SHA-256 unavailable</div>
      )}
      <div className="muted">
        <code>{run.run_id}</code>
      </div>
    </div>
  );
}

function Offer({ label, load, precise }: { label: string; load: WebOffer | null; precise: boolean }) {
  if (!load) return <div>{label} offer unavailable</div>;
  const rate = precise ? String(load.offered_rate_per_s) : load.offered_rate_per_s.toFixed(2);
  const successes = load.successes_min === load.successes_max
    ? load.successes_min
    : `${load.successes_min}–${load.successes_max}`;
  return (
    <div>
      {label} · {rate} requests/s ({(load.load_share * 100).toFixed(2)}% of capacity)
      {' · '}{successes} successes per measured window
    </div>
  );
}

function WebLatencyOffers({ comparison }: { comparison: RunComparison }) {
  const { baseline, candidate } = comparison.web_latency ?? { baseline: null, candidate: null };
  if (!baseline && !candidate && !comparison.metrics.some((row) =>
    row.module === 'web.static' && row.metric_key.startsWith('latency.')
  )) return null;
  const matched = baseline && candidate && baseline.offered_rate_per_s === candidate.offered_rate_per_s
    && baseline.load_share === candidate.load_share;
  const roundedTie = !!baseline && !!candidate && baseline.offered_rate_per_s !== candidate.offered_rate_per_s
    && baseline.offered_rate_per_s.toFixed(2) === candidate.offered_rate_per_s.toFixed(2);
  return (
    <div className="banner" role="note" aria-label="Web latency">
      <strong>Web latency under load</strong>
      <Offer label="Baseline" load={baseline} precise={roundedTie} />
      <Offer label="Candidate" load={candidate} precise={roundedTie} />
      {!matched && (
        <p>Latency changes require matching offered rates and capacity shares.
          The Web score can include latency at each run’s own load.</p>
      )}
    </div>
  );
}

function ComparisonResult({ comparison }: { comparison: RunComparison }) {
  const comparable = comparison.comparable && comparison.comparability_status === 'comparable' && comparison.metrics.length > 0;
  const { rows, better, worse, unchanged } = useMemo(
    () => tally(comparison.metrics, comparable),
    [comparison.metrics, comparable],
  );
  const eligible = better + worse + unchanged;

  return (
    <>
      {/* First, above everything it qualifies. A reader who scrolls to the
          table and stops must not be able to miss the reason the numbers in it
          are not what they look like. */}
      {comparison.comparability_status === 'incomparable' ? (
        <div className="banner" role="note">
          <strong>Not directly comparable.</strong> Differences in the run conditions may affect the measurements.
          <ul className="reasons">
            {[...comparison.incomparable_reasons, ...comparison.comparability_unknown_reasons].map((reason) => (
              <li key={reason}>{reason}</li>
            ))}
          </ul>
        </div>
      ) : !comparable ? (
        <div className="banner" role="note">
          <strong>Comparability unknown.</strong> There is insufficient evidence to compare these runs directly.
          <ul className="reasons">
            {comparison.comparability_unknown_reasons.map((reason) => (
              <li key={reason}>{reason}</li>
            ))}
          </ul>
        </div>
      ) : (
        <p className="muted">
          These runs pass the agent’s comparability checks. Matching recorded conditions cannot
          establish machine identity or explain the cause of a change.
        </p>
      )}

      <div className="tile-grid">
        <RunTile role="Baseline total" run={comparison.baseline} />
        <RunTile role="Candidate total" run={comparison.candidate} />
        <TotalChangeTile comparison={comparison} />
      </div>

      {comparison.metrics.some(m => m.module === 'web.static') && <LoopbackNote />}
      <WebLatencyOffers comparison={comparison} />

      <p className="muted">
        {comparable ? (
          <>
            Changes are <strong>direction-adjusted</strong>. Positive values indicate higher throughput
            or lower latency. These percentages describe the observed values without testing statistical
            significance.{' '}
            {eligible} {eligible === 1 ? 'metric' : 'metrics'} lined up — {better} better,{' '}
            {worse} worse, {unchanged} unchanged at the displayed precision.
            {eligible < rows.length && ' Other rows show raw measurements only.'}
          </>
        ) : 'Raw measurements are shown for inspection. Changes require comparable runs.'}
      </p>

      <div className="table-scroll">
        <table>
          <thead>
            <tr>
              <th scope="col">Metric</th>
              <th scope="col" className="num">
                Baseline
              </th>
              <th scope="col" className="num">
                Candidate
              </th>
              <th scope="col" className="num">
                Change
              </th>
              <th scope="col">Unit</th>
            </tr>
          </thead>
          <tbody>
            {rows.length === 0 && (
              <tr>
                <td colSpan={5} className="muted">
                  No shared metric has compatible positive measurements.
                </td>
              </tr>
            )}
            {rows.map((row) => (
              <tr key={`${row.module}/${row.metric_key}`}>
                <td>
                  <code>
                    {row.module}/{row.metric_key}
                  </code>
                </td>
                <td className="num">{row.values[0]}</td>
                <td className="num">{row.values[1]}</td>
                <td className="num">
                  {row.reading ? <ChangeCell reading={row.reading} /> : '—'}
                </td>
                <td>{row.unit}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      {comparison.unmatched.length > 0 && (
        <div className="unmatched">
          <p className="tile-label">
            Not compared · {comparison.unmatched.length}{' '}
            {comparison.unmatched.length === 1 ? 'metric' : 'metrics'}
          </p>
          <ul className="reasons">
            {comparison.unmatched.map((entry) => (
              <li key={entry}>
                <code>{entry}</code>
              </li>
            ))}
          </ul>
          <p className="muted">
            These are named rather than dropped. A metric present in one run only usually means a
            module failed, was not in the other run’s profile, or changed its metric set between
            agent versions — which is often a more interesting finding than any row in the table
            above.
          </p>
        </div>
      )}

      <p className="muted">
        Metric rows compare the first cycle of each run. For cycling profiles the total score can
        reflect a later cycle. See each report for sustained performance.
      </p>
    </>
  );
}

/** The selected pair, and which half of it the operator picked by hand. */
const EMPTY_PAIR = { baselineId: '', candidateId: '', baselineChosen: false, candidateChosen: false };

function ReviewLink({ id, label }: { id: string; label: string }) {
  return (
    <a href={`./#recording=${encodeURIComponent(id)}`} target="_blank" rel="noreferrer">
      {label}
    </a>
  );
}

export interface RunComparisonPanelProps {
  /**
   * The id of a run that has just reached a terminal state, or `null`.
   *
   * This is the panel's only input, and it is a plain string on purpose: it is
   * what makes the `memo` below hold through a run. It changes when a run
   * finishes, which is exactly when the history has gained a row worth
   * refetching, and not once during the thousands of events before that.
   */
  completedRunId: string | null;
}

/**
 * History and comparison.
 *
 * `memo` is a correctness constraint rather than an optimisation, for the same
 * reason it is on the radar: `App` re-renders on every telemetry frame, and
 * this panel holds fetched state that has nothing to do with the live run.
 * Re-rendering it at 1 Hz would be pure overhead on the machine under test.
 */
export const RunComparisonPanel = memo(function RunComparisonPanel({
  completedRunId,
}: RunComparisonPanelProps) {
  const [runs, setRuns] = useState<Loadable<RunListEntry[]>>({ status: 'loading' });
  const [{ baselineId, candidateId }, setPair] = useState(EMPTY_PAIR);
  const [comparison, setComparison] = useState<Loadable<RunComparison>>({ status: 'idle' });
  const [reloads, setReloads] = useState(0);

  /**
   * Drops the answer to a request the operator has already moved on from.
   *
   * Two selects and a button can outrun a request on a busy machine, and a
   * late-arriving response for the previous pair would render a comparison of
   * runs nobody has selected any more.
   */
  const requestTicket = useRef(0);

  useEffect(() => {
    let cancelled = false;
    setRuns({ status: 'loading' });
    (async () => {
      try {
        const list = await api.runs();
        if (cancelled) return;
        setRuns({ status: 'ready', value: list });
      } catch (caught) {
        if (cancelled) return;
        setRuns({
          status: 'failed',
          message: describeFailure(caught, 'Could not load the run history.'),
        });
      }
    })();
    return () => {
      cancelled = true;
    };
    // Refetched when a run finishes - the history has just gained a row - and
    // when the operator asks. Never on a timer: the list is not live data and
    // polling it would be the console spending the machine's CPU on itself.
  }, [completedRunId, reloads]);

  // Newest first, by the time the run ended where there is one. A run still in
  // flight has no `finished_at`, so it falls back to when it was created, which
  // keeps it at the top where it belongs.
  const selectable = useMemo(() => {
    if (runs.status !== 'ready') return [];
    const endedAt = (run: RunListEntry) => Date.parse(run.finished_at ?? run.created_at) || 0;
    return runs.value
      .filter((run) => COMPARABLE_STATES.includes(run.state))
      .sort((left, right) => endedAt(right) - endedAt(left));
  }, [runs]);

  // Default to the two most recent runs, candidate newest: "did the thing I
  // just did make it worse" is the question this panel is opened with. Only a
  // selection the operator made survives a refresh. Keeping an automatic one
  // would answer that question about the run before the one that just ended.
  useEffect(() => {
    if (selectable.length === 0) return;
    setPair((current) => {
      const kept = (id: string, chosen: boolean) =>
        chosen && selectable.some((run) => run.run_id === id);
      const candidateChosen = kept(current.candidateId, current.candidateChosen);
      const baselineChosen = kept(current.baselineId, current.baselineChosen);
      const baseline = baselineChosen ? current.baselineId : null;
      const candidate = candidateChosen
        ? current.candidateId
        : (selectable.find((run) => run.run_id !== baseline) ?? selectable[0])?.run_id ?? '';
      return {
        candidateId: candidate,
        candidateChosen,
        baselineId:
          baseline ??
          (selectable.find((run) => run.run_id !== candidate) ?? selectable[0])?.run_id ??
          '',
        baselineChosen,
      };
    });
  }, [selectable]);

  // A refresh can replace the contents of either bundle without changing
  // its run ID. Discard both displayed and pending results on each reload.
  useEffect(() => {
    requestTicket.current += 1;
    setComparison({ status: 'idle' });
  }, [baselineId, candidateId, completedRunId, reloads]);

  const compare = useCallback(async () => {
    if (!baselineId || !candidateId || baselineId === candidateId) return;
    const ticket = (requestTicket.current += 1);
    setComparison({ status: 'loading' });
    try {
      const result = await api.compare(baselineId, candidateId);
      if (ticket !== requestTicket.current) return;
      setComparison({ status: 'ready', value: result });
    } catch (caught) {
      if (ticket !== requestTicket.current) return;
      setComparison({
        status: 'failed',
        message: describeFailure(caught, 'Could not compare these two runs.'),
      });
    }
  }, [baselineId, candidateId]);

  // Re-reads the list on demand. Worth a control of its own because the history
  // includes runs from *other* agent processes: a run finished in a terminal
  // next to this browser tab exists on disk without anything having happened in
  // this page for the panel to notice.
  const reload = useCallback(() => setReloads((count) => count + 1), []);

  const sameRunSelected = baselineId !== '' && baselineId === candidateId;
  const canCompare = baselineId !== '' && candidateId !== '' && !sameRunSelected;

  return (
    <section className="panel" aria-labelledby="comparison-heading">
      <h2 id="comparison-heading">History and comparison</h2>

      {runs.status === 'loading' && <p className="muted">Reading the run history…</p>}

      {runs.status === 'failed' && (
        <>
          <div className="banner banner-error" role="alert">
            <strong>The run history could not be read.</strong> {runs.message}
          </div>
          <button onClick={reload}>Try again</button>
        </>
      )}

      {runs.status === 'ready' && selectable.length === 0 && (
        <>
          <p className="muted">
            No finished runs recorded yet. A run joins the history when its result bundle is
            written, so the first comparison becomes possible after two runs have completed on this
            machine.
          </p>
          <button onClick={reload}>Refresh history</button>
        </>
      )}

      {runs.status === 'ready' && selectable.length === 1 && (
        <>
          <p className="muted">
            One finished run recorded, <code>{selectable[0]?.run_id}</code>. You can review it now.
            Finish a second run to compare measurements.
          </p>
          <div className="controls">
            <ReviewLink id={selectable[0]!.run_id} label="Review recording" />
            <button onClick={reload}>Refresh history</button>
          </div>
        </>
      )}

      {selectable.length >= 2 && (
        <>
          <div className="controls">
            <label htmlFor="comparison-baseline">Baseline</label>
            <select
              id="comparison-baseline"
              value={baselineId}
              onChange={(event) => {
                const baselineId = event.target.value;
                setPair((current) => ({ ...current, baselineId, baselineChosen: true }));
              }}
            >
              {selectable.map((run) => (
                <option key={run.run_id} value={run.run_id}>
                  {pickerLabel(run)}
                </option>
              ))}
            </select>

            <label htmlFor="comparison-candidate">Candidate</label>
            <select
              id="comparison-candidate"
              value={candidateId}
              onChange={(event) => {
                const candidateId = event.target.value;
                setPair((current) => ({ ...current, candidateId, candidateChosen: true }));
              }}
            >
              {selectable.map((run) => (
                <option key={run.run_id} value={run.run_id}>
                  {pickerLabel(run)}
                </option>
              ))}
            </select>

            <button className="primary" onClick={compare} disabled={!canCompare}>
              Compare
            </button>
            <button onClick={reload}>Refresh history</button>

            {/* Not a spinner. The state of the request is a sentence, in a live
                region, which a screen reader announces and a still image
                records. */}
            <span className="status" role="status" aria-live="polite">
              {comparison.status === 'loading'
                ? 'comparing…'
                : comparison.status === 'ready'
                  ? `${comparison.value.metrics.length} ${
                      comparison.value.metrics.length === 1 ? 'metric' : 'metrics'
                    } compared`
                  : comparison.status === 'failed'
                    ? 'comparison failed'
                    : 'not compared yet'}
            </span>
          </div>

          {baselineId && candidateId && (
            <p className="artifacts">
              <ReviewLink id={baselineId} label={sameRunSelected ? 'Review recording' : 'Review baseline'} />
              {!sameRunSelected && <> · <ReviewLink id={candidateId} label="Review candidate" /></>}
            </p>
          )}

          {sameRunSelected && (
            <p className="muted">
              Baseline and candidate are the same run. Every metric would compare to itself and
              report no change, which measures nothing — pick two different runs.
            </p>
          )}

          {comparison.status === 'idle' && !sameRunSelected && (
            <p className="muted">
              Choose a baseline and a candidate, then compare. The comparison is fetched when you
              ask for it rather than kept up to date in the background, because this console runs on
              the machine being measured and should cost it as close to nothing as possible.
            </p>
          )}

          {comparison.status === 'failed' && (
            <div className="banner banner-error" role="alert">
              <strong>These two runs could not be compared.</strong> {comparison.message}
            </div>
          )}

          {comparison.status === 'ready' && <ComparisonResult comparison={comparison.value} />}
        </>
      )}
    </section>
  );
});
