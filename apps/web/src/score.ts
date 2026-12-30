import { api } from './api';
import type { Measurement } from './measurements';
import type { SavedReview } from './review';
import { readProjection } from './projection';

interface SeriesFlag {
  key: string;
  cv: number | null;
  degraded: boolean;
  summary_only: boolean;
}

export interface ScoreMetric extends SeriesFlag {
  value: number;
  reference: number;
  unit: string | null;
  direction: Measurement['direction'];
  ratio: number;
  weight: number;
  category_share: number;
  mean_weight: number;
}

export interface ScoreGroup {
  category: string;
  score: number;
  nominal_weight: number;
  mean_weight: number;
  metrics: ScoreMetric[];
}

export const applications = {
  wordpress_hosting: 'WordPress Hosting',
  php_commerce: 'PHP Commerce',
  node_nextjs: 'Node / Next.js',
  database_server: 'Database Server',
  static_media_server: 'Static / Media Server',
  build_server: 'Build Server',
  general_purpose_vps: 'General Purpose VPS',
};

interface Application {
  key: keyof typeof applications;
  direct_modules: boolean;
  score: number | null;
  inputs: {
    source: string;
    availability: 'ready' | 'missing' | 'degraded' | 'failed' | 'cancelled' | 'skipped' | 'incomplete';
    ratio: number | null;
    weight: number;
    mean_weight: number | null;
  }[];
}

export interface Breakdown {
  scoring_model: string;
  reference_profile: string;
  reference_anchor: number;
  uncalibrated: boolean;
  scored_cycle: number;
  total_is_standard: boolean;
  missing_required_categories: string[];
  unreferenced: number;
  categories: ScoreGroup[];
  before_stability: number | null;
  stability: {
    cv_count: number;
    stability_only: (SeriesFlag & { category: string; cv: number })[];
    median_cv: number | null;
    cv_ceiling: number;
    penalty_span: number;
    index: number;
    multiplier: number;
  };
  uncapped_total: number | null;
  cap: { category: string; score: number; factor: number; limit: number; applied: boolean } | null;
  total: number | null;
  applications: Application[];
}

type Response = Pick<SavedReview, 'run_id' | 'events' | 'bundle_digest' | 'local_verdict' |
  'state' | 'profile' | 'telemetry_recomputed' | 'evidence'> & {
    schema: string;
    breakdown: Breakdown;
  };

const positive = (x: number | null): x is number => x !== null && Number.isFinite(x) && x > 0;
function near(actual: number | null, expected: number) {
  return actual !== null && Number.isFinite(actual) && Number.isFinite(expected)
    && Math.abs(actual - expected) <= 1e-10 * Math.abs(expected);
}

const required = ['compute', 'memory', 'storage', 'network', 'web'];
const groups = [...required, 'database', 'deployment'];
const modules = ['cpu.mixed', 'memory.bandwidth', 'storage.mixed', 'web.static', 'database.oltp',
  'database.cache', 'deployment.container', 'wordpress.site'];

function validApplications(d: Breakdown, direct: boolean) {
  const keys = new Set(Object.keys(applications));
  if (direct) {
    keys.delete('php_commerce');
    keys.delete('node_nextjs');
  }
  if (!Array.isArray(d.applications) || d.applications.length !== keys.size) return false;
  for (const app of d.applications) {
    if (!keys.delete(app.key) || app.direct_modules !== direct
      || !Array.isArray(app.inputs) || !app.inputs.length) return false;
    const sources = new Set(direct ? modules : groups);
    let available = 0;
    let log = 0;
    for (const item of app.inputs) {
      if (!sources.delete(item.source) || !positive(item.weight)) return false;
      if (item.availability === 'ready') {
        if (!positive(item.ratio)) return false;
        available += item.weight;
        log += Math.log(item.ratio) * item.weight;
      } else if (item.ratio !== null || !['missing', 'degraded', 'failed', 'cancelled', 'skipped', 'incomplete']
        .includes(item.availability)) return false;
    }
    const included = direct ? app.inputs.every(s => s.ratio !== null) : available >= 0.6;
    if (included ? !near(app.score, d.reference_anchor * Math.exp(log / available)) : app.score !== null) return false;
    for (const input of app.inputs) {
      if (included && input.ratio !== null ? !near(input.mean_weight, input.weight / available)
        : input.mean_weight !== null) return false;
    }
  }
  return true;
}

// The mapping and all weights come from the checked agent. Bind this
// independent request to the cycle, observations and variation already
// displayed, including a CV that counted without a usable ratio.
function validGroups(d: Breakdown, data: SavedReview) {
  const v = data.variation;
  const s = d.stability;
  if (!Number.isSafeInteger(d.scored_cycle) || d.scored_cycle !== (v?.scored_cycle ?? 0)
    || s.median_cv !== (v?.median_cv ?? null) || !Array.isArray(s.stability_only)
    || !Array.isArray(d.categories) || d.categories.length > groups.length) return false;
  const byKey = new Map(v?.categories.flatMap(g => g.keys.map(k => [k, g] as const)));
  const measured = new Map<string, { metric: Measurement; degraded: boolean }>();
  for (const r of data.results) {
    if (r.cycle !== d.scored_cycle) continue;
    for (const metric of r.metrics) {
      const key = r.module.id + '/' + metric.key;
      if (measured.has(key)) return false;
      measured.set(key, { metric, degraded: r.status === 'degraded' });
    }
  }
  const seen = new Set<string>();
  function match(x: SeriesFlag, category: string) {
    const source = measured.get(x.key);
    if (!source || byKey.get(x.key)?.category !== category || seen.has(x.key)
      || x.cv !== source.metric.summary.cv || x.degraded !== source.degraded
      || typeof x.summary_only !== 'boolean') return;
    seen.add(x.key);
    return source.metric;
  }

  let logTotal = 0;
  let weakest: ScoreGroup | undefined;
  const participating = d.categories.reduce((a, g) => a + g.nominal_weight, 0);
  const present = new Set<string>();
  for (const g of d.categories) {
    if (!groups.includes(g.category) || present.has(g.category) || !Array.isArray(g.metrics)
      || !g.metrics.length || !positive(g.score) || !(positive(g.nominal_weight) || g.nominal_weight === 0)
      || !near(g.mean_weight, participating ? g.nominal_weight / participating : 0)) return false;
    present.add(g.category);
    const weights = g.metrics.reduce((a, m) => a + m.weight, 0);
    let log = 0;
    for (const x of g.metrics) {
      const m = match(x, g.category);
      if (!m || m.direction !== x.direction || x.value !== m.value || !positive(x.value)
        || (x.unit !== null && x.unit !== m.unit) || !positive(x.reference) || !positive(x.ratio)
        || !near(x.ratio, x.direction === 'higher_is_better' ? x.value / x.reference : x.reference / x.value)
        || !positive(x.weight) || !near(x.category_share, x.weight / weights)
        || !near(x.mean_weight, x.category_share * g.mean_weight)
        || byKey.get(x.key)?.included_in_stability !== (g.nominal_weight > 0)) return false;
      log += x.category_share * Math.log(x.ratio);
    }
    if (!near(g.score, d.reference_anchor * Math.exp(log))) return false;
    if (g.nominal_weight) {
      logTotal += g.mean_weight * Math.log(g.score / d.reference_anchor);
      if (!weakest || weakest.score > g.score) weakest = g;
    }
  }
  if (d.unreferenced !== measured.size - seen.size) return false;
  for (const x of s.stability_only) {
    if (!match(x, x.category) || x.cv === null || !byKey.get(x.key)?.included_in_stability) return false;
  }
  const expected = required.filter(key => !present.has(key));
  if (!Array.isArray(d.missing_required_categories) || expected.length !== d.missing_required_categories.length
    || expected.some((name, i) => name !== d.missing_required_categories[i])
    || (d.total_is_standard && (expected.length || !weakest))) return false;
  let observations = 0;
  for (const [key, { metric }] of measured) {
    const membership = byKey.get(key);
    if (!membership) continue;
    const eligible = membership.included_in_stability && metric.summary.cv !== null;
    if (eligible) observations++;
    if ((eligible || metric.value > 0) && !seen.has(key)) return false;
  }
  const index = s.median_cv === null ? 0.5 : Math.max(0, 1 - s.median_cv / s.cv_ceiling);
  if (s.cv_count !== observations || s.cv_ceiling !== 0.2 || s.penalty_span !== 0.1
    || !near(s.index, index) || !near(s.multiplier, 1 - s.penalty_span * (1 - index))) return false;
  if (!weakest) {
    return d.cap === null && d.total === null && d.before_stability === null && d.uncapped_total === null;
  }
  const cap = d.cap;
  return !!cap && cap.category === weakest.category && cap.score === weakest.score && cap.factor === 4
    && near(cap.limit, cap.score * cap.factor) && positive(d.before_stability) && positive(d.uncapped_total)
    && near(d.before_stability, d.reference_anchor * Math.exp(logTotal))
    && near(d.uncapped_total, d.before_stability * s.multiplier)
    && d.total === Math.min(d.uncapped_total, cap.limit) && cap.applied === (d.total < d.uncapped_total - 1e-9);
}

export function canShowScore(data: SavedReview) {
  return data.state === 'completed' && data.recorded_verdict !== 'invalid'
    && data.local_verdict !== 'invalid' && data.score_reproduced;
}

function matches(doc: Response, data: SavedReview) {
  const d = doc.breakdown;
  const direct = data.scoring_model === 'dbs/0.3.0-dev';
  return doc.schema === 'darcbench.score-breakdown/1' && doc.run_id === data.run_id
    && doc.events === data.events && doc.bundle_digest === data.bundle_digest
    && doc.state === 'completed' && canShowScore(data) && doc.profile === data.profile
    && doc.local_verdict === data.local_verdict
    && doc.telemetry_recomputed === data.telemetry_recomputed
    && doc.evidence.sampled_metrics === data.evidence.sampled_metrics
    && doc.evidence.summary_only_metrics === data.evidence.summary_only_metrics
    && d.scoring_model === data.scoring_model && d.uncalibrated === true
    && (direct || ['dbs/0.2.0-dev', 'dbs/0.1.0-dev'].includes(d.scoring_model))
    && d.reference_profile === 'DARC-REF-1' && d.reference_anchor === 1000
    && typeof d.total_is_standard === 'boolean' && validGroups(d, data) && validApplications(d, direct);
}

export function readScore(data: SavedReview, signal: AbortSignal) {
  const url = api.scoreUrl(data.run_id, data.bundle_digest);
  return readProjection<Response>(url, signal, doc => matches(doc, data));
}
