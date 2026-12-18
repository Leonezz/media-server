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
  stopFn: (() => Promise<void>) | null;
  setPublish: (next: Partial<ActiveBrowserPublishState>) => void;
  stopCurrent: (readersStopped?: Promise<void>) => Promise<void>;
}

export const useBrowserPublishStore = create<ActiveBrowserPublishState>((set, get) => ({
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
  stopFn: null,
  setPublish: (next) => set((s) => ({ ...s, ...next })),
  stopCurrent: async (readersStopped) => {
    const fn = get().stopFn;
    const old = activeAttempt;
    activeAttempt = null;
    old?.abort();
    set({
      active: false,
      connecting: false,
      ownerGeneration: null,
      stateLabel: '待命',
      sessionId: null,
      previewStream: null,
      localStats: null,
      setMaxBitrateFn: null,
      stopFn: null,
    });
    if (fn) {
      // Capture is already stopped. Closing the publication first would make
      // the server reap its WHEP subscribers before their DELETE arrives.
      try { if (readersStopped) await readersStopped; }
      finally { await fn(); }
    }
  },
}));

let activeAttempt: AbortController | null = null;

useStudioStore.subscribe((view, previous) => {
  if (view.generation !== previous.generation || view.discoveryRevision !== previous.discoveryRevision) {
    void useBrowserPublishStore.getState().stopCurrent().catch(() => {});
  }
});

interface PublishHandle {
  sessionId?: string;
  setMaxBitrateKbps?: (kbps: number) => Promise<void>;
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
  const controller = activeAttempt = new AbortController();
  const { signal } = controller;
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
  let owned = false;
  try {
    await stopping;
    if (signal.aborted) return false;
    const source = await openPublishSource(input);
    if (signal.aborted) { source.stop(); return false; }
    signal.addEventListener('abort', () => source.stop(), { once: true });
    const handle = await connect(source.stream, status, signal, fail);
    if (signal.aborted) { await handle.stop(); return false; }
    pub.setPublish({
      active: true, connecting: false, sessionId: handle.sessionId ?? null,
      previewStream: source.stream, stateLabel: input.label,
      setMaxBitrateFn: handle.setMaxBitrateKbps ?? null,
      stopFn: handle.stop,
    });
    owned = true;
    return true;
  } catch (error) {
    if (signal.aborted) return false;
    throw error;
  } finally {
    if (!owned && activeAttempt === controller) await pub.stopCurrent();
  }
}
