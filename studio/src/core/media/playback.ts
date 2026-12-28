import type { MediaFailure } from './media-error.ts';
import { mediaUrl, type PlayProto, type PlayRequest } from './media-request.ts';
import { startWhepPlay, type WhepPlayerHandle } from './whep-client.ts';
import { startMoqPlay } from './moq-play-client.ts';

export interface PlayerContext {
  video: HTMLVideoElement;
  signal: AbortSignal;
  preferredVideoCodec?: string;
  onError: (error: MediaFailure) => void;
  onSession: (id: string) => void;
  onDecoded: (kind: 'video' | 'audio') => void;
}
export interface PlayerHandle {
  stream?: MediaStream;
  whep?: WhepPlayerHandle;
  stop: () => void | Promise<void>;
}
type Open = (request: PlayRequest, context: PlayerContext) => Promise<PlayerHandle>;

/** Protocol adapters own their transports. The viewport owns the element, the
 * attempt and its cancellation, including handles returned after cancellation. */
const openHls: Open = async (req, ctx) => {
  const { startHls } = await import('./manifest-client');
  const transport = req.protocol === 'hls-ts';
  return startHls(mediaUrl(transport ? 'hls-ts' : 'hls', req, req.options), ctx, !transport);
};

const openDash: Open = async (req, ctx) => {
  const { startDash } = await import('./manifest-client');
  const protocol = req.protocol === 'dash-isoff' ? 'dash-isoff' : 'dash';
  return startDash(mediaUrl(protocol, req, req.options), ctx, protocol);
};

export const PLAYERS: Record<PlayProto, Open> = {
  async whep(req, ctx) {
    const whep = await startWhepPlay({ ...req, ...req.options, signal: ctx.signal, preferredVideoCodec: ctx.preferredVideoCodec });
    ctx.onSession(whep.sessionId);
    return { stream: whep.stream, whep, stop: whep.stop };
  },
  moq: (req, ctx) => startMoqPlay({
    ...req, tracks: req.options.tracks, signal: ctx.signal, onError: ctx.onError,
    onDecoded: ctx.onDecoded,
  }),
  async httpflv(req, ctx) {
    const { startHttpFlvPlay } = await import('./httpflv-client');
    ctx.signal.throwIfAborted();
    return startHttpFlvPlay({
      ...req, ...req.options, videoElement: ctx.video, onError: ctx.onError, onSession: ctx.onSession,
    });
  },
  async httpfmp4(req, ctx) {
    const { startFmp4 } = await import('./fmp4-client');
    ctx.signal.throwIfAborted();
    return startFmp4(mediaUrl('httpfmp4', req, req.options), ctx);
  },
  hls: openHls,
  'hls-ts': openHls,
  dash: openDash,
  'dash-isoff': openDash,
};
