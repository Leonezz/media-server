export const BUILD_CMD =
  'RUSTFLAGS="-C force-frame-pointers=yes" cargo build --profile profiling --features cpu-profiling';

export const FIREFOX_PROFILER_ORIGIN = 'https://profiler.firefox.com';
export const FIREFOX_PROFILER_EMBED_URL = 'https://profiler.firefox.com/from-post-message/';

export const MODULE_COLORS: Record<string, string> = {
  crypto: '#f43f5e',
  webrtc: '#38bdf8',
  rtp: '#22d3ee',
  rtsp: '#a78bfa',
  rtmp: '#fb923c',
  http: '#2dd4bf',
  streamcenter: '#10b981',
  codec: '#f59e0b',
  ice_turn: '#e879f9',
  observability: '#818cf8',
  tokio: '#60a5fa',
  sys: '#71717a',
};

/**
 * Performs the official Firefox Profiler `/from-post-message/` handshake
 * (`ready:request` -> `ready:response` -> `inject-profile`) against an iframe or popup window.
 */
export function injectFirefoxProfileToWindow(
  targetWin: Window,
  profile: Record<string, unknown>,
  onDone?: () => void,
): () => void {
  let injected = false;
  let attempts = 0;

  const onMessage = (ev: MessageEvent) => {
    if (ev.origin !== FIREFOX_PROFILER_ORIGIN) return;
    if (ev.source !== targetWin) return;
    if (ev.data && ev.data.name === 'ready:response' && !injected) {
      injected = true;
      window.clearInterval(pollTimer);
      window.removeEventListener('message', onMessage);
      targetWin.postMessage({ name: 'inject-profile', profile }, FIREFOX_PROFILER_ORIGIN);
      onDone?.();
    }
  };

  window.addEventListener('message', onMessage);

  const pollTimer = window.setInterval(() => {
    if (injected || attempts > 80) {
      window.clearInterval(pollTimer);
      window.removeEventListener('message', onMessage);
      return;
    }
    attempts += 1;
    try {
      targetWin.postMessage({ name: 'ready:request' }, FIREFOX_PROFILER_ORIGIN);
    } catch {
      // target still navigating
    }
  }, 150);

  return () => {
    window.clearInterval(pollTimer);
    window.removeEventListener('message', onMessage);
  };
}

export function downloadBlob(filename: string, content: string, mime: string) {
  const blob = new Blob([content], { type: mime });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  a.click();
  URL.revokeObjectURL(url);
}
