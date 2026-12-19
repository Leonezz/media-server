import { useCallback, useEffect, useMemo, useState } from 'react';
import { ChevronDown, ChevronUp, Volume2, VolumeX } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { resolveEndpoints } from '@/core/api-client';
import { useStudioStore } from '@/core/store';
import { cn } from '@/lib/utils';
import { PlayerViewport } from './PlayerViewport';
import type { ViewportSnapshot } from './player-registry';
import { availablePlayback, PLAY_PROTOCOLS, PLAYBACK, type PlayProto } from '@/core/media/media-request';
import { audioPlaybackIssue, defaultFlvMode } from '@/core/media/audio-codec';
import { mediaHint } from '@/core/media/media-error';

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
  const reachable = useStudioStore((s) => s.serverReachable);
  const activePlayerRequest = useStudioStore((s) => s.activePlayerRequest);
  const openDrawer = useStudioStore((s) => s.openDrawer);

  const snapshot = useMemo(() => streams.find(
    (x) => x.meta.key === `${app}/${stream}` && x.lifecycle.state === 'active',
  )?.snapshot, [app, stream, streams]);
  const activeVideoCodec = snapshot?.video_config?.codec?.toUpperCase() ??
    snapshot?.metadata?.video_codec?.toUpperCase();

  const flvUnsupportedHint = useMemo(() => {
    if (activeVideoCodec === 'VP8' || activeVideoCodec === 'VP9') {
      return `mpegts.js 暂不支持 Enhanced FLV ${activeVideoCodec} 解复用，请尝试其他协议`;
    }
    return undefined;
  }, [activeVideoCodec]);

  const [collapsed, setCollapsed] = useState(false);
  const [showHud, setShowHud] = useState(true);
  const [muted, setMuted] = useState(true);
  const [statusMap, setStatusMap] = useState<Partial<Record<PlayProto, ViewportSnapshot>>>({});

  const activeTarget = useMemo(
    () => targets.find((t) => t.id === activeTargetId) ?? targets[0],
    [targets, activeTargetId],
  );
  const endpoints = useMemo(
    () => resolveEndpoints(activeTarget, serverInfo),
    [activeTarget, serverInfo],
  );

  const request = activePlayerRequest?.httpBaseUrl === endpoints.httpBaseUrl &&
    activePlayerRequest.app === app && activePlayerRequest.stream === stream
    ? activePlayerRequest
    : null;
  const playbackProps = (protocol: PlayProto) => {
    const selected = request?.protocol === protocol ? request : null;
    const options = selected?.options;
    const playback = protocol === 'httpflv' && !options?.flv
      ? { ...options, flv: defaultFlvMode(snapshot?.audio_config?.codec, options?.tracks) }
      : options;
    const audioIssue = audioPlaybackIssue(protocol, snapshot?.audio_config?.codec, playback);
    let unsupportedHint: string | undefined;
    if (!availablePlayback(protocol, serverInfo)) unsupportedHint = '当前服务未启用该协议';
    else if (audioIssue) unsupportedHint = mediaHint(audioIssue);
    else if (protocol === 'httpflv' && playback?.tracks !== 'audio') unsupportedHint = flvUnsupportedHint;
    return { playback, autoStartNonce: selected?.nonce ?? 0, unsupportedHint };
  };

  useEffect(() => {
    if (request) setCollapsed(false);
  }, [request]);

  const handleViewportState = useCallback((proto: PlayProto, s: ViewportSnapshot) => {
    setStatusMap((prev) => ({ ...prev, [proto]: s }));
  }, []);

  const playing = PLAY_PROTOCOLS.filter((proto) => statusMap[proto]?.playing);
  const anyStarted = playing.length > 0 || PLAY_PROTOCOLS.some((p) => statusMap[p]?.connecting);
  const collapsedSummary = playing.map((proto) => {
    const state = statusMap[proto]!;
    return `${PLAYBACK[proto].label} ${state.resLabel}${state.renderFps == null ? '' : ' @ ' + state.renderFps.toFixed(1) + ' fps'}`;
  }).join(' · ') || '未播放';

  return (
    <div className="rounded-lg bg-[#111114] border border-zinc-800/90 shrink-0">
      {collapsed ? (
        <div className="px-3 py-2 flex items-center justify-between gap-2 text-xs">
          <div className="flex items-center gap-2 mono-num">
            <span className="font-sans font-semibold text-zinc-200">画面预览</span>
            <span className={playing.length ? 'text-emerald-400' : 'text-zinc-400'}>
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
              多协议同框对比 · 切换页面保持播放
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

        {reachable && !streamActive && !anyStarted && !request ? (
          <div className="rounded-md border border-dashed border-zinc-800 bg-zinc-950/60 p-4 text-center space-y-2">
            <div className="text-xs text-zinc-300 font-medium">
              当前流 <span className="mono-num text-sky-300">{app}/{stream}</span> 暂无活动发布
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
            {PLAY_PROTOCOLS.map((protocol) => (
              <PlayerViewport
                key={protocol}
                httpBaseUrl={endpoints.httpBaseUrl}
                app={app}
                stream={stream}
                protocol={protocol}
                preferredVideoCodec={activeVideoCodec}
                showHud={showHud}
                muted={muted || (playing.length > 0 && playing[0] !== protocol)}
                {...playbackProps(protocol)}
                onStateChange={handleViewportState}
              />
            ))}
          </div>
        )}
      </div>
    </div>
  );
}
