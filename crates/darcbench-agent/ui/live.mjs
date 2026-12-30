// Shared by the built-in console and the dashboard. Check the fields
// used to render a live event. Evidence and scoring checks belong to the
// agent and still require the complete recording.
const text = value => typeof value === 'string';
const object = value => value !== null && typeof value === 'object' && !Array.isArray(value);
const count = value => Number.isSafeInteger(value) && value >= 0;
const finite = Number.isFinite;
const maybe = value => value == null || finite(value);
const moduleRef = ref => text(ref?.id) && text(ref.version);
const verdicts = new Set(['local', 'custom', 'partial', 'invalid', 'self_reported', 'validated', 'verified', 'official']);

// Older agents omit this field. Only form download links for exact run IDs.
export function unsavedRunIds(reply) {
  const ids = reply?.unsaved_run_ids;
  if (!Array.isArray(ids)) return [];
  return [...new Set(ids.filter(id => text(id) && /^run_[0-9a-f]{32}$/.test(id)))];
}

function estimate(metric) {
  const summary = metric?.summary;
  return text(metric?.key) && text(metric.unit) && finite(metric.value)
    && count(summary?.n) && maybe(summary.cv)
    && (summary.ci95 == null ||
      (Array.isArray(summary.ci95) && summary.ci95.length === 2 && summary.ci95.every(finite)));
}

function category(row) {
  return text(row?.key) && text(row.label) && finite(row.score) && row.score >= 0
    && finite(row.weight) && row.weight >= 0 && row.weight <= 1;
}

function displayable(e) {
  switch (e.type) {
    case 'run.created':
      return text(e.profile) && text(e.agent_version) && text(e.scoring_model)
        && Array.isArray(e.modules) && e.modules.every(moduleRef);
    case 'run.preflight.completed':
      return text(e.risk) && typeof e.passed === 'boolean' && count(e.estimated_duration_s)
        && count(e.estimated_bytes_written) && count(e.estimated_network_bytes)
        && maybe(e.estimated_peak_memory_bytes) && maybe(e.estimated_write_volume_bytes)
        && Array.isArray(e.findings) && e.findings.every(f =>
          text(f?.check) && text(f.message) && text(f.severity) && typeof f.blocking === 'boolean');
    case 'module.queued':
    case 'module.preparing':
    case 'module.warmup':
    case 'module.started':
    case 'module.cancelled':
      return moduleRef(e.module) && count(e.index) && count(e.total)
        && (e.phase == null || text(e.phase));
    case 'module.sample':
      return text(e.module) && text(e.metric_key) && text(e.unit) && finite(e.value)
        && typeof e.warmup === 'boolean' && finite(e.module_progress)
        && e.module_progress >= 0 && e.module_progress <= 1;
    case 'module.telemetry': {
      const cpu = e.cgroup_cpu;
      const cores = e.cpu_core_coverage;
      return finite(e.cpu_busy_pct) && finite(e.cpu_external_busy_pct) && finite(e.cpu_steal_pct)
        && finite(e.load1) && finite(e.mem_used_bytes) && finite(e.mem_total_bytes)
        && maybe(e.cpu_freq_mhz) && maybe(e.cpu_temp_c) && maybe(e.cpu_critical_margin_c)
        && (!cpu || (finite(cpu.usage_usec) && finite(cpu.elapsed_usec) && maybe(cpu.throttled_periods)))
        && (!cores || (count(cores.channels) && typeof cores.alarm === 'boolean' && typeof cores.at_max === 'boolean'));
    }
    case 'module.warning':
      return text(e.module) && text(e.code) && text(e.message);
    case 'module.completed': {
      const result = e.result;
      return moduleRef(result?.module) && object(result.context) && text(result.status)
        && (result.cycle === undefined || count(result.cycle))
        && Array.isArray(result.metrics) && result.metrics.every(estimate);
    }
    case 'module.failed':
      return moduleRef(e.module) && text(e.error);
    case 'score.provisional':
    case 'score.final':
      return e.provisional === (e.type === 'score.provisional') && typeof e.uncalibrated === 'boolean'
        && (e.total === null || (finite(e.total) && e.total >= 0))
        && Array.isArray(e.categories) && e.categories.every(category)
        && new Set(e.categories.map(c => c.key)).size === e.categories.length;
    case 'report.generated':
      return text(e.bundle_sha256) && count(e.bytes) && Array.isArray(e.formats) && e.formats.every(text);
    case 'run.completed':
      return ['completed', 'failed', 'cancelled'].includes(e.state) && e.final_seq === e.seq
        && count(e.modules_completed) && count(e.modules_failed)
        && verdicts.has(e.verdict?.state) && Array.isArray(e.verdict.reasons);
    case 'run.invalidated':
      return verdicts.has(e.verdict?.state);
    case 'run.preflight.started':
    case 'stream.heartbeat':
      return true;
    default:
      return false;
  }
}

export function readLiveFrame(message, runId) {
  let e;
  try {
    e = JSON.parse(message.data);
  } catch {
    return null;
  }
  if (!object(e) || e.protocol !== 'darcbench.events/1' || e.run_id !== runId || !count(e.seq)
    || (message.type !== 'message' && message.type !== e.type)
    || (message.lastEventId && message.lastEventId !== String(e.seq))) return null;
  return displayable(e) ? e : null;
}

// EventSource advances its cursor independently of JSON decoding. A bad
// terminal frame or repeated empty responses can leave it past the last
// usable event. Allow an ordinary interrupted connection to resume first.
export function liveReader(runId) {
  let highest = -1;
  let opensWithoutProgress = 0;
  let unreadableTail = false;
  return {
    opened() { opensWithoutProgress += 1; },
    read(message) {
      const frame = readLiveFrame(message, runId);
      unreadableTail = frame === null;
      if (frame && frame.seq > highest) {
        highest = frame.seq;
        opensWithoutProgress = 0;
      }
      return frame;
    },
    needsFreshReplay() { return unreadableTail || opensWithoutProgress >= 2; },
  };
}
