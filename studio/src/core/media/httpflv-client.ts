import mpegts from 'mpegts.js';
import { MediaFailure } from './media-error.ts';
import { readLiveBody } from './live-body';
import { mediaUrl, type PlaybackOptions, type StreamTarget } from './media-request';

export interface HttpFlvPlayerHandle {
  url: string;
  stop: () => void;
}

export function startHttpFlvPlay(opts: StreamTarget & PlaybackOptions & {
  videoElement: HTMLVideoElement;
  onError?: (error: MediaFailure) => void;
  onSession?: (key: string) => void;
}): HttpFlvPlayerHandle {
  const { tracks, videoElement, onError } = opts;
  const url = mediaUrl('httpflv', opts, opts);

  if (!mpegts.isSupported()) {
    throw new MediaFailure('flvUnsupported');
  }

  const mediaDataSource: mpegts.MediaDataSource = {
    type: 'flv',
    isLive: true,
    url,
  };
  if (tracks === 'audio') mediaDataSource.hasVideo = false;
  if (tracks === 'video') mediaDataSource.hasAudio = false;

  const player = mpegts.createPlayer(mediaDataSource, {
    // Keep response identity on this exact request. A stream-name lookup can
    // silently bind diagnostics to another player of the same stream.
    customLoader: class extends mpegts.BaseLoader {
      private readonly controller = new AbortController();
      constructor() { super('yams-live'); }
      open() {
        let offset = 0;
        this._status = mpegts.LoaderStatus.kConnecting;
        const { signal } = this.controller;
        void readLiveBody(url, signal, (key) => opts.onSession?.(key), (data) => {
          this._status = mpegts.LoaderStatus.kBuffering;
          const end = offset + data.byteLength;
          this.onDataArrival(data.byteLength === data.buffer.byteLength ? data.buffer : data.slice().buffer, offset, end);
          offset = end;
        }, opts.flv === 'standard' ? 'standardFlvRejected' : 'liveRequest').then(() => {
          if (signal.aborted) return;
          this._status = mpegts.LoaderStatus.kComplete;
          this.onComplete(0, offset - 1);
        }).catch((cause) => {
          if (signal.aborted) return;
          this._status = mpegts.LoaderStatus.kError;
          onError?.(MediaFailure.from('flvBody', cause));
        });
      }
      abort() { this.controller.abort(); }
      destroy() { this.abort(); super.destroy(); }
    },
    enableWorker: false,
    enableStashBuffer: false,
    lazyLoad: false,
    liveBufferLatencyChasing: (opts.replayGops ?? 1) <= 1,
    liveBufferLatencyMaxLatency: 1.5,
    liveBufferLatencyMinRemain: 0.3,
  });

  player.on(mpegts.Events.ERROR, (type: unknown, detail: unknown, cause?: unknown) => {
    onError?.(new MediaFailure('flvPlayback', { cause: cause ?? detail ?? type }));
  });

  videoElement.autoplay = true;
  try {
    player.attachMediaElement(videoElement);
    player.load();
  } catch (error) {
    player.destroy();
    throw error;
  }
  const tryPlay = () => {
    void videoElement.play().catch(() => {});
  };
  videoElement.addEventListener('loadedmetadata', tryPlay, { once: true });
  videoElement.addEventListener('canplay', tryPlay, { once: true });
  void Promise.resolve(player.play()).catch(() => {});

  let lastCurrentTime = -1;
  let stalledTicks = 0;
  const syncTimer = window.setInterval(() => {
    try {
      if (videoElement.buffered && videoElement.buffered.length > 0) {
        const idx = videoElement.buffered.length - 1;
        const start = videoElement.buffered.start(idx);
        const end = videoElement.buffered.end(idx);
        const cur = videoElement.currentTime;

        if (cur < start) {
          videoElement.currentTime = (opts.replayGops ?? 1) > 1 ? start : Math.max(start, end - 0.25);
          stalledTicks = 0;
          void videoElement.play().catch(() => {});
        } else if (end - cur > 0.15 && Math.abs(cur - lastCurrentTime) < 0.001) {
          stalledTicks += 1;
          if (stalledTicks >= 2 && (opts.replayGops ?? 1) <= 1) {
            videoElement.currentTime = Math.max(start + 0.01, end - 0.25);
            stalledTicks = 0;
            void videoElement.play().catch(() => {});
          }
        } else {
          stalledTicks = 0;
          if (videoElement.paused && end > start) {
            void videoElement.play().catch(() => {});
          }
        }
        lastCurrentTime = videoElement.currentTime;
      }
    } catch {
      // ignore detached element errors
    }
  }, 200);

  let destroyed = false;
  return {
    url,
    stop: () => {
      if (destroyed) return;
      destroyed = true;
      window.clearInterval(syncTimer);
      videoElement.removeEventListener('loadedmetadata', tryPlay);
      videoElement.removeEventListener('canplay', tryPlay);
      try {
        player.pause();
        player.unload();
        player.detachMediaElement();
      } finally {
        player.destroy();
      }
    },
  };
}
