import { MediaFailure } from './media-error.ts';
import type { PlayerContext, PlayerHandle } from './playback';
import { assetRequest } from './media-request.ts';
import { dashTransport, directClock } from './dash-transport.ts';

export async function startHls(url: string, ctx: PlayerContext): Promise<PlayerHandle> {
  const { default: Hls, FetchLoader } = await import('hls.js');
  ctx.signal.throwIfAborted();
  if (!Hls.isSupported()) throw new MediaFailure('hlsUnsupported');
  const player = new Hls({
    loader: FetchLoader, lowLatencyMode: true, backBufferLength: 20,
    fetchSetup: async ({ url: child }, init) => {
      ctx.signal.throwIfAborted();
      return assetRequest(url, child, init);
    },
  });
  try {
    player.on(Hls.Events.ERROR, (_, data) => {
      if (!data.fatal) return;
      const status = data.response?.code;
      ctx.onError(typeof status !== 'number' ? MediaFailure.from('hlsPlayback', data.error)
        : MediaFailure.http('hlsPlayback', status, { cause: data.error }));
    });
    player.on(Hls.Events.MANIFEST_PARSED, () => {
      if (!ctx.signal.aborted) void ctx.video.play().catch(() => {});
    });
    player.attachMedia(ctx.video);
    player.loadSource(url);
    return { stop: () => player.destroy() };
  } catch (error) {
    player.destroy();
    throw error;
  }
}

// An MPD refresh can skip the segment containing dash.js's initial seek.
// Its regular gap handling may wait for that seek to finish. Only intervene
// before first playback, and only between two already buffered ranges.
export function dashStartupRecovery(video: HTMLVideoElement, signal: AbortSignal) {
  let started = false;
  const recover = () => {
    if (started || signal.aborted || video.paused || video.readyState >= 3) return;
    const { buffered, currentTime } = video;
    for (let i = 1; i < buffered.length; i++) {
      // While waiting the element may report the preceding frame's PTS.
      if (currentTime < buffered.start(i - 1) || currentTime + 0.04 < buffered.end(i - 1)) break;
      const next = buffered.start(i);
      if (currentTime < next) {
        video.currentTime = next;
        return;
      }
    }
  };
  video.addEventListener('waiting', recover, { signal });
  video.addEventListener('playing', () => {
    started = true;
    video.removeEventListener('waiting', recover);
  }, { once: true, signal });
  return recover;
}

export async function startDash(url: string, ctx: PlayerContext): Promise<PlayerHandle> {
  const { MediaPlayer } = await import('dashjs');
  ctx.signal.throwIfAborted();
  if (typeof MediaSource === 'undefined') throw new MediaFailure('dashUnsupported');
  const player = MediaPlayer().create();
  try {
    player.updateSettings({ debug: { logLevel: 0 } });
    const loader = dashTransport(url, ctx.signal);
    player.extend('XHRLoader', loader, true);
    player.extend('FetchLoader', loader, true);
    player.extend('DashAdapter', directClock, true);
    player.on(MediaPlayer.events.ERROR, (cause: unknown) => ctx.onError(new MediaFailure('dashPlayback', { cause })));
    player.on(MediaPlayer.events.BUFFER_LEVEL_UPDATED, dashStartupRecovery(ctx.video, ctx.signal));
    player.initialize(ctx.video, undefined, true);
    player.clearDefaultUTCTimingSources();
    player.attachSource(url);
    return { stop: () => player.destroy() };
  } catch (error) {
    player.destroy();
    throw error;
  }
}
