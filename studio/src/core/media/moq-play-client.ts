import { moqNamespace, type StreamTarget, type TrackSelection } from './media-request';
import {
  MSG_REQUEST_ERROR,
  MSG_SUBSCRIBE_OK,
  MoqStreamReader,
  base64ToBytes,
  connectMoqSession,
  decodeUtf8,
  encodeSubscribeRequest,
  tryDecodeVarInt,
  type MsfCatalogSnapshot,
} from './moq-wire';

export interface MoqPlayerHandle {
  stream: MediaStream;
  stop: () => Promise<void>;
}

export async function startMoqPlay(
  opts: StreamTarget & { tracks?: TrackSelection },
): Promise<MoqPlayerHandle> {
  const receiveVideo = opts.tracks !== 'audio';
  const receiveAudio = opts.tracks !== 'video';
  if (receiveVideo && typeof VideoDecoder === 'undefined') {
    throw new Error('当前浏览器不支持 WebCodecs VideoDecoder API');
  }

  const namespace = moqNamespace(opts);
  const { wt } = await connectMoqSession(opts.httpBaseUrl);
  let stopped = false;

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

  if (receiveAudio) {
    try {
      audioCtx = new AudioContext({ sampleRate: 48000 });
      audioDest = audioCtx.createMediaStreamDestination();
      for (const at of audioDest.stream.getAudioTracks()) {
        outStream.addTrack(at);
      }
    } catch {
      // AudioContext unavailable
    }
  }

  type TrackRole = 'catalog' | 'video' | 'audio';
  const aliasToRole = new Map<number, TrackRole>();
  const aliasWaiters = new Map<number, Array<(role: TrackRole | undefined) => void>>();
  let subscriptionsSettled = false;

  const registerAliasRole = (alias: number, role: TrackRole) => {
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

  const resolveRole = (alias: number): Promise<TrackRole | undefined> => {
    const existing = aliasToRole.get(alias);
    if (existing !== undefined) return Promise.resolve(existing);
    if (subscriptionsSettled || stopped) return Promise.resolve(undefined);
    return new Promise((resolve) => {
      const list = aliasWaiters.get(alias) ?? [];
      list.push(resolve);
      aliasWaiters.set(alias, list);
    });
  };

  const decoders: { video: VideoDecoder | null; audio: AudioDecoder | null } = {
    video: null,
    audio: null,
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
          if (stopped) {
            frame.close();
            return;
          }
          if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
            canvas.width = frame.displayWidth || 1280;
            canvas.height = frame.displayHeight || 720;
          }
          ctx2d.drawImage(frame, 0, 0, canvas.width, canvas.height);
          frame.close();
        },
        error: (err) => {
          console.error('MoQ VideoDecoder error:', err);
          waitingForVideoKey = true;
        },
      });
    }

    const cfg: VideoDecoderConfig = {
      codec,
      optimizeForLatency: true,
    };
    if (initDataB64) {
      cfg.description = base64ToBytes(initDataB64) as BufferSource;
    }
    try {
      decoders.video.configure(cfg);
      activeVideoSig = sig;
      waitingForVideoKey = true;
    } catch (err) {
      console.error(`MoQ VideoDecoder configure(${codec}) failed:`, err);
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
          if (stopped || !audioCtx || !audioDest) {
            audioData.close();
            return;
          }
          const numCh = audioData.numberOfChannels;
          const numFrames = audioData.numberOfFrames;
          const sr = audioData.sampleRate;
          const audioBuf = audioCtx.createBuffer(numCh, numFrames, sr);
          for (let ch = 0; ch < numCh; ch++) {
            const chData = new Float32Array(numFrames);
            audioData.copyTo(chData, { planeIndex: ch, format: 'f32-planar' });
            audioBuf.copyToChannel(chData, ch);
          }
          audioData.close();

          const src = audioCtx.createBufferSource();
          src.buffer = audioBuf;
          src.connect(audioDest);
          const now = audioCtx.currentTime;
          if (nextAudioPlayTime < now || nextAudioPlayTime > now + 0.35) {
            nextAudioPlayTime = now + 0.02;
          }
          src.start(nextAudioPlayTime);
          nextAudioPlayTime += audioBuf.duration;
        },
        error: (err) => console.error('MoQ AudioDecoder error:', err),
      });
    }

    const acfg: AudioDecoderConfig = {
      codec,
      sampleRate: sampleRate || 48000,
      numberOfChannels: channels || 2,
    };
    if (initDataB64) {
      acfg.description = base64ToBytes(initDataB64) as BufferSource;
    }
    try {
      decoders.audio.configure(acfg);
      activeAudioSig = sig;
    } catch (err) {
      console.error(`MoQ AudioDecoder configure(${codec}) failed:`, err);
    }
  };

  const subscribeTrack = async (
    reqId: number,
    trackName: string,
    role: TrackRole,
    priority: number,
  ) => {
    const reqStream = await wt.createBidirectionalStream();
    const w = reqStream.writable.getWriter();
    await w.write(
      encodeSubscribeRequest({
        requestId: reqId,
        namespace,
        trackName,
        priority,
      }),
    );
    w.releaseLock();

    const r = new MoqStreamReader(reqStream.readable);
    const resp = await r.readControlFrame();
    if (!resp) {
      throw new Error(`SUBSCRIBE '${trackName}' 未收到服务端响应`);
    }
    if (resp.msgType === MSG_REQUEST_ERROR) {
      const idVi = tryDecodeVarInt(resp.payload, 0);
      const codeVi = idVi ? tryDecodeVarInt(resp.payload, idVi.bytesRead) : null;
      throw new Error(`SUBSCRIBE '${role}' 被拒绝 (code=${codeVi?.value ?? -1})`);
    }
    if (resp.msgType !== MSG_SUBSCRIBE_OK) {
      throw new Error(`SUBSCRIBE '${trackName}' 非预期响应 (${resp.msgType})`);
    }
    const idVi = tryDecodeVarInt(resp.payload, 0);
    const aliasVi = idVi ? tryDecodeVarInt(resp.payload, idVi.bytesRead) : null;
    if (aliasVi) {
      registerAliasRole(Number(aliasVi.value), role);
    }
  };

  // Start background unidirectional Subgroup stream reader BEFORE sending SUBSCRIBE
  const uniStreamsReader = wt.incomingUnidirectionalStreams.getReader();
  void (async () => {
    try {
      while (!stopped) {
        const { value: uniReadable, done } = await uniStreamsReader.read();
        if (done || !uniReadable) break;
        void (async () => {
          const sr = new MoqStreamReader(uniReadable);
          try {
            const hdr = await sr.readSubgroupHeader();
            if (!hdr) return;
            const role = await resolveRole(hdr.trackAlias);
            if (!role) return;
            for (;;) {
              const obj = await sr.readSubgroupObject(hdr.hasProperties);
              if (!obj || stopped) break;
              if (obj.payload.length === 0) continue;

              if (role === 'catalog') {
                const snap = JSON.parse(decodeUtf8(obj.payload)) as MsfCatalogSnapshot;
                for (const tr of snap.tracks ?? []) {
                  if ((tr.role === 'video' || tr.name === 'video') && tr.codec && receiveVideo) {
                    ensureVideoDecoder(tr.codec, tr.initData);
                  } else if (
                    (tr.role === 'audio' || tr.name === 'audio') &&
                    tr.codec &&
                    receiveAudio
                  ) {
                    ensureAudioDecoder(
                      tr.codec,
                      tr.samplerate ?? 48000,
                      Number(tr.channelConfig ?? '2') || 2,
                      tr.initData,
                    );
                  }
                }
              } else if (
                role === 'video' &&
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
          } catch (err) {
            // Subgroup reset (e.g. intentional stale GOP drop!) -> wait cleanly for next keyframe
            waitingForVideoKey = true;
            if (!stopped) {
              console.debug('MoQ subgroup stream ended/reset:', err);
            }
          }
        })();
      }
    } catch {
      // session closed
    }
  })();

  try {
    await subscribeTrack(0, 'catalog', 'catalog', 0);
    if (receiveVideo) {
      await subscribeTrack(2, 'video', 'video', 64);
    }
    if (receiveAudio) {
      await subscribeTrack(4, 'audio', 'audio', 32).catch(() => {});
    }
  } finally {
    finishSubscriptions();
  }

  return {
    stream: outStream,
    stop: async () => {
      if (stopped) return;
      stopped = true;
      finishSubscriptions();
      await uniStreamsReader.cancel().catch(() => {});
      try {
        if (decoders.video && decoders.video.state !== 'closed') decoders.video.close();
      } catch {
        // ignore
      }
      try {
        if (decoders.audio && decoders.audio.state !== 'closed') decoders.audio.close();
      } catch {
        // ignore
      }
      await audioCtx?.close().catch(() => {});
      for (const tr of outStream.getTracks()) {
        tr.stop();
      }
      wt.close({ closeCode: 0, reason: 'player stopped' });
    },
  };
}
