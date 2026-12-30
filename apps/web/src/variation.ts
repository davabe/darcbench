import type { CycleResult } from './measurements';

export interface Peak {
  key: string;
  cycle: number;
  cv: number;
  degraded: boolean;
  summary_only: boolean;
}

const categories = ['compute', 'memory', 'storage', 'network', 'web', 'database', 'deployment'];

export interface CategoryVariation {
  category: string;
  included_in_stability: boolean;
  keys: string[];
  present: number;
  with_cv: number;
  median_cv: number | null;
  peak: Peak | null;
}

export interface Variation {
  scored_cycle: number;
  median_cv: number | null;
  categories: CategoryVariation[];
}

function median(values: number[]) {
  if (!values.length) return null;
  values.sort((a, b) => a - b);
  const i = Math.floor(values.length / 2);
  return values.length % 2 ? values[i]! : (values[i - 1]! + values[i]!) / 2;
}

interface Group {
  row: CategoryVariation;
  present: number;
  cvs: number[];
  peak: Omit<Peak, 'summary_only'> | null;
}

// The agent supplies the source model's anchor mapping. Check its coverage,
// medians and peak locations against the already decoded measurement rows.
export function validVariation(data: Variation, results: CycleResult[], model: string) {
  if (!data || !Array.isArray(data.categories) || !data.categories.length
    || data.categories.length > categories.length) return false;
  const groups = new Map<string, Group>();
  const byKey = new Map<string, Group>();
  for (const row of data.categories) {
    if (!row || !categories.includes(row.category) || groups.has(row.category)
      || row.included_in_stability !== !(model === 'dbs/0.3.0-dev' && row.category === 'network')
      || !Array.isArray(row.keys) || !row.keys.length) return false;
    const group: Group = { row, present: 0, cvs: [], peak: null };
    groups.set(row.category, group);
    for (const key of row.keys) {
      if (typeof key !== 'string' || !/^[a-z0-9._-]+\/[a-z0-9._-]+$/.test(key) || byKey.has(key)) return false;
      byKey.set(key, group);
    }
  }

  const cycles = new Map<number, Set<string>>();
  const modules = new Set<string>();
  const seen = new Set<string>();
  const cvs: number[] = [];
  for (const result of results) {
    const id = result.module.id;
    const cycle = result.cycle;
    if (cycle === undefined) return false;
    const present = cycles.get(cycle) ?? new Set<string>();
    if (present.has(id)) return false;
    present.add(id);
    cycles.set(cycle, present);
    modules.add(id);
    for (const metric of result.metrics) {
      const key = id + '/' + metric.key;
      const group = byKey.get(key);
      if (!group) continue;
      seen.add(key);
      if (cycle === data.scored_cycle) group.present++;
      const cv = metric.summary.cv;
      if (cv === null) continue;
      if (!Number.isFinite(cv * 100) || cv < 0) return false;
      if (cycle === data.scored_cycle) {
        group.cvs.push(cv);
        if (group.row.included_in_stability) cvs.push(cv);
      }
      const peak = group.peak;
      if (!peak || cv > peak.cv || (cv === peak.cv
        && (cycle < peak.cycle || (cycle === peak.cycle && key < peak.key)))) {
        group.peak = { key, cycle, cv, degraded: result.status === 'degraded' };
      }
    }
  }
  let selected = 0;
  for (const [cycle, present] of cycles) {
    if (present.size === modules.size) selected = Math.max(selected, cycle);
  }
  if (selected !== data.scored_cycle || seen.size !== byKey.size || data.median_cv !== median(cvs)) return false;
  for (const { row, present, cvs, peak } of groups.values()) {
    if (row.present !== present || row.with_cv !== cvs.length || row.median_cv !== median(cvs)) return false;
    const p = row.peak;
    if (peak === null) {
      if (p !== null) return false;
    } else if (!p || p.cv !== peak.cv || p.key !== peak.key || p.cycle !== peak.cycle
      || p.degraded !== peak.degraded || typeof p.summary_only !== 'boolean') return false;
  }
  return true;
}
