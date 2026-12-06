import { create } from 'zustand';
import type {
  EventRecord,
  NodeReport,
  OverviewReport,
  ServerProtocolsInfo,
  StreamSnapshot,
} from '@/types/observability';
import type { ServerTarget } from './api-client';
import { ringSeriesStore } from './ring-series';

const STORAGE_KEY = 'yams_studio_targets_v1';

const DEFAULT_TARGET: ServerTarget = {
  id: 'local-default',
  name: 'Local Server',
  httpBaseUrl: 'http://127.0.0.1:8000',
};

function loadSavedTargets(): { targets: ServerTarget[]; activeId: string } {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return { targets: [DEFAULT_TARGET], activeId: DEFAULT_TARGET.id };
    const parsed = JSON.parse(raw) as { targets?: ServerTarget[]; activeId?: string };
    if (Array.isArray(parsed.targets) && parsed.targets.length > 0) {
      const activeId = parsed.targets.some((t) => t.id === parsed.activeId)
        ? parsed.activeId!
        : parsed.targets[0].id;
      return { targets: parsed.targets, activeId };
    }
  } catch {
    // ignore storage errors
  }
  return { targets: [DEFAULT_TARGET], activeId: DEFAULT_TARGET.id };
}

function saveTargets(targets: ServerTarget[], activeId: string) {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ targets, activeId }));
  } catch {
    // ignore
  }
}

export type SseStatus = 'connecting' | 'connected' | 'disconnected';

export interface DrawerContext {
  open: boolean;
  app: string;
  stream: string;
  initialMode: 'whip' | 'moq' | 'play' | 'cli';
}

export interface StudioState {
  // Server targets
  targets: ServerTarget[];
  activeTargetId: string;
  serverInfo: ServerProtocolsInfo | null;
  serverReachable: boolean;
  sseStatus: SseStatus;
  lastError: string | null;

  // Live observability snapshots
  overview: OverviewReport | null;
  streams: NodeReport<StreamSnapshot>[];
  sessions: NodeReport[];
  events: EventRecord[];
  lastEventSeq: number;

  // Active stream page focus (for faster polling & timeline)
  focusedStreamKey: string | null;
  selectedNodeKey: string | null; // e.g., "stream:live/test" or "webrtc_session:uuid"

  // Global UI controls
  commandOpen: boolean;
  drawer: DrawerContext;
  activePlayerRequest: {
    app: string;
    stream: string;
    protocol: 'whep' | 'moq' | 'httpflv';
    backtrackGopCnt: number;
    videoOnly: boolean;
    audioOnly: boolean;
    nonce: number;
  } | null;

  // Actions
  setActiveTarget: (id: string) => void;
  upsertTarget: (target: ServerTarget) => void;
  removeTarget: (id: string) => void;
  setServerInfo: (info: ServerProtocolsInfo | null, reachable: boolean, err?: string | null) => void;
  setSseStatus: (status: SseStatus) => void;
  ingestSnapshotBatch: (payload: {
    overview: OverviewReport;
    streams: NodeReport<StreamSnapshot>[];
    sessions: NodeReport[];
  }) => void;
  setInitialEvents: (events: EventRecord[]) => void;
  pushLiveEvent: (evt: EventRecord) => void;
  setFocusedStreamKey: (key: string | null) => void;
  setSelectedNodeKey: (key: string | null) => void;
  setCommandOpen: (open: boolean) => void;
  openDrawer: (opts?: Partial<Omit<DrawerContext, 'open'>>) => void;
  closeDrawer: () => void;
  requestStreamPlay: (req: {
    app: string;
    stream: string;
    protocol: 'whep' | 'moq' | 'httpflv';
    backtrackGopCnt?: number;
    videoOnly?: boolean;
    audioOnly?: boolean;
  }) => void;
}

const initialTargets = loadSavedTargets();

export const useStudioStore = create<StudioState>((set, get) => ({
  targets: initialTargets.targets,
  activeTargetId: initialTargets.activeId,
  serverInfo: null,
  serverReachable: false,
  sseStatus: 'connecting',
  lastError: null,

  overview: null,
  streams: [],
  sessions: [],
  events: [],
  lastEventSeq: 0,

  focusedStreamKey: null,
  selectedNodeKey: null,

  commandOpen: false,
  drawer: {
    open: false,
    app: 'live',
    stream: 'camera_01',
    initialMode: 'whip',
  },
  activePlayerRequest: null,

  setActiveTarget: (id) => {
    const { targets } = get();
    if (!targets.some((t) => t.id === id)) return;
    ringSeriesStore.clear();
    saveTargets(targets, id);
    set({
      activeTargetId: id,
      serverInfo: null,
      serverReachable: false,
      sseStatus: 'connecting',
      overview: null,
      streams: [],
      sessions: [],
      events: [],
      lastEventSeq: 0,
      lastError: null,
    });
  },

  upsertTarget: (target) => {
    const cur = get().targets;
    const exists = cur.some((t) => t.id === target.id);
    const next = exists ? cur.map((t) => (t.id === target.id ? target : t)) : [...cur, target];
    saveTargets(next, target.id);
    ringSeriesStore.clear();
    set({ targets: next, activeTargetId: target.id });
  },

  removeTarget: (id) => {
    const cur = get().targets.filter((t) => t.id !== id);
    const next = cur.length > 0 ? cur : [DEFAULT_TARGET];
    const nextActive = get().activeTargetId === id ? next[0].id : get().activeTargetId;
    saveTargets(next, nextActive);
    set({ targets: next, activeTargetId: nextActive });
  },

  setServerInfo: (info, reachable, err = null) =>
    set({ serverInfo: info, serverReachable: reachable, lastError: err }),

  setSseStatus: (sseStatus) => set({ sseStatus }),

  ingestSnapshotBatch: ({ overview, streams, sessions }) =>
    set({
      overview,
      streams,
      sessions,
      serverReachable: true,
      lastError: null,
    }),

  setInitialEvents: (events) => {
    const maxSeq = events.reduce((acc, e) => Math.max(acc, e.seq), get().lastEventSeq);
    set({ events: events.slice(0, 300), lastEventSeq: maxSeq });
  },

  pushLiveEvent: (evt) =>
    set((state) => {
      if (evt.seq <= state.lastEventSeq && state.events.some((e) => e.seq === evt.seq)) {
        return state;
      }
      const nextEvents = [evt, ...state.events].slice(0, 300);
      return {
        events: nextEvents,
        lastEventSeq: Math.max(state.lastEventSeq, evt.seq),
      };
    }),

  setFocusedStreamKey: (focusedStreamKey) => set({ focusedStreamKey }),
  setSelectedNodeKey: (selectedNodeKey) => set({ selectedNodeKey }),
  setCommandOpen: (commandOpen) => set({ commandOpen }),

  openDrawer: (opts) =>
    set((state) => ({
      drawer: {
        open: true,
        app: opts?.app ?? state.drawer.app,
        stream: opts?.stream ?? state.drawer.stream,
        initialMode: opts?.initialMode ?? state.drawer.initialMode,
      },
    })),

  closeDrawer: () =>
    set((state) => ({
      drawer: { ...state.drawer, open: false },
    })),

  requestStreamPlay: (req) =>
    set({
      activePlayerRequest: {
        app: req.app,
        stream: req.stream,
        protocol: req.protocol,
        backtrackGopCnt: req.backtrackGopCnt ?? 1,
        videoOnly: req.videoOnly ?? false,
        audioOnly: req.audioOnly ?? false,
        nonce: Date.now(),
      },
    }),
}));
