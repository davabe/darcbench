import { api } from './api';
import { readProjection } from './projection';
import type { Timeline } from './timeline';

interface PeakGroup {
  first_tick: number;
  last_tick: number;
  first_ms: number;
  last_ms: number;
  max_gap_ms: number;
  peak_tick: number;
  peak_ms: number;
  peak_pct: number;
  peak_cycle: number | null;
}

export interface Peaks {
  schema: 'darcbench.peaks/1';
  run_id: string;
  bundle_digest: string;
  duration_ms: number;
  ticks: number;
  external_cpu: {
    above_pct: number;
    available_ticks: number;
    above_ticks: number;
    total_groups: number;
    groups: PeakGroup[];
    unlisted_maximum?: { group_number: number; group: PeakGroup };
  };
}

// The extra group keeps its real position. The gap between the prefix
// and that group can contain thousands of other groups.
export function highestIndex(data: Peaks['external_cpu']) {
  if (data.unlisted_maximum) return data.unlisted_maximum.group_number - 1;
  return data.groups.reduce((best, g, i, all) => g.peak_pct > all[best]!.peak_pct ? i : best, 0);
}

const count = (n: number) => Number.isSafeInteger(n) && n >= 0;

export function windowAt(t: Timeline, ms: number) {
  // A reading exactly at the end belongs to the final window.
  return Math.min(t.windows.length - 1, Math.floor(ms / t.window_ms));
}

// The agent verifies the log. Check that all detail shown to the operator
// agrees with the digest, selected threshold and already open timeline.
export function matches(data: Peaks, runId: string, digest: string, t: Timeline, above: number) {
  if (data?.schema !== 'darcbench.peaks/1' || data.run_id !== runId || data.bundle_digest !== digest
    || data.ticks !== t.ticks || data.duration_ms !== t.duration_ms
    || !Number.isFinite(above) || above < 0 || above > 100 || data.external_cpu?.above_pct !== above) return false;
  const { available_ticks, above_ticks, total_groups, groups, unlisted_maximum: extra } = data.external_cpu;
  if (!count(available_ticks) || !count(above_ticks) || !count(total_groups)
    || above_ticks > available_ticks || total_groups > Math.min(above_ticks, t.ticks - above_ticks + 1)
    || !Array.isArray(groups) || groups.length !== Math.min(total_groups, 256)) return false;

  if (extra !== undefined && (!extra || !extra.group || !count(extra.group_number)
    || extra.group_number <= groups.length || extra.group_number > total_groups)) return false;

  let offset = 0;
  let available = 0;
  let lower = 0;
  let upper = 0;
  let maximum = above;
  let peakWindow = -1;
  const windows = t.windows.map((w, i) => {
    const start = offset;
    offset += w.ticks;
    const range = w.cpu_external_busy_pct;
    available += range?.n ?? 0;
    if (range && range.max > maximum) {
      maximum = range.max;
      peakWindow = i;
    }
    const minHits = range && range.max > above ? (range.min > above ? range.n : 1) : 0;
    const maxHits = range && range.max > above ? (range.min > above ? range.n : range.n - 1) : 0;
    lower += minHits;
    upper += maxHits;
    return { w, start, end: offset - 1, range, minHits, maxHits, hits: 0, peak: 0 };
  });
  if (available_ticks !== available || above_ticks < lower || above_ticks > upper) return false;
  function locate(tick: number, ms: number) {
    if (!count(tick) || !count(ms)) return null;
    const { w, start, end, range } = windows[windowAt(t, ms)]!;
    if (!range || range.max <= above || tick < start || tick > end
      || w.first_ms === null || w.last_ms === null || ms < w.first_ms || ms > w.last_ms
      || (tick === start && ms !== w.first_ms) || (tick === end && ms !== w.last_ms)) return null;
    return { w, range };
  }

  let last = -2;
  let time = 0;
  let shown = 0;
  const gap = t.longest_gap ? t.longest_gap.end_ms - t.longest_gap.start_ms : 0;
  for (const g of extra ? [...groups, extra.group] : groups) {
    if (!g || !locate(g.first_tick, g.first_ms) || !locate(g.last_tick, g.last_ms)
      || g.first_tick <= last + 1 || g.first_tick > g.peak_tick || g.peak_tick > g.last_tick
      || g.first_ms < time || g.first_ms > g.peak_ms || g.peak_ms > g.last_ms) return false;
    const peak = locate(g.peak_tick, g.peak_ms);
    if (!peak || !Number.isFinite(g.peak_pct) || g.peak_pct <= above
      || g.peak_pct < peak.range.min || g.peak_pct > peak.range.max) return false;
    const { w } = peak;
    if (g.peak_cycle === null ? w.cycle_ticks === w.ticks
      : !count(g.peak_cycle) || w.first_cycle === null || w.last_cycle === null
        || g.peak_cycle < w.first_cycle || g.peak_cycle > w.last_cycle) return false;
    // A bound for both sides of the peak also covers equal timestamps
    // and single observations. There are no interpolated samples.
    if (!count(g.max_gap_ms) || g.max_gap_ms > gap || g.max_gap_ms > g.last_ms - g.first_ms
      || g.peak_ms - g.first_ms > (g.peak_tick - g.first_tick) * g.max_gap_ms
      || g.last_ms - g.peak_ms > (g.last_tick - g.peak_tick) * g.max_gap_ms) return false;
    // Adjacent readings can span multiple windows. A group cannot bridge
    // a window with unavailable ticks, even if both ends look plausible.
    for (let i = windowAt(t, g.first_ms); i <= windowAt(t, g.last_ms); i++) {
      const win = windows[i]!;
      win.hits += Math.max(0, Math.min(win.end, g.last_tick) - Math.max(win.start, g.first_tick) + 1);
      win.peak = Math.max(win.peak, g.peak_pct);
    }
    shown += g.last_tick - g.first_tick + 1;
    last = g.last_tick;
    time = g.last_ms;
  }
  if (!groups.length) return above_ticks === 0 && peakWindow < 0;
  const prefixEnd = groups[groups.length - 1]!.last_tick;
  const omitted = total_groups - groups.length;
  const first = extra?.group ?? groups[highestIndex(data.external_cpu)]!;
  if (first.peak_pct !== maximum || windowAt(t, first.peak_ms) !== peakWindow) return false;

  // An unlisted maximum must beat even the earliest tied reading in
  // the visible prefix. Each skipped group needs a hit and a separator.
  const before = extra ? extra.group_number - groups.length - 1 : omitted;
  const after = extra ? total_groups - extra.group_number : 0;
  if (extra && groups.some(g => g.peak_pct >= first.peak_pct)) return false;
  const between = (extra ? first.first_tick - 1 : t.ticks) - prefixEnd - 1;
  const tail = t.ticks - last - 1;
  if (between < 2 * before || tail < 2 * after) return false;
  const room = (before ? between - before : 0) + (after ? tail - after : 0);
  if (above_ticks - shown < before + after || above_ticks - shown > room) return false;

  for (const win of windows) {
    if (win.hits > win.maxHits) return false;
    const covered = before + after === 0 || win.end <= prefixEnd + 1
      || (extra && ((!before && win.end <= first.last_tick + 1) || (!after && win.start >= first.first_tick - 1)));
    if (covered && (win.hits < win.minHits || (win.minHits > 0 && win.peak < win.range!.max))) return false;
  }
  return true;
}

export function readPeaks(runId: string, digest: string, t: Timeline, above: number, signal: AbortSignal) {
  return readProjection<Peaks>(api.peaksUrl(runId, digest, above), signal,
    data => matches(data, runId, digest, t, above));
}
