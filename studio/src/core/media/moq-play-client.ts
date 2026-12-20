import { MediaFailure, type MoqTrackRole } from './media-error.ts';
import { playbackIssue } from './audio-codec.ts';
import { moqNamespace, type StreamTarget, type TrackSelection } from './media-request.ts';
import {
  MSG_REQUEST_ERROR,
  MSG_SUBSCRIBE_OK,
  MoqStreamReader,
  TRACK_DOES_NOT_EXIST,
  base64ToBytes,
  decodeUtf8,
  encodeSubscribeRequest,
  requestMoqTrack,
  startMoqSession,
  tryDecodeVarInt,
  type MoqSession,
  type MsfCatalogSnapshot,
} from './moq-wire.ts';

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
  const wt = await session.connect();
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
    for (const track of outStream.getTracks()) track.stop();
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

  const aliasToRole = new Map<number, MoqTrackRole>();
  const aliasWaiters = new Map<number, Array<(role: MoqTrackRole | undefined) => void>>();
  let subscriptionsSettled = false;

  const registerAliasRole = (alias: number, role: MoqTrackRole) => {
    aliasToRole.set(alias, role);
    const waiters = aliasWaiters.get(alias);
    if (waiters) {
      aliasWaiters.delete(alias);
      for (const resolve of waiters) {
        resolve(role);
      }
    }
  };

  const finishSubscriptions = () => {
    subscriptionsSettled = true;
    for (const waiters of aliasWaiters.values()) {
      for (const resolve of waiters) {
        resolve(undefined);
      }
    }
    aliasWaiters.clear();
  };
  signal.addEventListener('abort', finishSubscriptions, { once: true });

  const resolveRole = (alias: number): Promise<MoqTrackRole | undefined> => {
    const existing = aliasToRole.get(alias);
    if (existing !== undefined) return Promise.resolve(existing);
    if (subscriptionsSettled || signal.aborted) return Promise.resolve(undefined);
    return new Promise((resolve) => {
      const list = aliasWaiters.get(alias) ?? [];
      list.push(resolve);
      aliasWaiters.set(alias, list);
    });
  };

  // YAMS can accept a standard track name before it has any samples. A complete
  // catalog and individual SUBSCRIBE responses both constrain the selection.
  const available = new Set<MoqTrackRole>();
  if (wantVideo) available.add('video');
  if (audioDest) available.add('audio');
  const declared = new Set<MoqTrackRole>(available);
  let catalogGroup = -1;
  let decoded = false;
  const selectTracks = () => {
    const video = available.has('video') && declared.has('video');
    if (!video && !(available.has('audio') && declared.has('audio'))) {
      session.fail('moqNoTracks');
      return;
    }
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

  const ensureVideoDecoder = (codec: string, initDataB64?: string) => {
    const sig = `${codec}|${initDataB64 ?? ''}`;
    if (decoders.video && decoders.video.state !== 'closed' && activeVideoSig === sig) return;
    if (!decoders.video || decoders.video.state === 'closed') {
      decoders.video = new VideoDecoder({
        output: (frame) => {
          try {
            if (signal.aborted || !receiveVideo) return;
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
        error: (cause) => { if (receiveVideo) session.fail('moqVideoDecode', cause); },
      });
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
      decoders.audio = new AudioDecoder({
        output: (audioData) => {
          try {
            if (signal.aborted || !audioCtx || !audioDest) return;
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
        error: (cause) => { if (!receiveVideo) session.fail('moqAudioDecode', cause); },
      });
    }

    const acfg: AudioDecoderConfig = {
      codec,
      sampleRate: sampleRate || 48000,
      numberOfChannels: channels || 2,
    };
    try {
      if (initDataB64) {
        acfg.description = base64ToBytes(initDataB64) as BufferSource;
      }
      decoders.audio.configure(acfg);
      activeAudioSig = sig;
    } catch (cause) {
      if (!receiveVideo) session.fail('moqAudioConfig', cause);
    }
  };

  const subscribeTrack = async (
    reqId: number,
    role: MoqTrackRole,
    priority: number,
  ) => {
    const resp = await requestMoqTrack(wt, signal, reqId, encodeSubscribeRequest({
      requestId: reqId, namespace, trackName: role, priority,
    }));
    if (!resp) {
      throw MediaFailure.track('SUBSCRIBE', role, 'trackUnanswered');
    }
    if (resp.msgType === MSG_REQUEST_ERROR) {
      const codeVi = tryDecodeVarInt(resp.payload);
      if (auto && role !== 'catalog' && codeVi?.value === TRACK_DOES_NOT_EXIST &&
          available.has(role === 'video' ? 'audio' : 'video')) {
        available.delete(role);
        selectTracks();
        return;
      }
      throw MediaFailure.track('SUBSCRIBE', role, 'trackRefused', codeVi?.value);
    }
    if (resp.msgType !== MSG_SUBSCRIBE_OK) {
      throw MediaFailure.track('SUBSCRIBE', role, 'trackUnexpected', resp.msgType);
    }
    const aliasVi = tryDecodeVarInt(resp.payload);
    if (!aliasVi) throw MediaFailure.track('SUBSCRIBE', role, 'trackMissingAlias');
    registerAliasRole(Number(aliasVi.value), role);
  };

  // Start background unidirectional Subgroup stream reader BEFORE sending SUBSCRIBE
  const uniStreamsReader = wt.incomingUnidirectionalStreams.getReader();
  const subgroups = new Set<MoqStreamReader>();
  signal.addEventListener('abort', () => {
    void uniStreamsReader.cancel().catch(() => {});
    for (const reader of subgroups) void reader.cancel();
  }, { once: true });
  void (async () => {
    try {
      while (!signal.aborted) {
        const { value: uniReadable, done } = await uniStreamsReader.read();
        if (done || !uniReadable || signal.aborted) break;
        void (async () => {
          const sr = new MoqStreamReader(uniReadable);
          subgroups.add(sr);
          try {
            const hdr = await sr.readSubgroupHeader();
            if (!hdr || signal.aborted) return;
            const role = await resolveRole(hdr.trackAlias);
            if (!role || signal.aborted) return;
            while (!signal.aborted) {
              const obj = await sr.readSubgroupObject(hdr.hasProperties);
              if (!obj || signal.aborted) break;
              if (obj.payload.length === 0) continue;

              if (role === 'catalog') {
                const snap = JSON.parse(decodeUtf8(obj.payload)) as MsfCatalogSnapshot;
                if (hdr.groupId < catalogGroup || !Array.isArray(snap.tracks)) continue;
                catalogGroup = hdr.groupId;
                const video = snap.tracks.find(tr => tr.role === 'video' || tr.name === 'video');
                const audio = snap.tracks.find(tr => tr.role === 'audio' || tr.name === 'audio');
                if (snap.isComplete === true) declared.clear();
                if (video) declared.add('video');
                if (audio) declared.add('audio');
                if (available.has('audio')) {
                  const issue = playbackIssue('moq', { audioCodec: audio?.codec });
                  if (issue) return session.fail(issue);
                }
                selectTracks();
                if (signal.aborted) return;
                if (video?.codec && receiveVideo) ensureVideoDecoder(video.codec, video.initData);
                if (audio?.codec && available.has('audio') && !signal.aborted) {
                  ensureAudioDecoder(
                    audio.codec, audio.samplerate ?? 48000, Number(audio.channelConfig ?? '2') || 2, audio.initData,
                  );
                }
              } else if (
                role === 'video' &&
                receiveVideo &&
                decoders.video &&
                decoders.video.state === 'configured'
              ) {
                if (waitingForVideoKey && !obj.isKeyFrame) {
                  continue;
                }
                if (obj.isKeyFrame) {
                  waitingForVideoKey = false;
                }
                decoders.video.decode(
                  new EncodedVideoChunk({
                    type: obj.isKeyFrame ? 'key' : 'delta',
                    timestamp: obj.timestampUs ?? 0,
                    data: obj.payload as BufferSource,
                  }),
                );
              } else if (
                role === 'audio' &&
                decoders.audio &&
                decoders.audio.state === 'configured'
              ) {
                if (audioCtx?.state === 'suspended') {
                  void audioCtx.resume().catch(() => {});
                }
                decoders.audio.decode(
                  new EncodedAudioChunk({
                    type: 'key',
                    timestamp: obj.timestampUs ?? 0,
                    data: obj.payload as BufferSource,
                  }),
                );
              }
            }
          } catch {
            // Subgroup reset (e.g. intentional stale GOP drop!) -> wait cleanly for next keyframe
            waitingForVideoKey = true;
          } finally {
            subgroups.delete(sr);
          }
        })();
      }
    } catch (cause) {
      session.fail('moqRead', cause);
    }
  })();

  await subscribeTrack(0, 'catalog', 0);
  if (wantVideo) await subscribeTrack(2, 'video', 64);
  if (receiveAudio && audioDest) await subscribeTrack(4, 'audio', 32);
  signal.throwIfAborted();
  finishSubscriptions();
  if (decoded) opts.onDecoded?.(receiveVideo ? 'video' : 'audio');
  return { stream: outStream };
}
