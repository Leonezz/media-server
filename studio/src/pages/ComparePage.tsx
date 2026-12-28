import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useSearchParams } from 'react-router-dom';
import { Camera, Play, RefreshCw, Radio } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import {
  browserPublishTarget, publishConflictHint, publishFromBrowser, useBrowserPublishStore,
} from '@/components/drawer/browser-publish-store';
import { resolveEndpoints } from '@/core/api-client';
import { startWhipPublish } from '@/core/media-clients';
import { useStudioStore } from '@/core/store';
import {
  createPlayerSession, startPersistentSession, stopPersistentSession, type ViewportSnapshot,
} from '@/components/player/player-registry';
import { availablePlayback, PLAYBACK, PLAY_PROTOCOLS, compareRequest, type PlayProto, type PlaybackOptions } from '@/core/media/media-request';
import { projectNode } from '@/domains/telemetry';
import { flvMode, playbackIssue, playbackMedia } from '@/core/media/audio-codec';
import { mediaHint } from '@/core/media/media-error';
import { cn, formatKbps } from '@/lib/utils';

interface CompareSlotCardProps {
  slotLabel: string;
  defaultProto: PlayProto;
  options?: PlaybackOptions;
  httpBaseUrl: string;
  app: string;
  stream: string;
  reconnectToken: number;
  frozen: boolean;
}

function CompareSlotCard({
  slotLabel, defaultProto, options, httpBaseUrl, app, stream, reconnectToken, frozen,
}: CompareSlotCardProps) {
  const [proto, setProto] = useState<PlayProto>(defaultProto);
  const [replayGops, setReplayGops] = useState(options?.replayGops ?? 1);
  const [hasCapture, setHasCapture] = useState(false);
  const [snap, setSnap] = useState<ViewportSnapshot | null>(null);
  const generation = useStudioStore((s) => s.generation);
  const revision = useStudioStore((s) => s.discoveryRevision);
  const info = useStudioStore((s) => s.serverInfo);
  const activeNode = useStudioStore((s) => snap?.sessionId
    ? s.sessions.find(n => n.lifecycle.state === 'active' && n.meta.key === snap.sessionId) : undefined);
  const metric = activeNode ? projectNode(activeNode) : null;
  const serverMetric = metric?.role === 'play' ? metric : null;
  const streamSnapshot = useStudioStore((s) => s.streams.find(
    n => n.lifecycle.state === 'active' && n.meta.key === `${app}/${stream}`,
  )?.snapshot);
  const media = playbackMedia(streamSnapshot);
  const flv = proto === 'httpflv' ? flvMode(media, options) : undefined;
  const issue = playbackIssue(proto, media, options);
  const available = availablePlayback(proto, info);
  const enabled = available && !issue;
  const descriptor = PLAYBACK[proto];
  const videoRef = useRef<HTMLVideoElement>(null);
  const freezeCanvasRef = useRef<HTMLCanvasElement>(null);
  const session = useRef<ReturnType<typeof createPlayerSession> | null>(null);
  const connect = useCallback(() => {
    if (!session.current || !enabled) return;
    void startPersistentSession(session.current, {
      playback: {
        tracks: options?.tracks, layer: descriptor.layer ? options?.layer : undefined,
        replayGops: descriptor.replay ? replayGops : undefined,
        flv,
      },
    });
  }, [descriptor, enabled, options, proto, replayGops, flv]);

  // Slots have independent ownership, even with the same protocol and stream.
  useEffect(() => {
    const video = videoRef.current!;
    setHasCapture(false);
    const current = createPlayerSession(httpBaseUrl, proto, app, stream, video);
    session.current = current;
    const sync = () => setSnap(current.state);
    current.listeners.add(sync);
    sync();
    return () => {
      current.listeners.delete(sync);
      session.current = null;
      void stopPersistentSession(current);
    };
  }, [httpBaseUrl, proto, app, stream, generation, revision, replayGops]);

  const previousToken = useRef(0);
  useEffect(() => {
    if (reconnectToken > 0 && reconnectToken !== previousToken.current) {
      previousToken.current = reconnectToken;
      connect();
    }
  }, [connect, reconnectToken]);
  const err = !snap?.playing && issue ? mediaHint(issue) : snap?.error;
  const { ttffMs, bufferMs, renderFps: fps } = snap ?? {};

  // Freeze frame capture on exact render tick
  useEffect(() => {
    const v = videoRef.current;
    const c = freezeCanvasRef.current;
    if (!v || !c) return;
    setHasCapture(false);
    if (frozen && v.videoWidth > 0 && v.readyState >= 2) {
      c.width = v.videoWidth;
      c.height = v.videoHeight;
      const ctx = c.getContext('2d');
      if (ctx) {
        ctx.drawImage(v, 0, 0, c.width, c.height);
        setHasCapture(true);
      }
    }
  }, [frozen]);

  return (
    <div className="rounded-xl bg-[#111114] border border-zinc-800/90 overflow-hidden flex flex-col">
      <div className="px-3.5 py-2.5 border-b border-zinc-800 bg-zinc-950/70 flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <span className="text-xs font-semibold text-zinc-300 mono-num">{slotLabel}</span>
          <select aria-label={`${slotLabel} 协议`} value={proto} onChange={(e) => setProto(e.target.value as PlayProto)}
            className="h-7 px-2 rounded bg-zinc-900 border border-zinc-800 text-xs text-zinc-100">
            {PLAY_PROTOCOLS.map((key) => (
              <option key={key} value={key} disabled={!availablePlayback(key, info)}>{PLAYBACK[key].label}</option>
            ))}
          </select>
          {descriptor.replay && (
            <select aria-label={`${slotLabel} 回放 GOP`} value={replayGops}
              onChange={(e) => setReplayGops(Number(e.target.value))}
              className="h-7 rounded bg-zinc-900 border border-zinc-800 text-xs text-zinc-200">
              {[...new Set([0, 1, options?.replayGops ?? 1])].map((count) => (
                <option key={count} value={count}>GOP {count}</option>
              ))}
            </select>
          )}
        </div>

        <div className="flex items-center gap-2 text-xs mono-num">
          {ttffMs != null && (
            <span className="text-emerald-400 font-semibold">{snap?.startLabel} {ttffMs} ms</span>
          )}
          {snap?.playing || snap?.connecting ? (
            <Button size="xs" variant="danger" onClick={() => session.current && void stopPersistentSession(session.current)}>
              {snap.connecting ? '取消' : '停止'}
            </Button>
          ) : (
            <Button size="xs" variant="outline" disabled={!enabled} onClick={connect}>
              <Play className="w-3 h-3" />
              <span>{!available ? '未启用' : issue ? '轨道不兼容' : '连接'}</span>
            </Button>
          )}
        </div>
      </div>

      <div className="bg-black aspect-video relative flex items-center justify-center">
        <video
          ref={videoRef}
          autoPlay
          muted
          playsInline
          className={cn('w-full h-full object-contain', frozen && hasCapture && 'invisible')}
        />
        <canvas
          ref={freezeCanvasRef}
          className={cn('absolute inset-0 w-full h-full object-contain', (!frozen || !hasCapture) && 'hidden')}
        />
        {frozen && hasCapture && (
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
            {serverMetric?.latency ? `${serverMetric.latency.p95_ms.toFixed(1)} ms` : '—'}
          </div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">客户端缓冲</div>
          <div className="text-sky-300 mt-0.5">{bufferMs != null ? `${bufferMs} ms` : '—'}</div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">渲染帧率</div>
          <div className="text-zinc-100 mt-0.5">{fps != null ? `${fps.toFixed(1)} fps` : '—'}</div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">服务端出站码率</div>
          <div className="text-zinc-100 mt-0.5">
            {serverMetric?.outKbps != null ? formatKbps(serverMetric.outKbps) : '—'}
          </div>
        </div>
      </div>
    </div>
  );
}

export function ComparePage() {
  const [searchParams] = useSearchParams();
  const generation = useStudioStore((s) => s.generation);
  const revision = useStudioStore((s) => s.discoveryRevision);
  return <Comparison key={JSON.stringify([generation, revision, searchParams.toString()])} searchParams={searchParams} />;
}

function Comparison({ searchParams }: { searchParams: URLSearchParams }) {
  const streams = useStudioStore((s) => s.streams);
  const targets = useStudioStore((s) => s.targets);
  const activeTargetId = useStudioStore((s) => s.activeTargetId);
  const serverInfo = useStudioStore((s) => s.serverInfo);
  const selected = useMemo(() => compareRequest(searchParams), [searchParams]);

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
  const [sourceError, setSourceError] = useState<string | null>(null);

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
    setSourceError(null);
    setFrozen(false);
    try {
      const targetApp = app || 'live';
      const targetStream = `sync_${Math.floor(100 + Math.random() * 900)}`;
      const { blockedBy } = browserPublishTarget(useBrowserPublishStore.getState(), 'whip', targetApp, targetStream);
      if (blockedBy) {
        setSourceError(publishConflictHint(blockedBy));
        return;
      }
      setApp(targetApp);
      setStream(targetStream);

      const started = await publishFromBrowser({
        app: targetApp, stream: targetStream, width: 1280, height: 720, fps: 30,
        protocol: 'whip', sourceKind: 'test', label: '对比测试源推流中',
      }, (mediaStream, onStateChange, signal) => startWhipPublish({
        signal,
        httpBaseUrl: endpoints.httpBaseUrl, app: targetApp, stream: targetStream, mediaStream,
        maxBitrateKbps: 1500, onStateChange,
      }));
      if (started) setReconnectToken(Date.now());
    } catch {
      setSourceError('测试源推流失败，请检查 WHIP 服务和浏览器权限');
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
            onChange={(e) => setApp(e.target.value)}
            className="w-20 h-8 px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-100 mono-num"
            placeholder="app"
          />
          <span className="text-zinc-600">/</span>
          <input
            value={stream}
            onChange={(e) => setStream(e.target.value)}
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

      {sourceError && <p role="alert" className="text-rose-300">{sourceError}</p>}
      <p className="text-xs text-zinc-400">首帧与缓冲由本地浏览器测量。服务端指标只显示精确匹配的直连会话，HLS 与 DASH 的共享窗口见流详情。</p>
      <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
        <CompareSlotCard
          slotLabel="槽位 A"
          defaultProto={selected?.protocol ?? 'whep'}
          options={selected?.options}
          httpBaseUrl={endpoints.httpBaseUrl}
          app={app}
          stream={stream}
          reconnectToken={reconnectToken}
          frozen={frozen}
        />
        <CompareSlotCard
          slotLabel="槽位 B"
          defaultProto={selected?.protocol === 'httpflv' ? 'httpfmp4' : 'httpflv'}
          options={selected?.options}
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
