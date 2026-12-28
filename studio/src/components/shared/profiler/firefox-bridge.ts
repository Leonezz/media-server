import type { ObservabilityCapabilities } from '@/types/observability';

// The server may run on a different platform than the browser. A legacy
// server that only reports false gives no basis for recommending a rebuild.
export function cpuSupport(caps: ObservabilityCapabilities | undefined, hasSample: boolean) {
  const reason = caps?.cpu_profiling_unavailable;
  const statsEnabled = caps?.cpu_stats ?? hasSample;
  const profileEnabled = Boolean(caps?.cpu_profiling && !reason);
  const profileLabel = profileEnabled ? '可用'
    : reason === 'unsupported_platform' ? '服务端平台不支持'
    : reason === 'inactive' ? '实例未启用观测'
    : reason === 'feature_disabled' ? '构建未启用'
    : caps ? '不可用' : '等待服务端能力信息';
  const buildCommand = reason === 'feature_disabled'
    ? 'RUSTFLAGS="-C force-frame-pointers=yes" cargo build --profile profiling --features cpu-profiling'
    : reason === 'unsupported_platform' && !statsEnabled
      ? 'cargo build --bin yam_server --features cpu-stats'
      : null;
  return { statsEnabled, profileEnabled, profileLabel, buildCommand };
}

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
