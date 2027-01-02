import type { DarcEvent } from '../types';

/** Enough of `EventSource` to drive the hook: named listeners, open, error, close. */
export class FakeEventSource {
  static CLOSED = 2;
  readyState = 0;
  static instances: FakeEventSource[] = [];
  readonly listeners = new Map<string, ((event: MessageEvent<string>) => void)[]>();
  onopen: (() => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((event: MessageEvent<string>) => void) | null = null;
  closed = false;

  constructor(readonly url: string) {
    FakeEventSource.instances.push(this);
  }

  addEventListener(kind: string, listener: (event: MessageEvent<string>) => void) {
    this.listeners.set(kind, [...(this.listeners.get(kind) ?? []), listener]);
  }

  close() {
    this.closed = true;
  }

  emit(event: DarcEvent) {
    this.emitRaw(event.type, JSON.stringify(event), String(event.seq));
  }

  emitRaw(kind: string, data: string, lastEventId = '') {
    for (const listener of this.listeners.get(kind) ?? []) {
      listener(new MessageEvent(kind, { data, lastEventId }));
    }
  }
}
