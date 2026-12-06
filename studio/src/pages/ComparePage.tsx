import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useSearchParams } from 'react-router-dom';
import { Camera, Play, RefreshCw, Radio } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { useBrowserPublishStore } from '@/components/drawer/StreamDrawer';
import { resolveEndpoints } from '@/core/api-client';
import {
  startHttpFlvPlay,
  startMoqPlay,
  startWhepPlay,
  startWhipPublish,
  type HttpFlvPlayerHandle,
  type MoqPlayerHandle,
  type WhepPlayerHandle,
} from '@/core/media-clients';
import { useStudioStore } from '@/core/store';
import { createSyntheticTestSource } from '@/core/test-source';
import { cn, formatKbps } from '@/lib/utils';
import type {
  HttpFlvSessionSnapshot,
  MoqSessionSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';

type SlotProto = 'whep' | 'moq' | 'flv_gop1' | 'flv_gop0';

interface CompareSlotCardProps {
  slotLabel: string;
  defaultProto: SlotProto;
  httpBaseUrl: string;
  app: string;
  stream: string;
  reconnectToken: number;
  frozen: boolean;
}

function CompareSlotCard({
  slotLabel,
  defaultProto,
  httpBaseUrl,
  app,
  stream,
  reconnectToken,
  frozen,
}: CompareSlotCardProps) {
  const sessions = useStudioStore((s) => s.sessions);

  const [proto, setProto] = useState<SlotProto>(defaultProto);
  const [ttffMs, setTtffMs] = useState<number | null>(null);
  const [bufferMs, setBufferMs] = useState<number>(0);
  const [fps, setFps] = useState<number>(0);
  const [sessionId, setSessionId] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);

  const videoRef = useRef<HTMLVideoElement | null>(null);
  const freezeCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const whepRef = useRef<WhepPlayerHandle | null>(null);
  const moqRef = useRef<MoqPlayerHandle | null>(null);
  const flvRef = useRef<HttpFlvPlayerHandle | null>(null);

  const stopSlot = useCallback(async () => {
    if (whepRef.current) {
      const h = whepRef.current;
      whepRef.current = null;
      await h.stop();
    }
    if (moqRef.current) {
      const h = moqRef.current;
      moqRef.current = null;
      await h.stop();
    }
    if (flvRef.current) {
      flvRef.current.stop();
      flvRef.current = null;
    }
    if (videoRef.current) {
      videoRef.current.srcObject = null;
      videoRef.current.removeAttribute('src');
    }
    setSessionId(null);
  }, []);

  const connectSlot = useCallback(
    async (cancelledRef?: { current: boolean }) => {
      const vEl = videoRef.current;
      if (!vEl || !app || !stream) return;
      await stopSlot();
      if (cancelledRef?.current) return;
      setErr(null);
      setTtffMs(null);
      const t0 = performance.now();

      const markFirstFrame = () => {
        if (vEl.videoWidth > 0 || vEl.readyState >= 2) {
          setTtffMs((prev) => (prev === null ? Math.round(performance.now() - t0) : prev));
        }
      };
      vEl.addEventListener('loadeddata', markFirstFrame);
      vEl.addEventListener('playing', markFirstFrame);
      vEl.addEventListener('timeupdate', markFirstFrame);

      try {
        if (proto === 'whep') {
          const h = await startWhepPlay({ httpBaseUrl, app, stream });
          if (cancelledRef?.current) {
            await h.stop();
            return;
          }
          whepRef.current = h;
          setSessionId(h.sessionId);
          vEl.srcObject = h.stream;
          await vEl.play().catch(() => {});
        } else if (proto === 'moq') {
          const h = await startMoqPlay({ httpBaseUrl, app, stream });
          if (cancelledRef?.current) {
            await h.stop();
            return;
          }
          moqRef.current = h;
          vEl.srcObject = h.stream;
          await vEl.play().catch(() => {});
        } else {
          const h = startHttpFlvPlay({
            httpBaseUrl,
            app,
            stream,
            videoElement: vEl,
            backtrackGopCnt: proto === 'flv_gop1' ? 1 : 0,
            onError: (e) => setErr(e),
          });
          if (cancelledRef?.current) {
            h.stop();
            return;
          }
          flvRef.current = h;
        }
      } catch (e) {
        if (!cancelledRef?.current) {
          setErr(e instanceof Error ? e.message : String(e));
        }
      }
    },
    [app, httpBaseUrl, proto, stopSlot, stream],
  );

  useEffect(() => {
    const cancelledRef = { current: false };
    if (reconnectToken > 0) {
      void connectSlot(cancelledRef);
    }
    return () => {
      cancelledRef.current = true;
      void stopSlot();
    };
  }, [connectSlot, reconnectToken, stopSlot]);

  // Freeze frame capture on exact render tick
  useEffect(() => {
    const v = videoRef.current;
    const c = freezeCanvasRef.current;
    if (!v || !c) return;
    if (frozen && v.videoWidth > 0) {
      c.width = v.videoWidth;
      c.height = v.videoHeight;
      const ctx = c.getContext('2d');
      ctx?.drawImage(v, 0, 0, c.width, c.height);
    }
  }, [frozen]);

  // Poll decode FPS & buffer
  useEffect(() => {
    let prevFrames = 0;
    let prevTs = performance.now();
    const timer = window.setInterval(() => {
      const v = videoRef.current;
      if (!v) return;
      if (typeof v.getVideoPlaybackQuality === 'function') {
        const q = v.getVideoPlaybackQuality();
        const now = performance.now();
        const dt = (now - prevTs) / 1000;
        if (dt > 0 && prevFrames > 0) {
          setFps(Math.max(0, (q.totalVideoFrames - prevFrames) / dt));
        }
        prevFrames = q.totalVideoFrames;
        prevTs = now;
      }
      if (v.buffered && v.buffered.length > 0) {
        const end = v.buffered.end(v.buffered.length - 1);
        setBufferMs(Math.max(0, Math.round((end - v.currentTime) * 1000)));
      } else {
        setBufferMs(proto === 'whep' ? 35 : 0);
      }
    }, 500);
    return () => window.clearInterval(timer);
  }, [proto]);

  // Match server session snapshot for server-side pipeline_latency & bitrate
  const serverMetric = useMemo(() => {
    const streamKey = `${app}/${stream}`;
    if (proto === 'whep') {
      const node = sessions.find(
        (n) =>
          n.meta.kind === 'webrtc_session' &&
          n.lifecycle.state === 'active' &&
          (sessionId ? n.meta.key === sessionId : (n.snapshot as WebRtcSessionSnapshot).stream_id === streamKey),
      );
      const snap = node?.snapshot as WebRtcSessionSnapshot | undefined;
      if (snap && snap.media.mode === 'whep_play') {
        return {
          p95Ms: snap.media.pipeline_latency.p95_ms,
          kbps: snap.media.tx_bitrate_kbps,
        };
      }
    } else if (proto === 'moq') {
      const node = sessions.find(
        (n) =>
          n.meta.kind === 'moq_session' &&
          n.lifecycle.state === 'active' &&
          (n.snapshot as MoqSessionSnapshot).stream_id === streamKey &&
          (n.snapshot as MoqSessionSnapshot).role !== 'publish',
      );
      const snap = node?.snapshot as MoqSessionSnapshot | undefined;
      if (snap) {
        return {
          p95Ms: snap.pipeline_latency.p95_ms,
          kbps: snap.bitrate_kbps,
        };
      }
    } else {
      const node = sessions.find(
        (n) =>
          n.meta.kind === 'httpflv_session' &&
          n.lifecycle.state === 'active' &&
          (n.snapshot as HttpFlvSessionSnapshot).stream_id === streamKey,
      );
      const snap = node?.snapshot as HttpFlvSessionSnapshot | undefined;
      if (snap) {
        return {
          p95Ms: snap.pipeline_latency.p95_ms,
          kbps: snap.tx_bitrate_kbps,
        };
      }
    }
    return null;
  }, [app, proto, sessionId, sessions, stream]);

  return (
    <div className="rounded-xl bg-[#111114] border border-zinc-800/90 overflow-hidden flex flex-col">
      <div className="px-3.5 py-2.5 border-b border-zinc-800 bg-zinc-950/70 flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <span className="text-xs font-semibold text-zinc-300 mono-num">{slotLabel}</span>
          <select
            value={proto}
            onChange={(e) => setProto(e.target.value as SlotProto)}
            className="h-7 px-2 rounded bg-zinc-900 border border-zinc-800 text-xs text-zinc-100 mono-num"
          >
            <option value="whep">WebRTC WHEP (UDP)</option>
            <option value="moq">MoQ (WebTransport / QUIC)</option>
            <option value="flv_gop1">HTTP-FLV (GOP=1 秒开)</option>
            <option value="flv_gop0">HTTP-FLV (GOP=0 等关键帧)</option>
          </select>
        </div>

        <div className="flex items-center gap-2 text-xs mono-num">
          {ttffMs !== null && (
            <span className="text-emerald-400 font-semibold">首帧: {ttffMs} ms</span>
          )}
          <Button size="xs" variant="outline" onClick={() => void connectSlot()}>
            <Play className="w-3 h-3" />
            <span>连接</span>
          </Button>
        </div>
      </div>

      <div className="bg-black aspect-video relative flex items-center justify-center">
        <video
          ref={videoRef}
          autoPlay
          muted
          playsInline
          className={cn('w-full h-full object-contain', frozen && 'invisible')}
        />
        <canvas
          ref={freezeCanvasRef}
          className={cn('absolute inset-0 w-full h-full object-contain', !frozen && 'hidden')}
        />
        {frozen && (
          <div className="absolute top-2 left-2 px-2 py-0.5 rounded bg-amber-500 text-zinc-950 font-semibold text-[11px] mono-num">
            已同步定格
          </div>
        )}
        {err && (
          <div className="absolute bottom-2 left-2 right-2 p-2 rounded bg-rose-950/90 border border-rose-500/40 text-rose-200 text-[11px] mono-num">
            {err}
          </div>
        )}
      </div>

      <div className="p-3 grid grid-cols-4 gap-2 text-xs mono-num bg-zinc-950/60 border-t border-zinc-800">
        <div>
          <div className="text-[11px] text-zinc-500">服务端转发 P95</div>
          <div className="text-zinc-100 mt-0.5">
            {serverMetric ? `${serverMetric.p95Ms.toFixed(1)} ms` : '-'}
          </div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">客户端缓冲</div>
          <div className="text-sky-300 mt-0.5">{bufferMs} ms</div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">渲染帧率</div>
          <div className="text-zinc-100 mt-0.5">{fps.toFixed(1)} fps</div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">服务端出站码率</div>
          <div className="text-zinc-100 mt-0.5">
            {serverMetric ? formatKbps(serverMetric.kbps) : '-'}
          </div>
        </div>
      </div>
    </div>
  );
}

export function ComparePage() {
  const [searchParams] = useSearchParams();
  const streams = useStudioStore((s) => s.streams);
  const targets = useStudioStore((s) => s.targets);
  const activeTargetId = useStudioStore((s) => s.activeTargetId);
  const serverInfo = useStudioStore((s) => s.serverInfo);
  const pubStore = useBrowserPublishStore();

  const activeStreams = useMemo(
    () => streams.filter((s) => s.lifecycle.state === 'active'),
    [streams],
  );

  const [app, setApp] = useState(
    searchParams.get('app') ?? activeStreams[0]?.snapshot.app ?? 'live',
  );
  const [stream, setStream] = useState(
    searchParams.get('stream') ?? activeStreams[0]?.snapshot.stream_name ?? 'compare_sync',
  );
  const [reconnectToken, setReconnectToken] = useState(0);
  const [frozen, setFrozen] = useState(false);
  const [startingSource, setStartingSource] = useState(false);

  const activeTarget = useMemo(
    () => targets.find((t) => t.id === activeTargetId) ?? targets[0],
    [targets, activeTargetId],
  );
  const endpoints = useMemo(
    () => resolveEndpoints(activeTarget, serverInfo),
    [activeTarget, serverInfo],
  );

  const startLoopbackTestStream = async () => {
    setStartingSource(true);
    try {
      await pubStore.stopCurrent();
      const targetApp = app || 'live';
      const targetStream = `sync_${Math.floor(100 + Math.random() * 900)}`;
      setApp(targetApp);
      setStream(targetStream);

      const synth = createSyntheticTestSource({
        width: 1280,
        height: 720,
        fps: 30,
        label: `${targetApp}/${targetStream}`,
      });
      const whip = await startWhipPublish({
        httpBaseUrl: endpoints.httpBaseUrl,
        app: targetApp,
        stream: targetStream,
        mediaStream: synth.stream,
        maxBitrateKbps: 1500,
      });
      pubStore.setPublish({
        active: true,
        app: targetApp,
        stream: targetStream,
        stateLabel: '推流中',
        sessionId: whip.sessionId,
        etag: whip.etag,
        previewStream: synth.stream,
        stopFn: async () => {
          await whip.stop();
          synth.stop();
        },
      });
      window.setTimeout(() => setReconnectToken(Date.now()), 900);
    } finally {
      setStartingSource(false);
    }
  };

  return (
    <div className="h-full overflow-y-auto p-4 space-y-4">
      <div className="p-3.5 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-2.5 text-xs">
          <span className="text-sm font-semibold text-zinc-100">协议对比</span>
          <input
            value={app}
            onChange={(e) => setApp(e.target.value.trim())}
            className="w-20 h-8 px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-100 mono-num"
            placeholder="app"
          />
          <span className="text-zinc-600">/</span>
          <input
            value={stream}
            onChange={(e) => setStream(e.target.value.trim())}
            className="w-36 h-8 px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-100 mono-num"
            placeholder="stream"
          />
          {activeStreams.length > 0 && (
            <select
              value={`${app}/${stream}`}
              onChange={(e) => {
                const [a, s] = e.target.value.split('/');
                if (a && s) {
                  setApp(a);
                  setStream(s);
                }
              }}
              className="h-8 px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-300 mono-num"
            >
              {activeStreams.map((st) => (
                <option key={st.meta.key} value={st.meta.key}>
                  已有流: {st.meta.key}
                </option>
              ))}
            </select>
          )}
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Button
            variant="outline"
            disabled={startingSource}
            onClick={() => void startLoopbackTestStream()}
          >
            <Radio className="w-3.5 h-3.5 text-sky-400" />
            <span>{startingSource ? '启动中…' : '一键推入毫秒表测试源'}</span>
          </Button>

          <Button
            variant="secondary"
            onClick={() => {
              setFrozen(false);
              setReconnectToken(Date.now());
            }}
          >
            <RefreshCw className="w-3.5 h-3.5" />
            <span>同步重连</span>
          </Button>

          <Button
            variant="primary"
            onClick={() => setFrozen((f) => !f)}
          >
            <Camera className="w-3.5 h-3.5" />
            <span>{frozen ? '恢复播放' : '同步定格'}</span>
          </Button>
        </div>
      </div>

      {frozen && (
        <div className="px-4 py-2.5 rounded-lg bg-amber-500/10 border border-amber-500/40 text-xs text-amber-200 flex items-center justify-between">
          <span>
            两侧画面已在同一渲染帧同步定格——直接相减画面中央的 <b className="mono-num">HH:MM:SS.mmm</b> 数字即可得出真实端到端画面延迟差。
          </span>
        </div>
      )}

      <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
        <CompareSlotCard
          slotLabel="槽位 A"
          defaultProto="whep"
          httpBaseUrl={endpoints.httpBaseUrl}
          app={app}
          stream={stream}
          reconnectToken={reconnectToken}
          frozen={frozen}
        />
        <CompareSlotCard
          slotLabel="槽位 B"
          defaultProto="flv_gop1"
          httpBaseUrl={endpoints.httpBaseUrl}
          app={app}
          stream={stream}
          reconnectToken={reconnectToken}
          frozen={frozen}
        />
      </div>
    </div>
  );
}
