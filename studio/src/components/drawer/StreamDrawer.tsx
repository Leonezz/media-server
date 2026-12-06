import { useEffect, useMemo, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { Dices, Square } from 'lucide-react';
import { Button, Sheet, SheetContent } from '@/components/ui/primitives';
import { resolveEndpoints } from '@/core/api-client';
import { useStudioStore } from '@/core/store';
import { cn } from '@/lib/utils';
import { useBrowserPublishStore } from './browser-publish-store';
import { CliCommandsTab } from './CliCommandsTab';
import { MoqPublishTab } from './MoqPublishTab';
import { WhipPublishTab } from './WhipPublishTab';

export { useBrowserPublishStore } from './browser-publish-store';

export function StreamDrawer() {
  const drawer = useStudioStore((s) => s.drawer);
  const closeDrawer = useStudioStore((s) => s.closeDrawer);

  return (
    <Sheet open={drawer.open} onOpenChange={(o) => !o && closeDrawer()}>
      <SheetContent
        title="推流 / 拉流"
        subtitle="发起浏览器 WHIP / MoQ 推流、WHEP / MoQ / HTTP-FLV 拉流，或生成 FFmpeg / OBS 参数化接入指令"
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
}: {
  initialApp?: string;
  initialStream?: string;
  initialMode?: 'whip' | 'moq' | 'play' | 'cli';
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
  const [mode, setMode] = useState<'whip' | 'moq' | 'play' | 'cli'>(initialMode);

  // Browser Play options
  const [playProto, setPlayProto] = useState<'whep' | 'moq' | 'httpflv'>('whep');
  const [gopCnt, setGopCnt] = useState<number>(1);
  const [videoOnly, setVideoOnly] = useState(false);
  const [audioOnly, setAudioOnly] = useState(false);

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

  const flvPreviewUrl = useMemo(() => {
    const q = new URLSearchParams();
    q.set('backtrackGopCnt', String(gopCnt));
    if (videoOnly) q.set('videoOnly', 'true');
    if (audioOnly) q.set('audioOnly', 'true');
    return `${endpoints.httpBaseUrl}/live_stream/v1/${app}/${stream}.flv?${q.toString()}`;
  }, [app, audioOnly, endpoints.httpBaseUrl, gopCnt, stream, videoOnly]);

  const handleNavigateStream = () => {
    onDoneNavigate?.();
    navigate(`/streams/${app}/${stream}`);
  };

  return (
    <div className="divide-y divide-zinc-800/80 text-xs">
      {pubState.active && (
        <div className="px-4 py-2.5 bg-sky-500/10 flex items-center justify-between gap-2">
          <div className="mono-num text-sky-200 truncate">
            ● 正在浏览器推流: <b>{pubState.app}/{pubState.stream}</b> ({pubState.stateLabel})
          </div>
          <Button size="xs" variant="danger" onClick={() => void pubState.stopCurrent()}>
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
              onChange={(e) => setApp(e.target.value.trim() || 'live')}
              className="w-full h-8 px-2.5 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-100 mono-num focus:outline-none focus:border-sky-500"
            />
          </div>
          <div className="col-span-5">
            <label className="block text-[11px] text-zinc-400 mb-1">Stream</label>
            <div className="flex">
              <input
                value={stream}
                onChange={(e) => setStream(e.target.value.trim())}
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

        <div className="grid grid-cols-4 gap-1 p-1 rounded-md bg-zinc-950 border border-zinc-800">
          {(
            [
              ['whip', 'WHIP 推流'],
              ['moq', 'MoQ 推流'],
              ['play', '浏览器拉流'],
              ['cli', '命令行 / OBS'],
            ] as const
          ).map(([k, label]) => (
            <button
              key={k}
              onClick={() => setMode(k)}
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

      {mode === 'whip' && (
        <WhipPublishTab
          app={app}
          stream={stream}
          httpBaseUrl={endpoints.httpBaseUrl}
          onOpenStream={handleNavigateStream}
        />
      )}

      {mode === 'moq' && (
        <MoqPublishTab
          app={app}
          stream={stream}
          httpBaseUrl={endpoints.httpBaseUrl}
          webtransportUrl={endpoints.moqWebTransportUrl}
          certHashPreview={endpoints.moqCertHashes[0]}
          onOpenStream={handleNavigateStream}
        />
      )}

      {mode === 'play' && (
        <div className="p-4 space-y-3.5">
          <div className="grid grid-cols-3 gap-2">
            <div
              onClick={() => setPlayProto('whep')}
              className={cn(
                'p-3 rounded-lg border cursor-pointer',
                playProto === 'whep'
                  ? 'border-sky-500/60 bg-sky-500/10'
                  : 'border-zinc-800 bg-zinc-950/60',
              )}
            >
              <div className="flex items-center justify-between">
                <span className="font-semibold text-zinc-100">WebRTC WHEP</span>
                <span className="text-[10px] mono-num text-sky-300">UDP</span>
              </div>
              <p className="text-[11px] text-zinc-400 mt-1">
                超低延迟播放，支持观察 NACK 重传与 PLI 恢复
              </p>
            </div>

            <div
              onClick={() => setPlayProto('moq')}
              className={cn(
                'p-3 rounded-lg border cursor-pointer',
                playProto === 'moq'
                  ? 'border-violet-500/60 bg-violet-500/10'
                  : 'border-zinc-800 bg-zinc-950/60',
              )}
            >
              <div className="flex items-center justify-between">
                <span className="font-semibold text-zinc-100">MoQ (QUIC)</span>
                <span className="text-[10px] mono-num text-violet-300">WT/H3</span>
              </div>
              <p className="text-[11px] text-zinc-400 mt-1">
                IETF MOQT + MSF + LOC，GOP 独立流分发不队头阻塞
              </p>
            </div>

            <div
              onClick={() => setPlayProto('httpflv')}
              className={cn(
                'p-3 rounded-lg border cursor-pointer',
                playProto === 'httpflv'
                  ? 'border-teal-500/60 bg-teal-500/10'
                  : 'border-zinc-800 bg-zinc-950/60',
              )}
            >
              <div className="flex items-center justify-between">
                <span className="font-semibold text-zinc-100">HTTP-FLV</span>
                <span className="text-[10px] mono-num text-teal-300">TCP</span>
              </div>
              <p className="text-[11px] text-zinc-400 mt-1">
                支持配置 GOP 回溯数验证首屏秒开
              </p>
            </div>
          </div>

          <div className="p-3 rounded-lg bg-zinc-950 border border-zinc-800 space-y-2.5">
            {playProto === 'httpflv' && (
              <div className="flex items-center justify-between gap-2">
                <span className="text-zinc-300">
                  GOP 回溯数 (<code className="text-teal-300 mono-num">backtrackGopCnt</code>)
                </span>
                <div className="flex gap-1 mono-num">
                  {[0, 1, 2].map((n) => (
                    <button
                      key={n}
                      onClick={() => setGopCnt(n)}
                      className={cn(
                        'px-2 py-0.5 rounded border text-[11px] cursor-pointer',
                        gopCnt === n
                          ? 'bg-teal-500/20 border-teal-500/40 text-teal-300'
                          : 'bg-zinc-900 border-zinc-800 text-zinc-400',
                      )}
                    >
                      {n === 1 ? '1 (默认)' : n}
                    </button>
                  ))}
                </div>
              </div>
            )}

            <div className="flex items-center justify-between">
              <span className="text-zinc-400">轨道过滤</span>
              <div className="flex gap-3 mono-num text-zinc-300">
                <label className="flex items-center gap-1.5 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={videoOnly}
                    onChange={(e) => {
                      setVideoOnly(e.target.checked);
                      if (e.target.checked) setAudioOnly(false);
                    }}
                  />
                  <span>videoOnly</span>
                </label>
                <label className="flex items-center gap-1.5 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={audioOnly}
                    onChange={(e) => {
                      setAudioOnly(e.target.checked);
                      if (e.target.checked) setVideoOnly(false);
                    }}
                  />
                  <span>audioOnly</span>
                </label>
              </div>
            </div>

            <div className="p-2 rounded bg-zinc-900/90 border border-zinc-800 text-[11px] mono-num text-sky-300 truncate">
              {playProto === 'whep'
                ? `POST ${endpoints.httpBaseUrl}/webrtc/v1/whep/${app}/${stream}`
                : playProto === 'moq'
                  ? `WT ${endpoints.moqWebTransportUrl}/${app}/${stream}`
                  : `GET ${flvPreviewUrl}`}
            </div>
          </div>

          <div className="flex gap-2">
            <Button
              className="flex-1"
              size="md"
              variant="primary"
              onClick={() => {
                requestStreamPlay({
                  app,
                  stream,
                  protocol: playProto,
                  backtrackGopCnt: gopCnt,
                  videoOnly,
                  audioOnly,
                });
                handleNavigateStream();
              }}
            >
              在流详情页播放
            </Button>
            <Button
              size="md"
              variant="secondary"
              onClick={() => {
                onDoneNavigate?.();
                navigate(`/compare?app=${encodeURIComponent(app)}&stream=${encodeURIComponent(stream)}`);
              }}
            >
              加入协议对比
            </Button>
          </div>
        </div>
      )}

      {mode === 'cli' && (
        <CliCommandsTab
          app={app}
          stream={stream}
          endpoints={endpoints}
          onOpenStream={handleNavigateStream}
        />
      )}
    </div>
  );
}
