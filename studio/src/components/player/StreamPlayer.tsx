import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ChevronDown, ChevronUp, Volume2, VolumeX } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { resolveEndpoints } from '@/core/api-client';
import { useStudioStore } from '@/core/store';
import { cn } from '@/lib/utils';
import { PlayerViewport } from './PlayerViewport';
import type { PlayProto, ViewportSnapshot } from './player-registry';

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

  const activeVideoCodec = useMemo(() => {
    const st = streams.find(
      (x) => x.meta.key === `${app}/${stream}` && x.lifecycle.state === 'active',
    );
    return (
      st?.snapshot.video_config?.codec?.toUpperCase() ??
      st?.snapshot.metadata?.video_codec?.toUpperCase()
    );
  }, [app, stream, streams]);

  const flvUnsupportedHint = useMemo(() => {
    if (activeVideoCodec === 'VP8' || activeVideoCodec === 'VP9') {
      return `mpegts.js 暂不支持 Enhanced FLV ${activeVideoCodec} 解复用，请使用左侧 WHEP / MoQ 播放`;
    }
    return undefined;
  }, [activeVideoCodec]);

  const [collapsed, setCollapsed] = useState(false);
  const [showHud, setShowHud] = useState(true);
  const [muted, setMuted] = useState(true);
  const [whepNonce, setWhepNonce] = useState(0);
  const [moqNonce, setMoqNonce] = useState(0);
  const [flvNonce, setFlvNonce] = useState(0);
  const [statusMap, setStatusMap] = useState<Record<PlayProto, ViewportSnapshot | null>>({
    whep: null,
    moq: null,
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
      } else if (activePlayerRequest.protocol === 'moq') {
        setMoqNonce(activePlayerRequest.nonce);
      } else {
        setWhepNonce(activePlayerRequest.nonce);
      }
    }
  }, [activePlayerRequest, app, stream]);

  const handleViewportState = useCallback((proto: PlayProto, s: ViewportSnapshot) => {
    setStatusMap((prev) => ({ ...prev, [proto]: s }));
  }, []);

  const anyPlaying = Boolean(
    statusMap.whep?.playing || statusMap.moq?.playing || statusMap.httpflv?.playing,
  );
  const whepPlaying = Boolean(statusMap.whep?.playing);
  const moqPlaying = Boolean(statusMap.moq?.playing);

  const collapsedSummary = useMemo(() => {
    const parts: string[] = [];
    if (statusMap.whep?.playing) {
      parts.push(`WHEP ${statusMap.whep.resLabel} @ ${statusMap.whep.renderFps.toFixed(1)}fps`);
    }
    if (statusMap.moq?.playing) {
      parts.push(`MoQ ${statusMap.moq.resLabel} @ ${statusMap.moq.renderFps.toFixed(1)}fps`);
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
              WHEP + MoQ + HTTP-FLV 同框对比 · 切换页面保持后台不断流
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
          <div className="grid grid-cols-1 sm:grid-cols-3 gap-2">
            <PlayerViewport
              httpBaseUrl={endpoints.httpBaseUrl}
              app={app}
              stream={stream}
              protocol="whep"
              backtrackGopCnt={1}
              preferredVideoCodec={activeVideoCodec}
              showHud={showHud}
              muted={muted}
              autoStartNonce={whepNonce}
              onStateChange={handleViewportState}
            />
            <PlayerViewport
              httpBaseUrl={endpoints.httpBaseUrl}
              app={app}
              stream={stream}
              protocol="moq"
              backtrackGopCnt={1}
              showHud={showHud}
              muted={whepPlaying ? true : muted}
              autoStartNonce={moqNonce}
              onStateChange={handleViewportState}
            />
            <PlayerViewport
              httpBaseUrl={endpoints.httpBaseUrl}
              app={app}
              stream={stream}
              protocol="httpflv"
              backtrackGopCnt={activePlayerRequest?.backtrackGopCnt ?? 1}
              forceFlvVideoOnly={Boolean(activePlayerRequest?.videoOnly)}
              unsupportedHint={flvUnsupportedHint}
              showHud={showHud}
              muted={whepPlaying || moqPlaying ? true : muted}
              autoStartNonce={flvNonce}
              onStateChange={handleViewportState}
            />
          </div>
        )}
      </div>
    </div>
  );
}
