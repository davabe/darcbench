import { useEffect, useState } from 'react';
import { api } from './api';
import { Brand, EventLog, MetricTable, RiskPanel, Telemetry } from './components';
import { CycleDriftPanel } from './cycleDrift';
import { CycleDipsPanel } from './CycleDipsPanel';
import { MemoryPlanPanel } from './memoryPlan';
import { CpuScalingPanel } from './cpuScaling';
import { RunNotices } from './runConditions';
import { InterruptedPanel, StreamPanel } from './interrupted';
import { TimelinePanel } from './TimelinePanel';
import { VariationPanel } from './VariationPanel';
import { ScorePanel } from './ScorePanel';
import { readReview, ReviewBusy, type Review } from './review';
import { LOG_LIMIT, useMeasurements } from './useRunStream';

type Status =
  | { phase: 'reading' }
  | { phase: 'failed' | 'busy' }
  | { phase: 'ready'; review: Review };

function Results({ view, data }: Review) {
  const started = new Date(data.started_at).toISOString().slice(0, 19).replace('T', ' ');
  const [cycle, setCycle] = useState<number | null>(null);
  const { metrics, cycleWindow, webCapacity, pgbench } = useMeasurements(view, cycle, setCycle);
  return (
    <>
      <section className="panel" aria-labelledby="result-heading">
        <h2 id="result-heading">Recorded result</h2>
        <dl className="kv">
          <div><dt>Profile</dt><dd>{data.profile}</dd></div>
          {data.conditions?.workload_profile && (
            <div><dt>Workload</dt><dd>{data.conditions.workload_profile}</dd></div>
          )}
          <div><dt>Run state</dt><dd>{data.state}</dd></div>
          <div><dt>Recorded verdict</dt><dd>{data.recorded_verdict}</dd></div>
          <div><dt>Local recheck</dt><dd>{data.local_verdict}</dd></div>
          <div><dt>Elapsed</dt><dd>{(data.duration_ms / 1000).toLocaleString()} s</dd></div>
          {data.conditions?.cycle_target_minutes != null && (
            <div><dt>Time target</dt><dd>{data.conditions.cycle_target_minutes} min</dd></div>
          )}
          <div><dt>Started</dt><dd><time dateTime={data.started_at} title={data.started_at}>{started} UTC</time></dd></div>
          <div><dt>Events</dt><dd>{data.events.toLocaleString()}</dd></div>
          <div><dt>Agent</dt><dd>{data.agent_version}</dd></div>
          <div><dt>Scoring model</dt><dd>{data.scoring_model}</dd></div>
        </dl>
        {data.conditions && <RunNotices conditions={data.conditions} />}
        <p className="muted">
          The agent checked the signature and all events and reproduced the score card locally.
          Independent validation and calibration are separate checks.
        </p>
        <p className="muted">
          {data.evidence.sampled_metrics.toLocaleString()} metrics checked against repetitions
          {' · '}{data.evidence.summary_only_metrics.toLocaleString()} summary only
          {' · '}{data.telemetry_recomputed ? 'Telemetry recomputed' : 'Telemetry retained as recorded'}
          {' · '}{data.comparison_facts_checked ? 'Comparison checks passed' : 'Limited comparison coverage'}
        </p>
        <details>
          <summary>Bundle digest</summary>
          <code>{view.bundleDigest}</code>
        </details>
        <ScorePanel review={data} />
      </section>
      {view.preflight && !view.preflight.passed && (
        <RiskPanel check={view.preflight} heading="Recorded preflight" />
      )}
      {data.interrupted_attempts && <InterruptedPanel rows={data.interrupted_attempts} />}
      {data.interrupted_streams && <StreamPanel rows={data.interrupted_streams} />}
      <CycleDriftPanel results={view.results} incomplete={false} />
      {data.cycle_dips && <CycleDipsPanel review={data} dips={data.cycle_dips} />}
      {data.variation && <VariationPanel review={data} variation={data.variation} />}
      {data.cpu_scaling && <CpuScalingPanel cpu={data.cpu_scaling} />}
      {data.memory_plan && <MemoryPlanPanel plan={data.memory_plan} />}
      <MetricTable metrics={metrics} cycleWindow={cycleWindow} webCapacity={webCapacity}
        pgbench={pgbench} recorded review={data} />
      {data.timeline && <TimelinePanel key={data.bundle_digest} timeline={data.timeline} runId={data.run_id}
        digest={data.bundle_digest} />}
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
  const [status, setStatus] = useState<Status>({ phase: 'reading' });
  useEffect(() => {
    if (!valid) return;
    const controller = new AbortController();
    const { signal } = controller;
    void readReview(runId, signal).then(
      review => { if (!signal.aborted) setStatus({ phase: 'ready', review }); },
      error => { if (!signal.aborted) setStatus({ phase: error instanceof ReviewBusy ? 'busy' : 'failed' }); },
    );
    return () => controller.abort();
  }, [runId, valid, attempt]);

  return (
    <main className="shell">
      <Brand meta={null} />
      <section className="panel" aria-labelledby="recording-heading">
        <h2 id="recording-heading">Saved recording</h2>
        {valid ? <p className="recording-id">Read only <code>{runId}</code></p> : <p role="alert">Invalid run ID.</p>}
        <p className="artifacts">
          <a href="./">Dashboard</a>
          {valid && status.phase !== 'busy' && (
            <>
              {' · '}<a href={api.reportUrl(runId)} target="_blank" rel="noreferrer">Open HTML report</a>
              {' · '}<a href={api.bundleUrl(runId)} target="_blank" rel="noreferrer">Download JSON bundle</a>
            </>
          )}
        </p>
        {valid && status.phase === 'reading' && (
          <p role="status">Checking the saved bundle and event log…</p>
        )}
        {valid && (status.phase === 'failed' || status.phase === 'busy') && (
          <>
            {status.phase === 'busy' ? (
              <p role="status">The agent is busy. Retry after the current run or cleanup finishes.
                Checking a recording during a benchmark can affect its measurements.</p>
            ) : (
              <p className="banner banner-error" role="alert">
                Recording unavailable or incomplete. Check your dashboard session and the saved files.
                The HTML report may still be available.
              </p>
            )}
            <button onClick={() => {
              setStatus({ phase: 'reading' });
              setAttempt(n => n + 1);
            }}>Retry recording</button>
          </>
        )}
      </section>
      {valid && status.phase === 'ready' && <Results {...status.review} />}
    </main>
  );
}
