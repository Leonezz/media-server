import { create } from 'zustand';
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
  app: string;
  stream: string;
  stateLabel: string;
  sessionId: string | null;
  etag: string | null;
  previewStream: MediaStream | null;
  localStats: LocalWhipStatsSnapshot | null;
  setMaxBitrateFn: ((kbps: number) => Promise<void>) | null;
  stopFn: (() => Promise<void>) | null;
  setPublish: (next: Partial<ActiveBrowserPublishState>) => void;
  stopCurrent: () => Promise<void>;
}

export const useBrowserPublishStore = create<ActiveBrowserPublishState>((set, get) => ({
  active: false,
  app: 'live',
  stream: 'camera_01',
  stateLabel: '待命',
  sessionId: null,
  etag: null,
  previewStream: null,
  localStats: null,
  setMaxBitrateFn: null,
  stopFn: null,
  setPublish: (next) => set((s) => ({ ...s, ...next })),
  stopCurrent: async () => {
    const fn = get().stopFn;
    set({
      active: false,
      stateLabel: '待命',
      sessionId: null,
      etag: null,
      previewStream: null,
      localStats: null,
      setMaxBitrateFn: null,
      stopFn: null,
    });
    if (fn) await fn();
  },
}));
