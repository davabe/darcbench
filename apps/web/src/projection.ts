export type Projection<T> =
  | { state: 'ready'; data: T }
  | { state: 'busy' | 'changed' | 'failed' };

// One policy for reads tied to the digest of an open recording. Never
// follow redirects, cache private measurements, or display server text.
export async function readProjection<T>(
  url: string, signal: AbortSignal, matches: (data: T) => boolean,
): Promise<Projection<T>> {
  try {
    const response = await fetch(url, {
      credentials: 'same-origin', mode: 'same-origin', cache: 'no-store', redirect: 'error', signal,
    });
    if (response.status === 409) {
      const code = (await response.json()).code;
      if (code === 'state_busy') return { state: 'busy' };
      if (code === 'recording_changed') return { state: 'changed' };
    }
    if (response.ok) {
      const data: T = await response.json();
      if (matches(data)) return { state: 'ready', data };
    }
  } catch { /* No private error text in the UI. */ }
  return { state: 'failed' };
}
