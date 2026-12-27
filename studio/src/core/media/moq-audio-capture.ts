import { MediaFailure } from './media-error.ts';
import type { MoqSession } from './moq-session.ts';

export const MOQ_AUDIO_FORMAT = { sampleRate: 48_000, numberOfChannels: 2, bitrate: 128_000 } as const;
const FRAMES = MOQ_AUDIO_FORMAT.sampleRate / 50; // 20 ms, independent of the render quantum.
export const MAX_AUDIO_BLOCKS = 50; // 1 s / 384 kB of stereo PCM in flight.

type ConsumeAudio = (data: AudioData, capturePerfUs: number) => void;
type StartCapture = (consume: ConsumeAudio) => void;

function audioTrackProcessor() {
  return (globalThis as typeof globalThis & {
    MediaStreamTrackProcessor?: new (init: { track: MediaStreamTrack }) => {
      readable: ReadableStream<AudioData>;
    };
  }).MediaStreamTrackProcessor;
}

function canUseWorklet() {
  return typeof AudioData === 'function' && typeof AudioWorkletNode === 'function' &&
    typeof AudioContext === 'function' && 'audioWorklet' in AudioContext.prototype;
}

// The picker has no source yet. Only constructing the processor for the
// selected track can tell whether this browser exposes it for audio.
export function canCaptureMoqAudio() {
  return typeof audioTrackProcessor() === 'function' || canUseWorklet();
}

function prepareProcessor(track: MediaStreamTrack, session: MoqSession, signal: AbortSignal): StartCapture | undefined {
  const Processor = audioTrackProcessor();
  if (typeof Processor !== 'function') return;
  const { sampleRate, channelCount } = track.getSettings();
  // Use the audio graph for resampling and channel mixing when necessary.
  if ((sampleRate && sampleRate !== MOQ_AUDIO_FORMAT.sampleRate)
    || (channelCount && channelCount !== MOQ_AUDIO_FORMAT.numberOfChannels)) return;

  let processor;
  try {
    processor = new Processor({ track });
  } catch (cause) {
    if (canUseWorklet() && (cause instanceof TypeError ||
      (cause instanceof DOMException && cause.name === 'NotSupportedError'))) return;
    throw cause;
  }

  const reader = processor.readable.getReader();
  signal.addEventListener('abort', () => {
    void reader.cancel().catch(() => {});
    reader.releaseLock();
  }, { once: true });
  let consume: ConsumeAudio | undefined;
  // Drain pre-publication samples immediately. They predate the shared video
  // clock and must not be replayed after a slow handshake. EOF during setup
  // also belongs to the session, even if the video track is still live.
  void (async () => {
    try {
      while (!signal.aborted) {
        const { done, value: data } = await reader.read();
        if (done) {
          if (!signal.aborted) session.fail('moqAudioCapture');
          return;
        }
        try {
          if (signal.aborted) return;
          if (data.sampleRate !== MOQ_AUDIO_FORMAT.sampleRate ||
            data.numberOfChannels !== MOQ_AUDIO_FORMAT.numberOfChannels) {
            return session.fail('moqAudioCapture');
          }
          consume?.(data, performance.now() * 1000 - data.duration);
        } finally {
          data.close();
        }
      }
    } catch (cause) {
      if (!signal.aborted) session.fail('moqAudioCapture', cause);
    }
  })();
  return accept => { consume = accept; };
}

type CaptureBlock = { frame: number; pcm: Float32Array } | null;

async function prepareWorklet(track: MediaStreamTrack, session: MoqSession, signal: AbortSignal): Promise<StartCapture> {
  if (!canUseWorklet()) throw new MediaFailure('moqAudioCapture');
  const { sampleRate, numberOfChannels } = MOQ_AUDIO_FORMAT;
  const ctx = new AudioContext({ sampleRate });
  signal.addEventListener('abort', () => { void ctx.close().catch(() => {}); }, { once: true });
  if (ctx.sampleRate !== sampleRate) throw new MediaFailure('moqAudioCapture');

  // Request resume while the user's activation is still available. Keep the
  // module external even in a relative-base Pages build (no blob:/data: CSP).
  const url = new URL('./moq-audio-worklet.js?no-inline', import.meta.url);
  await Promise.all([ctx.resume(), ctx.audioWorklet.addModule(url)]);
  signal.throwIfAborted();
  const source = ctx.createMediaStreamSource(new MediaStream([track]));
  signal.addEventListener('abort', () => source.disconnect(), { once: true });
  const node = new AudioWorkletNode(ctx, 'yams-moq-audio', {
    numberOfInputs: 1,
    numberOfOutputs: 0, // Never monitor a live microphone through the speakers.
    channelCountMode: 'explicit',
    channelCount: numberOfChannels,
    processorOptions: { frames: FRAMES, capacity: MAX_AUDIO_BLOCKS },
  });
  node.onprocessorerror = event => session.fail('moqAudioCapture', event);
  node.port.onmessageerror = event => session.fail('moqAudioCapture', event);
  signal.addEventListener('abort', () => {
    node.onprocessorerror = node.port.onmessage = node.port.onmessageerror = null;
    node.port.close();
    node.disconnect();
  }, { once: true });

  return consume => {
    // Map the sample clock to video's performance clock once, independent
    // of message latency, render quantum size or main thread scheduling.
    const originUs = Math.round(performance.now() * 1000 - ctx.currentTime * 1_000_000);
    node.port.onmessage = ({ data: block }: MessageEvent<CaptureBlock>) => {
      if (signal.aborted) return;
      if (!block) return session.fail('moqBacklog');
      const { frame, pcm } = block;
      try {
        const data = new AudioData({
          format: 'f32-planar', sampleRate, numberOfChannels, numberOfFrames: FRAMES,
          timestamp: originUs + Math.round(frame * 1_000_000 / sampleRate), data: pcm,
        });
        try { consume(data, data.timestamp); }
        finally { data.close(); }
        // AudioData copied the samples. Return their storage for reuse.
        if (!signal.aborted) node.port.postMessage(pcm, [pcm.buffer]);
      } catch (cause) {
        session.fail('moqAudioCapture', cause);
      }
    };
    source.connect(node);
    node.port.postMessage('start');
  };
}

/** Borrow the source track. Only the publisher's source owner may stop it. */
export async function prepareMoqAudioCapture(track: MediaStreamTrack, session: MoqSession) {
  const controller = new AbortController();
  // Stop capture immediately even when the session still has writes to drain.
  const signal = AbortSignal.any([session.signal, controller.signal]);
  signal.throwIfAborted();
  if (track.readyState === 'ended') throw new MediaFailure('moqAudioCapture');
  track.addEventListener('ended', () => session.fail('moqAudioCapture'), { signal, once: true });
  try {
    const start = prepareProcessor(track, session, signal) ?? await prepareWorklet(track, session, signal);
    signal.throwIfAborted();
    return {
      stop: () => controller.abort(),
      start(consume: ConsumeAudio) {
        signal.throwIfAborted();
        try { start(consume); }
        catch (cause) { throw MediaFailure.from('moqAudioCapture', cause); }
      },
    };
  } catch (cause) {
    controller.abort();
    session.signal.throwIfAborted();
    throw MediaFailure.from('moqAudioCapture', cause);
  }
}
