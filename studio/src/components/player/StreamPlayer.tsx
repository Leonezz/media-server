import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ChevronDown, ChevronUp, Play, Square, Volume2, VolumeX } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { resolveEndpoints } from '@/core/api-client';
import {
  createAudioLevelMeter,
  startHttpFlvPlay,
  startWhepPlay,
  type HttpFlvPlayerHandle,
  type WhepPlayerHandle,
} from '@/core/media-clients';
import { useStudioStore } from '@/core/store';
import { cn } from '@/lib/utils';

type PlayProto = 'whep' | 'httpflv';

interface ViewportSnapshot {
  playing: boolean;
  connecting: boolean;
  error: string | null;
  ttffMs: number | null;
  resLabel: string;
  renderFps: number;
  bufferMs: number;
  dropped: number;
  vu: [number, number];
}

interface PersistentPlayerSession {
  key: string;
  protocol: PlayProto;
  app: string;
  stream: string;
  videoEl: HTMLVideoElement;
  whepHandle: WhepPlayerHandle | null;
  flvHandle: HttpFlvPlayerHandle | null;
  meterCleanup: (() => void) | null;
  statsTimer: number | null;
  attempt: number;
  state: ViewportSnapshot;
  listeners: Set<() => void>;
}

const persistentSessions = new Map<string, PersistentPlayerSession>();
let parkingContainer: HTMLDivElement | null = null;

function getParkingContainer(): HTMLDivElement {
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

function getOrCreateSession(protocol: PlayProto, app: string, stream: string): PersistentPlayerSession {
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

    let bufferMs = sess.protocol === 'whep' ? 35 : 0;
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

async function stopPersistentSession(sess: PersistentPlayerSession) {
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
  };
  notifySession(sess);
}

async function startPersistentSession(
  sess: PersistentPlayerSession,
  opts: {
    httpBaseUrl: string;
    backtrackGopCnt: number;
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

interface DualViewportProps {
  httpBaseUrl: string;
  app: string;
  stream: string;
  protocol: PlayProto;
  backtrackGopCnt: number;
  forceFlvVideoOnly?: boolean;
  showHud: boolean;
  muted: boolean;
  autoStartNonce: number;
  onStateChange?: (protocol: PlayProto, snap: ViewportSnapshot) => void;
}

function PlayerViewport({
  httpBaseUrl,
  app,
  stream,
  protocol,
  backtrackGopCnt,
  forceFlvVideoOnly = false,
  showHud,
  muted,
  autoStartNonce,
  onStateChange,
}: DualViewportProps) {
  const slotRef = useRef<HTMLDivElement | null>(null);
  const lastNonceRef = useRef(0);
  const sess = useMemo(() => getOrCreateSession(protocol, app, stream), [app, protocol, stream]);
  const [snap, setSnap] = useState<ViewportSnapshot>(() => sess.state);

  // Subscribe to persistent session updates & mount/park its <video> element without stopping playback
  useEffect(() => {
    const sync = () => setSnap({ ...sess.state });
    sess.listeners.add(sync);
    sync();

    const slot = slotRef.current;
    if (slot && sess.videoEl.parentElement !== slot) {
      slot.appendChild(sess.videoEl);
      if (sess.state.playing && sess.videoEl.paused) {
        void sess.videoEl.play().catch(() => {});
      }
    }

    return () => {
      sess.listeners.delete(sync);
      // Park the live <video> element offscreen instead of destroying playback on route/tab switch!
      const parking = getParkingContainer();
      if (sess.videoEl.parentElement !== parking) {
        parking.appendChild(sess.videoEl);
        if (sess.state.playing && sess.videoEl.paused) {
          void sess.videoEl.play().catch(() => {});
        }
      }
    };
  }, [sess]);

  useEffect(() => {
    sess.videoEl.muted = muted;
  }, [muted, sess]);

  useEffect(() => {
    onStateChange?.(protocol, snap);
  }, [onStateChange, protocol, snap]);

  useEffect(() => {
    if (autoStartNonce > 0 && autoStartNonce !== lastNonceRef.current) {
      lastNonceRef.current = autoStartNonce;
      if (!sess.state.playing && !sess.state.connecting) {
        void startPersistentSession(sess, {
          httpBaseUrl,
          backtrackGopCnt,
          forceFlvVideoOnly,
        });
      }
    }
  }, [autoStartNonce, backtrackGopCnt, forceFlvVideoOnly, httpBaseUrl, sess]);

  const vuPctL = Math.max(0, Math.min(100, ((snap.vu[0] + 60) / 60) * 100));
  const vuPctR = Math.max(0, Math.min(100, ((snap.vu[1] + 60) / 60) * 100));
  const protoTitle = protocol === 'whep' ? 'WHEP' : 'HTTP-FLV';

  return (
    <div className="space-y-1.5 min-w-0">
      <div className="relative rounded-md overflow-hidden border border-zinc-800 bg-black w-full h-[146px] flex items-center justify-center">
        {/* Persistent <video> host slot (keep laid out rather than display:none so Chrome MSE never throttles video decode) */}
        <div
          ref={slotRef}
          className={cn(
            'w-full h-full flex items-center justify-center',
            !snap.playing && 'opacity-0 pointer-events-none absolute inset-0',
          )}
        />

        {/* Protocol pill top-left */}
        <div className="absolute top-1.5 left-1.5 px-1.5 py-0.5 rounded bg-zinc-950/85 border border-zinc-800 text-[10px] mono-num font-semibold flex items-center gap-1.5 pointer-events-none">
          <span
            className={cn(
              'w-1.5 h-1.5 rounded-full',
              snap.playing ? 'bg-emerald-400' : snap.connecting ? 'bg-amber-400 animate-pulse' : 'bg-zinc-600',
            )}
          />
          <span className={protocol === 'whep' ? 'text-sky-300' : 'text-teal-300'}>
            {protoTitle}
          </span>
        </div>

        {!snap.playing && (
          <div className="text-center px-3 py-2 space-y-2">
            {snap.error ? (
              <div className="text-[11px] text-rose-400 mono-num max-w-xs line-clamp-2" title={snap.error}>
                {snap.error}
              </div>
            ) : (
              <div className="text-xs text-zinc-400">
                点击播放以 {protoTitle} 拉取实时画面
              </div>
            )}
            <Button
              size="sm"
              variant="primary"
              disabled={snap.connecting}
              onClick={() =>
                void startPersistentSession(sess, {
                  httpBaseUrl,
                  backtrackGopCnt,
                  forceFlvVideoOnly,
                })
              }
            >
              <Play className="w-3.5 h-3.5" />
              <span>{snap.connecting ? `连接 ${protoTitle}…` : `播放 ${protoTitle}`}</span>
            </Button>
          </div>
        )}

        {snap.playing && (
          <button
            onClick={() => void stopPersistentSession(sess)}
            title="停止该路播放"
            className="absolute bottom-1.5 right-1.5 px-2 py-0.5 rounded bg-zinc-950/85 border border-zinc-700 text-[11px] text-zinc-200 hover:bg-rose-500/20 hover:border-rose-500/50 flex items-center gap-1 cursor-pointer"
          >
            <Square className="w-3 h-3 text-rose-400" />
            <span>停止</span>
          </button>
        )}

        {snap.playing && showHud && (
          <div className="absolute top-1.5 right-1.5 px-2 py-1 rounded bg-black/75 backdrop-blur-xs border border-zinc-700/80 text-[10px] mono-num space-y-0.5 leading-tight text-zinc-200 pointer-events-none">
            <div>
              {snap.resLabel} @ {snap.renderFps.toFixed(1)} fps
            </div>
            <div>
              首帧 TTFF:{' '}
              <span className="text-emerald-400">
                {snap.ttffMs !== null ? `${snap.ttffMs} ms` : '…'}
              </span>
            </div>
            <div>
              缓冲: {snap.bufferMs} ms · 丢帧: {snap.dropped}
            </div>
          </div>
        )}

        {/* Compact inline VU bar at bottom-left when WHEP is playing */}
        {snap.playing && protocol === 'whep' && (
          <div className="absolute bottom-1.5 left-1.5 px-1.5 py-0.5 rounded bg-black/70 border border-zinc-800/80 flex items-center gap-1.5 text-[9px] mono-num text-zinc-400 pointer-events-none">
            <span>L</span>
            <div className="w-10 h-1 rounded bg-zinc-800 overflow-hidden">
              <div style={{ width: `${vuPctL}%` }} className="h-full bg-emerald-400 transition-all" />
            </div>
            <span>R</span>
            <div className="w-10 h-1 rounded bg-zinc-800 overflow-hidden">
              <div style={{ width: `${vuPctR}%` }} className="h-full bg-emerald-400 transition-all" />
            </div>
          </div>
        )}
      </div>
    </div>
  );
}

export function StreamPlayer({
  app,
  stream,
  streamActive,
}: {
  app: string;
  stream: string;
  streamActive: boolean;
}) {
  const targets = useStudioStore((s) => s.targets);
  const activeTargetId = useStudioStore((s) => s.activeTargetId);
  const serverInfo = useStudioStore((s) => s.serverInfo);
  const streams = useStudioStore((s) => s.streams);
  const activePlayerRequest = useStudioStore((s) => s.activePlayerRequest);
  const openDrawer = useStudioStore((s) => s.openDrawer);

  const isOpusAudio = useMemo(() => {
    const st = streams.find(
      (x) => x.meta.key === `${app}/${stream}` && x.lifecycle.state === 'active',
    );
    return st?.snapshot.audio_config?.codec?.toUpperCase() === 'OPUS';
  }, [app, stream, streams]);

  const [collapsed, setCollapsed] = useState(false);
  const [showHud, setShowHud] = useState(true);
  const [muted, setMuted] = useState(true);
  const [whepNonce, setWhepNonce] = useState(0);
  const [flvNonce, setFlvNonce] = useState(0);
  const [statusMap, setStatusMap] = useState<Record<PlayProto, ViewportSnapshot | null>>({
    whep: null,
    httpflv: null,
  });
  const lastHandledNonceRef = useRef(0);

  const activeTarget = useMemo(
    () => targets.find((t) => t.id === activeTargetId) ?? targets[0],
    [targets, activeTargetId],
  );
  const endpoints = useMemo(
    () => resolveEndpoints(activeTarget, serverInfo),
    [activeTarget, serverInfo],
  );

  useEffect(() => {
    if (
      activePlayerRequest &&
      activePlayerRequest.app === app &&
      activePlayerRequest.stream === stream &&
      activePlayerRequest.nonce !== lastHandledNonceRef.current
    ) {
      lastHandledNonceRef.current = activePlayerRequest.nonce;
      setCollapsed(false);
      if (activePlayerRequest.protocol === 'httpflv') {
        setFlvNonce(activePlayerRequest.nonce);
      } else {
        setWhepNonce(activePlayerRequest.nonce);
      }
    }
  }, [activePlayerRequest, app, stream]);

  const handleViewportState = useCallback((proto: PlayProto, s: ViewportSnapshot) => {
    setStatusMap((prev) => ({ ...prev, [proto]: s }));
  }, []);

  const anyPlaying = Boolean(statusMap.whep?.playing || statusMap.httpflv?.playing);
  const whepPlaying = Boolean(statusMap.whep?.playing);

  const collapsedSummary = useMemo(() => {
    const parts: string[] = [];
    if (statusMap.whep?.playing) {
      parts.push(`WHEP ${statusMap.whep.resLabel} @ ${statusMap.whep.renderFps.toFixed(1)}fps`);
    }
    if (statusMap.httpflv?.playing) {
      parts.push(`FLV ${statusMap.httpflv.resLabel} @ ${statusMap.httpflv.renderFps.toFixed(1)}fps`);
    }
    return parts.length > 0 ? parts.join(' · ') : '未播放';
  }, [statusMap]);

  return (
    <div className="rounded-lg bg-[#111114] border border-zinc-800/90 shrink-0">
      {collapsed ? (
        <div className="px-3 py-2 flex items-center justify-between gap-2 text-xs">
          <div className="flex items-center gap-2 mono-num">
            <span className="font-sans font-semibold text-zinc-200">画面预览</span>
            <span className={anyPlaying ? 'text-emerald-400' : 'text-zinc-400'}>
              {collapsedSummary}
            </span>
          </div>
          <Button size="xs" variant="ghost" onClick={() => setCollapsed(false)}>
            <ChevronDown className="w-3.5 h-3.5" />
            <span>展开</span>
          </Button>
        </div>
      ) : null}

      <div className={cn('p-2.5 space-y-2', collapsed && 'hidden')}>
        <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
          <div className="flex items-center gap-2">
            <span className="font-semibold text-zinc-200">画面预览</span>
            <span className="text-[11px] text-zinc-500">
              WHEP + HTTP-FLV 同框对比 · 切换页面保持后台不断流
            </span>
          </div>

          <div className="flex items-center gap-1">
            <Button
              size="xs"
              variant="ghost"
              onClick={() => setMuted((m) => !m)}
              title={muted ? '取消静音' : '静音'}
            >
              {muted ? (
                <VolumeX className="w-3.5 h-3.5" />
              ) : (
                <Volume2 className="w-3.5 h-3.5 text-emerald-400" />
              )}
            </Button>
            <Button
              size="xs"
              variant={showHud ? 'secondary' : 'ghost'}
              onClick={() => setShowHud((h) => !h)}
            >
              HUD
            </Button>
            <Button
              size="xs"
              variant="ghost"
              onClick={() => setCollapsed(true)}
              title="收起画面（后台继续播放）"
            >
              <ChevronUp className="w-3.5 h-3.5" />
            </Button>
          </div>
        </div>

        {!streamActive && !anyPlaying ? (
          <div className="rounded-md border border-dashed border-zinc-800 bg-zinc-950/60 p-4 text-center space-y-2">
            <div className="text-xs text-zinc-300 font-medium">
              当前流 <span className="mono-num text-sky-300">{app}/{stream}</span> 尚未推流
            </div>
            <div className="flex justify-center gap-2">
              <Button
                size="sm"
                variant="primary"
                onClick={() => openDrawer({ app, stream, initialMode: 'whip' })}
              >
                启动测试源推流
              </Button>
              <Button
                size="sm"
                variant="outline"
                onClick={() => openDrawer({ app, stream, initialMode: 'cli' })}
              >
                命令行 / OBS 接入
              </Button>
            </div>
          </div>
        ) : (
          <div className="grid grid-cols-2 gap-2.5">
            <PlayerViewport
              httpBaseUrl={endpoints.httpBaseUrl}
              app={app}
              stream={stream}
              protocol="whep"
              backtrackGopCnt={1}
              showHud={showHud}
              muted={muted}
              autoStartNonce={whepNonce}
              onStateChange={handleViewportState}
            />
            <PlayerViewport
              httpBaseUrl={endpoints.httpBaseUrl}
              app={app}
              stream={stream}
              protocol="httpflv"
              backtrackGopCnt={activePlayerRequest?.backtrackGopCnt ?? 1}
              forceFlvVideoOnly={Boolean(activePlayerRequest?.videoOnly || isOpusAudio)}
              showHud={showHud}
              muted={whepPlaying ? true : muted}
              autoStartNonce={flvNonce}
              onStateChange={handleViewportState}
            />
          </div>
        )}
      </div>
    </div>
  );
}
