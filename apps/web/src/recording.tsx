import { useEffect, useState } from 'react';
import { api } from './api';
import { Brand, EventLog, MetricTable, RiskPanel, Telemetry } from './components';
import { CycleDriftPanel } from './cycleDrift';
import { EVENT_KINDS, PROTOCOL_VERSION, type DarcEvent } from './types';
import {
  initialRunView, LOG_LIMIT, MAX_PENDING, reduceRunView, type RunView, useMeasurements,
} from './useRunStream';

interface Review {
  view: RunView;
  start: Extract<DarcEvent, { type: 'run.created' }>;
  end: Extract<DarcEvent, { type: 'run.completed' }>;
}

type Status =
  | { phase: 'reading'; count: number }
  | { phase: 'failed' }
  | { phase: 'ready'; review: Review };

// A recording has a known beginning and end. A lost connection, cursor gap or
// wrong stream must never turn a partial history into an apparent result.
function readRecording(runId: string, update: (status: Status) => void) {
  let view = reduceRunView(initialRunView, { type: 'reset', runId });
  let start: Review['start'] | undefined;
  let previous: DarcEvent['type'] | undefined;
  let next = 0;
  let pending: DarcEvent[] = [];
  let lastUpdate = performance.now();
  let closed = false;
  const source = new EventSource(api.recordingUrl(runId));
  function close() {
    if (closed) return;
    closed = true;
    source.close();
    pending = [];
    view = initialRunView;
    start = undefined;
  }
  function fail() {
    if (closed) return;
    close();
    update({ phase: 'failed' });
  }
  function receive(raw: MessageEvent<string>) {
    if (closed) return;
    try {
      const event = JSON.parse(raw.data) as DarcEvent;
      if (event.run_id !== runId || event.protocol !== PROTOCOL_VERSION ||
          !Number.isSafeInteger(event.seq) || event.seq !== next ||
          event.type !== raw.type || raw.lastEventId !== String(next) ||
          (next === 0) !== (event.type === 'run.created') ||
          (previous === 'report.generated') !== (event.type === 'run.completed') ||
          (event.type === 'report.generated' && previous !== 'score.final')) return fail();
      if (event.type === 'run.created') start = event;
      next++;
      previous = event.type;
      pending.push(event);
      if (pending.length < MAX_PENDING && event.type !== 'run.completed') return;
      view = reduceRunView(view, { type: 'events', events: pending });
      pending = [];
      if (event.type === 'run.completed') {
        if (!start || view.incomplete || event.final_seq !== event.seq ||
            !['completed', 'failed', 'cancelled'].includes(event.state) ||
            !view.scoresFinal || !view.bundleDigest || !/^sha256:[0-9a-f]{64}$/.test(view.bundleDigest)) {
          return fail();
        }
        const review = { view, start, end: event };
        close();
        update({ phase: 'ready', review });
      } else if (performance.now() - lastUpdate >= 500) {
        lastUpdate = performance.now();
        update({ phase: 'reading', count: next });
      }
    } catch {
      fail();
    }
  }
  source.onmessage = fail;
  source.onerror = fail;
  for (const kind of EVENT_KINDS) source.addEventListener(kind, receive as EventListener);
  return close;
}

function Results({ view, start, end }: Review) {
  const [cycle, setCycle] = useState<number | null>(null);
  const { metrics, cycleWindow } = useMeasurements(view, cycle, setCycle);
  return (
    <>
      <section className="panel" aria-labelledby="result-heading">
        <h2 id="result-heading">Recorded result</h2>
        <dl className="kv">
          <div><dt>Profile</dt><dd>{start.profile}</dd></div>
          <div><dt>Run state</dt><dd>{end.state}</dd></div>
          <div><dt>Recorded verdict</dt><dd>{end.verdict.state}</dd></div>
          <div><dt>Elapsed</dt><dd>{(end.duration_ms / 1000).toLocaleString()} s</dd></div>
          <div><dt>Started</dt><dd><time dateTime={start.ts}>{start.ts}</time></dd></div>
          <div><dt>Events</dt><dd>{(end.final_seq + 1).toLocaleString()}</dd></div>
          <div><dt>Agent</dt><dd>{start.agent_version}</dd></div>
          <div><dt>Scoring model</dt><dd>{start.scoring_model}</dd></div>
        </dl>
        <p className="muted">
          The agent checked the local signature and event log. The recorded verdict comes from
          the original agent. Independent validation and calibration are separate checks.
        </p>
        <details>
          <summary>Bundle digest</summary>
          <code>{view.bundleDigest}</code>
        </details>
      </section>
      {view.preflight && !view.preflight.passed && (
        <RiskPanel check={view.preflight} heading="Recorded preflight" />
      )}
      <CycleDriftPanel results={view.results} incomplete={false} />
      <MetricTable metrics={metrics} cycleWindow={cycleWindow} recorded />
      {view.latest && (
        <Telemetry latest={view.latest} history={view.telemetry} recorded
          agentRssPeakBytes={view.agentRssPeakBytes} agentRssPartial={view.agentRssMissing} />
      )}
      <EventLog lines={view.log} recordedLimit={LOG_LIMIT} />
    </>
  );
}

// This page never initializes the live dashboard or exchanges a token. The
// operator's original tab keeps its controls and live subscription.
export function Recording({ runId }: { runId: string }) {
  const valid = /^run_[0-9a-f]{32}$/.test(runId);
  const [attempt, setAttempt] = useState(0);
  const [status, setStatus] = useState<Status>({ phase: 'reading', count: 0 });
  useEffect(() => {
    if (!valid) return;
    try {
      return readRecording(runId, setStatus);
    } catch {
      setStatus({ phase: 'failed' });
    }
  }, [runId, valid, attempt]);

  return (
    <main className="shell">
      <Brand meta={null} />
      <section className="panel" aria-labelledby="recording-heading">
        <h2 id="recording-heading">Saved recording</h2>
        {valid ? <p>Read only · <code>{runId}</code></p> : <p role="alert">Invalid run ID.</p>}
        <p className="artifacts">
          <a href="./">Dashboard</a>
          {valid && (
            <>
              {' · '}<a href={api.reportUrl(runId)} target="_blank" rel="noreferrer">Open HTML report</a>
              {' · '}<a href={api.bundleUrl(runId)} target="_blank" rel="noreferrer">Download JSON bundle</a>
            </>
          )}
        </p>
        {valid && status.phase === 'reading' && (
          <p role="status">{status.count
            ? `Reading recording… ${status.count.toLocaleString()} events`
            : 'Checking the saved bundle and event log…'}</p>
        )}
        {valid && status.phase === 'failed' && (
          <>
            <p className="banner banner-error" role="alert">
              Recording unavailable or incomplete. Check your dashboard session and the saved files.
              The HTML report may still be available.
            </p>
            <button onClick={() => {
              setStatus({ phase: 'reading', count: 0 });
              setAttempt(n => n + 1);
            }}>Retry recording</button>
          </>
        )}
      </section>
      {valid && status.phase === 'ready' && <Results {...status.review} />}
    </main>
  );
}
