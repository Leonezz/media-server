import { useEffect, useMemo, useRef, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { create } from 'zustand';
import { Check, Copy, Dices, Square } from 'lucide-react';
import { Button, Sheet, SheetContent } from '@/components/ui/primitives';
import { LocalWhipPublisherPanel } from '@/components/shared/LocalWhipPublisherPanel';
import { resolveEndpoints } from '@/core/api-client';
import { startWhipPublish, type WhipSessionHandle } from '@/core/media-clients';
import { ringSeriesStore } from '@/core/ring-series';
import { useStudioStore } from '@/core/store';
import { createSyntheticTestSource, type SyntheticTestSourceHandle } from '@/core/test-source';
import type { LocalWhipStatsSnapshot } from '@/types/observability';
import { cn } from '@/lib/utils';
import { ConnectionSteps } from './ConnectionSteps';

// Persist active browser WHIP publish session across drawer open/close
interface ActiveBrowserPublishState {
  active: boolean;
  app: string;
  stream: string;
  stateLabel: string;
  sessionId: string | null;
  etag: string | null;
  previewStream: MediaStream | null;
  localStats: LocalWhipStatsSnapshot | null;
  setMaxBitrateFn: ((kbps: number) => Promise<void>) | null;
  stopFn: (() => Promise<void>) | null;
  setPublish: (next: Partial<ActiveBrowserPublishState>) => void;
  stopCurrent: () => Promise<void>;
}

export const useBrowserPublishStore = create<ActiveBrowserPublishState>((set, get) => ({
  active: false,
  app: 'live',
  stream: 'camera_01',
  stateLabel: '待命',
  sessionId: null,
  etag: null,
  previewStream: null,
  localStats: null,
  setMaxBitrateFn: null,
  stopFn: null,
  setPublish: (next) => set((s) => ({ ...s, ...next })),
  stopCurrent: async () => {
    const fn = get().stopFn;
    set({
      active: false,
      stateLabel: '待命',
      sessionId: null,
      etag: null,
      previewStream: null,
      localStats: null,
      setMaxBitrateFn: null,
      stopFn: null,
    });
    if (fn) await fn();
  },
}));

type WhipResPreset = '1080p30' | '720p60' | '720p30' | '540p30' | '360p30' | '360p15';
type CliKind =
  | 'rtmp_pub'
  | 'rtsp_tcp'
  | 'rtsp_udp'
  | 'obs'
  | 'rtsp_play'
  | 'rtmp_play'
  | 'httpflv_play';
type CliSourceKind = 'lavfi' | 'mp4' | 'camera';
type CliResolution = '1920x1080' | '1280x720' | '960x540' | '640x360';
type CliProfile = 'baseline' | 'main' | 'high';
type CliAudioSpec = 'aac_128k' | 'aac_64k_mono' | 'none';

const CLI_PRESETS: Array<{
  label: string;
  res: CliResolution;
  fps: 60 | 30 | 25 | 15;
  kbps: number;
  profile: CliProfile;
  gopSec: 1 | 2 | 4;
}> = [
  { label: '1080p60 · 4M', res: '1920x1080', fps: 60, kbps: 4000, profile: 'high', gopSec: 1 },
  { label: '720p30 · 1.5M (推荐)', res: '1280x720', fps: 30, kbps: 1500, profile: 'baseline', gopSec: 1 },
  { label: '540p25 · 1M', res: '960x540', fps: 25, kbps: 1000, profile: 'baseline', gopSec: 2 },
  { label: '360p15 · 500k', res: '640x360', fps: 15, kbps: 500, profile: 'baseline', gopSec: 2 },
];

function parseWhipPreset(preset: WhipResPreset): [number, number, number] {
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

export function StreamDrawer() {
  const drawer = useStudioStore((s) => s.drawer);
  const closeDrawer = useStudioStore((s) => s.closeDrawer);

  return (
    <Sheet open={drawer.open} onOpenChange={(o) => !o && closeDrawer()}>
      <SheetContent
        title="推流 / 拉流"
        subtitle="发起浏览器 WHIP 推流、WHEP/HTTP-FLV 拉流，或生成 FFmpeg / OBS 参数化接入指令"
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
  initialMode?: 'whip' | 'play' | 'cli';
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
  const [mode, setMode] = useState<'whip' | 'play' | 'cli'>(initialMode);

  // WHIP options
  const [sourceKind, setSourceKind] = useState<'test' | 'camera' | 'screen' | 'file'>('test');
  const [resPreset, setResPreset] = useState<WhipResPreset>('720p30');
  const [maxKbps, setMaxKbps] = useState<number>(1500);
  const [localFile, setLocalFile] = useState<File | null>(null);
  const [whipError, setWhipError] = useState<string | null>(null);
  const [whipBusy, setWhipBusy] = useState(false);

  // Browser Play options
  const [playProto, setPlayProto] = useState<'whep' | 'httpflv'>('whep');
  const [gopCnt, setGopCnt] = useState<number>(1);
  const [videoOnly, setVideoOnly] = useState(false);
  const [audioOnly, setAudioOnly] = useState(false);

  // CLI / OBS parameterized options
  const [cliKind, setCliKind] = useState<CliKind>('rtmp_pub');
  const [cliSource, setCliSource] = useState<CliSourceKind>('lavfi');
  const [cliFilePath, setCliFilePath] = useState('./sample.mp4');
  const [cliRes, setCliRes] = useState<CliResolution>('1280x720');
  const [cliFps, setCliFps] = useState<60 | 30 | 25 | 15>(30);
  const [cliKbps, setCliKbps] = useState<number>(1500);
  const [cliProfile, setCliProfile] = useState<CliProfile>('baseline');
  const [cliGopSec, setCliGopSec] = useState<1 | 2 | 4>(1);
  const [cliAudio, setCliAudio] = useState<CliAudioSpec>('aac_128k');
  const [cliPlayLowDelay, setCliPlayLowDelay] = useState(true);
  const [copied, setCopied] = useState(false);
  const [listenSinceMs, setListenSinceMs] = useState(() => Date.now());

  const previewVideoRef = useRef<HTMLVideoElement | null>(null);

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

  useEffect(() => {
    const el = previewVideoRef.current;
    if (!el) return;
    if (pubState.previewStream) {
      el.srcObject = pubState.previewStream;
      void el.play().catch(() => {});
    } else {
      el.srcObject = null;
    }
  }, [pubState.previewStream]);

  const handleStartWhip = async () => {
    setWhipError(null);
    setWhipBusy(true);
    let synthHandle: SyntheticTestSourceHandle | null = null;
    let fileVideoEl: HTMLVideoElement | null = null;
    let rawStream: MediaStream | null = null;

    try {
      await pubState.stopCurrent();
      const [width, height, fps] = parseWhipPreset(resPreset);

      if (sourceKind === 'test') {
        synthHandle = createSyntheticTestSource({
          width,
          height,
          fps,
          label: `${app}/${stream}`,
        });
        rawStream = synthHandle.stream;
      } else if (sourceKind === 'camera') {
        rawStream = await navigator.mediaDevices.getUserMedia({
          video: { width, height, frameRate: fps },
          audio: true,
        });
      } else if (sourceKind === 'screen') {
        rawStream = await navigator.mediaDevices.getDisplayMedia({
          video: { frameRate: fps },
          audio: true,
        });
      } else {
        if (!localFile) throw new Error('请先选择本地 MP4 / WebM 视频文件');
        fileVideoEl = document.createElement('video');
        fileVideoEl.src = URL.createObjectURL(localFile);
        fileVideoEl.loop = true;
        fileVideoEl.muted = true;
        await fileVideoEl.play();
        rawStream = (fileVideoEl as any).captureStream
          ? (fileVideoEl as any).captureStream(fps)
          : (fileVideoEl as any).mozCaptureStream(fps);
      }

      if (!rawStream) throw new Error('无法获取媒体流');

      const whipHandle: WhipSessionHandle = await startWhipPublish({
        httpBaseUrl: endpoints.httpBaseUrl,
        app,
        stream,
        mediaStream: rawStream,
        maxBitrateKbps: maxKbps,
        onStateChange: (st) => {
          useBrowserPublishStore.getState().setPublish({ stateLabel: st });
        },
        onStats: (stats) => {
          useBrowserPublishStore.getState().setPublish({ localStats: stats });
          const tsSec = stats.sampledAtMs / 1000;
          ringSeriesStore.record(`local_whip:${app}/${stream}`, tsSec, {
            video_kbps: stats.videoBitrateKbps,
            target_kbps: stats.targetBitrateKbps,
            bwe_kbps: stats.availableOutgoingBitrateKbps,
            encode_fps: stats.encodeFps,
            capture_fps: stats.captureFps,
          });
        },
      });

      pubState.setPublish({
        active: true,
        app,
        stream,
        stateLabel: '推流中',
        sessionId: whipHandle.sessionId,
        etag: whipHandle.etag,
        previewStream: rawStream,
        setMaxBitrateFn: whipHandle.setMaxBitrateKbps,
        stopFn: async () => {
          await whipHandle.stop();
          synthHandle?.stop();
          if (fileVideoEl) {
            fileVideoEl.pause();
            URL.revokeObjectURL(fileVideoEl.src);
          }
          for (const t of rawStream?.getTracks() ?? []) t.stop();
        },
      });
    } catch (err) {
      synthHandle?.stop();
      for (const t of rawStream?.getTracks() ?? []) t.stop();
      setWhipError(err instanceof Error ? err.message : String(err));
    } finally {
      setWhipBusy(false);
    }
  };

  const isPublishCli =
    cliKind === 'rtmp_pub' || cliKind === 'rtsp_tcp' || cliKind === 'rtsp_udp';
  const isPlayCli =
    cliKind === 'rtsp_play' || cliKind === 'rtmp_play' || cliKind === 'httpflv_play';

  const flvPreviewUrl = useMemo(() => {
    const q = new URLSearchParams();
    q.set('backtrackGopCnt', String(gopCnt));
    if (videoOnly) q.set('videoOnly', 'true');
    if (audioOnly) q.set('audioOnly', 'true');
    return `${endpoints.httpBaseUrl}/live_stream/v1/${app}/${stream}.flv?${q.toString()}`;
  }, [app, audioOnly, endpoints.httpBaseUrl, gopCnt, stream, videoOnly]);

  const cliText = useMemo(() => {
    const gopFrames = cliFps * cliGopSec;
    const bufKbps = cliKbps * 2;
    const [resW, resH] = cliRes.split('x');

    let inputClause = '';
    if (cliSource === 'lavfi') {
      // IMPORTANT: In FFmpeg, `-re` only applies to the immediately following `-i`.
      // Omitting `-re` on the second `lavfi` input (`sine`) causes PCM audio to run at ~5000x
      // CPU speed and overflow FFmpeg 7.x's scheduler queue with `-28 (No space left on device)`.
      const videoIn = `-re -f lavfi -i "testsrc2=size=${cliRes}:rate=${cliFps}"`;
      const audioIn =
        cliAudio === 'none'
          ? ''
          : ` \\\n  -re -f lavfi -i "sine=frequency=1000:sample_rate=48000"`;
      inputClause = `${videoIn}${audioIn}`;
    } else if (cliSource === 'mp4') {
      const safePath = cliFilePath.trim() || './sample.mp4';
      inputClause = `-re -stream_loop -1 -i "${safePath}" \\\n  -vf "scale=${resW}:${resH},fps=${cliFps}"`;
    } else {
      const devSpec = cliAudio === 'none' ? '0:none' : '0:0';
      inputClause = `-f avfoundation -framerate ${cliFps} -video_size ${cliRes} -i "${devSpec}"`;
    }

    const videoEnc = `-c:v libx264 -pix_fmt yuv420p -preset ultrafast -profile:v ${cliProfile} -tune zerolatency \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames} -keyint_min ${gopFrames} -sc_threshold 0`;

    const audioEnc =
      cliAudio === 'none'
        ? '-an'
        : cliAudio === 'aac_64k_mono'
          ? '-c:a aac -ar 44100 -ac 1 -b:a 64k'
          : '-c:a aac -ar 48000 -ac 2 -b:a 128k';

    const playFlags = cliPlayLowDelay ? '-fflags nobuffer -flags low_delay -framedrop ' : '';

    switch (cliKind) {
      case 'rtmp_pub':
        return [
          `ffmpeg ${inputClause} \\`,
          `  ${videoEnc} \\`,
          `  ${audioEnc} \\`,
          `  -f flv "rtmp://${endpoints.host}:${endpoints.rtmpPort}/${app}/${stream}"`,
        ].join('\n');
      case 'rtsp_tcp':
        return [
          `ffmpeg ${inputClause} \\`,
          `  ${videoEnc} \\`,
          `  ${audioEnc} \\`,
          `  -f rtsp -rtsp_transport tcp "rtsp://${endpoints.host}:${endpoints.rtspPort}/${app}/${stream}"`,
        ].join('\n');
      case 'rtsp_udp':
        return [
          `ffmpeg ${inputClause} \\`,
          `  ${videoEnc} \\`,
          `  ${audioEnc} \\`,
          `  -f rtsp -rtsp_transport udp "rtsp://${endpoints.host}:${endpoints.rtspPort}/${app}/${stream}"`,
        ].join('\n');
      case 'obs':
        return [
          `[OBS -> 设置 -> 直播 (RTMP)]`,
          `服务      : 自定义`,
          `服务器    : rtmp://${endpoints.host}:${endpoints.rtmpPort}/${app}`,
          `串流密钥  : ${stream}`,
          ``,
          `[OBS -> 设置 -> 直播 (WHIP 超低延迟)]`,
          `服务      : WHIP`,
          `服务器    : ${endpoints.httpBaseUrl}/webrtc/v1/whip/${app}/${stream}`,
          `兼容参数式: ${endpoints.httpBaseUrl}/webrtc/v1/whip?app=${app}&stream=${stream}`,
          ``,
          `[推荐编码参数 (${cliRes.replace('x', '×')} @ ${cliFps}fps)]`,
          `编码器    : x264 | 码率控制: CBR ${cliKbps} Kbps | 关键帧间隔: ${cliGopSec} s`,
          `CPU 预设  : ultrafast | 配置 (Profile): ${cliProfile} | 微调 (Tune): zerolatency (B帧=0)`,
        ].join('\n');
      case 'rtsp_play':
        return `ffplay -rtsp_transport tcp ${playFlags}"rtsp://${endpoints.host}:${endpoints.rtspPort}/${app}/${stream}"`;
      case 'rtmp_play':
        return `ffplay ${playFlags}"rtmp://${endpoints.host}:${endpoints.rtmpPort}/${app}/${stream}"`;
      case 'httpflv_play':
        return `ffplay ${playFlags}"${endpoints.httpBaseUrl}/live_stream/v1/${app}/${stream}.flv?backtrackGopCnt=1"`;
    }
  }, [
    app,
    cliAudio,
    cliFilePath,
    cliFps,
    cliGopSec,
    cliKbps,
    cliKind,
    cliPlayLowDelay,
    cliProfile,
    cliRes,
    cliSource,
    endpoints,
    stream,
  ]);

  return (
    <div className="divide-y divide-zinc-800/80 text-xs">
      {/* Active Browser WHIP Banner (if already publishing) */}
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

      {/* Stream Target Bar */}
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

        {/* Mode Sub-Tabs */}
        <div className="grid grid-cols-3 gap-1 p-1 rounded-md bg-zinc-950 border border-zinc-800">
          {(
            [
              ['whip', 'WHIP 推流'],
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

      {/* ==================== Mode 1: WHIP Publish ==================== */}
      {mode === 'whip' && (
        <div className="p-4 space-y-3.5">
          <div className="grid grid-cols-2 sm:grid-cols-4 gap-2">
            {(
              [
                ['test', '测试源', '彩条 + 毫秒表'],
                ['camera', '摄像头', '音视频设备'],
                ['screen', '屏幕共享', '桌面窗口'],
                ['file', '本地文件', 'MP4 循环推'],
              ] as const
            ).map(([k, title, sub]) => (
              <button
                key={k}
                onClick={() => setSourceKind(k)}
                className={cn(
                  'p-2 rounded-md border text-left cursor-pointer',
                  sourceKind === k
                    ? 'border-sky-500/60 bg-sky-500/10 text-zinc-100'
                    : 'border-zinc-800 bg-zinc-950/60 text-zinc-400 hover:text-zinc-200',
                )}
              >
                <div className="font-semibold text-xs">{title}</div>
                <div className="text-[10px] text-zinc-500 mt-0.5">{sub}</div>
              </button>
            ))}
          </div>

          {sourceKind === 'file' && (
            <input
              type="file"
              accept="video/*"
              onChange={(e) => setLocalFile(e.target.files?.[0] ?? null)}
              className="block w-full text-xs text-zinc-300 file:mr-3 file:px-2.5 file:py-1 file:rounded file:border-0 file:bg-zinc-800 file:text-zinc-200"
            />
          )}

          {/* Local Preview */}
          <div className="relative rounded-lg overflow-hidden border border-zinc-800 bg-black aspect-video max-h-[190px] w-full flex items-center justify-center">
            <video
              ref={previewVideoRef}
              muted
              playsInline
              className={cn('w-full h-full object-contain', !pubState.previewStream && 'hidden')}
            />
            {!pubState.previewStream && (
              <div className="text-center space-y-1 p-4">
                <div className="text-zinc-300 font-medium">
                  {sourceKind === 'test'
                    ? '点击下方「开始推流」将自动合成 SMPTE 彩条 + 毫秒跳表 + 1kHz 同步音'
                    : '点击「开始推流」采集设备并推送至 YAMS'}
                </div>
                <div className="text-[11px] text-sky-400 mono-num">
                  POST {endpoints.httpBaseUrl}/webrtc/v1/whip/{app}/{stream}
                </div>
              </div>
            )}
            <div className="absolute top-2 right-2 px-2 py-0.5 rounded bg-zinc-950/85 border border-zinc-800 text-[11px] mono-num text-zinc-200">
              {pubState.active ? `● ${pubState.stateLabel}` : '待命'}
            </div>
          </div>

          <div className="grid grid-cols-2 gap-2.5">
            <div>
              <label className="block text-[11px] text-zinc-400 mb-1">分辨率与帧率</label>
              <select
                value={resPreset}
                onChange={(e) => setResPreset(e.target.value as WhipResPreset)}
                className="w-full h-8 px-2 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num"
              >
                <option value="1080p30">1920×1080 @ 30 fps</option>
                <option value="720p60">1280×720 @ 60 fps</option>
                <option value="720p30">1280×720 @ 30 fps</option>
                <option value="540p30">960×540 @ 30 fps</option>
                <option value="360p30">640×360 @ 30 fps</option>
                <option value="360p15">640×360 @ 15 fps</option>
              </select>
            </div>
            <div>
              <label className="block text-[11px] text-zinc-400 mb-1">码率上限 (实时生效)</label>
              <select
                value={maxKbps}
                onChange={(e) => {
                  const next = Number(e.target.value);
                  setMaxKbps(next);
                  if (pubState.active && pubState.setMaxBitrateFn) {
                    void pubState.setMaxBitrateFn(next);
                  }
                }}
                className="w-full h-8 px-2 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num"
              >
                <option value={6000}>6,000 kbps</option>
                <option value={4000}>4,000 kbps</option>
                <option value={2500}>2,500 kbps</option>
                <option value={1500}>1,500 kbps</option>
                <option value={1000}>1,000 kbps</option>
                <option value={500}>500 kbps</option>
              </select>
            </div>
          </div>

          {pubState.active && pubState.localStats && (
            <LocalWhipPublisherPanel stats={pubState.localStats} compact />
          )}

          {whipError && (
            <div className="p-2.5 rounded bg-rose-500/15 border border-rose-500/40 text-rose-300 mono-num">
              {whipError}
            </div>
          )}

          <div className="flex gap-2">
            {pubState.active && pubState.app === app && pubState.stream === stream ? (
              <>
                <Button
                  className="flex-1"
                  variant="danger"
                  onClick={() => void pubState.stopCurrent()}
                >
                  停止推流 (DELETE)
                </Button>
                <Button
                  variant="primary"
                  onClick={() => {
                    onDoneNavigate?.();
                    navigate(`/streams/${app}/${stream}`);
                  }}
                >
                  查看流详情 →
                </Button>
              </>
            ) : (
              <Button
                className="w-full"
                size="md"
                variant="primary"
                disabled={whipBusy || !stream}
                onClick={() => void handleStartWhip()}
              >
                {whipBusy ? '正在协商 WHIP SDP…' : '开始推流'}
              </Button>
            )}
          </div>
        </div>
      )}

      {/* ==================== Mode 2: Browser Play ==================== */}
      {mode === 'play' && (
        <div className="p-4 space-y-3.5">
          <div className="grid grid-cols-2 gap-2.5">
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
                onDoneNavigate?.();
                navigate(`/streams/${app}/${stream}`);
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

      {/* ==================== Mode 3: CLI / OBS + Connection Status ==================== */}
      {mode === 'cli' && (
        <div className="p-4 space-y-3.5">
          {/* Row 1: Protocol & Input Source */}
          <div className="grid grid-cols-2 gap-2.5">
            <div className={cn(!isPublishCli && 'col-span-2')}>
              <label className="block text-[11px] text-zinc-400 mb-1">协议与方式</label>
              <select
                value={cliKind}
                onChange={(e) => {
                  setCliKind(e.target.value as CliKind);
                  setListenSinceMs(Date.now());
                }}
                className="w-full h-8 px-2 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num"
              >
                <option value="rtmp_pub">RTMP 推流 (FFmpeg)</option>
                <option value="rtsp_tcp">RTSP 推流 · TCP Interleaved</option>
                <option value="rtsp_udp">RTSP 推流 · UDP</option>
                <option value="obs">OBS Studio 配置</option>
                <option value="rtsp_play">RTSP 拉流 (ffplay)</option>
                <option value="rtmp_play">RTMP 拉流 (ffplay)</option>
                <option value="httpflv_play">HTTP-FLV 拉流 (ffplay)</option>
              </select>
            </div>

            {isPublishCli && (
              <div>
                <label className="block text-[11px] text-zinc-400 mb-1">输入源</label>
                <select
                  value={cliSource}
                  onChange={(e) => setCliSource(e.target.value as CliSourceKind)}
                  className="w-full h-8 px-2 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num"
                >
                  <option value="lavfi">内置测试源 (testsrc2 + 1kHz)</option>
                  <option value="mp4">本地视频文件 (循环推流)</option>
                  <option value="camera">macOS 摄像头 (avfoundation)</option>
                </select>
              </div>
            )}
          </div>

          {isPublishCli && cliSource === 'mp4' && (
            <div>
              <label className="block text-[11px] text-zinc-400 mb-1">本地视频文件路径</label>
              <input
                value={cliFilePath}
                onChange={(e) => setCliFilePath(e.target.value)}
                placeholder="./sample.mp4"
                className="w-full h-8 px-2.5 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-100 mono-num focus:outline-none focus:border-sky-500"
              />
            </div>
          )}

          {/* Publish / OBS encoding parameters */}
          {(isPublishCli || cliKind === 'obs') && (
            <div className="p-3 rounded-lg bg-zinc-950/70 border border-zinc-800 space-y-2.5">
              {/* Quick Presets */}
              <div className="flex items-center justify-between gap-2 flex-wrap">
                <span className="text-[11px] text-zinc-400">快速档位</span>
                <div className="flex flex-wrap gap-1">
                  {CLI_PRESETS.map((p) => {
                    const active =
                      cliRes === p.res &&
                      cliFps === p.fps &&
                      cliKbps === p.kbps &&
                      cliProfile === p.profile;
                    return (
                      <button
                        key={p.label}
                        type="button"
                        onClick={() => {
                          setCliRes(p.res);
                          setCliFps(p.fps);
                          setCliKbps(p.kbps);
                          setCliProfile(p.profile);
                          setCliGopSec(p.gopSec);
                        }}
                        className={cn(
                          'px-2 py-0.5 rounded border text-[10px] mono-num transition cursor-pointer',
                          active
                            ? 'bg-sky-500/20 border-sky-500/50 text-sky-200'
                            : 'bg-zinc-900 border-zinc-800 text-zinc-400 hover:text-zinc-200',
                        )}
                      >
                        {p.label}
                      </button>
                    );
                  })}
                </div>
              </div>

              <div className="grid grid-cols-3 gap-2">
                <div>
                  <label className="block text-[10px] text-zinc-500 mb-1">分辨率</label>
                  <select
                    value={cliRes}
                    onChange={(e) => setCliRes(e.target.value as CliResolution)}
                    className="w-full h-7 px-1.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num"
                  >
                    <option value="1920x1080">1920×1080 (1080p)</option>
                    <option value="1280x720">1280×720 (720p)</option>
                    <option value="960x540">960×540 (540p)</option>
                    <option value="640x360">640×360 (360p)</option>
                  </select>
                </div>

                <div>
                  <label className="block text-[10px] text-zinc-500 mb-1">帧率 (FPS)</label>
                  <select
                    value={cliFps}
                    onChange={(e) => setCliFps(Number(e.target.value) as 60 | 30 | 25 | 15)}
                    className="w-full h-7 px-1.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num"
                  >
                    <option value={60}>60 fps</option>
                    <option value={30}>30 fps</option>
                    <option value={25}>25 fps</option>
                    <option value={15}>15 fps</option>
                  </select>
                </div>

                <div>
                  <label className="block text-[10px] text-zinc-500 mb-1">目标码率 (CBR)</label>
                  <select
                    value={cliKbps}
                    onChange={(e) => setCliKbps(Number(e.target.value))}
                    className="w-full h-7 px-1.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num"
                  >
                    <option value={6000}>6,000 kbps</option>
                    <option value={4000}>4,000 kbps</option>
                    <option value={2500}>2,500 kbps</option>
                    <option value={1500}>1,500 kbps</option>
                    <option value={1000}>1,000 kbps</option>
                    <option value={500}>500 kbps</option>
                  </select>
                </div>

                <div>
                  <label className="block text-[10px] text-zinc-500 mb-1">H.264 Profile</label>
                  <select
                    value={cliProfile}
                    onChange={(e) => setCliProfile(e.target.value as CliProfile)}
                    className="w-full h-7 px-1.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num"
                  >
                    <option value="baseline">Baseline (WebRTC 兼容)</option>
                    <option value="main">Main</option>
                    <option value="high">High</option>
                  </select>
                </div>

                <div>
                  <label className="block text-[10px] text-zinc-500 mb-1">GOP 关键帧间隔</label>
                  <select
                    value={cliGopSec}
                    onChange={(e) => setCliGopSec(Number(e.target.value) as 1 | 2 | 4)}
                    className="w-full h-7 px-1.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num"
                  >
                    <option value={1}>1s (-g {cliFps})</option>
                    <option value={2}>2s (-g {cliFps * 2})</option>
                    <option value={4}>4s (-g {cliFps * 4})</option>
                  </select>
                </div>

                {isPublishCli && (
                  <div>
                    <label className="block text-[10px] text-zinc-500 mb-1">音频轨道</label>
                    <select
                      value={cliAudio}
                      onChange={(e) => setCliAudio(e.target.value as CliAudioSpec)}
                      className="w-full h-7 px-1.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num"
                    >
                      <option value="aac_128k">AAC 48kHz 128k 立体声</option>
                      <option value="aac_64k_mono">AAC 44.1kHz 64k 单声道</option>
                      <option value="none">无音频 (-an 纯视频)</option>
                    </select>
                  </div>
                )}
              </div>
            </div>
          )}

          {isPlayCli && (
            <div className="px-3 py-2 rounded-lg bg-zinc-950/70 border border-zinc-800 flex items-center justify-between">
              <span className="text-[11px] text-zinc-400">播放器缓冲策略</span>
              <label className="flex items-center gap-1.5 text-[11px] text-zinc-200 mono-num cursor-pointer">
                <input
                  type="checkbox"
                  checked={cliPlayLowDelay}
                  onChange={(e) => setCliPlayLowDelay(e.target.checked)}
                />
                <span>极低延迟 (-fflags nobuffer -flags low_delay)</span>
              </label>
            </div>
          )}

          <div className="rounded-lg bg-zinc-950 border border-zinc-800 overflow-hidden">
            <div className="px-3 py-1.5 bg-zinc-900/80 border-b border-zinc-800 flex items-center justify-between gap-2">
              <span className="text-[11px] text-zinc-400 mono-num truncate">
                {isPublishCli
                  ? `FFmpeg 推流 · ${cliRes.replace('x', '×')}@${cliFps}fps · CBR ${cliKbps}k`
                  : '参数化命令'}
              </span>
              <Button
                size="xs"
                variant="outline"
                onClick={() => {
                  void navigator.clipboard.writeText(cliText);
                  setListenSinceMs(Date.now());
                  setCopied(true);
                  window.setTimeout(() => setCopied(false), 1500);
                }}
              >
                {copied ? <Check className="w-3 h-3 text-emerald-400" /> : <Copy className="w-3 h-3" />}
                <span>{copied ? '已复制' : '复制命令'}</span>
              </Button>
            </div>
            <pre className="p-3 text-[11px] mono-num text-amber-200/90 overflow-x-auto whitespace-pre-wrap leading-relaxed m-0">
              {cliText}
            </pre>
          </div>

          <ConnectionSteps
            app={app}
            stream={stream}
            protocolHint={cliKind}
            sinceMs={listenSinceMs}
            onOpenStream={() => {
              onDoneNavigate?.();
              navigate(`/streams/${app}/${stream}`);
            }}
          />
        </div>
      )}
    </div>
  );
}
