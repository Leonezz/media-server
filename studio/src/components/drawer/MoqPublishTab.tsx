import { useEffect, useMemo, useRef, useState } from 'react';
import { MediaFailure, mediaHint } from '@/core/media/media-error';
import { moqTransportIssue } from '@/core/media/moq-session';
import { Button } from '@/components/ui/primitives';
import {
  probeSupportedMoqCodecs,
  startMoqPublish,
  type MoqAudioCodecKind,
  type MoqCodecSupport,
  type MoqVideoCodecKind,
  type MoqVideoSettings,
} from '@/core/media-clients';
import { cn } from '@/lib/utils';
import {
  browserPublishTarget,
  parseWhipPreset,
  publishConflictHint,
  publishFromBrowser,
  useBrowserPublishStore,
  type WhipResPreset,
} from './browser-publish-store';

export function MoqPublishTab({
  app,
  stream,
  httpBaseUrl,
  webtransportUrl,
  certHashPreview,
  onOpenStream,
}: {
  app: string;
  stream: string;
  httpBaseUrl: string;
  webtransportUrl: string;
  certHashPreview?: string;
  onOpenStream: () => void;
}) {
  const { publisher, blockedBy } = browserPublishTarget(useBrowserPublishStore(), 'moq', app, stream);
  const [sourceKind, setSourceKind] = useState<'test' | 'camera' | 'screen' | 'file'>('test');
  const [resPreset, setResPreset] = useState<WhipResPreset>('720p30');
  const [maxKbps, setMaxKbps] = useState<number>(1500);
  const [selectedVideo, setSelectedVideo] = useState<MoqVideoCodecKind>();
  const [audioCodec, setAudioCodec] = useState<MoqAudioCodecKind>('opus');
  const settings = useMemo(() => {
    const [width, height, fps] = parseWhipPreset(resPreset);
    return { width, height, fps, maxBitrateKbps: maxKbps };
  }, [resPreset, maxKbps]);
  const [probe, setProbe] = useState<{ settings: MoqVideoSettings; support: MoqCodecSupport }>();
  const transportIssue = moqTransportIssue();
  const codecSupport = !transportIssue && probe?.settings === settings ? probe.support : undefined;
  const videoCodec = selectedVideo ?? (['h264', 'vp8', 'vp9', 'av1', 'hevc'] as const)
    .find(kind => codecSupport?.video[kind]) ?? 'h264';
  const unavailable = codecSupport && (!codecSupport.video[videoCodec]
    || (audioCodec !== 'none' && !codecSupport.audio[audioCodec]));
  const [localFile, setLocalFile] = useState<File | null>(null);
  const [moqError, setMoqError] = useState<string | null>(null);
  const error = mediaHint(transportIssue) ?? moqError;
  const [moqBusy, setMoqBusy] = useState(false);
  const settingsLocked = !!publisher || moqBusy;

  const previewStream = publisher?.previewStream;
  const previewVideoRef = useRef<HTMLVideoElement | null>(null);

  useEffect(() => {
    if (transportIssue) return;
    const abort = new AbortController();
    void probeSupportedMoqCodecs(settings, abort.signal).then((support) => {
      if (!abort.signal.aborted) setProbe({ settings, support });
    });
    return () => abort.abort();
  }, [settings, transportIssue]);

  useEffect(() => {
    const el = previewVideoRef.current;
    if (!el) return;
    if (previewStream) {
      el.srcObject = previewStream;
      void el.play().catch(() => {});
    } else {
      el.srcObject = null;
    }
  }, [previewStream]);

  const handleStartMoq = async () => {
    setMoqError(null);
    setMoqBusy(true);
    const { width, height, fps } = settings;
    try {
      await publishFromBrowser({
        protocol: 'moq', app, stream, width, height, fps, sourceKind, localFile,
        label: 'MoQ 推流中', preflight: moqTransportIssue,
      }, (mediaStream, onStateChange, signal, fail) => startMoqPublish({
        signal, onError: (error) => {
          if (signal.aborted) return;
          const message = MediaFailure.text(error, 'publish');
          setMoqError(message);
          fail(message);
        },
        httpBaseUrl, app, stream, mediaStream, ...settings, videoCodec, audioCodec, onStateChange,
      }));
    } catch (err) {
      setMoqError(MediaFailure.text(err, 'publish'));
    } finally {
      setMoqBusy(false);
    }
  };

  return (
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
                ? 'border-violet-500/60 bg-violet-500/10 text-zinc-100'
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

      <div className="relative rounded-lg overflow-hidden border border-zinc-800 bg-black aspect-video max-h-[190px] w-full flex items-center justify-center">
        <video
          ref={previewVideoRef}
          muted
          playsInline
          className={cn('w-full h-full object-contain', !previewStream && 'hidden')}
        />
        {!previewStream && (
          <div className="text-center space-y-1 p-4">
            <div className="text-zinc-300 font-medium">
              WebTransport + WebCodecs ({videoCodec.toUpperCase()}
              {audioCodec !== 'none' ? `/${audioCodec.toUpperCase()}` : ''} → LOC + MSF Catalog)
            </div>
            <div className="text-[11px] text-violet-300 mono-num truncate">
              WT {webtransportUrl} · yams/{app}/{stream}
            </div>
            {certHashPreview && (
              <div className="text-[10px] text-zinc-500 mono-num">
                SHA-256 指纹已就绪: {certHashPreview.slice(0, 16)}…
              </div>
            )}
          </div>
        )}
        <div className="absolute top-2 right-2 px-2 py-0.5 rounded bg-zinc-950/85 border border-zinc-800 text-[11px] mono-num text-zinc-200">
          {publisher ? `● ${publisher.stateLabel}` : '待命'}
        </div>
      </div>

      <div className="grid grid-cols-2 gap-2.5">
        <div>
          <label className="block text-[11px] text-zinc-400 mb-1">视频编码 (WebCodecs)</label>
          <select
            value={videoCodec}
            disabled={settingsLocked}
            onChange={(e) => setSelectedVideo(e.target.value as MoqVideoCodecKind)}
            className="w-full h-8 px-2 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num"
          >
            {(
              [
                ['h264', 'H.264 (avc1)'],
                ['vp8', 'VP8 (vp8)'],
                ['vp9', 'VP9 (vp09)'],
                ['av1', 'AV1 (av01)'],
                ['hevc', 'HEVC (hvc1)'],
              ] as const
            ).map(([k, label]) => {
              const sup = codecSupport ? codecSupport.video[k] : true;
              return (
                <option key={k} value={k} disabled={!sup}>
                  {label}
                  {sup ? '' : ' (不支持)'}
                </option>
              );
            })}
          </select>
        </div>
        <div>
          <label className="block text-[11px] text-zinc-400 mb-1">音频编码 (WebCodecs)</label>
          <select
            value={audioCodec}
            disabled={settingsLocked}
            onChange={(e) => setAudioCodec(e.target.value as MoqAudioCodecKind)}
            className="w-full h-8 px-2 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num"
          >
            <option value="opus" disabled={codecSupport ? !codecSupport.audio.opus : false}>
              Opus 48kHz 128k{codecSupport && !codecSupport.audio.opus ? ' (不支持)' : ''}
            </option>
            <option value="aac" disabled={codecSupport ? !codecSupport.audio.aac : false}>
              AAC-LC (mp4a.40.2){codecSupport && !codecSupport.audio.aac ? ' (不支持)' : ''}
            </option>
            <option value="none">无音频 (仅推视频轨)</option>
          </select>
        </div>
        <div>
          <label className="block text-[11px] text-zinc-400 mb-1">分辨率与帧率</label>
          <select
            value={resPreset}
            disabled={settingsLocked}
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
          <label className="block text-[11px] text-zinc-400 mb-1">WebCodecs 目标码率</label>
          <select
            value={maxKbps}
            disabled={settingsLocked}
            onChange={(e) => setMaxKbps(Number(e.target.value))}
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

      {error && (
        <div role="status" className="p-2.5 rounded bg-rose-500/15 border border-rose-500/40 text-rose-300 mono-num">
          {error}
        </div>
      )}

      {blockedBy && <p role="status" className="text-amber-300">{publishConflictHint(blockedBy)}</p>}

      <div className="flex gap-2">
        {publisher ? (
          <>
            <Button
              key={publisher.attemptId}
              className="flex-1"
              variant="danger"
              onClick={() => void publisher.finishCurrent()}
            >
              {publisher.active ? '停止 MoQ 推流' : '取消 MoQ 推流'}
            </Button>
            {publisher.active && (
              <Button variant="primary" onClick={onOpenStream}>
                查看流详情 →
              </Button>
            )}
          </>
        ) : (
          <Button
            className="w-full"
            size="md"
            variant="primary"
            disabled={!!blockedBy || !!transportIssue || moqBusy || !stream || !codecSupport || !!unavailable}
            onClick={() => void handleStartMoq()}
          >
            {blockedBy ? '开始 MoQ 推流' : moqBusy ? '正在建立 WebTransport + MOQT SETUP…'
              : !transportIssue && !codecSupport ? '正在检查编码器…'
              : unavailable ? '请改选可用的编解码器' : '开始 MoQ 推流'}
          </Button>
        )}
      </div>
    </div>
  );
}
