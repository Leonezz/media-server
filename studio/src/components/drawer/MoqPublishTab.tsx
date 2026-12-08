import { useEffect, useRef, useState } from 'react';
import { Button } from '@/components/ui/primitives';
import {
  probeSupportedMoqCodecs,
  startMoqPublish,
  type MoqAudioCodecKind,
  type MoqCodecSupport,
  type MoqPublishHandle,
  type MoqVideoCodecKind,
} from '@/core/media-clients';
import { createSyntheticTestSource, type SyntheticTestSourceHandle } from '@/core/test-source';
import { cn } from '@/lib/utils';
import {
  parseWhipPreset,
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
  const pubState = useBrowserPublishStore();
  const [sourceKind, setSourceKind] = useState<'test' | 'camera' | 'screen' | 'file'>('test');
  const [resPreset, setResPreset] = useState<WhipResPreset>('720p30');
  const [maxKbps, setMaxKbps] = useState<number>(1500);
  const [videoCodec, setVideoCodec] = useState<MoqVideoCodecKind>('h264');
  const [audioCodec, setAudioCodec] = useState<MoqAudioCodecKind>('opus');
  const [codecSupport, setCodecSupport] = useState<MoqCodecSupport | null>(null);
  const [localFile, setLocalFile] = useState<File | null>(null);
  const [moqError, setMoqError] = useState<string | null>(null);
  const [moqBusy, setMoqBusy] = useState(false);

  const previewVideoRef = useRef<HTMLVideoElement | null>(null);

  useEffect(() => {
    const [w, h, fps] = parseWhipPreset(resPreset);
    let cancelled = false;
    void probeSupportedMoqCodecs(w, h, fps).then((sup) => {
      if (!cancelled) setCodecSupport(sup);
    });
    return () => {
      cancelled = true;
    };
  }, [resPreset]);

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

  const handleStartMoq = async () => {
    setMoqError(null);
    setMoqBusy(true);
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
        const cap = fileVideoEl as HTMLVideoElement & {
          captureStream?: (fps?: number) => MediaStream;
          mozCaptureStream?: (fps?: number) => MediaStream;
        };
        rawStream = cap.captureStream ? cap.captureStream(fps) : (cap.mozCaptureStream?.(fps) ?? null);
      }

      if (!rawStream) throw new Error('无法获取媒体流');

      const moqHandle: MoqPublishHandle = await startMoqPublish({
        httpBaseUrl,
        app,
        stream,
        mediaStream: rawStream,
        width,
        height,
        fps,
        maxBitrateKbps: maxKbps,
        videoCodec,
        audioCodec,
        onStateChange: (st) => {
          useBrowserPublishStore.getState().setPublish({ stateLabel: st });
        },
      });

      pubState.setPublish({
        active: true,
        app,
        stream,
        stateLabel: 'MoQ 推流中',
        sessionId: null,
        etag: null,
        previewStream: rawStream,
        localStats: null,
        setMaxBitrateFn: null,
        stopFn: async () => {
          await moqHandle.stop();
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
      setMoqError(err instanceof Error ? err.message : String(err));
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
          className={cn('w-full h-full object-contain', !pubState.previewStream && 'hidden')}
        />
        {!pubState.previewStream && (
          <div className="text-center space-y-1 p-4">
            <div className="text-zinc-300 font-medium">
              WebTransport + WebCodecs ({videoCodec.toUpperCase()}
              {audioCodec !== 'none' ? `/${audioCodec.toUpperCase()}` : ''} → LOC + MSF Catalog)
            </div>
            <div className="text-[11px] text-violet-300 mono-num truncate">
              WT {webtransportUrl}/{app}/{stream}
            </div>
            {certHashPreview && (
              <div className="text-[10px] text-zinc-500 mono-num">
                SHA-256 指纹已就绪: {certHashPreview.slice(0, 16)}…
              </div>
            )}
          </div>
        )}
        <div className="absolute top-2 right-2 px-2 py-0.5 rounded bg-zinc-950/85 border border-zinc-800 text-[11px] mono-num text-zinc-200">
          {pubState.active ? `● ${pubState.stateLabel}` : '待命'}
        </div>
      </div>

      <div className="grid grid-cols-2 gap-2.5">
        <div>
          <label className="block text-[11px] text-zinc-400 mb-1">视频编码 (WebCodecs)</label>
          <select
            value={videoCodec}
            disabled={pubState.active}
            onChange={(e) => setVideoCodec(e.target.value as MoqVideoCodecKind)}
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
            disabled={pubState.active}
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

      {moqError && (
        <div className="p-2.5 rounded bg-rose-500/15 border border-rose-500/40 text-rose-300 mono-num">
          {moqError}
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
              停止 MoQ 推流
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
            disabled={moqBusy || !stream}
            onClick={() => void handleStartMoq()}
          >
            {moqBusy ? '正在建立 WebTransport + MOQT SETUP…' : '开始 MoQ 推流'}
          </Button>
        )}
      </div>
    </div>
  );
}
