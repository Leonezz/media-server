import { MediaFailure, type MoqTrackRole } from './media-error.ts';
import { playbackIssue } from './audio-codec.ts';
import { moqNamespace, type StreamTarget, type TrackSelection } from './media-request.ts';
import {
  TRACK_DOES_NOT_EXIST, LOC_PROP_VIDEO_FRAME_MARKING, base64ToBytes, bytesToBase64,
  type Properties, type MoqObject,
} from './moq-wire.ts';
import { pending, startMoqSession, type MoqSession, type Subscription } from './moq-session.ts';
import { initProperty, MsfCatalog, msfPayload, type CatalogTrack } from './moq-catalog.ts';
import { LocClock, PlaybackRouter, type TrackDelivery } from './moq-delivery.ts';

const CATALOG_REPAIR_TIMEOUT_MS = 5000;

export interface MoqPlayerHandle {
  stream: MediaStream;
  stop: () => Promise<void>;
}

interface MoqPlayOptions extends StreamTarget {
  tracks?: TrackSelection;
  signal?: AbortSignal;
  onDecoded?: (kind: 'video' | 'audio') => void;
  onError?: (error: MediaFailure) => void;
}

export function startMoqPlay(opts: MoqPlayOptions): Promise<MoqPlayerHandle> {
  return startMoqSession(opts, session => preparePlayer(opts, session));
}

async function preparePlayer(opts: MoqPlayOptions, session: MoqSession) {
  const { signal } = session;
  const auto = (opts.tracks ?? 'auto') === 'auto';
  const wantVideo = opts.tracks !== 'audio';
  let receiveVideo = wantVideo;
  const receiveAudio = opts.tracks !== 'video' && typeof AudioDecoder !== 'undefined';
  if (receiveVideo && typeof VideoDecoder === 'undefined') {
    throw new MediaFailure('videoDecoderUnsupported');
  }
  if (!receiveVideo && !receiveAudio) throw new MediaFailure('audioDecoderUnsupported');

  const namespace = moqNamespace(opts);
  const router = new PlaybackRouter(signal);
  const wt = await session.connect(router);
  signal.throwIfAborted();

  const canvas = document.createElement('canvas');
  canvas.width = 1280;
  canvas.height = 720;
  const ctx2d = canvas.getContext('2d')!;
  ctx2d.fillStyle = '#000';
  ctx2d.fillRect(0, 0, canvas.width, canvas.height);
  const outStream = receiveVideo ? canvas.captureStream(60) : new MediaStream();

  let audioCtx: AudioContext | null = null;
  let audioDest: MediaStreamAudioDestinationNode | null = null;
  let nextAudioPlayTime = 0;
  const decoders: { video: VideoDecoder | null; audio: AudioDecoder | null } = {
    video: null, audio: null,
  };
  signal.addEventListener('abort', () => {
    for (const decoder of Object.values(decoders)) {
      if (decoder && decoder.state !== 'closed') decoder.close();
    }
    void audioCtx?.close().catch(() => {});
    for (const track of new Set([...outStream.getTracks(), ...(audioDest?.stream.getAudioTracks() ?? [])])) track.stop();
  }, { once: true });

  if (receiveAudio) {
    try {
      audioCtx = new AudioContext({ sampleRate: 48000 });
      audioDest = audioCtx.createMediaStreamDestination();
      for (const at of audioDest.stream.getAudioTracks()) {
        outStream.addTrack(at);
      }
    } catch (cause) {
      if (!receiveVideo) throw new MediaFailure('moqAudioOutput', { cause });
    }
  }

  let subscriptionsSettled = false;
  let decoded = false;
  const selectVideo = (video: boolean) => {
    if (video === receiveVideo) return;
    receiveVideo = video;
    if (!subscriptionsSettled) decoded = false;
    if (video) {
      for (const track of canvas.captureStream(60).getVideoTracks()) outStream.addTrack(track);
    } else {
      for (const track of outStream.getVideoTracks()) {
        outStream.removeTrack(track);
        track.stop();
      }
    }
  };

  // The selected decoder owns both first output and the progress deadline.
  // Neither a blank canvas nor optional audio can mask a stalled video track.
  const onOutput = (kind: 'video' | 'audio') => {
    if (signal.aborted || kind !== (receiveVideo ? 'video' : 'audio')) return;
    session.progress();
    if (decoded) return;
    decoded = true;
    if (subscriptionsSettled) opts.onDecoded?.(kind);
  };
  let waitingForVideoKey = true;
  let activeVideoSig = '';
  let activeAudioSig = '';
  let singleStreamOpus = false;

  type MediaRole = Exclude<MoqTrackRole, 'catalog'>;
  const releaseDecoder = (role: MediaRole) => {
    const decoder = decoders[role];
    decoders[role] = null;
    if (decoder && decoder.state !== 'closed') decoder.close();
    if (role === 'video') {
      activeVideoSig = '';
      waitingForVideoKey = true;
    } else {
      activeAudioSig = '';
      singleStreamOpus = false;
      nextAudioPlayTime = 0;
    }
  };

  const ensureVideoDecoder = (codec: string, initDataB64?: string) => {
    const sig = `${codec}|${initDataB64 ?? ''}`;
    if (decoders.video && decoders.video.state !== 'closed' && activeVideoSig === sig) return;
    if (!decoders.video || decoders.video.state === 'closed') {
      const decoder = new VideoDecoder({
        output: (frame) => {
          try {
            if (signal.aborted || !receiveVideo || decoders.video !== decoder) return;
            if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
              canvas.width = frame.displayWidth || 1280;
              canvas.height = frame.displayHeight || 720;
            }
            ctx2d.drawImage(frame, 0, 0, canvas.width, canvas.height);
          } catch (cause) {
            session.fail('moqVideoOutput', cause);
            return;
          } finally {
            frame.close();
          }
          onOutput('video');
        },
        error: (cause) => { if (receiveVideo && decoders.video === decoder) session.fail('moqVideoDecode', cause); },
      });
      decoders.video = decoder;
    }

    const cfg: VideoDecoderConfig = {
      codec,
      optimizeForLatency: true,
    };
    try {
      if (initDataB64) {
        cfg.description = base64ToBytes(initDataB64) as BufferSource;
      }
      decoders.video.configure(cfg);
      activeVideoSig = sig;
      waitingForVideoKey = true;
    } catch (cause) {
      session.fail('moqVideoConfig', cause);
    }
  };

  const ensureAudioDecoder = (
    codec: string,
    sampleRate: number,
    channels: number,
    initDataB64?: string,
  ) => {
    if (typeof AudioDecoder === 'undefined' || !audioCtx || !audioDest) return;
    const sig = `${codec}|${sampleRate}|${channels}|${initDataB64 ?? ''}`;
    if (decoders.audio && decoders.audio.state !== 'closed' && activeAudioSig === sig) return;
    if (!decoders.audio || decoders.audio.state === 'closed') {
      const decoder = new AudioDecoder({
        output: (audioData) => {
          try {
            if (signal.aborted || !audioCtx || !audioDest || decoders.audio !== decoder) return;
            const numCh = audioData.numberOfChannels;
            const numFrames = audioData.numberOfFrames;
            const audioBuf = audioCtx.createBuffer(numCh, numFrames, audioData.sampleRate);
            for (let ch = 0; ch < numCh; ch++) {
              const chData = new Float32Array(numFrames);
              audioData.copyTo(chData, { planeIndex: ch, format: 'f32-planar' });
              audioBuf.copyToChannel(chData, ch);
            }
            const src = audioCtx.createBufferSource();
            src.buffer = audioBuf;
            src.connect(audioDest);
            const now = audioCtx.currentTime;
            if (nextAudioPlayTime < now || nextAudioPlayTime > now + 0.35) {
              nextAudioPlayTime = now + 0.02;
            }
            src.start(nextAudioPlayTime);
            nextAudioPlayTime += audioBuf.duration;
          } catch (cause) {
            if (!receiveVideo) session.fail('moqAudioSample', cause);
            return;
          } finally {
            audioData.close();
          }
          onOutput('audio');
        },
        error: (cause) => { if (!receiveVideo && decoders.audio === decoder) session.fail('moqAudioDecode', cause); },
      });
      decoders.audio = decoder;
    }

    const acfg: AudioDecoderConfig = {
      codec,
      sampleRate,
      numberOfChannels: channels,
    };
    try {
      const description = initDataB64 ? base64ToBytes(initDataB64) : undefined;
      if (description) acfg.description = description as BufferSource;
      decoders.audio.configure(acfg);
      activeAudioSig = sig;
      // Only bare WebCodecs Opus or mapping family 0 carries a single
      // elementary stream. Other mappings use self-delimited framing.
      singleStreamOpus = codec.toLowerCase() === 'opus' && (channels === 1 || channels === 2) &&
        (!description || (description.length === 19 &&
          new TextDecoder().decode(description.subarray(0, 8)) === 'OpusHead' &&
          description[8] === 1 && description[9] === channels && description[18] === 0));
    } catch (cause) {
      // A failed configure() can leave WebCodecs configured for the old
      // audio stream. Discard it even when playback can continue on video.
      releaseDecoder('audio');
      if (!receiveVideo) session.fail('moqAudioConfig', cause);
    }
  };

  interface Binding {
    track: CatalogTrack;
    delivery: TrackDelivery;
    clock: LocClock;
  }
  const bindings = new Map<MediaRole, Binding>();
  const retire = (role: MediaRole) => {
    const binding = bindings.get(role);
    if (!binding) return;
    binding.delivery.retire();
    bindings.delete(role);
    releaseDecoder(role);
  };

  const subscribeMedia = async (role: MediaRole, track: CatalogTrack, optional: boolean) => {
    const binding = bindings.get(role);
    const previous = binding?.track;
    // Keep bitrate-only changes on the existing alias. A different decoder
    // contract needs a fresh subscription, including its properties and Fill.
    // For a given role the catalog already validated the only legal LOC
    // config ID. Its hexadecimal spelling and the initRef name are immaterial.
    if (binding && previous?.identity === track.identity && previous.mapping === track.mapping &&
      previous.init?.type === track.init?.type &&
      (track.init?.type !== 'inline' || previous.init?.data === track.init.data) &&
      previous.descriptor.codec === track.descriptor.codec &&
      previous.descriptor.samplerate === track.descriptor.samplerate &&
      previous.descriptor.channelConfig === track.descriptor.channelConfig) {
      if (previous.descriptor.timescale !== track.descriptor.timescale) binding.clock.reset();
      binding.track = track;
      return true;
    }
    retire(role);
    const clock = new LocClock();
    let source: Subscription;
    let initialised = false;
    const configureDecoder = (data?: string) => {
      const desc = track.descriptor;
      if (role === 'video') ensureVideoDecoder(desc.codec!, data);
      else {
        const channels = Number(desc.channelConfig);
        if (!Number.isSafeInteger(channels) || channels <= 0) throw new MediaFailure('moqAudioConfig');
        ensureAudioDecoder(desc.codec!, desc.samplerate!, channels, data);
      }
      initialised = decoders[role]?.state === 'configured';
    };
    const readInit = (scope: 'track-property' | 'object-property', properties: Properties) => {
      try { return initProperty(track, scope, properties); }
      catch (cause) { throw new MediaFailure(role === 'video' ? 'moqVideoConfig' : 'moqAudioConfig', { cause }); }
    };
    const gap = () => {
      clock.reset();
      if (role === 'video') waitingForVideoKey = true;
    };
    const sample = async (object: MoqObject) => {
      if (!object.payload.length) return;
      const payload = await msfPayload(object, source.properties, false);
      if (signal.aborted || bindings.get(role)?.delivery.subscription !== source) return;
      const bytes = readInit('object-property', object.properties);
      if (bytes) {
        const prior = activeAudioSig;
        configureDecoder(bytesToBase64(bytes));
        if (role === 'audio' && activeAudioSig !== prior) clock.reset();
      }
      if (!initialised) return;
      let timestamp: number | null;
      try {
        timestamp = clock.timestamp(object, source.properties, track.descriptor.codec!, payload,
          role === 'audio' && singleStreamOpus);
      } catch (cause) {
        throw new MediaFailure('moqTimestamp', { cause });
      }
      if (timestamp === null) throw new MediaFailure('moqTimestamp');
      if (role === 'video' && receiveVideo && decoders.video?.state === 'configured') {
        const marking = object.properties.get(BigInt(LOC_PROP_VIDEO_FRAME_MARKING));
        const independent = marking instanceof Uint8Array ? (marking[0] & 0x20) !== 0 : object.objectId === 0n;
        if (waitingForVideoKey && !independent) return;
        waitingForVideoKey = false;
        decoders.video.decode(new EncodedVideoChunk({
          type: independent ? 'key' : 'delta', timestamp, data: payload as BufferSource,
        }));
      } else if (role === 'audio' && decoders.audio?.state === 'configured') {
        if (audioCtx?.state === 'suspended') void audioCtx.resume().catch(() => {});
        decoders.audio.decode(new EncodedAudioChunk({ type: 'key', timestamp, data: payload as BufferSource }));
      }
    };
    const delivery = await router.subscribe(wt, role, track, role === 'video' ? 64 : 32, sub => {
      source = sub;
      const data = readInit('track-property', sub.properties);
      if (track.init?.type !== 'object-property') configureDecoder(data ? bytesToBase64(data) : track.init?.data);
      const ended = () => {
        if (bindings.get(role)?.delivery.subscription !== sub) return;
        retire(role);
        if (!bindings.size) session.fail('moqClosed');
        else if (role === 'video') selectVideo(false);
      };
      return { object: sample, gap, mapping: track.mapping, ended };
    });
    if ('error' in delivery) {
      if (optional && delivery.error === TRACK_DOES_NOT_EXIST) return false;
      throw MediaFailure.track('SUBSCRIBE', role, 'trackRefused', delivery.error);
    }
    // An empty PUBLISH_DONE may have followed SUBSCRIBE_OK in the same read.
    if (delivery.retired) {
      releaseDecoder(role);
      return false;
    }
    bindings.set(role, { track, delivery, clock });
    return true;
  };

  const opening = pending<void>();
  const catalog = new MsfCatalog(namespace);
  const applySelection = async () => {
    // A final empty catalog may overtake the last media streams. Their
    // PUBLISH_DONE stream counts, including fills, decide when to retire.
    if (catalog.isComplete && !catalog.tracks.length && subscriptionsSettled) return;
    const choices = catalog.tracks;
    const video = wantVideo && choices.find(track => track.mediaRole === 'video');
    const audio = receiveAudio && audioDest && choices.find(track => track.mediaRole === 'audio');
    if (audio) {
      const issue = playbackIssue('moq', { audioCodec: audio.descriptor.codec });
      if (issue) throw new MediaFailure(issue);
    }
    if (!video || bindings.get('video')?.track.identity !== video.identity) retire('video');
    if (!audio || bindings.get('audio')?.track.identity !== audio.identity) retire('audio');
    const hasVideo = !!video && await subscribeMedia('video', video, auto && !!audio);
    signal.throwIfAborted();
    selectVideo(hasVideo);
    const hasAudio = !!audio && await subscribeMedia('audio', audio, auto && hasVideo);
    signal.throwIfAborted();
    // A live publisher can announce audio before its first video key.
    // Leave the existing setup deadline in charge until the requested
    // role appears, without subscribing to unselected tracks.
    if (!video && !audio && !subscriptionsSettled && choices.length && !catalog.isComplete) return;
    if (!hasVideo && !hasAudio) throw new MediaFailure('moqNoTracks');
    // The audio destination survives a subscription change and can be
    // reattached if the catalog reintroduces audio.
    for (const track of audioDest?.stream.getAudioTracks() ?? []) {
      if (hasAudio && !outStream.getAudioTracks().includes(track)) outStream.addTrack(track);
      if (!hasAudio) outStream.removeTrack(track);
    }
    if (!subscriptionsSettled) {
      subscriptionsSettled = true;
      if (decoded) opts.onDecoded?.(receiveVideo ? 'video' : 'audio');
      opening.resolve();
    }
  };

  // The media names exist only in the catalog. Apply all deltas in a fill
  // before opening any media request for its final set of tracks.
  const catalogReady = pending<TrackDelivery>();
  let needsSnapshot = false;
  let repairTimer: ReturnType<typeof setTimeout> | undefined;
  signal.addEventListener('abort', () => clearTimeout(repairTimer), { once: true });
  let changed = false;
  const commitCatalog = async () => {
    if (needsSnapshot) {
      if (repairTimer !== undefined) throw new MediaFailure('moqCatalog');
      needsSnapshot = false;
      // One deadline covers the UPDATE reply and the entire repair Fill.
      // Other media may still be progressing while this catalog is stalled.
      repairTimer = setTimeout(() => session.fail('moqCatalog'), CATALOG_REPAIR_TIMEOUT_MS);
      await router.refill(await catalogReady.promise);
    } else {
      clearTimeout(repairTimer);
      repairTimer = undefined;
      if (!changed) return;
      changed = false;
      await applySelection();
    }
  };
  const subscription = await router.subscribe(wt, 'catalog', { namespace, trackName: 'catalog' }, 0, sub => ({
    gap() { needsSnapshot = true; },
    filled: commitCatalog,
    interrupted: commitCatalog,
    ended() {
      if (needsSnapshot || repairTimer !== undefined) session.fail('moqCatalog');
      else if (!subscriptionsSettled) session.fail('moqClosed');
    },
    async object(object, fromFill) {
      try {
        if (object.subgroupId !== 0n) throw new MediaFailure('moqCatalog');
        const result = catalog.apply(object, await msfPayload(object, sub.properties, true));
        if (result === 'gap') needsSnapshot = true;
        if (result === 'applied') changed = true;
      } catch (cause) {
        throw MediaFailure.from('moqCatalog', cause);
      }
      if (!fromFill) await commitCatalog();
    },
  }));
  if ('error' in subscription) throw MediaFailure.track('SUBSCRIBE', 'catalog', 'trackRefused', subscription.error);
  catalogReady.resolve(subscription);
  await opening.promise;
  signal.throwIfAborted();
  return { stream: outStream };
}
