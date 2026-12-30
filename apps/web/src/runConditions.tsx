const messages = {
  external_load: 'The external load ceiling was unavailable for this CPU scope. Other work can affect the measured rates.',
  container_load: 'The load ceiling was suspended during container workloads.',
  interpreter_cpu: 'Interpreter CPU accounting was incomplete. Some intervals lack a residual CPU estimate.',
  md_raid: 'Linux software RAID monitoring was unavailable.',
  other: 'The HTML report records another guard limitation.',
} as const;

export interface RunConditions {
  workload_profile: string | null;
  cycle_target_minutes: number | null;
  duration_ms: number;
  guard_messages: number;
  guard_limits: (keyof typeof messages)[];
  stop_notice: 'write_allowance' | 'other' | null;
}

export function validConditions(c: RunConditions, profile: string, state: string, duration: number) {
  if (!c || c.duration_ms !== duration || !Number.isSafeInteger(c.guard_messages)
    || c.guard_messages < 0 || !Array.isArray(c.guard_limits)
    || c.guard_limits.length > Object.keys(messages).length || c.guard_limits.length > c.guard_messages
    || (c.guard_limits.length === 0) !== (c.guard_messages === 0)
    || new Set(c.guard_limits).size !== c.guard_limits.length
    || c.guard_limits.some(k => typeof k !== 'string' || !Object.hasOwn(messages, k))) return false;
  const { workload_profile: workload, cycle_target_minutes: minutes, stop_notice: stop } = c;
  if (workload !== null && (!['quick', 'standard', 'deep', 'endurance', 'read_only', 'web_only', 'custom'].includes(workload)
    || (profile !== 'custom' && profile !== workload))) return false;
  if (workload === 'endurance') {
    if (minutes === null || !Number.isSafeInteger(minutes) || minutes < 2 || minutes > 1440
      || (profile !== 'custom' && minutes !== 60)) return false;
  } else if (minutes !== null) return false;
  return stop === null || stop === 'other' || (stop === 'write_allowance' && state === 'completed');
}

export function RunNotices({ conditions: c }: { conditions: RunConditions }) {
  const delta = c.cycle_target_minutes === null ? null : c.duration_ms - c.cycle_target_minutes * 60_000;
  return (
    <>
      {delta !== null && (
        <p className="muted">
          {delta === 0
            ? 'Elapsed time matched the target to the millisecond.'
            : `Elapsed time was ${(Math.abs(delta) / 1000).toLocaleString(undefined, { maximumFractionDigits: 3 })} s ${delta > 0 ? 'above' : 'below'} target.`}{' '}
          The target guides whether to start another whole cycle. Elapsed time includes setup and shutdown.
        </p>
      )}
      {c.stop_notice && (
        <p className="banner">
          {c.stop_notice === 'write_allowance'
            ? 'The agent stopped before the next storage cycle to stay within the write budget.'
            : 'The agent recorded an early stop. See the HTML report for the reason.'}
        </p>
      )}
      {c.guard_limits.length > 0 && (
        <div className="banner">
          <strong>Guard limitations</strong>
          <ul>{c.guard_limits.map(k => <li key={k}>{messages[k]}</li>)}</ul>
        </div>
      )}
    </>
  );
}
