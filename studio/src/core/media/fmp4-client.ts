import { createFile, MP4BoxBuffer } from 'mp4box';
import { MediaFailure } from './media-error.ts';
import { frameAudioCodec } from './audio-codec.ts';
import { readLiveBody } from './live-body.ts';
import type { PlayerContext, PlayerHandle } from './playback';

// Probe only the initialization segment. After this the browser handles all
// fragment boundaries, including a box spread across many fetch chunks.
const MAX_INIT_BYTES = 1024 * 1024;

function initialization() {
  const file = createFile(false);
  let mime: string | undefined;
  let offset = 0;
  const prefix: Uint8Array<ArrayBuffer>[] = [];
  file.onError = (module, message) => {
    throw new MediaFailure('mp4Init', { cause: { module, message } });
  };
  file.onReady = (info) => {
    const tracks = [...info.videoTracks, ...info.audioTracks];
    if (!info.isFragmented || !tracks.length) throw new MediaFailure('mp4Tracks');
    const codecs = tracks.map(({ codec }) => codec.toLowerCase() === 'opus' ? 'opus' : codec);
    mime = `${info.videoTracks.length ? 'video' : 'audio'}/mp4; codecs="${codecs.join(',')}"`;
    if (!MediaSource.isTypeSupported(mime)) {
      const audio = info.audioTracks.map(track => frameAudioCodec(track.codec));
      if (audio.includes('AC-3')) throw new MediaFailure('mp4Ac3Codecs');
      if (audio.includes('E-AC-3')) throw new MediaFailure('mp4Eac3Codecs');
      if (audio.includes('MPEG Audio')) throw new MediaFailure('mp4MpegAudioCodecs');
      if (audio.includes('MP3')) throw new MediaFailure('mp4Mp3Codecs');
      throw new MediaFailure('mp4Codecs');
    }
  };
  return (data: Uint8Array<ArrayBuffer>) => {
    const length = Math.min(data.byteLength, MAX_INIT_BYTES - offset);
    if (length <= 0 || prefix.length >= 1024) throw new MediaFailure('mp4InitLimit');
    prefix.push(data);
    file.appendBuffer(MP4BoxBuffer.fromArrayBuffer(data.slice(0, length).buffer, offset));
    offset += length;
    if (!mime) return null;
    return { mime, prefix };
  };
}

function waitFor(target: EventTarget, success: string, signal: AbortSignal, initiate: () => void) {
  return new Promise<void>((resolve, reject) => {
    signal.throwIfAborted();
    const done = () => { cleanup(); resolve(); };
    const fail = () => { cleanup(); reject(new MediaFailure('mp4Buffer')); };
    const cleanup = () => {
      target.removeEventListener(success, done);
      target.removeEventListener('error', fail);
      target.removeEventListener('abort', fail);
      signal.removeEventListener('abort', fail);
    };
    target.addEventListener(success, done);
    target.addEventListener('error', fail);
    target.addEventListener('abort', fail);
    signal.addEventListener('abort', fail);
    try { initiate(); } catch (error) { cleanup(); reject(error); }
  });
}

// Skip only the gaps between playable ranges, never the contents of a range.
export function nextPlayableTime(ranges: TimeRanges, current: number) {
  for (let i = 0; i < ranges.length; i++) {
    if (current < ranges.start(i)) return ranges.start(i);
    if (current < ranges.end(i)) return current;
  }
  return current;
}

async function pump(url: string, ctx: PlayerContext, source: MediaSource, objectUrl: string) {
  const { video, signal } = ctx;
  await waitFor(source, 'sourceopen', signal, () => { video.src = objectUrl; });
  let probe: ReturnType<typeof initialization> | null = initialization();
  let buffer: SourceBuffer | undefined;
  const append = async (data: Uint8Array<ArrayBuffer>) => {
    const sink = buffer;
    if (!sink) throw new MediaFailure('mp4Incomplete');
    await waitFor(sink, 'updateend', signal, () => sink.appendBuffer(data));
    const ranges = sink.buffered;
    if (!ranges.length) return;
    const end = ranges.end(ranges.length - 1);
    // Preserve the beginning of a requested GOP replay. Throttle the reader
    // until playback makes room, instead of seeking past buffered samples.
    for (;;) {
      const next = nextPlayableTime(ranges, video.currentTime);
      if (next > video.currentTime) video.currentTime = next;
      if (video.paused) void video.play().catch(() => {});
      if (end - video.currentTime <= 12) break;
      await waitFor(video, 'timeupdate', signal, () => {});
    }
    const cut = video.currentTime - 15;
    if (cut > 0 && ranges.start(0) < cut - 5) {
      await waitFor(sink, 'updateend', signal, () => sink.remove(0, cut));
    }
  };
  await readLiveBody(url, signal, ctx.onSession, async (data) => {
    if (!probe) return append(data);
    const init = probe(data);
    if (!init) return;
    probe = null;
    buffer = source.addSourceBuffer(init.mime);
    for (const chunk of init.prefix) await append(chunk);
  });
  if (!buffer) throw new MediaFailure('mp4Incomplete');
  if (source.readyState === 'open') source.endOfStream();
}

export function startFmp4(url: string, ctx: PlayerContext): PlayerHandle {
  if (typeof MediaSource === 'undefined') throw new MediaFailure('mseUnsupported');
  const source = new MediaSource();
  const objectUrl = URL.createObjectURL(source);
  void pump(url, ctx, source, objectUrl).catch((error) => {
    if (!ctx.signal.aborted) ctx.onError(MediaFailure.from('mp4Playback', error));
  });
  return { stop() { URL.revokeObjectURL(objectUrl); } };
}
