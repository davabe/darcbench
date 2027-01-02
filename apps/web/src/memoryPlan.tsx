import type { CycleResult } from './measurements';

interface CacheReview {
  last_level_domains: number;
  largest_llc_bytes: number;
  concurrent_llc_bytes: number;
  largest_l2_bytes: number;
  shared_l2_bytes_per_worker: number;
  single_small: boolean;
  multi_small: boolean;
  cache_may_spill: boolean;
}

export interface MemoryPlan {
  threads: number;
  single_bytes: number;
  multi_bytes_per_thread: number;
  multi_bytes_aggregate: number;
  cache_bytes: number;
  domain_check_supported: true;
  cache_review: CacheReview | null;
}

const positive = (n: number) => Number.isSafeInteger(n) && n > 0;
const buffer = (n: number) => positive(n) && n <= 512 * 1024 ** 2 && n % 4096 === 0;

export function validMemoryPlan(p: MemoryPlan, results: CycleResult[]) {
  if (!p || p.domain_check_supported !== true || !positive(p.threads)
    || ![p.single_bytes, p.multi_bytes_per_thread, p.cache_bytes].every(buffer)
    || p.cache_bytes > Math.min(p.single_bytes, p.multi_bytes_per_thread)
    || (p.threads === 1 && p.single_bytes !== p.multi_bytes_per_thread)
    || !positive(p.multi_bytes_aggregate)
    || p.multi_bytes_aggregate !== p.multi_bytes_per_thread * p.threads) return false;
  const r = p.cache_review;
  const cycles = new Set<number>();
  let version;
  for (const { module, cycle, status, settings } of results) {
    if (module.id !== 'memory.bandwidth') continue;
    version ??= module.version;
    if ((version !== '4.0.0' && version !== '3.1.2') || module.version !== version
      || settings !== 'initial' || cycle === undefined || cycles.has(cycle)) return false;
    if ((!r || r.single_small || r.multi_small || r.cache_may_spill) && status !== 'degraded') return false;
    cycles.add(cycle);
  }
  if (!cycles.size || r === undefined) return false;
  if (r === null) return true;
  const slots = Math.min(r.last_level_domains, p.threads);
  const share = r.shared_l2_bytes_per_worker;
  return [r.last_level_domains, r.largest_llc_bytes, r.concurrent_llc_bytes, r.largest_l2_bytes].every(positive)
    && r.last_level_domains <= 4096 && p.threads <= 4096
    && Number.isSafeInteger(share) && share >= 0 && share <= r.largest_l2_bytes
    && r.concurrent_llc_bytes >= r.largest_llc_bytes + slots - 1
    && r.concurrent_llc_bytes <= r.largest_llc_bytes * slots
    && r.single_small === (p.single_bytes / 2 < Math.max(r.largest_llc_bytes, r.largest_l2_bytes))
    && r.multi_small === (p.multi_bytes_aggregate / 2 < r.concurrent_llc_bytes
      || p.multi_bytes_per_thread / 2 < r.largest_l2_bytes)
    && r.cache_may_spill === (p.cache_bytes > share);
}

function bytes(n: number) {
  if (n && n % 1048576 === 0) return `${n / 1048576} MiB`;
  if (n && n % 1024 === 0) return `${n / 1024} KiB`;
  return `${n} B`;
}

export function MemoryPlanPanel({ plan: p }: { plan: MemoryPlan }) {
  const r = p.cache_review;
  return (
    <section className="panel" aria-labelledby="memory-plan">
      <h2 id="memory-plan">Memory working sets</h2>
      <dl className="kv">
        <div><dt>Cache probe per worker</dt><dd>{bytes(p.cache_bytes)}</dd></div>
        <div><dt>Modeled L2 per worker</dt><dd>{r ? bytes(r.shared_l2_bytes_per_worker) : 'Unknown'}</dd></div>
        <div><dt>Single stream</dt><dd>{bytes(p.single_bytes)}</dd></div>
        <div><dt>Multi stream</dt><dd>{p.threads} × {bytes(p.multi_bytes_per_thread)} = {bytes(p.multi_bytes_aggregate)}</dd></div>
      </dl>
      {r ? (
        <>
          <p>
            {r.cache_may_spill ? <strong>The probe exceeds the modeled L2 share.</strong>
              : p.cache_bytes === r.shared_l2_bytes_per_worker
                ? 'The probe equals the modeled L2 share. This leaves no room for other data in that model.'
                : 'The probe is smaller than the modeled L2 share.'}
            {' '}Actual worker placement and cache residency are unknown.
          </p>
          <p className="muted">
            {r.last_level_domains} last-level cache {r.last_level_domains === 1 ? 'domain' : 'domains'}.
            {' '}Up to {bytes(r.concurrent_llc_bytes)} across eligible domains with this many workers.
            {r.single_small && <strong> Single stream below size threshold.</strong>}
            {r.multi_small && <strong> Multi stream below size threshold.</strong>}
          </p>
        </>
      ) : <p>Cache coverage was incomplete. The L2 share could not be checked.</p>}
      <p className="muted">
        Sizes apply to one stream in all measured memory cycles. Copy uses two streams and triad uses three.
        These sizes cannot establish how much data reached DRAM.
      </p>
    </section>
  );
}
