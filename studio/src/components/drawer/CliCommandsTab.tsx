import { useState } from 'react';
import { Check, Copy } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { cn } from '@/lib/utils';
import type { PlaybackMedia } from '@/core/media/audio-codec';
import { availablePlayback, type PlaybackOptions } from '@/core/media/media-request';
import type { ServerProtocolsInfo } from '@/types/common';
import { mediaHint } from '@/core/media/media-error';
import {
  buildMediaCommand, CLI_AUDIO, commandMediaIssue, httpPlaybackCommands, type CliAudioSpec, type CliKind, type CliProfile,
  type CliResolution, type CliSourceKind, type CliVideoCodec,
} from '@/core/media/commands';
import { ConnectionSteps } from './ConnectionSteps';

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
  serverInfo,
  media,
  endpoints,
  playback,
  onOpenStream,
}: {
  app: string;
  stream: string;
  serverInfo: ServerProtocolsInfo | null;
  media?: PlaybackMedia;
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

  const isPublishCli =
    cliKind === 'cmaf_pub' || cliKind === 'rtmp_pub' || cliKind === 'rtsp_tcp' || cliKind === 'rtsp_udp';
  const isPlayCli = cliKind.endsWith('_play');

  const protocol = httpPlaybackCommands.find(({ id }) => id === cliKind)?.protocol;
  const commandIssue = protocol && !availablePlayback(protocol, serverInfo)
    ? 'playbackUnavailable' : commandMediaIssue(cliKind, cliAudio, media, playback);
  const cliText = commandIssue ? '' : buildMediaCommand({
    app, stream, endpoints, cliKind, cliSource, cliFilePath, cliRes, cliFps, cliKbps,
    cliVideoCodec, cliProfile, cliGopSec, cliAudio, cliPlayLowDelay, playback, media,
  });

  return (
    <div className="p-4 space-y-3.5">
      <div className="grid grid-cols-2 gap-2.5">
        <div className={cn(!isPublishCli && 'col-span-2')}>
          <label htmlFor="cli-kind" className="block text-[11px] text-zinc-400 mb-1">协议与方式</label>
          <select
            id="cli-kind"
            value={cliKind}
            onChange={(e) => {
              const next = e.target.value as CliKind;
              if (next === 'cmaf_pub' && cliVideoCodec === 'vp8') setCliVideoCodec('h264');
              setCliKind(next);
            }}
            className="w-full h-8 px-2 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num"
          >
            <option value="cmaf_pub">CMAF 推流 (FFmpeg · POST)</option>
            <option value="rtmp_pub">RTMP 推流 (FFmpeg)</option>
            <option value="rtsp_tcp">RTSP 推流 · TCP Interleaved</option>
            <option value="rtsp_udp">RTSP 推流 · UDP</option>
            <option value="obs">OBS Studio 配置</option>
            <option value="rtsp_play">RTSP 拉流 (ffplay)</option>
            <option value="rtmp_play">RTMP 拉流 (ffplay)</option>
            {httpPlaybackCommands.map(({ id, label, protocol }) => (
              <option key={id} value={id} disabled={!availablePlayback(protocol, serverInfo)}>{label} 拉流 (ffplay)</option>
            ))}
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
                <option value="vp8" disabled={cliKind === 'cmaf_pub'}>
                  {cliKind === 'cmaf_pub' ? 'VP8（FFmpeg MP4 不支持）' : 'VP8 (libvpx)'}
                </option>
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
                  aria-label="音频编码"
                  value={cliAudio}
                  onChange={(e) => setCliAudio(e.target.value as CliAudioSpec)}
                  className="w-full h-7 px-1.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num"
                >
                  {(Object.keys(CLI_AUDIO) as CliAudioSpec[]).map((preset) => {
                    const issue = commandMediaIssue(cliKind, preset);
                    return (
                      <option key={preset} value={preset} disabled={Boolean(issue)} title={mediaHint(issue)}>
                        {CLI_AUDIO[preset].label}{issue ? '（不可用）' : ''}
                      </option>
                    );
                  })}
                </select>
              </div>
            )}
          </div>
          {isPublishCli && !commandIssue && cliAudio === 'mp3_128k' && (
            <p className="text-zinc-400">需要 libmp3lame 编码器。Studio 的标准 FLV 预览可搭配 H.264 视频，其他视频编码请单独预览音频。</p>
          )}
          {cliKind === 'rtmp_pub' && cliAudio === 'ac3_192k' && (
            <p className="text-zinc-400">需要支持 Enhanced RTMP 和 AC-3 封装的 FFmpeg，标准 FLV 无法传输 AC-3。</p>
          )}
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
            <span>减少 ffplay 缓冲 (-fflags nobuffer -flags low_delay)</span>
          </label>
        </div>
      )}

      {commandIssue ? (
        <p role="alert" className="text-amber-300">{mediaHint(commandIssue)}</p>
      ) : <div className="rounded-lg bg-zinc-950 border border-zinc-800 overflow-hidden">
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
        {(protocol === 'dash' || protocol === 'dash-isoff') && (
          <p className="px-3 pb-3 text-[11px] text-zinc-400">
            需要支持 DASH 解复用的 ffplay。运行 <code>ffplay -hide_banner -demuxers</code>，确认列表含 <code>dash</code>。
          </p>
        )}
      </div>}

      <ConnectionSteps
        app={app}
        stream={stream}
        protocolHint={cliKind}
        onOpenStream={onOpenStream}
      />
    </div>
  );
}
