import {
  createAudioLevelMeter,
  startHttpFlvPlay,
  startMoqPlay,
  startWhepPlay,
  type HttpFlvPlayerHandle,
  type MoqPlayerHandle,
  type WhepPlayerHandle,
} from '@/core/media-clients';

export type PlayProto = 'whep' | 'moq' | 'httpflv';

export interface ViewportSnapshot {
  playing: boolean;
  connecting: boolean;
  error: string | null;
  ttffMs: number | null;
  resLabel: string;
  renderFps: number;
  bufferMs: number;
  dropped: number;
  vu: [number, number];
  simulcastLayers: string[];
  selectedLayer: string | null;
  activeLayer: string | null;
}

export interface PersistentPlayerSession {
  key: string;
  protocol: PlayProto;
  app: string;
  stream: string;
  videoEl: HTMLVideoElement;
  whepHandle: WhepPlayerHandle | null;
  moqHandle: MoqPlayerHandle | null;
  flvHandle: HttpFlvPlayerHandle | null;
  meterCleanup: (() => void) | null;
  statsTimer: number | null;
  attempt: number;
  state: ViewportSnapshot;
  listeners: Set<() => void>;
}

const persistentSessions = new Map<string, PersistentPlayerSession>();
let parkingContainer: HTMLDivElement | null = null;

export function getParkingContainer(): HTMLDivElement {
  if (parkingContainer && document.body.contains(parkingContainer)) {
    return parkingContainer;
  }
  const el = document.createElement('div');
  el.id = 'yams-player-parking';
  el.setAttribute('aria-hidden', 'true');
  el.style.cssText =
    'position:fixed;left:-9999px;top:-9999px;width:1px;height:1px;overflow:hidden;opacity:0;pointer-events:none;z-index:-1;';
  document.body.appendChild(el);
  parkingContainer = el;
  return el;
}

export function getOrCreateSession(
  protocol: PlayProto,
  app: string,
  stream: string,
): PersistentPlayerSession {
  const key = `${protocol}:${app}/${stream}`;
  const existing = persistentSessions.get(key);
  if (existing) return existing;

  const videoEl = document.createElement('video');
  videoEl.autoplay = true;
  videoEl.playsInline = true;
  videoEl.muted = true;
  videoEl.className = 'w-full h-full object-contain';
  getParkingContainer().appendChild(videoEl);

  const created: PersistentPlayerSession = {
    key,
    protocol,
    app,
    stream,
    videoEl,
    whepHandle: null,
    moqHandle: null,
    flvHandle: null,
    meterCleanup: null,
    statsTimer: null,
    attempt: 0,
    state: {
      playing: false,
      connecting: false,
      error: null,
      ttffMs: null,
      resLabel: '-',
      renderFps: 0,
      bufferMs: 0,
      dropped: 0,
      vu: [-60, -60],
      simulcastLayers: [],
      selectedLayer: null,
      activeLayer: null,
    },
    listeners: new Set(),
  };
  persistentSessions.set(key, created);
  return created;
}

function notifySession(sess: PersistentPlayerSession) {
  for (const fn of sess.listeners) {
    fn();
  }
}

function startStatsLoop(sess: PersistentPlayerSession) {
  if (sess.statsTimer !== null) {
    window.clearInterval(sess.statsTimer);
  }
  let prevFrames = 0;
  let prevTime = performance.now();

  sess.statsTimer = window.setInterval(() => {
    if (!sess.state.playing) return;
    const v = sess.videoEl;
    const w = v.videoWidth;
    const h = v.videoHeight;
    const rStr = w > 0 ? `${w}×${h}` : sess.state.resLabel;

    let fps = sess.state.renderFps;
    let dropped = sess.state.dropped;
    if (typeof v.getVideoPlaybackQuality === 'function') {
      const q = v.getVideoPlaybackQuality();
      const now = performance.now();
      const dt = (now - prevTime) / 1000;
      if (dt > 0 && prevFrames > 0) {
        fps = Math.max(0, (q.totalVideoFrames - prevFrames) / dt);
      }
      prevFrames = q.totalVideoFrames;
      prevTime = now;
      dropped = q.droppedVideoFrames;
    }

    let bufferMs = sess.protocol === 'whep' ? 35 : sess.protocol === 'moq' ? 40 : 0;
    if (v.buffered && v.buffered.length > 0) {
      const end = v.buffered.end(v.buffered.length - 1);
      bufferMs = Math.max(0, Math.round((end - v.currentTime) * 1000));
    }

    sess.state = {
      ...sess.state,
      resLabel: rStr,
      renderFps: fps,
      dropped,
      bufferMs,
    };
    notifySession(sess);
  }, 500);
}

export async function stopPersistentSession(sess: PersistentPlayerSession) {
  sess.attempt += 1;
  if (sess.statsTimer !== null) {
    window.clearInterval(sess.statsTimer);
    sess.statsTimer = null;
  }
  sess.meterCleanup?.();
  sess.meterCleanup = null;

  if (sess.whepHandle) {
    const h = sess.whepHandle;
    sess.whepHandle = null;
    await h.stop().catch(() => {});
  }
  if (sess.moqHandle) {
    const h = sess.moqHandle;
    sess.moqHandle = null;
    await h.stop().catch(() => {});
  }
  if (sess.flvHandle) {
    const h = sess.flvHandle;
    sess.flvHandle = null;
    h.stop();
  }
  sess.videoEl.srcObject = null;
  sess.videoEl.removeAttribute('src');
  sess.state = {
    playing: false,
    connecting: false,
    error: null,
    ttffMs: null,
    resLabel: '-',
    renderFps: 0,
    bufferMs: 0,
    dropped: 0,
    vu: [-60, -60],
    simulcastLayers: [],
    selectedLayer: null,
    activeLayer: null,
  };
  notifySession(sess);
}

export async function selectPersistentWhepLayer(
  sess: PersistentPlayerSession,
  encodingId: string | null,
) {
  if (!sess.whepHandle) return;
  sess.state = { ...sess.state, selectedLayer: encodingId };
  notifySession(sess);
  try {
    const info = await sess.whepHandle.selectLayer(encodingId);
    if (info) {
      sess.state = {
        ...sess.state,
        simulcastLayers: info.available_layers ?? sess.state.simulcastLayers,
        activeLayer: info.active_layer ?? sess.state.activeLayer,
        selectedLayer: info.target_layer ?? null,
      };
      notifySession(sess);
    }
  } catch (err) {
    sess.state = {
      ...sess.state,
      error: err instanceof Error ? err.message : String(err),
    };
    notifySession(sess);
  }
}

export async function startPersistentSession(
  sess: PersistentPlayerSession,
  opts: {
    httpBaseUrl: string;
    backtrackGopCnt: number;
    preferredVideoCodec?: string;
    forceFlvVideoOnly: boolean;
  },
) {
  await stopPersistentSession(sess);
  const myAttempt = ++sess.attempt;
  sess.state = {
    ...sess.state,
    connecting: true,
    error: null,
    ttffMs: null,
  };
  notifySession(sess);

  const vEl = sess.videoEl;
  const t0 = performance.now();
  const onFirstFrame = () => {
    if (sess.attempt !== myAttempt) return;
    if (vEl.videoWidth > 0 || vEl.readyState >= 2) {
      if (sess.state.ttffMs === null) {
        sess.state = {
          ...sess.state,
          ttffMs: Math.round(performance.now() - t0),
          resLabel: vEl.videoWidth > 0 ? `${vEl.videoWidth}×${vEl.videoHeight}` : sess.state.resLabel,
        };
        notifySession(sess);
      }
    }
  };
  vEl.addEventListener('loadeddata', onFirstFrame);
  vEl.addEventListener('playing', onFirstFrame);
  vEl.addEventListener('timeupdate', onFirstFrame);

  try {
    if (sess.protocol === 'whep') {
      const handle = await startWhepPlay({
        httpBaseUrl: opts.httpBaseUrl,
        app: sess.app,
        stream: sess.stream,
        preferredVideoCodec: opts.preferredVideoCodec,
      });
      if (sess.attempt !== myAttempt) {
        await handle.stop().catch(() => {});
        return;
      }
      sess.whepHandle = handle;
      vEl.srcObject = handle.stream;
      await vEl.play().catch(() => {});
      if (sess.attempt !== myAttempt) {
        await stopPersistentSession(sess);
        return;
      }
      sess.state = { ...sess.state, playing: true, connecting: false };
      startStatsLoop(sess);
      notifySession(sess);

      if (handle.hasSimulcast) {
        void handle
          .selectLayer(null)
          .then((info) => {
            if (sess.attempt !== myAttempt || !info) return;
            sess.state = {
              ...sess.state,
              simulcastLayers: info.available_layers ?? [],
              activeLayer: info.active_layer ?? null,
              selectedLayer: info.target_layer ?? null,
            };
            notifySession(sess);
          })
          .catch(() => {});
      }

      window.setTimeout(() => {
        if (sess.attempt !== myAttempt) return;
        if (handle.stream.getAudioTracks().length > 0) {
          sess.meterCleanup = createAudioLevelMeter(handle.stream, (l, r) => {
            sess.state = { ...sess.state, vu: [l, r] };
            notifySession(sess);
          });
        }
      }, 350);
    } else if (sess.protocol === 'moq') {
      const handle = await startMoqPlay({
        httpBaseUrl: opts.httpBaseUrl,
        app: sess.app,
        stream: sess.stream,
      });
      if (sess.attempt !== myAttempt) {
        await handle.stop().catch(() => {});
        return;
      }
      sess.moqHandle = handle;
      vEl.srcObject = handle.stream;
      await vEl.play().catch(() => {});
      if (sess.attempt !== myAttempt) {
        await stopPersistentSession(sess);
        return;
      }
      sess.state = { ...sess.state, playing: true, connecting: false };
      startStatsLoop(sess);
      notifySession(sess);

      window.setTimeout(() => {
        if (sess.attempt !== myAttempt) return;
        if (handle.stream.getAudioTracks().length > 0) {
          sess.meterCleanup = createAudioLevelMeter(handle.stream, (l, r) => {
            sess.state = { ...sess.state, vu: [l, r] };
            notifySession(sess);
          });
        }
      }, 350);
    } else {
      const handle = startHttpFlvPlay({
        httpBaseUrl: opts.httpBaseUrl,
        app: sess.app,
        stream: sess.stream,
        videoElement: vEl,
        backtrackGopCnt: opts.backtrackGopCnt,
        videoOnly: opts.forceFlvVideoOnly,
        onError: (e) => {
          if (sess.attempt === myAttempt) {
            sess.state = { ...sess.state, error: e };
            notifySession(sess);
          }
        },
      });
      if (sess.attempt !== myAttempt) {
        handle.stop();
        return;
      }
      sess.flvHandle = handle;
      sess.state = { ...sess.state, playing: true, connecting: false };
      startStatsLoop(sess);
      notifySession(sess);
    }
  } catch (err) {
    if (sess.attempt === myAttempt) {
      sess.state = {
        ...sess.state,
        playing: false,
        connecting: false,
        error: err instanceof Error ? err.message : String(err),
      };
      notifySession(sess);
    }
  }
}
