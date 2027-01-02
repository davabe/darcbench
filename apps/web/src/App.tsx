import { useCallback, useEffect, useState } from 'react';
import { api, ApiError, AUTH_HELP, bootstrapToken, scrubUrl } from './api';
import {
  Brand,
  CalibrationBanner,
  EventLog,
  MetricTable,
  RiskPanel,
  ScoreBoard,
  Telemetry,
} from './components';
import { RunComparisonPanel } from './comparison';
import { CycleDriftPanel } from './cycleDrift';
import { CategoryBalancePanel } from './radar';
import { Recording } from './recording';
import type { AgentMeta, Inventory, MemoryCapacity, PreflightCompleted, ProfileInfo } from './types';
import { useRunStream } from './useRunStream';

type Phase = 'connecting' | 'ready' | 'error';

function quotaDescription({ platform, gaps }: Inventory): string {
  if (gaps.some((gap) => gap.field === 'platform.cgroup_cpu_limit')) return 'Unresolved';
  if (platform.cgroup_cpu_limit != null) return `${platform.cgroup_cpu_limit} CPU`;
  return platform.cgroup_cpu_budgets?.length === 0 ? 'No visible limit' : 'Not recorded';
}

function amount(bytes?: number | null): string {
  if (bytes == null || bytes < 0) return 'Unavailable';
  for (const [unit, power] of [['GiB', 3], ['MiB', 2], ['KiB', 1]] as const) {
    if (bytes >= 1024 ** power) return `${(bytes / 1024 ** power).toFixed(1)} ${unit}`;
  }
  return `${bytes} bytes`;
}

function memoryLimit(capacity?: MemoryCapacity): string {
  switch (capacity?.cgroup_status) {
    case 'limited': return amount(capacity.cgroup_limit_bytes);
    case 'no_visible_limit': return 'No visible limit';
    case 'unresolved': return 'Unresolved';
    default: return 'Not recorded';
  }
}

export default function App() {
  const runId = new URLSearchParams(window.location.hash.slice(1)).get('recording');
  return runId === null ? <Dashboard /> : <Recording key={runId} runId={runId} />;
}

function Dashboard() {
  const [phase, setPhase] = useState<Phase>('connecting');
  const [error, setError] = useState<string | null>(null);
  const [meta, setMeta] = useState<AgentMeta | null>(null);
  const [inventory, setInventory] = useState<Inventory | null>(null);
  const [capacity, setCapacity] = useState<MemoryCapacity>();
  const [profiles, setProfiles] = useState<ProfileInfo[]>([]);
  const [selected, setSelected] = useState<string>('quick');
  const [canControl, setCanControl] = useState(false);
  const [preview, setPreview] = useState<PreflightCompleted | null>(null);
  const [acknowledged, setAcknowledged] = useState(false);
  const [busy, setBusy] = useState(false);
  const [unsaved, setUnsaved] = useState<string[]>([]);

  const { view, metrics, cycleWindow, connect } = useRunStream();

  useEffect(() => {
    let cancelled = false;

    (async () => {
      try {
        const token = bootstrapToken();
        if (token) {
          await api.openSession(token);
          // Only strip the URL once the session cookie is actually set;
          // otherwise a failed exchange would leave no way back in.
          scrubUrl();
        }
        const [agentMeta, profileList, inv, overview] = await Promise.all([
          api.meta(),
          api.profiles(),
          api.inventory(),
          api.liveOverview(),
        ]);
        if (cancelled) return;
        setMeta(agentMeta);
        setProfiles(profileList);
        setInventory(inv.inventory);
        setCapacity(inv.memory_capacity);
        setUnsaved(overview.unsaved);
        const active = overview.runs.find((run) => ['created', 'preflight', 'running', 'finalizing'].includes(run.state));
        const firstAvailable = profileList.find((p) => p.available);
        setCanControl(Boolean(token));
        if (active) connect(active.run_id);
        if (firstAvailable) setSelected(active?.profile ?? firstAvailable.key);
        setPhase('ready');
      } catch (caught) {
        if (cancelled) return;
        const message =
          caught instanceof ApiError && caught.status === 401
            ? AUTH_HELP
            : caught instanceof Error
              ? caught.message
              : 'Could not reach the agent.';
        setError(message);
        setPhase('error');
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [connect]);

  const running = ['created', 'preflight', 'running', 'finalizing'].includes(view.state);

  // A failed measurement may still be saved. Only the agent knows which
  // signed bundles will disappear on shutdown.
  useEffect(() => {
    if (view.state !== 'failed') return;
    let stale = false;
    api.liveOverview().then(
      overview => { if (!stale) setUnsaved(overview.unsaved); },
      () => { if (!stale) setError('Could not check for unsaved results. Reload before stopping the agent.'); },
    );
    return () => { stale = true; };
  }, [view.state, view.runId]);

  // Joining a live run can select a plan the picker never offers, such as
  // `custom`. Once it ends, a select showing one profile while the state holds
  // another would leave the controls disabled with no change event to fix it.
  useEffect(() => {
    if (running || profiles.some((profile) => profile.key === selected)) return;
    const fallback = profiles.find((profile) => profile.available);
    if (fallback) setSelected(fallback.key);
  }, [running, profiles, selected]);

  const finished = view.state === 'completed' || view.state === 'failed' || view.state === 'cancelled';
  const canCheck = canControl && !running && !busy && profiles.some((p) => p.key === selected && p.available);
  const blocked = preview?.findings.some((finding) => finding.blocking);
  const canOverride = preview?.risk === 'production_risk' && !preview.passed && !blocked &&
    preview.findings.some((finding) => finding.severity === 'warning');
  const canStart = canCheck && !blocked && (preview?.passed || (canOverride && acknowledged));

  function resetPreview() {
    setPreview(null);
    setAcknowledged(false);
  }

  async function checkPlan() {
    if (!canCheck) return;
    resetPreview();
    setBusy(true);
    setError(null);
    try {
      setPreview(await api.preflight(selected));
    } catch (caught) {
      setError(caught instanceof Error ? caught.message : 'Could not check the plan.');
    } finally {
      setBusy(false);
    }
  }

  async function start() {
    if (!canStart) return;
    // Consent is single-use, even if a conflicting run or a network error
    // prevents the request from succeeding.
    resetPreview();
    setBusy(true);
    setError(null);
    try {
      const run = await api.startRun(selected, canOverride && acknowledged);
      connect(run.run_id);
    } catch (caught) {
      setError(caught instanceof Error ? caught.message : 'Could not start the run.');
    } finally {
      setBusy(false);
    }
  }

  const cancel = useCallback(async () => {
    if (!view.runId) return;
    setBusy(true);
    try {
      await api.cancelRun(view.runId);
    } catch (caught) {
      setError(caught instanceof Error ? caught.message : 'Could not cancel the run.');
    } finally {
      setBusy(false);
    }
  }, [view.runId]);

  if (phase === 'connecting') {
    return (
      <main className="shell">
        <Brand meta={null} />
        <p className="muted">Connecting to the agent…</p>
      </main>
    );
  }

  return (
    <main className="shell">
      <Brand meta={meta} />

      {meta && !meta.scoring_calibrated && <CalibrationBanner model={meta.scoring_model} />}

      {unsaved.length > 0 && (
        <section className="banner" role="alert" aria-label="Unsaved results">
          <strong>Results in memory only.</strong> The agent could not save these failed runs.
          {' '}Download the diagnostic JSON before stopping the agent. The full event log is unavailable.
          {running ? <p>Downloads resume after the current run.</p> : unsaved.map(id => (
            <p className="artifacts" key={id}>
              <a href={api.bundleUrl(id)} download={`${id}.json`}>Download JSON · {id}</a>
            </p>
          ))}
        </section>
      )}

      {error && (
        <div className="banner banner-error" role="alert">
          {error}
        </div>
      )}

      {inventory && (
        <section className="panel" aria-labelledby="env-heading">
          <h2 id="env-heading">This machine</h2>
          <dl className="kv">
            <div>
              <dt>CPU</dt>
              <dd>{inventory.cpu.model ?? 'unknown'}</dd>
            </div>
            <div>
              <dt>Worker limit</dt>
              <dd>{inventory.cpu.logical_cpus}</dd>
            </div>
            <div>
              <dt>Allowed logical CPUs</dt>
              <dd>{inventory.cpu.affinity_cpu_count ?? 'unknown'}</dd>
            </div>
            <div>
              <dt>System CPU counters</dt>
              <dd>{inventory.cpu.proc_stat_cpu_count ?? 'unknown'}</dd>
            </div>
            <div>
              <dt>Physical cores</dt>
              <dd>{inventory.cpu.physical_cores ?? 'unknown'}</dd>
            </div>
            <div>
              <dt>cgroup CPU limit</dt>
              <dd>{quotaDescription(inventory)}</dd>
            </div>
            <div>
              <dt>Visible RAM</dt>
              <dd>{amount(capacity ? capacity.visible_total_bytes : inventory.memory.total_bytes || null)}</dd>
            </div>
            <div>
              <dt>cgroup RAM cap</dt>
              <dd>{memoryLimit(capacity)}</dd>
            </div>
            <div>
              <dt>RAM headroom</dt>
              <dd>{amount(capacity?.headroom_bytes)}</dd>
            </div>
            <div>
              <dt>Scope</dt>
              <dd>
                {inventory.platform.scope}
                {inventory.platform.virtualization ? ` (${inventory.platform.virtualization})` : ''}
              </dd>
            </div>
            <div>
              <dt>Kernel</dt>
              <dd>{inventory.platform.kernel_release ?? 'unknown'}</dd>
            </div>
            <div>
              <dt>Governor</dt>
              <dd>{inventory.cpu.governor ?? 'not exposed'}</dd>
            </div>
          </dl>
          <p className="muted">
            System counters can include work outside the benchmark’s cgroup. RAM headroom reflects
            available memory and visible cgroup limits at inventory time, before benchmark reserves.
          </p>
          {inventory.software.production_signals.length > 0 && (
            <p className="muted">
              Production signals include {inventory.software.production_signals.join(', ')}.
            </p>
          )}
          {inventory.storage?.md_raid && (
            <p className="muted">
              Linux software RAID at inventory time · {inventory.storage.md_raid.arrays} visible
              {' · '}{inventory.storage.md_raid.checking} checking
              {' · '}{inventory.storage.md_raid.rebuilding} synchronising or repairing
              {' · '}{inventory.storage.md_raid.degraded} degraded
              {' · '}{inventory.storage.md_raid.unknown} with incomplete coverage
              {inventory.storage.md_raid.mismatch_reports
                ? ` · ${inventory.storage.md_raid.mismatch_reports} with reported mismatches` : ''}
            </p>
          )}
        </section>
      )}

      <section className="panel" aria-labelledby="control-heading">
        <h2 id="control-heading">Run control</h2>
        {phase === 'ready' && !canControl && (
          <p className="banner" role="note">
            Read-only session. Reopen the original agent URL with its token to start or cancel a run.
          </p>
        )}
        <div className="controls">
          <label htmlFor="profile">Profile</label>
          <select
            id="profile"
            value={selected}
            disabled={!canControl || running || busy}
            onChange={(event) => {
              resetPreview();
              setError(null);
              setSelected(event.target.value);
            }}
          >
            {running && !profiles.some((p) => p.key === selected) && <option>{selected}</option>}
            {profiles.map((profile) => (
              <option key={profile.key} value={profile.key} disabled={!profile.available}>
                {profile.key} · {profile.nominal_minutes[0]}–{profile.nominal_minutes[1]} min
                {profile.available ? '' : ' · not implemented yet'}
              </option>
            ))}
          </select>

          <button onClick={checkPlan} disabled={!canCheck}>
            Check preflight
          </button>
        </div>
        {selected === 'standard_local' && (
          <p className="muted">
            Standard sampling for CPU, memory, storage and loopback web. No external transfers.
            Saved as Custom and excluded from standard rankings.
          </p>
        )}
        {selected === 'quick' && (
          <p className="muted">
            Quick measures CPU, memory and storage with five repetitions. Use it for an initial
            check. Standard sampling provides more observations for comparisons.
          </p>
        )}
        {preview && (
          <>
            <RiskPanel check={preview} heading={`Preflight preview · ${selected}`} />
            <p className="muted">The agent repeats these checks when you start.</p>
            {canOverride ? (
              <label className="ack">
                <input
                  type="checkbox"
                  checked={acknowledged}
                  disabled={!canCheck}
                  onChange={(event) => setAcknowledged(event.target.checked)}
                />
                I accept the production risk and want to proceed despite warnings for this run.
              </label>
            ) : (blocked || !preview.passed) && (
              <p role="alert">Preflight blocked this plan. Resolve the findings and check again.</p>
            )}
          </>
        )}
        <div className="controls">
          <button className="primary" onClick={start} disabled={!canStart}>
            Start benchmark
          </button>
          <button className="danger" onClick={cancel} disabled={!canControl || !running || busy || view.state === 'finalizing'}>
            Cancel
          </button>

          <span className={`status status-${view.state}`} role="status" aria-live="polite">
            {view.state}
            {running && (view.connected ? ' · streaming' : view.streamClosed ? ' · disconnected' : ' · reconnecting')}
          </span>
          {running && view.streamClosed && view.runId && (
            <button onClick={() => connect(view.runId!)}>Reconnect to run</button>
          )}
        </div>

        {view.incomplete && (
          <p className="banner" role="alert">Some events are missing. The measurements below may be incomplete.</p>
        )}
        <progress value={view.progress} max={1} aria-label="Module progress" />
        {view.currentModule && (
          <p className="muted">
            {view.currentModule}
            {view.currentPhase ? ` · ${view.currentPhase}` : ''} · module {view.moduleIndex + 1} of{' '}
            {view.moduleTotal} · {Math.round(view.progress * 100)}%
          </p>
        )}

        {finished && view.runId && (
          <p className="artifacts">
            <a href={api.reportUrl(view.runId)} target="_blank" rel="noreferrer">
              Open HTML report
            </a>
            {' · '}
            <a href={api.bundleUrl(view.runId)} target="_blank" rel="noreferrer">
              Download JSON bundle
            </a>
            {view.bundleDigest && <span className="muted"> · {view.bundleDigest}</span>}
          </p>
        )}
      </section>

      {!preview && view.preflight && (
        <RiskPanel check={view.preflight} heading={`Run preflight · ${view.profile ?? view.runId}`} />
      )}

      {finished && (view.state !== 'completed' || view.verdict === 'invalid') ? (
        <p className="banner banner-error" role="status">
          Scores withheld. Measurements are for diagnosis only.
        </p>
      ) : view.streamClosed || view.incomplete || (finished && !view.scoresFinal) ? (
        <p className="banner" role="status">
          Live scores unavailable. Check the saved report for the final result.
        </p>
      ) : (
        <ScoreBoard
          total={view.total}
          categories={view.categories}
          provisional={!finished}
          uncalibrated={view.uncalibrated || meta?.scoring_calibrated !== true}
          verdict={view.verdict}
          runActive={running}
        />
      )}

      {/* Immediately under the scores it decomposes, and above the live
          telemetry: the shape of the machine is a conclusion about the run,
          not something to watch while it happens. It renders nothing until a
          score event has arrived. */}
      <CategoryBalancePanel categories={view.categories} total={view.total} />

      <Telemetry
        latest={view.latest}
        history={view.telemetry}
        agentRssPeakBytes={view.agentRssPeakBytes}
        agentRssPartial={view.incomplete || view.agentRssMissing}
      />

      <CycleDriftPanel results={view.results} incomplete={view.incomplete} />

      <MetricTable metrics={metrics} cycleWindow={cycleWindow} />

      {/* Below this run's own measurements, because it is about a different
          question: not what this machine did, but what changed since last time.
          `finished ? view.runId : null` is deliberately a plain string - it
          changes once, when a run reaches a terminal state and the history
          gains a row - so the panel's `memo` boundary holds through the
          thousands of events before that and the comparison never re-renders on
          the telemetry stream. */}
      <RunComparisonPanel completedRunId={finished ? view.runId : null} />

      <EventLog lines={view.log} />

      <footer className="foot">
        DARCBench · Tombatossals Softworks LLC · the result bundle records the raw samples
        used to compute the scores.
      </footer>
    </main>
  );
}
