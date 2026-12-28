import { useEffect, useMemo, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { Dices, Square } from 'lucide-react';
import { Button, Sheet, SheetContent } from '@/components/ui/primitives';
import { resolveEndpoints } from '@/core/api-client';
import {
  availablePlayback, availablePublish, MAX_REPLAY_GOPS, PLAY_PROTOCOLS, PLAYBACK, mediaUrl, streamHref, validLayer, validSegment,
  type FlvMode, type PlaybackOptions, type PlayProto, type TrackSelection,
} from '@/core/media/media-request';
import { useStudioStore, type DrawerContext } from '@/core/store';
import { flvMode, playbackIssue, playbackMedia } from '@/core/media/audio-codec';
import { mediaHint } from '@/core/media/media-error';
import { cn } from '@/lib/utils';
import { BROWSER_PUBLISH_LABEL, useBrowserPublishStore } from './browser-publish-store';
import { CmafPublishTab } from './CmafPublishTab';
import { CliCommandsTab } from './CliCommandsTab';
import { MoqPublishTab } from './MoqPublishTab';
import { WhipPublishTab } from './WhipPublishTab';

export function StreamDrawer() {
  const drawer = useStudioStore((s) => s.drawer);
  const closeDrawer = useStudioStore((s) => s.closeDrawer);

  return (
    <Sheet open={drawer.open} onOpenChange={(o) => !o && closeDrawer()}>
      <SheetContent
        title="推流 / 拉流"
        subtitle="浏览器推流、CMAF 上传、多协议播放与命令行接入"
      >
        <StreamLaunchPanel
          initialApp={drawer.app}
          initialStream={drawer.stream}
          initialMode={drawer.initialMode}
          onDoneNavigate={closeDrawer}
        />
      </SheetContent>
    </Sheet>
  );
}

export function StreamLaunchPanel({
  initialApp = 'live',
  initialStream = 'camera_01',
  initialMode = 'whip',
  onDoneNavigate,
  onModeChange,
}: {
  initialApp?: string;
  initialStream?: string;
  initialMode?: DrawerContext['initialMode'];
  onModeChange?: (mode: DrawerContext['initialMode']) => void;
  onDoneNavigate?: () => void;
}) {
  const navigate = useNavigate();
  const targets = useStudioStore((s) => s.targets);
  const activeTargetId = useStudioStore((s) => s.activeTargetId);
  const serverInfo = useStudioStore((s) => s.serverInfo);
  const streams = useStudioStore((s) => s.streams);
  const requestStreamPlay = useStudioStore((s) => s.requestStreamPlay);
  const pubState = useBrowserPublishStore();

  const [app, setApp] = useState(initialApp);
  const [stream, setStream] = useState(initialStream);
  const [mode, setMode] = useState(initialMode);

  // Browser Play options
  const [playProto, setPlayProto] = useState<PlayProto>('whep');
  const [tracks, setTracks] = useState<TrackSelection>('auto');
  const [replayGops, setReplayGops] = useState('1');
  const [layer, setLayer] = useState('');
  const [flvOverride, setFlv] = useState<FlvMode>();

  useEffect(() => {
    setApp(initialApp);
    setStream(initialStream);
    setMode(initialMode);
  }, [initialApp, initialStream, initialMode]);

  const activeTarget = useMemo(
    () => targets.find((t) => t.id === activeTargetId) ?? targets[0],
    [targets, activeTargetId],
  );
  const endpoints = useMemo(
    () => resolveEndpoints(activeTarget, serverInfo),
    [activeTarget, serverInfo],
  );

  const existingStream = useMemo(
    () =>
      streams.find((s) => s.meta.key === `${app}/${stream}` && s.lifecycle.state === 'active'),
    [app, stream, streams],
  );

  const validTarget = validSegment(app) && validSegment(stream);
  const media = playbackMedia(existingStream?.snapshot);
  const flv = flvMode(media, { tracks, flv: flvOverride });
  const descriptor = PLAYBACK[playProto];
  const fixedLayer = tracks === 'audio' || !layer ? undefined : layer;
  const validReplay = /^\d+$/.test(replayGops) && Number(replayGops) <= MAX_REPLAY_GOPS;
  const validRid = fixedLayer === undefined || validLayer(fixedLayer);
  const validOptions = (!descriptor.replay || validReplay) && (!descriptor.layer || validRid);
  const playback: PlaybackOptions = {
    tracks, replayGops: descriptor.replay ? Number(replayGops) : undefined,
    layer: descriptor.layer ? fixedLayer : undefined, flv: playProto === 'httpflv' ? flv : undefined,
  };
  const target = { app, stream, httpBaseUrl: endpoints.httpBaseUrl };
  const issue = playbackIssue(playProto, media, playback);
  const supported = availablePlayback(playProto, serverInfo) && !issue;

  const handleNavigateStream = () => {
    onDoneNavigate?.();
    navigate(streamHref(app, stream));
  };

  return (
    <div className="divide-y divide-zinc-800/80 text-xs">
      {pubState.protocol && (
        <div className="px-4 py-2.5 bg-sky-500/10 flex items-center justify-between gap-2">
          <div className="mono-num text-sky-200 truncate">
            ● 浏览器 {BROWSER_PUBLISH_LABEL[pubState.protocol]} 推流 <b>{pubState.app}/{pubState.stream}</b> ({pubState.stateLabel})
          </div>
          <Button key={pubState.attemptId} size="xs" variant="danger" onClick={() => void pubState.finishCurrent()}>
            <Square className="w-3 h-3" />
            <span>停止推流</span>
          </Button>
        </div>
      )}

      <div className="p-4 bg-zinc-950/50 space-y-3">
        <div className="grid grid-cols-12 gap-2.5 items-end">
          <div className="col-span-4">
            <label className="block text-[11px] text-zinc-400 mb-1">App</label>
            <input
              value={app}
              onChange={(e) => setApp(e.target.value)}
              className="w-full h-8 px-2.5 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-100 mono-num focus:outline-none focus:border-sky-500"
            />
          </div>
          <div className="col-span-5">
            <label className="block text-[11px] text-zinc-400 mb-1">Stream</label>
            <div className="flex">
              <input
                value={stream}
                onChange={(e) => setStream(e.target.value)}
                className="w-full h-8 px-2.5 rounded-l-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-100 mono-num focus:outline-none focus:border-sky-500 min-w-0"
              />
              <button
                onClick={() => setStream(`cam_${Math.floor(10 + Math.random() * 89)}`)}
                title="随机流名"
                className="h-8 px-2 bg-zinc-900 border border-l-0 border-zinc-800 rounded-r-md text-zinc-400 hover:text-zinc-200 cursor-pointer"
              >
                <Dices className="w-3.5 h-3.5" />
              </button>
            </div>
          </div>
          <div className="col-span-3">
            <div
              className={cn(
                'h-8 px-2 rounded-md border flex items-center justify-center gap-1.5 text-[11px] mono-num',
                existingStream
                  ? 'bg-orange-500/10 border-orange-500/30 text-orange-300'
                  : 'bg-emerald-500/10 border-emerald-500/25 text-emerald-400',
              )}
            >
              <span>●</span>
              <span>{existingStream ? '推流中' : '空闲'}</span>
            </div>
          </div>
        </div>

        <div className="grid grid-cols-3 sm:grid-cols-5 gap-1 p-1 rounded-md bg-zinc-950 border border-zinc-800">
          {(
            [
              ['whip', 'WHIP 推流'],
              ['moq', 'MoQ 推流'],
              ['cmaf', 'CMAF 推流'],
              ['play', '浏览器拉流'],
              ['cli', '命令行 / OBS'],
            ] as const
          ).map(([k, label]) => (
            <button
              key={k}
              onClick={() => { setMode(k); onModeChange?.(k); }}
              className={cn(
                'py-1.5 rounded font-medium transition cursor-pointer',
                mode === k
                  ? 'bg-zinc-800 text-zinc-100 shadow-xs'
                  : 'text-zinc-400 hover:text-zinc-200',
              )}
            >
              {label}
            </button>
          ))}
        </div>
      </div>

      {!validTarget && (
        <p className="p-4 text-amber-300">请输入有效的应用名和流名，每项对应一个路径段。</p>
      )}
      {validTarget && mode === 'whip' && (
        <WhipPublishTab
          enabled={availablePublish('whip', serverInfo)}
          app={app}
          stream={stream}
          httpBaseUrl={endpoints.httpBaseUrl}
          onOpenStream={handleNavigateStream}
        />
      )}

      {validTarget && mode === 'moq' && (
        <MoqPublishTab
          app={app}
          stream={stream}
          httpBaseUrl={endpoints.httpBaseUrl}
          webtransportUrl={endpoints.moqWebTransportUrl}
          certHashPreview={endpoints.moqCertHashes[0]}
          onOpenStream={handleNavigateStream}
        />
      )}

      {validTarget && mode === 'cmaf' && (
        <CmafPublishTab target={target} enabled={availablePublish('cmaf', serverInfo)}
          onOpenStream={handleNavigateStream} />
      )}

      {validTarget && mode === 'play' && (
        <div className="p-4 space-y-3.5">
          <div className="grid grid-cols-3 gap-2">
            {PLAY_PROTOCOLS.map((proto) => {
              const enabled = availablePlayback(proto, serverInfo);
              return (
                <button type="button" key={proto} aria-pressed={playProto === proto}
                  disabled={!enabled} onClick={() => setPlayProto(proto)}
                  className={cn('rounded-lg border px-2.5 py-2 text-left transition disabled:opacity-50',
                    playProto === proto ? 'border-sky-500/70 bg-sky-500/10' : 'border-zinc-800 bg-zinc-950 hover:border-zinc-600')}>
                  <span className="block font-semibold text-zinc-100">{PLAYBACK[proto].label}</span>
                  <span className="text-[10px] text-zinc-400">{enabled ? PLAYBACK[proto].hint : '服务未启用'}</span>
                </button>
              );
            })}
          </div>

          <div className="p-3 rounded-lg bg-zinc-950 border border-zinc-800 space-y-2.5">
            <label className="flex items-center justify-between gap-2 text-zinc-300">
              轨道
              <select
                value={tracks}
                onChange={(e) => setTracks(e.target.value as TrackSelection)}
                className="rounded border border-zinc-700 bg-zinc-900 px-2 py-1"
              >
                <option value="auto">自动</option>
                <option value="audio">仅音频</option>
                <option value="video">仅视频</option>
              </select>
            </label>
            {descriptor.layer && (
              <>
                {descriptor.replay && <label className="flex items-center justify-between gap-2 text-zinc-300">
                  回放 GOP 数量（0 仅直播，最多 {MAX_REPLAY_GOPS}）
                  <input
                    inputMode="numeric"
                    value={replayGops}
                    onChange={(e) => setReplayGops(e.target.value)}
                    className="w-16 rounded border border-zinc-700 bg-zinc-900 px-2 py-1"
                  />
                </label>}
                {tracks !== 'audio' && (
                  <label className="flex items-center justify-between gap-2 text-zinc-300">
                    视频层 RID（区分大小写）
                    <input
                      value={layer}
                      onChange={(e) => setLayer(e.target.value)}
                      placeholder="留空自动选择"
                      className="w-32 rounded border border-zinc-700 bg-zinc-900 px-2 py-1"
                    />
                  </label>
                )}
                {playProto === 'httpflv' && (
                  <label className="flex items-center justify-between gap-2 text-zinc-300">
                    FLV 封装
                    <select
                      value={flv}
                      onChange={(e) => setFlv(e.target.value as FlvMode)}
                      className="rounded border border-zinc-700 bg-zinc-900 px-2 py-1"
                    >
                      <option value="enhanced">Enhanced</option>
                      <option value="standard">Standard</option>
                      <option value="enhanced-modex">Enhanced + ModEx</option>
                    </select>
                  </label>
                )}
              </>
            )}

            <div className="p-2 rounded bg-zinc-900/90 border border-zinc-800 text-[11px] mono-num text-sky-300 break-all">
              {playProto === 'moq'
                ? `WT ${endpoints.moqWebTransportUrl} · yams/${app}/${stream}`
                : validOptions
                  ? `${playProto === 'whep' ? 'POST' : 'GET'} ${mediaUrl(playProto, target, playback)}`
                  : '请输入有效的 GOP 数量和视频层 RID'}
            </div>
            {issue && <p role="status" className="text-amber-300">{mediaHint(issue)}</p>}
          </div>

          <div className="flex gap-2">
            <Button
              className="flex-1"
              size="md"
              variant="primary"
              disabled={!supported || !validOptions}
              onClick={() => {
                requestStreamPlay({
                  app,
                  stream,
                  protocol: playProto,
                  options: playback,
                });
                handleNavigateStream();
              }}
            >
              在流详情页播放
            </Button>
            <Button
              size="md"
              variant="secondary"
              disabled={!supported || !validOptions}
              onClick={() => {
                onDoneNavigate?.();
                const params = new URLSearchParams({ app, stream, protocol: playProto, tracks });
                if (validOptions && playback.layer) params.set('layer', playback.layer);
                if (validOptions && descriptor.replay) params.set('replayGops', replayGops);
                if (playProto === 'httpflv') params.set('flv', flv);
                navigate(`/compare?${params}`);
              }}
            >
              加入协议对比
            </Button>
          </div>
        </div>
      )}

      {validTarget && mode === 'cli' && (
        <CliCommandsTab
          serverInfo={serverInfo}
          media={media}
          playback={validReplay && validRid ? { tracks, replayGops: Number(replayGops), layer: fixedLayer, flv } : { tracks }}
          app={app}
          stream={stream}
          endpoints={endpoints}
          onOpenStream={handleNavigateStream}
        />
      )}
    </div>
  );
}
