import { applyPage } from './event-feed.ts';
import { create } from 'zustand';
import { validHttpBase, type PlayRequest } from './media/media-request.ts';
import type {
  EventRecord,
  EventPage,
  NodeReport,
  OverviewReport,
  ServerProtocolsInfo,
  StreamSnapshot,
} from '@/types/observability';
import type { ServerTarget } from './api-client';
import { ringSeriesStore } from './ring-series.ts';
import { hosted } from './hosted.ts';

const STORAGE_KEY = 'yams_studio_targets_v1';

const DEFAULT_TARGET: ServerTarget = {
  id: 'local-default',
  name: 'Local Server',
  httpBaseUrl: 'http://127.0.0.1:8000',
};

function loadSavedTargets(): { targets: ServerTarget[]; activeId: string } {
  if (hosted) return { targets: [DEFAULT_TARGET], activeId: DEFAULT_TARGET.id };
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return { targets: [DEFAULT_TARGET], activeId: DEFAULT_TARGET.id };
    const parsed = JSON.parse(raw) as { targets?: ServerTarget[]; activeId?: string };
    const targets = parsed.targets?.filter((target) => validHttpBase(target.httpBaseUrl));
    if (targets?.length) {
      const activeId = targets.some((t) => t.id === parsed.activeId)
        ? parsed.activeId!
        : targets[0].id;
      return { targets, activeId };
    }
  } catch {
    // ignore storage errors
  }
  return { targets: [DEFAULT_TARGET], activeId: DEFAULT_TARGET.id };
}

function saveTargets(targets: ServerTarget[], activeId: string) {
  if (hosted) return;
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
  initialMode: 'whip' | 'moq' | 'cmaf' | 'play' | 'cli';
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
  eventCursor: string | null;
  generation: number;
  discoveryRevision: number;
  accessDenied: boolean;
  eventGap: boolean;
  managementToken: string;
  setManagementToken: (token: string) => void;
  revokeAccess: (generation: number, status: 401 | 403) => void;

  // Active stream page focus (for faster polling & timeline)
  focusedStreamKey: string | null;
  selectedNodeKey: string | null; // e.g., "stream:live/test" or "webrtc_session:uuid"

  // Global UI controls
  commandOpen: boolean;
  drawer: DrawerContext;
  activePlayerRequest: (PlayRequest & { nonce: number }) | null;

  // Actions
  setActiveTarget: (id: string) => void;
  upsertTarget: (target: ServerTarget) => void;
  removeTarget: (id: string) => void;
  setServerInfo: (info: ServerProtocolsInfo | null) => void;
  setSnapshotError: (error: string) => void;
  setSseStatus: (status: SseStatus) => void;
  ingestSnapshotBatch: (payload: {
    overview: OverviewReport | null;
    streams: NodeReport<StreamSnapshot>[];
    sessions: NodeReport[];
  }) => void;
  applyEventPage: (generation: number, expected: string | null, page: EventPage) => void;
  setFocusedStreamKey: (key: string | null) => void;
  setSelectedNodeKey: (key: string | null) => void;
  setCommandOpen: (open: boolean) => void;
  openDrawer: (opts?: Partial<Omit<DrawerContext, 'open'>>) => void;
  closeDrawer: () => void;
  requestStreamPlay: (req: Omit<PlayRequest, 'httpBaseUrl'>) => void;
  takePlayRequest: (nonce: number) => boolean;
}

const initialTargets = loadSavedTargets();
let playNonce = 0;

function resetView(current: StudioState) {
  ringSeriesStore.clear();
  return {
    generation: current.generation + 1, accessDenied: false, eventGap: false, managementToken: '', eventCursor: null,
    serverInfo: null, serverReachable: false, sseStatus: 'connecting' as const,
    streams: [], sessions: [], overview: null, events: [], lastError: null,
    selectedNodeKey: null, activePlayerRequest: null, drawer: { ...current.drawer, open: false },
  };
}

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
  eventCursor: null,
  generation: 0,
  discoveryRevision: 0,
  accessDenied: false,
  eventGap: false,
  managementToken: '',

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
    saveTargets(targets, id);
    set({ ...resetView(get()), activeTargetId: id });
  },

  setManagementToken: (token) => set({ ...resetView(get()), managementToken: token.trim() }),

  revokeAccess: (generation, status) => {
    if (generation !== get().generation) return;
    set({ ...resetView(get()), accessDenied: true, sseStatus: 'disconnected',
      lastError: status === 401 ? '凭据已过期或未登录' : '没有观测权限' });
  },

  upsertTarget: (target) => {
    const cur = get().targets;
    const exists = cur.some((t) => t.id === target.id);
    const next = exists ? cur.map((t) => (t.id === target.id ? target : t)) : [...cur, target];
    saveTargets(next, target.id);
    set({ ...resetView(get()), targets: next, activeTargetId: target.id });
  },

  removeTarget: (id) => {
    const cur = get().targets.filter((t) => t.id !== id);
    const next = cur.length > 0 ? cur : [DEFAULT_TARGET];
    const nextActive = get().activeTargetId === id ? next[0].id : get().activeTargetId;
    saveTargets(next, nextActive);
    set({ ...resetView(get()), targets: next, activeTargetId: nextActive });
  },

  setServerInfo: (serverInfo) => set({ serverInfo }),
  setSnapshotError: (lastError) => set({ serverReachable: false, lastError }),

  setSseStatus: (sseStatus) => set({ sseStatus }),

  ingestSnapshotBatch: ({ overview, streams, sessions }) =>
    set({
      overview,
      streams,
      sessions,
      serverReachable: true,
      lastError: null,
    }),

  applyEventPage: (generation, expected, page) =>
    set((state) => {
      const next = applyPage(state, generation, expected, page);
      if (next === state) return state;
      if (page.status === 'reset') {
        return { ...next, serverInfo: null, activePlayerRequest: null, discoveryRevision: state.discoveryRevision + 1, streams: [], sessions: [], overview: null, selectedNodeKey: null, eventGap: false };
      }
      return { ...next, eventGap: state.eventGap || page.status === 'gap' };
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

  takePlayRequest: (nonce) => {
    const intent = get().activePlayerRequest;
    if (!intent || nonce <= 0 || intent.nonce !== nonce) return false;
    // Preserve explicit playback options for manual reconnect, never restart on remount.
    set({ activePlayerRequest: { ...intent, nonce: 0 } });
    return true;
  },

  requestStreamPlay: (req) =>
    set(({ targets, activeTargetId }) => {
      const target = targets.find((item) => item.id === activeTargetId) ?? targets[0];
      const httpBaseUrl = target.httpBaseUrl.replace(/\/+$/, '');
      return { activePlayerRequest: { ...req, httpBaseUrl, nonce: ++playNonce } };
    }),
}));
