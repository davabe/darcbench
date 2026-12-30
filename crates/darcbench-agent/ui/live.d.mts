import type { DarcEvent } from '../../../apps/web/src/types';

type Frame = Pick<MessageEvent<string>, 'type' | 'data' | 'lastEventId'>;

export function unsavedRunIds(reply: unknown): string[];
export function readLiveFrame(frame: Frame, runId: string): DarcEvent | null;
export function liveReader(runId: string): {
  opened(): void;
  read(message: Frame): DarcEvent | null;
  needsFreshReplay(): boolean;
};
