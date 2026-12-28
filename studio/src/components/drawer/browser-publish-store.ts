import { create } from 'zustand';
import { useStudioStore } from '../../core/store.ts';
import { MediaFailure, type MediaIssue } from '../../core/media/media-error.ts';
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

export const BROWSER_PUBLISH_LABEL = { whip: 'WHIP', moq: 'MoQ' } as const;
type PublishProtocol = keyof typeof BROWSER_PUBLISH_LABEL;

export interface ActiveBrowserPublishState {
  protocol: PublishProtocol | null;
  attemptId: number | null;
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
  finishCurrent: () => Promise<void>;
  stopCurrent: (readersStopped?: Promise<void>) => Promise<void>;
}

/** A tab controls only its own protocol and exact target, including during setup. */
export function browserPublishTarget(
  state: ActiveBrowserPublishState, protocol: PublishProtocol, app: string, stream: string,
) {
  const current = state.app === app && state.stream === stream ? state.protocol : null;
  return current === protocol
    ? { publisher: state, blockedBy: null }
    : { publisher: null, blockedBy: current };
}

export function publishConflictHint(protocol: PublishProtocol) {
  return `请先停止同名的 ${BROWSER_PUBLISH_LABEL[protocol]} 推流。`;
}

const idle = {
  protocol: null,
  attemptId: null,
  active: false,
  connecting: false,
  ownerGeneration: null,
  stateLabel: '待命',
  sessionId: null,
  previewStream: null,
  localStats: null,
  setMaxBitrateFn: null,
  finishCurrent: async () => {},
  stopCurrent: async () => {},
};

export const useBrowserPublishStore = create<ActiveBrowserPublishState>(() => ({
  ...idle,
  app: 'live',
  stream: 'camera_01',
}));

interface PublishAttempt {
  readonly id: number;
  controller: AbortController;
  handle?: PublishHandle;
}

let nextAttemptId = 0;
let activeAttempt: PublishAttempt | null = null;

async function releasePublish(id: number, mode: 'finish' | 'cancel', readersStopped?: Promise<void>) {
  const attempt = activeAttempt;
  if (attempt?.id !== id) return;
  activeAttempt = null;
  const { handle } = attempt;
  let drain: Promise<void> | undefined;
  try {
    // Only an explicit user stop may transfer an established publication to
    // its bounded drain. Target changes and in-flight setup cancel immediately.
    if (mode === 'finish' && handle?.drainOnStop) drain = handle.stop();
  } finally {
    attempt.controller.abort();
    if (!activeAttempt) useBrowserPublishStore.setState(idle);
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
  input: PublishInput & { protocol: PublishProtocol; label: string; preflight?: () => MediaIssue | undefined },
  connect: (stream: MediaStream, status: (label: string) => void, signal: AbortSignal,
    fail: (message: string) => void) => Promise<PublishHandle>,
) {
  // Reject an unavailable transport before replacing a working publisher.
  const check = () => {
    const issue = input.preflight?.();
    if (issue) throw new MediaFailure(issue);
  };
  check();
  const pub = useBrowserPublishStore.getState();
  if (browserPublishTarget(pub, input.protocol, input.app, input.stream).blockedBy) return false;
  const generation = useStudioStore.getState().generation;
  const stopping = pub.stopCurrent();
  const attemptId = ++nextAttemptId;
  const attempt: PublishAttempt = { id: attemptId, controller: new AbortController() };
  activeAttempt = attempt;
  const { signal } = attempt.controller;
  // Bind both actions once, before capture. A stale render must never retire a
  // later attempt, even when protocol, target and server session ID all match.
  const stopCurrent = (readersStopped?: Promise<void>) => releasePublish(attemptId, 'cancel', readersStopped);
  useBrowserPublishStore.setState({
    ...idle, protocol: input.protocol, attemptId, connecting: true, ownerGeneration: generation,
    app: input.app, stream: input.stream, stateLabel: '申请媒体源',
    finishCurrent: () => releasePublish(attemptId, 'finish'), stopCurrent,
  });
  const status = (stateLabel: string) => {
    if (activeAttempt === attempt) useBrowserPublishStore.setState({ stateLabel });
  };
  const fail = (stateLabel: string) => {
    if (activeAttempt !== attempt) return;
    void stopCurrent().catch(() => {});
    if (!activeAttempt) useBrowserPublishStore.setState({ stateLabel });
  };
  try {
    await stopping;
    if (signal.aborted) return false;
    check();
    const source = await openPublishSource(input);
    if (signal.aborted) { source.stop(); return false; }
    signal.addEventListener('abort', () => source.stop(), { once: true });
    check();
    const handle = await connect(source.stream, status, signal, fail);
    if (signal.aborted) { await handle.stop(); return false; }
    attempt.handle = handle;
    useBrowserPublishStore.setState({
      active: true, connecting: false, sessionId: handle.sessionId ?? null,
      previewStream: source.stream, stateLabel: input.label,
      setMaxBitrateFn: handle.setMaxBitrateKbps ?? null,
    });
    return true;
  } catch (error) {
    if (signal.aborted) return false;
    throw error;
  } finally {
    if (!attempt.handle) await stopCurrent();
  }
}
