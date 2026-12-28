import { MediaFailure } from './media-error.ts';
import type { PlayerContext, PlayerHandle } from './playback';
import { assetRequest } from './media-request.ts';
import { dashTransport, directClock } from './dash-transport.ts';

export async function startHls(url: string, ctx: PlayerContext, lowLatencyMode: boolean): Promise<PlayerHandle> {
  const { default: Hls, FetchLoader } = await import('hls.js');
  ctx.signal.throwIfAborted();
  if (!Hls.isSupported()) throw new MediaFailure('hlsUnsupported');
  const player = new Hls({
    loader: FetchLoader, lowLatencyMode, backBufferLength: 20,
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

const DASH_ABORTED_CODES = new Set([1]);
const DASH_MANIFEST_DOWNLOAD_CODES = new Set([11, 25]);
const DASH_MANIFEST_PARSE_CODES = new Set([10, 22, 31, 32, 34]);
const DASH_TRANSPORT_DOWNLOAD_CODES = new Set([2, 12, 15, 16, 17, 18, 19, 26, 27, 28, 29]);
const DASH_UNSUPPORTED_CODES = new Set([4, 5, 23, 24, 36]);
const DASH_DECODE_CODES = new Set([3, 20, 21, 35]);

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return typeof value === 'object' && value !== null ? value as Record<string, unknown> : undefined;
}

function validHttpStatus(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isInteger(value) && value >= 100 && value <= 599
    ? value : undefined;
}

export function classifyDashError(event: unknown, aborted: boolean): MediaFailure | null {
  if (aborted) return null;
  const ev = asRecord(event);
  const errObj = asRecord(ev?.error);
  const errorKind = typeof ev?.error === 'string' ? ev.error : undefined;
  const code = typeof errObj?.code === 'number' && Number.isFinite(errObj.code) ? errObj.code : undefined;
  if (code !== undefined && DASH_ABORTED_CODES.has(code)) return null;
  const status = validHttpStatus(asRecord(asRecord(errObj?.data)?.response)?.status)
    ?? validHttpStatus(asRecord(ev?.request)?.status)
    ?? validHttpStatus(asRecord(asRecord(ev?.event)?.request)?.status);
  const options: ErrorOptions = { cause: event };

  if (code !== undefined && DASH_MANIFEST_DOWNLOAD_CODES.has(code)) {
    return status !== undefined ? MediaFailure.http('dashManifest', status, options) : new MediaFailure('dashManifest', options);
  }
  if ((code !== undefined && DASH_MANIFEST_PARSE_CODES.has(code)) || errorKind === 'manifestError') {
    return new MediaFailure('dashManifest', options);
  }
  if ((code !== undefined && DASH_TRANSPORT_DOWNLOAD_CODES.has(code)) || errorKind === 'download') {
    return status !== undefined ? MediaFailure.http('dashTransport', status, options) : new MediaFailure('dashTransport', options);
  }
  if ((code !== undefined && DASH_UNSUPPORTED_CODES.has(code)) || errorKind === 'capability') {
    return new MediaFailure('dashUnsupported', options);
  }
  if ((code !== undefined && DASH_DECODE_CODES.has(code)) || errorKind === 'mediasource') {
    return new MediaFailure('dashDecode', options);
  }
  return status !== undefined ? MediaFailure.http('dashPlayback', status, options) : new MediaFailure('dashPlayback', options);
}

export async function startDash(
  url: string,
  ctx: PlayerContext,
  protocol: 'dash' | 'dash-isoff',
  loadDash: () => Promise<Pick<typeof import('dashjs'), 'MediaPlayer'>> = () => import('dashjs'),
): Promise<PlayerHandle> {
  const { MediaPlayer } = await loadDash();
  ctx.signal.throwIfAborted();
  if (typeof MediaSource === 'undefined') throw new MediaFailure('dashUnsupported');
  const player = MediaPlayer().create();
  try {
    player.updateSettings({
      debug: { logLevel: 0 },
      // Anchor DVR range to <SegmentTimeline> across encoder clock drift and <2s startup windows.
      // Note: dash.js 5.3 sums S@d from S[0]@t, so timeline gaps under-report range.end until evicted.
      streaming: {
        timeShiftBuffer: {
          calcFromSegmentTimeline: true,
          fallbackToSegmentTimeline: true,
        },
      },
    });
    const loader = dashTransport(url, ctx.signal);
    player.extend('XHRLoader', loader, true);
    player.extend('FetchLoader', loader, true);
    player.extend('DashAdapter', directClock, true);
    if (protocol === 'dash-isoff') {
      // Discovery may be unavailable or lack a sample rate. When the MPD
      // arrives, don't silently accept video after dash.js drops all audio.
      player.on(MediaPlayer.events.ADAPTATION_SET_REMOVED_NO_CAPABILITIES, event => {
        if (ctx.signal.aborted || event.remainingAdaptationSets.length) return;
        const set = asRecord(event.adaptationSet);
        if (set?.contentType === 'audio' || set?.mimeType === 'audio/mp4') {
          ctx.onError(new MediaFailure('dashIsoffBrowser'));
        }
      });
    }
    player.on(MediaPlayer.events.ERROR, (event: unknown) => {
      const failure = classifyDashError(event, ctx.signal.aborted);
      if (failure) ctx.onError(failure);
    });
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
