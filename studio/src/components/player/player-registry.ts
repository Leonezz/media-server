import { MediaFailure } from '../../core/media/media-error.ts';
import { createAudioLevelMeter } from '../../core/media/audio-meter.ts';
import { PLAYERS, type PlayerHandle } from '../../core/media/playback.ts';
import type { PlaybackOptions, PlayProto } from '../../core/media/media-request.ts';
import { useStudioStore } from '../../core/store.ts';

export interface ViewportSnapshot {
  playing: boolean;
  connecting: boolean;
  error: string | null;
  sessionId: string | null;
  ttffMs: number | null;
  startLabel: string;
  resLabel: string;
  renderFps: number | null;
  bufferMs: number | null;
  dropped: number | null;
  vu: [number, number];
  simulcastLayers: string[];
  selectedLayer: string | null;
  activeLayer: string | null;
}

function idle(): ViewportSnapshot {
  return {
    playing: false, connecting: false, error: null, sessionId: null, ttffMs: null, startLabel: '',
    resLabel: '-', renderFps: null, bufferMs: null, dropped: null, vu: [-60, -60],
    simulcastLayers: [], selectedLayer: null, activeLayer: null,
  };
}

interface PlayerSession {
  key: string;
  httpBaseUrl: string;
  protocol: PlayProto;
  app: string;
  stream: string;
  videoEl: HTMLVideoElement;
  handle: PlayerHandle | null;
  attempt: AbortController | null;
  state: ViewportSnapshot;
  listeners: Set<() => void>;
}

const persistentSessions = new Map<string, PlayerSession>();
// Active WHEP readers include independent comparison slots, which are never
// parked in persistentSessions. The attempt owns membership until it aborts.
const whepReaders = new Set<PlayerSession>();
let parkingContainer: HTMLDivElement | null = null;

export async function stopWhepReaders() {
  await Promise.allSettled([...whepReaders].map(session => stopPersistentSession(session)));
}

export function createPlayerSession(
  httpBaseUrl: string, protocol: PlayProto, app: string, stream: string, videoEl: HTMLVideoElement,
): PlayerSession {
  videoEl.autoplay = true;
  videoEl.playsInline = true;
  videoEl.muted = true;
  return {
    key: JSON.stringify([httpBaseUrl, protocol, app, stream]),
    httpBaseUrl, protocol, app, stream, videoEl, handle: null, attempt: null,
    state: idle(), listeners: new Set(),
  };
}

export function getOrCreateSession(httpBaseUrl: string, protocol: PlayProto, app: string, stream: string) {
  const key = JSON.stringify([httpBaseUrl, protocol, app, stream]);
  const existing = persistentSessions.get(key);
  if (existing) return existing;
  const video = document.createElement('video');
  video.className = 'w-full h-full object-contain';
  return createPlayerSession(httpBaseUrl, protocol, app, stream, video);
}

/** Only open players survive navigation. Idle previews never accumulate in the DOM. */
export function mountPreview(sess: PlayerSession, slot: HTMLElement, sync: () => void) {
  persistentSessions.set(sess.key, sess);
  sess.listeners.add(sync);
  slot.appendChild(sess.videoEl);
  sync();
  if (sess.state.playing && sess.videoEl.paused) void sess.videoEl.play().catch(() => {});
  return () => {
    sess.listeners.delete(sync);
    if (sess.listeners.size || persistentSessions.get(sess.key) !== sess) return;
    if (!sess.attempt) {
      releaseIdlePreview(sess);
      return;
    }
    if (!parkingContainer) {
      parkingContainer = document.createElement('div');
      parkingContainer.id = 'yams-player-parking';
      parkingContainer.setAttribute('aria-hidden', 'true');
      parkingContainer.style.cssText = 'position:fixed;left:-9999px;top:-9999px;width:1px;height:1px;overflow:hidden;pointer-events:none';
      document.body.appendChild(parkingContainer);
    }
    parkingContainer.appendChild(sess.videoEl);
  };
}

function releaseIdlePreview(sess: PlayerSession) {
  if (sess.listeners.size || sess.attempt || persistentSessions.get(sess.key) !== sess) return;
  persistentSessions.delete(sess.key);
  sess.videoEl.remove();
}

// A new target, auth scope or server epoch cannot inherit an earlier player.
useStudioStore.subscribe((next, previous) => {
  if (next.generation === previous.generation && next.discoveryRevision === previous.discoveryRevision) return;
  const old = [...persistentSessions.values()];
  persistentSessions.clear();
  for (const sess of old) {
    void stopPersistentSession(sess);
    sess.videoEl.remove();
  }
});

function update(sess: PlayerSession, patch: Partial<ViewportSnapshot>) {
  sess.state = { ...sess.state, ...patch };
  for (const fn of sess.listeners) fn();
}

function startStatsLoop(sess: PlayerSession, signal: AbortSignal) {
  const video = sess.videoEl;
  let previous = video.getVideoPlaybackQuality?.().totalVideoFrames;
  let last = performance.now();
  const timer = setInterval(() => {
    if (signal.aborted) return;
    const now = performance.now();
    const quality = video.getVideoPlaybackQuality?.();
    const hasVideo = video.videoWidth > 0;
    let bufferMs = null;
    for (let i = 0; i < video.buffered.length; i++) {
      const end = video.buffered.end(i);
      if (video.buffered.start(i) <= video.currentTime && end >= video.currentTime && Number.isFinite(end)) {
        bufferMs = Math.round((end - video.currentTime) * 1000);
        break;
      }
    }
    update(sess, {
      resLabel: hasVideo ? `${video.videoWidth}×${video.videoHeight}` : '音频',
      renderFps: hasVideo && quality && previous !== undefined && now > last
        ? Math.max(0, (quality.totalVideoFrames - previous) * 1000 / (now - last)) : null,
      dropped: hasVideo ? quality?.droppedVideoFrames ?? null : null,
      bufferMs,
    });
    previous = quality?.totalVideoFrames;
    last = now;
  }, 500);
  signal.addEventListener('abort', () => clearInterval(timer), { once: true });
}

async function close(handle: PlayerHandle | null) {
  try { await handle?.stop(); } catch { /* A retired transport cannot affect its successor. */ }
}

export async function stopPersistentSession(sess: PlayerSession, error: string | null = null) {
  const { handle, attempt, videoEl } = sess;
  sess.attempt = null;
  sess.handle = null;
  attempt?.abort();
  const closing = close(handle);
  if (attempt || handle) {
    videoEl.pause();
    videoEl.srcObject = null;
    videoEl.removeAttribute('src');
    videoEl.load();
  }
  update(sess, { ...idle(), error });
  releaseIdlePreview(sess);
  await closing;
}

export async function selectPersistentWhepLayer(sess: PlayerSession, layer: string | null) {
  const handle = sess.handle?.whep;
  if (!handle) return;
  try {
    const info = await handle.selectLayer(layer);
    if (info && handle === sess.handle?.whep) update(sess, {
      simulcastLayers: info.available_layers ?? sess.state.simulcastLayers,
      activeLayer: info.active_layer ?? sess.state.activeLayer,
      selectedLayer: info.target_layer ?? null,
    });
  } catch (error) {
    if (handle === sess.handle?.whep) update(sess, { error: MediaFailure.text(error, 'layerSwitch') });
  }
}

export async function startPersistentSession(
  sess: PlayerSession,
  opts: { playback?: PlaybackOptions; preferredVideoCodec?: string } = {},
  open: (typeof PLAYERS)[PlayProto] = PLAYERS[sess.protocol],
) {
  const stopping = stopPersistentSession(sess);
  const attempt = sess.attempt = new AbortController();
  const { signal } = attempt;
  const { videoEl: video, protocol, httpBaseUrl, app, stream } = sess;
  update(sess, { connecting: true, selectedLayer: opts.playback?.layer ?? null });
  await stopping;
  if (signal.aborted) return;

  const fail = (error: unknown) => {
    if (!signal.aborted) void stopPersistentSession(sess, MediaFailure.text(error));
  };
  const t0 = performance.now();
  const deadline = setTimeout(() => fail(new MediaFailure('playbackTimeout')), 30000);
  signal.addEventListener('abort', () => clearTimeout(deadline), { once: true });
  const first = (startLabel: string) => {
    if (signal.aborted || sess.state.playing) return;
    clearTimeout(deadline);
    update(sess, {
      playing: true, connecting: false, startLabel, ttffMs: Math.round(performance.now() - t0),
      resLabel: video.videoWidth ? `${video.videoWidth}×${video.videoHeight}` : '音频',
    });
    startStatsLoop(sess, signal);
  };
  // A canvas capture can play black frames before any MoQ object has decoded.
  // For native video register before attaching the source, including low-FPS streams.
  if (protocol !== 'moq') {
    const frames = typeof video.requestVideoFrameCallback === 'function';
    if (frames && opts.playback?.tracks !== 'audio') {
      const id = video.requestVideoFrameCallback(() => first('首帧'));
      signal.addEventListener('abort', () => video.cancelVideoFrameCallback(id), { once: true });
    }
    video.addEventListener('playing', () => {
      if (opts.playback?.tracks === 'audio') first('音频起播');
      else if (!frames || (opts.playback?.tracks !== 'video' && !video.videoWidth)) first('起播');
    }, { once: true, signal });
  }
  // dash.js attaches its own <video> error listener before opening MediaSource,
  // retries recoverable MEDIA_ERR_DECODE resets, and forwards terminal MediaErrors
  // through MediaPlayer.events.ERROR -> classifyDashError.
  if (protocol !== 'dash' && protocol !== 'dash-isoff') {
    video.addEventListener('error', () => fail(new MediaFailure('decode', { cause: video.error })), { signal });
  }
  video.addEventListener('ended', () => {
    if (!signal.aborted) void stopPersistentSession(sess);
  }, { signal });

  try {
    const handle = await open({
      protocol, httpBaseUrl, app, stream, options: opts.playback ?? {},
    }, {
      video, signal, preferredVideoCodec: opts.preferredVideoCodec,
      onSession: (sessionId) => { if (!signal.aborted) update(sess, { sessionId }); },
      onError: fail,
      onDecoded: (kind) => first(kind === 'video' ? '首帧解码' : '音频解码'),
    });
    if (signal.aborted) return close(handle);
    sess.handle = handle;
    if (handle.whep) {
      whepReaders.add(sess);
      signal.addEventListener('abort', () => whepReaders.delete(sess), { once: true });
    }
    if (handle.stream) {
      video.srcObject = handle.stream;
      void video.play().catch(cause => fail(new MediaFailure('autoplay', { cause })));
      if (handle.whep && handle.stream.getAudioTracks().length) {
        const cleanup = createAudioLevelMeter(handle.stream, (l, r) => {
          if (!signal.aborted) update(sess, { vu: [l, r] });
        });
        signal.addEventListener('abort', cleanup, { once: true });
      }
    }
  } catch (error) {
    fail(error);
  }
}
