import { useMemo, useState } from 'react';
import { Check, Copy } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { cn } from '@/lib/utils';
import { mediaUrl, playbackQuery, streamPath, type PlaybackOptions } from '@/core/media/media-request';
import { ConnectionSteps } from './ConnectionSteps';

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
type CliVideoCodec = 'h264' | 'hevc' | 'vp8' | 'vp9' | 'av1';
type CliProfile = 'baseline' | 'main' | 'high';
type CliAudioSpec =
  | 'aac_128k'
  | 'aac_64k_mono'
  | 'opus_128k'
  | 'opus_64k_mono'
  | 'none';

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

export function CliCommandsTab({
  app,
  stream,
  endpoints,
  playback,
  onOpenStream,
}: {
  app: string;
  stream: string;
  endpoints: {
    httpBaseUrl: string;
    host: string;
    rtmpPort: number;
    rtspPort: number;
  };
  playback?: PlaybackOptions;
  onOpenStream: () => void;
}) {
  const [cliKind, setCliKind] = useState<CliKind>('rtmp_pub');
  const [cliSource, setCliSource] = useState<CliSourceKind>('lavfi');
  const [cliFilePath, setCliFilePath] = useState('./sample.mp4');
  const [cliRes, setCliRes] = useState<CliResolution>('1280x720');
  const [cliFps, setCliFps] = useState<60 | 30 | 25 | 15>(30);
  const [cliKbps, setCliKbps] = useState<number>(1500);
  const [cliVideoCodec, setCliVideoCodec] = useState<CliVideoCodec>('h264');
  const [cliProfile, setCliProfile] = useState<CliProfile>('baseline');
  const [cliGopSec, setCliGopSec] = useState<1 | 2 | 4>(1);
  const [cliAudio, setCliAudio] = useState<CliAudioSpec>('aac_128k');
  const [cliPlayLowDelay, setCliPlayLowDelay] = useState(true);
  const [copied, setCopied] = useState(false);
  const [listenSinceMs, setListenSinceMs] = useState(() => Date.now());

  const isPublishCli =
    cliKind === 'rtmp_pub' || cliKind === 'rtsp_tcp' || cliKind === 'rtsp_udp';
  const isPlayCli =
    cliKind === 'rtsp_play' || cliKind === 'rtmp_play' || cliKind === 'httpflv_play';

  const cliText = useMemo(() => {
    if ((cliKind.startsWith('rtmp') || cliKind === 'obs') && !endpoints.rtmpPort) return 'RTMP 服务不可用';
    if (cliKind.startsWith('rtsp') && !endpoints.rtspPort) return 'RTSP 服务不可用';
    const target = { httpBaseUrl: endpoints.httpBaseUrl, app, stream };
    const path = streamPath(app, stream);
    const gopFrames = cliFps * cliGopSec;
    const bufKbps = cliKbps * 2;
    const [resW, resH] = cliRes.split('x');

    let inputClause = '';
    if (cliSource === 'lavfi') {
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

    let videoEnc: string;
    switch (cliVideoCodec) {
      case 'hevc':
        videoEnc = `-c:v libx265 -pix_fmt yuv420p -preset ultrafast -tune zerolatency \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames} -x265-params "keyint=${gopFrames}:min-keyint=${gopFrames}:bframes=0:repeat-headers=1"`;
        break;
      case 'vp8':
        videoEnc = `-c:v libvpx -pix_fmt yuv420p -deadline realtime -cpu-used 5 \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames} -keyint_min ${gopFrames}`;
        break;
      case 'vp9':
        videoEnc = `-c:v libvpx-vp9 -pix_fmt yuv420p -deadline realtime -cpu-used 6 -row-mt 1 \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames} -keyint_min ${gopFrames}`;
        break;
      case 'av1':
        videoEnc = `-c:v libsvtav1 -pix_fmt yuv420p -preset 10 -svtav1-params "lp=2:pred-struct=1" \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames}`;
        break;
      default:
        videoEnc = `-c:v libx264 -pix_fmt yuv420p -preset ultrafast -profile:v ${cliProfile} -tune zerolatency \\\n  -b:v ${cliKbps}k -maxrate ${cliKbps}k -bufsize ${bufKbps}k -g ${gopFrames} -keyint_min ${gopFrames} -sc_threshold 0`;
        break;
    }

    const audioEnc =
      cliAudio === 'none'
        ? '-an'
        : cliAudio === 'aac_64k_mono'
          ? '-c:a aac -ar 44100 -ac 1 -b:a 64k'
          : cliAudio === 'opus_128k'
            ? '-c:a libopus -ar 48000 -ac 2 -b:a 128k -application lowdelay'
            : cliAudio === 'opus_64k_mono'
              ? '-c:a libopus -ar 48000 -ac 1 -b:a 64k -application lowdelay'
              : '-c:a aac -ar 48000 -ac 2 -b:a 128k';

    const playFlags = cliPlayLowDelay ? '-fflags nobuffer -flags low_delay -framedrop ' : '';

    switch (cliKind) {
      case 'rtmp_pub':
        return [
          `ffmpeg ${inputClause} \\`,
          `  ${videoEnc} \\`,
          `  ${audioEnc} \\`,
          `  -f flv "rtmp://${endpoints.host}:${endpoints.rtmpPort}/${path}"`,
        ].join('\n');
      case 'rtsp_tcp':
        return [
          `ffmpeg ${inputClause} \\`,
          `  ${videoEnc} \\`,
          `  ${audioEnc} \\`,
          `  -f rtsp -rtsp_transport tcp "rtsp://${endpoints.host}:${endpoints.rtspPort}/${path}"`,
        ].join('\n');
      case 'rtsp_udp':
        return [
          `ffmpeg ${inputClause} \\`,
          `  ${videoEnc} \\`,
          `  ${audioEnc} \\`,
          `  -f rtsp -rtsp_transport udp "rtsp://${endpoints.host}:${endpoints.rtspPort}/${path}"`,
        ].join('\n');
      case 'obs':
        return [
          `[OBS -> 设置 -> 直播 (Enhanced RTMP v2 — 支持 H.264 / HEVC / AV1 / Opus / AAC)]`,
          `服务      : 自定义`,
          `服务器    : rtmp://${endpoints.host}:${endpoints.rtmpPort}/${encodeURIComponent(app)}`,
          `串流密钥  : ${encodeURIComponent(stream)}`,
          ``,
          `[OBS -> 设置 -> 直播 (WHIP 超低延迟 — 支持 H.264 / HEVC / VP8 / VP9 / AV1 + Opus)]`,
          `服务      : WHIP`,
          `服务器    : ${mediaUrl('whip', target)}`,
          ``,
          `[推荐编码参数 (${cliRes.replace('x', '×')} @ ${cliFps}fps)]`,
          `视频编码  : ${cliVideoCodec.toUpperCase()} | 码率控制: CBR ${cliKbps} Kbps | 关键帧间隔: ${cliGopSec} s`,
          `低延迟建议: B帧=0${cliVideoCodec === 'h264' ? ` | Profile: ${cliProfile} | Tune: zerolatency` : ''}`,
        ].join('\n');
      case 'rtsp_play':
        return `ffplay -rtsp_transport tcp ${playFlags}"rtsp://${endpoints.host}:${endpoints.rtspPort}/${path}?${playbackQuery(playback)}"`;
      case 'rtmp_play':
        return `ffplay ${playFlags}"rtmp://${endpoints.host}:${endpoints.rtmpPort}/${path}?${playbackQuery(playback)}"`;
      case 'httpflv_play':
        return `ffplay ${playFlags}"${mediaUrl('httpflv', target, playback)}"`;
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
    cliVideoCodec,
    endpoints,
    playback,
    stream,
  ]);

  return (
    <div className="p-4 space-y-3.5">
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

      {(isPublishCli || cliKind === 'obs') && (
        <div className="p-3 rounded-lg bg-zinc-950/70 border border-zinc-800 space-y-2.5">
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
              <label className="block text-[10px] text-zinc-500 mb-1">视频编码</label>
              <select
                value={cliVideoCodec}
                onChange={(e) => setCliVideoCodec(e.target.value as CliVideoCodec)}
                className="w-full h-7 px-1.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num"
              >
                <option value="h264">H.264 (libx264)</option>
                <option value="hevc">HEVC / H.265 (libx265)</option>
                <option value="av1">AV1 (libsvtav1)</option>
                <option value="vp9">VP9 (libvpx-vp9)</option>
                <option value="vp8">VP8 (libvpx)</option>
              </select>
            </div>

            {cliVideoCodec === 'h264' && (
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
            )}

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
                <label className="block text-[10px] text-zinc-500 mb-1">音频编码</label>
                <select
                  value={cliAudio}
                  onChange={(e) => setCliAudio(e.target.value as CliAudioSpec)}
                  className="w-full h-7 px-1.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num"
                >
                  <option value="aac_128k">AAC 48kHz 128k 立体声</option>
                  <option value="aac_64k_mono">AAC 44.1kHz 64k 单声道</option>
                  <option value="opus_128k">Opus 48kHz 128k 立体声</option>
                  <option value="opus_64k_mono">Opus 48kHz 64k 单声道</option>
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
              ? `FFmpeg 推流 · ${cliVideoCodec.toUpperCase()} · ${cliRes.replace('x', '×')}@${cliFps}fps · CBR ${cliKbps}k`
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
        onOpenStream={onOpenStream}
      />
    </div>
  );
}
