import { MediaFailure } from './media-error.ts';
import type { MoqSession } from './moq-session.ts';

export const MOQ_AUDIO_FORMAT = { sampleRate: 48_000, numberOfChannels: 2, bitrate: 128_000 } as const;
const FRAMES = MOQ_AUDIO_FORMAT.sampleRate / 50; // 20 ms, independent of the render quantum.
export const MAX_AUDIO_BLOCKS = 50; // 1 s / 384 kB of stereo PCM in flight.

export function audioTrackProcessor() {
  return (globalThis as typeof globalThis & {
    MediaStreamTrackProcessor?: new (init: { track: MediaStreamTrack }) => {
      readable: ReadableStream<AudioData>;
    };
  }).MediaStreamTrackProcessor;
}

export function canCaptureMoqAudio() {
  return typeof audioTrackProcessor() === 'function' || (
    typeof AudioData === 'function' && typeof AudioWorkletNode === 'function' &&
    typeof AudioContext === 'function' && 'audioWorklet' in AudioContext.prototype
  );
}

type CaptureBlock = { frame: number; pcm: Float32Array } | null;

/** Borrow the source track. Only the publisher's source owner may stop it. */
export async function prepareAudioWorklet(track: MediaStreamTrack, session: MoqSession) {
  const controller = new AbortController();
  // Stop capture immediately even when the session still has writes to drain.
  const signal = AbortSignal.any([session.signal, controller.signal]);
  signal.throwIfAborted();
  if (!canCaptureMoqAudio() || track.readyState === 'ended') throw new MediaFailure('moqAudioCapture');

  try {
    const { sampleRate, numberOfChannels } = MOQ_AUDIO_FORMAT;
    const ctx = new AudioContext({ sampleRate });
    signal.addEventListener('abort', () => { void ctx.close().catch(() => {}); }, { once: true });
    track.addEventListener('ended', () => session.fail('moqAudioCapture'), { signal, once: true });

    // Request resume while the user's activation is still available. Keep the
    // module external even in a relative-base Pages build (no blob:/data: CSP).
    const url = new URL('./moq-audio-worklet.js?no-inline', import.meta.url);
    await Promise.all([ctx.resume(), ctx.audioWorklet.addModule(url)]);
    signal.throwIfAborted();
    const source = ctx.createMediaStreamSource(new MediaStream([track]));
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
      source.disconnect();
      node.port.close();
      node.disconnect();
    }, { once: true });

    return {
      stop: () => controller.abort(),
      start(consume: (data: AudioData) => void) {
        signal.throwIfAborted();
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
            try { consume(data); }
            finally { data.close(); }
            // AudioData copied the samples. Return their storage for reuse.
            if (!signal.aborted) node.port.postMessage(pcm, [pcm.buffer]);
          } catch (cause) {
            session.fail('moqAudioCapture', cause);
          }
        };
        node.port.postMessage('start');
        source.connect(node);
      },
    };
  } catch (cause) {
    controller.abort();
    session.signal.throwIfAborted();
    throw MediaFailure.from('moqAudioCapture', cause);
  }
}
