import { create } from 'zustand';
import { useStudioStore } from '../../core/store.ts';
import { openPublishSource, type PublishInput } from '../../core/media/publish-source.ts';
import type { LocalWhipStatsSnapshot } from '@/types/observability';

export type WhipResPreset = '1080p30' | '720p60' | '720p30' | '540p30' | '360p30' | '360p15';

export function parseWhipPreset(preset: WhipResPreset): [number, number, number] {
  switch (preset) {
    case '1080p30':
      return [1920, 1080, 30];
    case '720p60':
      return [1280, 720, 60];
    case '720p30':
      return [1280, 720, 30];
    case '540p30':
      return [960, 540, 30];
    case '360p30':
      return [640, 360, 30];
    case '360p15':
      return [640, 360, 15];
  }
}

export interface ActiveBrowserPublishState {
  active: boolean;
  connecting: boolean;
  ownerGeneration: number | null;
  app: string;
  stream: string;
  stateLabel: string;
  sessionId: string | null;
  previewStream: MediaStream | null;
  localStats: LocalWhipStatsSnapshot | null;
  setMaxBitrateFn: ((kbps: number) => Promise<void>) | null;
  setPublish: (next: Partial<ActiveBrowserPublishState>) => void;
  finishCurrent: () => Promise<void>;
  stopCurrent: (readersStopped?: Promise<void>) => Promise<void>;
}

export const useBrowserPublishStore = create<ActiveBrowserPublishState>((set) => ({
  active: false,
  connecting: false,
  ownerGeneration: null,
  app: 'live',
  stream: 'camera_01',
  stateLabel: '待命',
  sessionId: null,
  previewStream: null,
  localStats: null,
  setMaxBitrateFn: null,
  setPublish: (next) => set((s) => ({ ...s, ...next })),
  finishCurrent: () => releasePublish('finish'),
  stopCurrent: readersStopped => releasePublish('cancel', readersStopped),
}));

interface PublishAttempt {
  controller: AbortController;
  handle?: PublishHandle;
}

let activeAttempt: PublishAttempt | null = null;

async function releasePublish(mode: 'finish' | 'cancel', readersStopped?: Promise<void>) {
  const old = activeAttempt;
  activeAttempt = null;
  const handle = old?.handle;
  let drain: Promise<void> | undefined;
  try {
    // Only an explicit user stop may transfer an established publication to
    // its bounded drain. Target changes and in-flight setup cancel immediately.
    if (mode === 'finish' && handle?.drainOnStop) drain = handle.stop();
  } finally {
    old?.controller.abort();
    useBrowserPublishStore.setState({
      active: false,
      connecting: false,
      ownerGeneration: null,
      stateLabel: '待命',
      sessionId: null,
      previewStream: null,
      localStats: null,
      setMaxBitrateFn: null,
    });
  }
  if (drain) return drain;
  if (handle) {
    // Closing WHIP before the WHEP readers settle would race their DELETEs.
    try { if (readersStopped) await readersStopped; }
    finally { await handle.stop(); }
  }
}

useStudioStore.subscribe((view, previous) => {
  if (view.generation !== previous.generation || view.discoveryRevision !== previous.discoveryRevision) {
    void useBrowserPublishStore.getState().stopCurrent().catch(() => {});
  }
});

interface PublishHandle {
  sessionId?: string;
  setMaxBitrateKbps?: (kbps: number) => Promise<void>;
  drainOnStop?: true;
  stop: () => Promise<void>;
}

/** A stop, target change or newer start invalidates both capture and negotiation.
 * Hand over the resource only after both have succeeded in the same attempt. */
export async function publishFromBrowser(
  input: PublishInput & { label: string },
  connect: (stream: MediaStream, status: (label: string) => void, signal: AbortSignal,
    fail: (message: string) => void) => Promise<PublishHandle>,
) {
  const pub = useBrowserPublishStore.getState();
  const generation = useStudioStore.getState().generation;
  const stopping = pub.stopCurrent();
  const attempt: PublishAttempt = { controller: new AbortController() };
  activeAttempt = attempt;
  const { signal } = attempt.controller;
  pub.setPublish({ connecting: true, ownerGeneration: generation,
    app: input.app, stream: input.stream, stateLabel: '申请媒体源' });
  const status = (stateLabel: string) => {
    if (!signal.aborted) pub.setPublish({ stateLabel });
  };
  const fail = (stateLabel: string) => {
    if (signal.aborted) return;
    void pub.stopCurrent().catch(() => {});
    pub.setPublish({ stateLabel });
  };
  try {
    await stopping;
    if (signal.aborted) return false;
    const source = await openPublishSource(input);
    if (signal.aborted) { source.stop(); return false; }
    signal.addEventListener('abort', () => source.stop(), { once: true });
    const handle = await connect(source.stream, status, signal, fail);
    if (signal.aborted) { await handle.stop(); return false; }
    attempt.handle = handle;
    pub.setPublish({
      active: true, connecting: false, sessionId: handle.sessionId ?? null,
      previewStream: source.stream, stateLabel: input.label,
      setMaxBitrateFn: handle.setMaxBitrateKbps ?? null,
    });
    return true;
  } catch (error) {
    if (signal.aborted) return false;
    throw error;
  } finally {
    if (!attempt.handle && activeAttempt === attempt) await pub.stopCurrent();
  }
}
