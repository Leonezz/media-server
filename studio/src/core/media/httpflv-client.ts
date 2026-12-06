import mpegts from 'mpegts.js';

export interface HttpFlvPlayerHandle {
  url: string;
  stop: () => void;
}

export function startHttpFlvPlay(opts: {
  httpBaseUrl: string;
  app: string;
  stream: string;
  videoElement: HTMLVideoElement;
  backtrackGopCnt?: number;
  videoOnly?: boolean;
  audioOnly?: boolean;
  onError?: (err: string) => void;
}): HttpFlvPlayerHandle {
  const {
    httpBaseUrl,
    app,
    stream,
    videoElement,
    backtrackGopCnt = 1,
    videoOnly = false,
    audioOnly = false,
    onError,
  } = opts;

  const q = new URLSearchParams();
  q.set('backtrackGopCnt', String(backtrackGopCnt));
  if (videoOnly) q.set('videoOnly', 'true');
  if (audioOnly) q.set('audioOnly', 'true');
  const url = `${httpBaseUrl.replace(/\/+$/, '')}/live_stream/v1/${encodeURIComponent(app)}/${encodeURIComponent(stream)}.flv?${q.toString()}`;

  if (!mpegts.isSupported()) {
    onError?.('当前浏览器不支持 MSE / HTTP-FLV 播放');
    return { url, stop: () => {} };
  }

  const mediaDataSource: mpegts.MediaDataSource = {
    type: 'flv',
    isLive: true,
    url,
  };
  if (audioOnly) mediaDataSource.hasVideo = false;
  if (videoOnly) mediaDataSource.hasAudio = false;

  const player = mpegts.createPlayer(mediaDataSource, {
    enableWorker: false,
    enableStashBuffer: false,
    lazyLoad: false,
    liveBufferLatencyChasing: true,
    liveBufferLatencyMaxLatency: 1.5,
    liveBufferLatencyMinRemain: 0.3,
  });

  player.on(mpegts.Events.ERROR, (errType: string, errDetail: string) => {
    onError?.(`${errType}: ${errDetail}`);
  });

  videoElement.autoplay = true;
  player.attachMediaElement(videoElement);
  player.load();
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
          videoElement.currentTime = Math.min(end, Math.max(start + 0.01, end - 0.25));
          stalledTicks = 0;
          void videoElement.play().catch(() => {});
        } else if (end - cur > 0.15 && Math.abs(cur - lastCurrentTime) < 0.001) {
          stalledTicks += 1;
          if (stalledTicks >= 2) {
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
      try {
        player.pause();
        player.unload();
        player.detachMediaElement();
        player.destroy();
      } catch {
        // ignore
      }
    },
  };
}
