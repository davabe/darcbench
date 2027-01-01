// A bounded projection of every recorded observation. The agent authenticates
// the source. Here we check its shape, coverage and consistency with the tail.
import type { SavedReview } from './review';

export const fields = {
  cpu_busy_pct: ['Host CPU busy', '%'],
  cpu_external_busy_pct: ['Residual CPU', '%'],
  cpu_steal_pct: ['CPU steal', '%'],
  cpu_freq_mhz: ['CPU frequency', 'MHz'],
  cpu_temp_c: ['CPU temperature', '°C'],
  cpu_critical_margin_c: ['Critical margin', '°C'],
  agent_rss_mib: ['Agent RSS', 'MiB'],
} as const;

export type Field = keyof typeof fields;
export const keys = Object.keys(fields) as Field[];

interface ObservedRange {
  n: number;
  min: number;
  max: number;
}

export interface TimeWindow extends Record<Field, ObservedRange | null> {
  ticks: number;
  first_ms: number | null;
  last_ms: number | null;
  first_cycle: number | null;
  last_cycle: number | null;
  cycle_ticks: number;
  partial_margin_ticks: number;
}

export interface CycleRssComparison {
  cycles: number;
  group_cycles: number;
  min_ticks: number;
  max_ticks: number;
  opening_mib: number;
  closing_mib: number;
}

export interface Timeline {
  cycle_rss?: CycleRssComparison;
  ticks: number;
  duration_ms: number;
  window_ms: number;
  longest_gap: { start_ms: number; end_ms: number } | null;
  windows: TimeWindow[];
}

const count = (v: number | null): v is number => v !== null && Number.isSafeInteger(v) && v >= 0;

function validRange(key: Field, range: ObservedRange | null, ticks: number) {
  if (range === null) return true;
  if (!range || !count(range.n) || range.n < 1 || range.n > ticks
    || ![range.min, range.max].every(Number.isFinite) || range.min > range.max
    || (range.n === 1 && range.min !== range.max)) return false;
  if (fields[key][1] === '%') return range.min >= 0 && range.max <= 100;
  if (key === 'agent_rss_mib') return range.min > 0;
  return true;
}

// The timeline alone cannot reconstruct the individual cycles. Check the
// comparison against the available coverage, ranges and recorded attempts.
function validCycleRss(t: Timeline, data: SavedReview) {
  const c = t.cycle_rss;
  if (c === undefined) return true;
  if (!c || data.state !== 'completed' || !count(c.cycles) || c.cycles < 9
    || c.group_cycles !== Math.floor(c.cycles / 3)
    || !count(c.min_ticks) || !count(c.max_ticks) || c.min_ticks < 3 || c.min_ticks > c.max_ticks
    || !data.results.length || data.results.length % c.cycles !== 0) return false;

  const width = data.results.length / c.cycles;
  if (!data.results.every((r, i) => r.status === 'completed' && r.cycle === Math.floor(i / width)
    && r.module.id === data.results[i % width]!.module.id
    && r.module.version === data.results[i % width]!.module.version)) return false;

  const inside = t.windows.filter(w => w.cycle_ticks);
  if (inside[0]?.first_cycle !== 0 || inside.at(-1)?.last_cycle !== c.cycles - 1
    || inside.some(w => (w.agent_rss_mib?.n ?? 0) < w.cycle_ticks)) return false;
  const ticks = inside.reduce((n, w) => n + w.cycle_ticks, 0);
  if (ticks < (c.cycles - 1) * c.min_ticks + c.max_ticks
    || ticks > (c.cycles - 1) * c.max_ticks + c.min_ticks) return false;

  // Each contributing observation is a whole KiB. An even-sized group
  // can have its median halfway between two readings.
  return [c.opening_mib, c.closing_mib].every((value, i) => {
    const windows = inside.filter(w => i === 0 ? w.first_cycle! < c.group_cycles
      : w.last_cycle! >= c.cycles - c.group_cycles);
    return Number.isFinite(value) && Number.isInteger(value * (c.group_cycles % 2 ? 1024 : 2048))
      && value >= Math.min(...windows.map(w => w.agent_rss_mib!.min))
      && value <= Math.max(...windows.map(w => w.agent_rss_mib!.max));
  });
}

export function validTimeline(t: Timeline, data: SavedReview) {
  if (!data.telemetry_recomputed || !t || t.duration_ms !== data.duration_ms
    || !count(t.ticks) || t.ticks < 1 || t.ticks >= data.events
    || !data.telemetry.length || t.ticks < data.telemetry.length
    || t.window_ms !== Math.max(5, Math.ceil(t.duration_ms / 96_000)) * 1000
    || !Array.isArray(t.windows) || t.windows.length > 96
    || t.windows.length !== Math.max(1, Math.ceil(t.duration_ms / t.window_ms))) return false;
  const gap = t.longest_gap;
  if (t.ticks < 2 ? gap !== null
    : !gap || !count(gap.start_ms) || !count(gap.end_ms)
      || gap.start_ms > gap.end_ms || gap.end_ms > t.duration_ms) return false;
  let ticks = 0;
  let lastCycle = 0;
  let lastTime: number | null = null;
  let rss: number | null = null;
  let rssCount = 0;
  let gapMatched = false;
  for (const [i, w] of t.windows.entries()) {
    if (!w || !count(w.ticks) || w.ticks > t.ticks
      || !count(w.cycle_ticks) || w.cycle_ticks > w.ticks
      || !count(w.partial_margin_ticks) || w.partial_margin_ticks > w.ticks
      || !keys.every(key => validRange(key, w[key], w.ticks))) return false;
    if (!w.ticks) {
      if (w.first_ms !== null || w.last_ms !== null) return false;
    } else {
      if (!count(w.first_ms) || !count(w.last_ms) || w.first_ms > w.last_ms
        || (w.ticks === 1 && w.first_ms !== w.last_ms) || w.first_ms < i * t.window_ms
        || w.last_ms > t.duration_ms || (i + 1 < t.windows.length && w.last_ms >= (i + 1) * t.window_ms)
        || (lastTime !== null && gap && w.first_ms - lastTime > gap.end_ms - gap.start_ms)) return false;
      if (gap) {
        const longest = gap.end_ms - gap.start_ms;
        if (w.last_ms - w.first_ms > (w.ticks - 1) * longest) return false;
        if (lastTime === gap.start_ms && w.first_ms === gap.end_ms) gapMatched = true;
        if (w.ticks >= 2 && w.first_ms <= gap.start_ms && w.last_ms >= gap.end_ms) {
          const required = 2 + Number(w.first_ms < gap.start_ms) + Number(w.last_ms > gap.end_ms);
          if (w.ticks >= required) gapMatched = true;
        }
      }
      lastTime = w.last_ms;
    }
    if (!w.cycle_ticks) {
      if (w.first_cycle !== null || w.last_cycle !== null) return false;
    } else {
      if (!count(w.first_cycle) || !count(w.last_cycle) || w.first_cycle < lastCycle
        || w.first_cycle > w.last_cycle || (w.cycle_ticks === 1 && w.first_cycle !== w.last_cycle)) return false;
      lastCycle = w.last_cycle;
    }
    if (w.cpu_busy_pct?.n !== w.cpu_steal_pct?.n || (w.cpu_external_busy_pct
      && (!w.cpu_busy_pct || w.cpu_external_busy_pct.n > w.cpu_busy_pct.n
        || w.cpu_external_busy_pct.max > w.cpu_busy_pct.max))) return false;
    if (w.agent_rss_mib) {
      rss = Math.max(rss ?? 0, w.agent_rss_mib.max * 1_048_576);
      rssCount += w.agent_rss_mib.n;
    }
    ticks += w.ticks;
  }
  return ticks === t.ticks && (gap === null || gapMatched)
    && rss === data.agent_rss_peak && (rssCount < ticks) === data.agent_rss_missing
    && validCycleRss(t, data);
}
