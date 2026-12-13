import { useEffect, useMemo, useRef, useState } from 'react';
import { Button } from '@/components/ui/primitives';
import { LocalWhipPublisherPanel } from '@/components/shared/LocalWhipPublisherPanel';
import {
  getSupportedWebRtcVideoCodecs,
  startWhipPublish,
  type WebRtcAudioMode,
  type WebRtcVideoCodecKind,
  type WhipSessionHandle,
} from '@/core/media-clients';
import { ringSeriesStore } from '@/core/ring-series';
import { createSyntheticTestSource, type SyntheticTestSourceHandle } from '@/core/test-source';
import { cn } from '@/lib/utils';
import { mediaUrl } from '@/core/media/media-request';
import {
  parseWhipPreset,
  useBrowserPublishStore,
  type WhipResPreset,
} from './browser-publish-store';

export function WhipPublishTab({
  app,
  stream,
  httpBaseUrl,
  onOpenStream,
}: {
  app: string;
  stream: string;
  httpBaseUrl: string;
  onOpenStream: () => void;
}) {
  const pubState = useBrowserPublishStore();
  const supportedVideoCodecs = useMemo(() => getSupportedWebRtcVideoCodecs('send'), []);
  const [sourceKind, setSourceKind] = useState<'test' | 'camera' | 'screen' | 'file'>('test');
  const [resPreset, setResPreset] = useState<WhipResPreset>('720p30');
  const [maxKbps, setMaxKbps] = useState<number>(1500);
  const [videoCodec, setVideoCodec] = useState<WebRtcVideoCodecKind>('H264');
  const [audioMode, setAudioMode] = useState<WebRtcAudioMode>('opus_128k_stereo');
  const [simulcast, setSimulcast] = useState<boolean>(false);
  const [localFile, setLocalFile] = useState<File | null>(null);
  const [whipError, setWhipError] = useState<string | null>(null);
  const [whipBusy, setWhipBusy] = useState(false);

  const previewVideoRef = useRef<HTMLVideoElement | null>(null);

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
        httpBaseUrl,
        app,
        stream,
        mediaStream: rawStream,
        maxBitrateKbps: maxKbps,
        simulcast,
        videoCodec,
        audioMode,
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
              POST {mediaUrl('whip', { httpBaseUrl, app, stream })}
            </div>
          </div>
        )}
        <div className="absolute top-2 right-2 px-2 py-0.5 rounded bg-zinc-950/85 border border-zinc-800 text-[11px] mono-num text-zinc-200">
          {pubState.active ? `● ${pubState.stateLabel}` : '待命'}
        </div>
      </div>

      <div className="grid grid-cols-2 gap-2.5">
        <div>
          <label className="block text-[11px] text-zinc-400 mb-1">视频编码 (RTP)</label>
          <select
            value={videoCodec}
            disabled={pubState.active}
            onChange={(e) => setVideoCodec(e.target.value as WebRtcVideoCodecKind)}
            className="w-full h-8 px-2 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num"
          >
            {(
              [
                ['H264', 'H.264 (AVC)'],
                ['VP8', 'VP8'],
                ['VP9', 'VP9'],
                ['AV1', 'AV1'],
                ['H265', 'H.265 (HEVC)'],
              ] as const
            ).map(([k, label]) => {
              const sup = supportedVideoCodecs.includes(k);
              return (
                <option key={k} value={k} disabled={!sup}>
                  {label}
                  {sup ? '' : ' (当前浏览器不支持)'}
                </option>
              );
            })}
          </select>
        </div>
        <div>
          <label className="block text-[11px] text-zinc-400 mb-1">音频编码模式</label>
          <select
            value={audioMode}
            disabled={pubState.active}
            onChange={(e) => setAudioMode(e.target.value as WebRtcAudioMode)}
            className="w-full h-8 px-2 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num"
          >
            <option value="opus_128k_stereo">Opus 48kHz 128k 立体声 + FEC</option>
            <option value="opus_64k_mono">Opus 48kHz 64k 单声道 + DTX</option>
            <option value="none">无音频 (仅推视频轨)</option>
          </select>
        </div>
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

      <label
        className={cn(
          'flex items-center justify-between gap-2 px-3 py-2 rounded-md border text-xs select-none',
          simulcast
            ? 'border-sky-500/50 bg-sky-500/10 text-zinc-100'
            : 'border-zinc-800 bg-zinc-950/60 text-zinc-300',
          pubState.active ? 'opacity-60 cursor-not-allowed' : 'cursor-pointer',
        )}
      >
        <div>
          <div className="font-semibold">Simulcast 三层编码 (h / m / l)</div>
          <div className="text-[10px] text-zinc-400 mono-num">
            1× / ½× / ¼× 分辨率同时上行 (RFC 8851 / 8853)，支持 WHEP 零卡顿无缝切层
          </div>
        </div>
        <input
          type="checkbox"
          checked={simulcast}
          disabled={pubState.active}
          onChange={(e) => setSimulcast(e.target.checked)}
          className="h-4 w-4 accent-sky-500"
        />
      </label>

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
            <Button variant="primary" onClick={onOpenStream}>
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
  );
}
