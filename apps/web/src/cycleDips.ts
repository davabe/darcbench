import type { CycleResult, Measurement } from './measurements';

export interface DipSeries {
  key: string;
  opening_median: number;
  checked: number;
  below: number;
  any_rep_below: number;
  all_reps_below: number;
  longest: { first: number; last: number } | null;
  worst_cycle: number;
  worst_ratio: number;
  includes_degraded: boolean;
}

export interface CycleDips {
  opening_cycles: number;
  later_cycles: number;
  threshold: number;
  rows: DipSeries[];
}

// A saved review has cycle medians but omits comparison facts and raw
// repetitions. The agent determines eligibility. Recompute the complete
// cycle set and the reported observations from the figures we do have.
export function validCycleDips(d: CycleDips, results: CycleResult[]) {
  if (!d || d.threshold !== 0.95 || !Array.isArray(d.rows) || !d.rows.length || d.rows.length > 128) {
    return false;
  }
  const byKey = new Map<string, Map<number, Measurement>>();
  for (const row of d.rows) {
    if (!row || typeof row.key !== 'string' || byKey.has(row.key)
      || !/^(cpu\.mixed|memory\.bandwidth|storage\.mixed)\/[a-z0-9_.-]{1,96}$/.test(row.key)) return false;
    byKey.set(row.key, new Map());
  }
  const modules = new Map<string, string>();
  const changed = new Set<string>();
  const cycles = new Map<number, Set<string>>();
  const degraded = new Set<string>();
  for (const result of results) {
    const id = result.module.id;
    const cycle = result.cycle;
    if (cycle === undefined || !Number.isSafeInteger(cycle) || cycle < 0 || cycle > 0xffff_ffff) return false;
    const present = cycles.get(cycle) ?? new Set<string>();
    if (present.has(id)) return false;
    present.add(id);
    cycles.set(cycle, present);
    if ((modules.has(id) && modules.get(id) !== result.module.version)
      || result.settings !== 'initial') changed.add(id);
    modules.set(id, result.module.version);
    if (result.status === 'degraded') degraded.add(id + '/' + cycle);
    for (const m of result.metrics) {
      const points = byKey.get(id + '/' + m.key);
      if (!points) continue;
      if (points.has(cycle) || m.summary.n < 1 || !(m.value > 0) || !Number.isFinite(m.value)) return false;
      points.set(cycle, m);
    }
  }

  const complete = Array.from(cycles).filter(([, present]) => present.size === modules.size)
    .map(([cycle]) => cycle).sort((a, b) => a - b);
  const width = Math.floor(complete.length / 3);
  if (width < 3 || width !== d.opening_cycles || d.later_cycles !== complete.length - width) return false;
  let previous: DipSeries | undefined;
  for (const row of d.rows) {
    const id = row.key.split('/')[0]!;
    const points = byKey.get(row.key)!;
    const initial = points.get(complete[0]!);
    if (!initial || changed.has(id)) return false;
    for (const value of points.values()) {
      if (value.unit !== initial.unit || value.direction !== initial.direction) return false;
    }
    const opening: number[] = [];
    for (let i = 0; i < width; i++) {
      const value = points.get(complete[i]!);
      if (!value) return false;
      opening.push(value.value);
    }
    opening.sort((a, b) => a - b);
    const mid = Math.floor(width / 2);
    const base = width % 2 ? opening[mid]! : opening[mid - 1]! + (opening[mid]! - opening[mid - 1]!) / 2;
    if (row.opening_median !== base) return false;
    let seen = 0;
    let below = 0;
    let singleLows = 0;
    let singleOthers = 0;
    let low = Infinity;
    let at = -1;
    let streak = 0;
    let last = -2;
    let best = 0;
    let end = -1;
    let caution = false;
    for (const [i, cycle] of complete.entries()) {
      const point = points.get(cycle);
      if (!point) continue;
      caution ||= degraded.has(id + '/' + cycle);
      if (i < width) continue;
      const ratio = point.direction === 'higher_is_better' ? point.value / base : base / point.value;
      if (!Number.isFinite(ratio) || ratio <= 0) return false;
      seen++;
      if (ratio < low) { low = ratio; at = cycle; }
      if (ratio < d.threshold) {
        below++;
        if (point.summary.n === 1) singleLows++;
        streak = cycle === last + 1 ? streak + 1 : 1;
        last = cycle;
        if (streak > best) { best = streak; end = cycle; }
      } else if (point.summary.n === 1) singleOthers++;
    }
    // Individual samples are available only on demand. Bound both
    // counts by the medians and by cycles with only one measurement.
    if (!Number.isSafeInteger(row.any_rep_below) || !Number.isSafeInteger(row.all_reps_below)
      || row.all_reps_below < singleLows || row.all_reps_below > below
      || row.any_rep_below < below || row.any_rep_below > seen - singleOthers) return false;
    if (!seen || seen !== row.checked || below !== row.below || low !== row.worst_ratio
      || at !== row.worst_cycle || caution !== row.includes_degraded) return false;
    if (best ? row.longest?.first !== end - best + 1 || row.longest?.last !== end : row.longest !== null) {
      return false;
    }
    if (previous && (previous.below < below || (previous.below === below
      && (previous.worst_ratio > low || (previous.worst_ratio === low && previous.key > row.key))))) return false;
    previous = row;
  }
  return true;
}
