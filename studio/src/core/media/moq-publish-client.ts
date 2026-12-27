import { MediaFailure, type MoqTrackRole } from './media-error.ts';
import { moqNamespace, type StreamTarget } from './media-request.ts';
import {
  LOC_MICROSECOND_TIMESCALE, LOC_PROP_TIMESCALE, LOC_PROP_TIMESTAMP, LOC_PROP_VIDEO_FRAME_MARKING,
  LOC_PROP_AUDIO_CONFIG, LOC_PROP_VIDEO_CONFIG,
  encodeSubgroupHeader, encodeSubgroupObject, encodeUtf8, type Location,
} from './moq-wire.ts';
import { startMoqSession, type MoqSession } from './moq-session.ts';
import {
  MAX_AUDIO_BLOCKS, MOQ_AUDIO_FORMAT, audioTrackProcessor, canCaptureMoqAudio, prepareAudioWorklet,
} from './moq-audio-capture.ts';
import { MSF_VERSION, type InitSource, type MsfCatalogSnapshot, type MsfTrackDescriptor } from './moq-catalog.ts';

export type MoqVideoCodecKind = 'h264' | 'vp8' | 'vp9' | 'av1' | 'hevc';
export type MoqAudioCodecKind = 'opus' | 'aac' | 'none';

export interface MoqCodecSupport {
  video: Record<MoqVideoCodecKind, boolean>;
  audio: Record<Exclude<MoqAudioCodecKind, 'none'>, boolean>;
}

export function resolveMoqVideoCodecString(
  kind: MoqVideoCodecKind,
  width: number,
  height: number,
  fps: number,
): string {
  const highLoad = width * height > 1280 * 720 || fps > 30;
  switch (kind) {
    case 'h264':
      return highLoad ? 'avc1.42002a' : 'avc1.42001f';
    case 'vp8':
      return 'vp8';
    case 'vp9':
      return highLoad ? 'vp09.00.40.08' : 'vp09.00.31.08';
    case 'av1':
      return width * height > 1920 * 1080 || fps > 30 ? 'av01.0.09M.08' : 'av01.0.08M.08';
    case 'hevc':
      return highLoad ? 'hvc1.1.6.L120.B0' : 'hvc1.1.6.L93.B0';
  }
}

function buildBaseVideoEncoderConfig(
  kind: MoqVideoCodecKind,
  width: number,
  height: number,
  fps: number,
  maxBitrateKbps: number,
): VideoEncoderConfig {
  const cfg: VideoEncoderConfig & { hevc?: { format: string } } = {
    codec: resolveMoqVideoCodecString(kind, width, height, fps),
    width,
    height,
    bitrate: maxBitrateKbps * 1000,
    framerate: fps,
    latencyMode: 'realtime',
  };
  if (kind === 'h264') {
    cfg.avc = { format: 'avc' };
  } else if (kind === 'hevc') {
    cfg.hevc = { format: 'hevc' };
  }
  return cfg;
}

// Probe and publication must use the same acceleration preference and format.
async function selectVideoConfig(base: VideoEncoderConfig, signal?: AbortSignal) {
  if (typeof VideoEncoder.isConfigSupported !== 'function') return base;
  try {
    const hw = await VideoEncoder.isConfigSupported({ ...base, hardwareAcceleration: 'prefer-hardware' });
    if (hw.supported && hw.config) return hw.config;
  } catch {
    // Some browsers do not accept an explicit acceleration preference.
  }
  signal?.throwIfAborted();
  const fallback = await VideoEncoder.isConfigSupported(base);
  return fallback.supported ? fallback.config ?? base : undefined;
}

// A positive H.264 capability result can precede an asynchronous EncodingError
// on the first key frame. Exercise just the default codec with a synthetic frame,
// before requesting a real source or opening a WebTransport session.
async function canStartAvc(config: VideoEncoderConfig, signal?: AbortSignal): Promise<boolean> {
  if (typeof VideoFrame === 'undefined' || signal?.aborted) return false;
  let key = false;
  const encoder = new VideoEncoder({
    output: chunk => { key ||= chunk.type === 'key' && chunk.byteLength > 0; },
    error: () => { /* flush rejects on encoder failure */ },
  });
  const close = () => {
    if (encoder.state !== 'closed') encoder.close();
  };
  signal?.addEventListener('abort', close, { once: true });
  // Cold hardware encoders can take seconds to initialize. A time budget
  // bounds the UI probe, but only an actual codec failure overrides support.
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    close();
  }, 3000);
  try {
    encoder.configure(config);
    const { width, height } = config;
    const frame = new VideoFrame(new Uint8Array(width * height * 3 / 2), {
      format: 'I420', codedWidth: width, codedHeight: height, timestamp: 0,
    });
    try {
      encoder.encode(frame, { keyFrame: true });
    } finally {
      frame.close();
    }
    await encoder.flush();
    return key;
  } catch {
    return timedOut && !signal?.aborted;
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener('abort', close);
    close();
  }
}

export async function probeSupportedMoqCodecs(
  width = 1280,
  height = 720,
  fps = 30,
  signal?: AbortSignal,
): Promise<MoqCodecSupport> {
  const video: Record<MoqVideoCodecKind, boolean> = {
    h264: false,
    vp8: false,
    vp9: false,
    av1: false,
    hevc: false,
  };
  const audio: Record<Exclude<MoqAudioCodecKind, 'none'>, boolean> = {
    opus: false,
    aac: false,
  };

  if (typeof VideoEncoder !== 'undefined' && typeof VideoEncoder.isConfigSupported === 'function') {
    for (const kind of ['h264', 'vp8', 'vp9', 'av1', 'hevc'] as const) {
      try {
        const base = buildBaseVideoEncoderConfig(kind, width, height, fps, 1500);
        if (signal?.aborted) return { video, audio };
        const config = await selectVideoConfig(base, signal);
        video[kind] = !!config && (kind !== 'h264' || await canStartAvc(config, signal));
      } catch {
        video[kind] = false;
      }
    }
  }

  if (canCaptureMoqAudio() && typeof AudioEncoder !== 'undefined' && typeof AudioEncoder.isConfigSupported === 'function') {
    for (const [k, codec] of [
      ['opus', 'opus'],
      ['aac', 'mp4a.40.2'],
    ] as const) {
      try {
        const res = await AudioEncoder.isConfigSupported({ codec, ...MOQ_AUDIO_FORMAT });
        audio[k] = Boolean(res.supported);
      } catch {
        audio[k] = false;
      }
    }
  }

  return { video, audio };
}

export interface MoqPublishOptions extends StreamTarget {
  mediaStream: MediaStream;
  width: number;
  height: number;
  fps: number;
  maxBitrateKbps: number;
  videoCodec?: MoqVideoCodecKind;
  audioCodec?: MoqAudioCodecKind;
  signal?: AbortSignal;
  onError?: (error: MediaFailure) => void;
  onStateChange?: (label: string) => void;
}

export interface MoqPublishHandle {
  readonly drainOnStop: true;
  stop: () => Promise<void>;
}

const ALIAS_CATALOG = 1;
const ALIAS_VIDEO = 2;
const ALIAS_AUDIO = 3;

// Standard 2-byte ISO/IEC 14496-3 AudioSpecificConfig for AAC-LC (AOT=2), 48kHz (idx=3), Stereo (ch=2)
const DEFAULT_AAC_LC_48K_STEREO_ASC = new Uint8Array([0x11, 0x90]);

export function startMoqPublish(opts: MoqPublishOptions): Promise<MoqPublishHandle> {
  return startMoqSession(opts, session => preparePublisher(opts, session));
}

async function preparePublisher(opts: MoqPublishOptions, session: MoqSession) {
  const { signal } = session;
  if (typeof VideoEncoder === 'undefined') {
    throw new MediaFailure('videoEncoderUnsupported');
  }
  const vTrack = opts.mediaStream.getVideoTracks()[0];
  if (!vTrack) throw new MediaFailure('moqVideoRequired');

  const videoCodecKind: MoqVideoCodecKind = opts.videoCodec ?? 'h264';
  const audioCodecKind: MoqAudioCodecKind = opts.audioCodec ?? 'opus';
  const aTrack = audioCodecKind === 'none' ? undefined : opts.mediaStream.getAudioTracks()[0];
  const AudioProcCtor = audioTrackProcessor();
  if (aTrack && typeof AudioEncoder === 'undefined') throw new MediaFailure('audioEncoding');
  const worklet = aTrack && !AudioProcCtor ? await prepareAudioWorklet(aTrack, session) : undefined;
  const baseVideoCfg = buildBaseVideoEncoderConfig(
    videoCodecKind,
    opts.width,
    opts.height,
    opts.fps,
    opts.maxBitrateKbps,
  );

  const selectedVideoCfg = await selectVideoConfig(baseVideoCfg, signal).catch(cause => {
    signal.throwIfAborted();
    throw new MediaFailure('videoEncoding', { cause });
  });
  signal.throwIfAborted();
  if (!selectedVideoCfg) throw new MediaFailure('videoEncoding');

  const targetAudioCodecStr = audioCodecKind === 'aac' ? 'mp4a.40.2' : 'opus';
  const audioConfig = { codec: targetAudioCodecStr, ...MOQ_AUDIO_FORMAT };
  if (aTrack && typeof AudioEncoder.isConfigSupported === 'function') {
    const aSup = await AudioEncoder.isConfigSupported(audioConfig).catch((cause) => {
      signal.throwIfAborted();
      throw new MediaFailure('audioEncoding', { cause });
    });
    signal.throwIfAborted();
    if (!aSup.supported) {
      throw new MediaFailure('audioEncoding');
    }
  }

  opts.onStateChange?.('WebTransport 握手中...');
  const namespace = moqNamespace(opts);
  const wt = await session.connect();
  signal.throwIfAborted();

  const last = new Map<MoqTrackRole, Location>();
  let forceKeyFrame = false;
  const announce = (role: MoqTrackRole, alias: number) => wt.publish(role, namespace, alias, {
    latest: () => last.get(role),
    newGroup: role === 'video' ? () => { forceKeyFrame = true; } : undefined,
  });

  await announce('catalog', ALIAS_CATALOG);
  await announce('video', ALIAS_VIDEO);
  if (aTrack) await announce('audio', ALIAS_AUDIO);
  signal.throwIfAborted();

  let catalogGroupId = 0;
  let lastCatalog: string | undefined;
  let stopping = false;
  let audioStreams = 0;
  let activeVideoCodecStr = selectedVideoCfg.codec;
  let latestVideoDesc: Uint8Array | null = null;
  let latestAudioDesc: Uint8Array | null =
    audioCodecKind === 'aac' ? DEFAULT_AAC_LC_48K_STEREO_ASC : null;

  const snapshot = (): MsfCatalogSnapshot => {
    const tracks: MsfTrackDescriptor[] = [];
    const initDataList: InitSource[] = [];
    let vCodec = activeVideoCodecStr;
    if (videoCodecKind === 'h264' && latestVideoDesc && latestVideoDesc.length >= 4) {
      const pHex = latestVideoDesc[1].toString(16).padStart(2, '0');
      const cHex = latestVideoDesc[2].toString(16).padStart(2, '0');
      const lHex = latestVideoDesc[3].toString(16).padStart(2, '0');
      vCodec = `avc1.${pHex}${cHex}${lHex}`;
    } else if (videoCodecKind === 'hevc' && !latestVideoDesc && vCodec.startsWith('hvc1.')) {
      vCodec = `hev1.${vCodec.slice(5)}`;
    }

    const vTrackDesc: MsfTrackDescriptor = {
      name: 'video',
      packaging: 'loc',
      role: 'video',
      isLive: true,
      packagingMetadata: 'streamMapping=group',
      codec: vCodec,
      width: opts.width,
      height: opts.height,
      framerate: opts.fps,
      bitrate: opts.maxBitrateKbps * 1000,
      renderGroup: 1,
    };
    if (latestVideoDesc && latestVideoDesc.length > 0) {
      vTrackDesc.initRef = 'video-config';
      initDataList.push({ id: vTrackDesc.initRef, type: 'object-property', data: '0x0D' });
    }
    tracks.push(vTrackDesc);

    if (aTrack) {
      const aTrackDesc: MsfTrackDescriptor = {
        name: 'audio',
        packaging: 'loc',
        role: 'audio',
        isLive: true,
        packagingMetadata: 'streamMapping=group',
        codec: targetAudioCodecStr,
        samplerate: audioConfig.sampleRate,
        channelConfig: String(audioConfig.numberOfChannels),
        bitrate: audioConfig.bitrate,
        renderGroup: 1,
      };
      if (latestAudioDesc && latestAudioDesc.length > 0) {
        aTrackDesc.initRef = 'audio-config';
        initDataList.push({ id: aTrackDesc.initRef, type: 'object-property', data: '0x0F' });
      }
      tracks.push(aTrackDesc);
    }

    return {
      version: MSF_VERSION,
      tracks,
      ...(initDataList.length ? { initDataList } : {}),
    };
  };
  const sendCatalog = async (snap: MsfCatalogSnapshot) => {
    signal.throwIfAborted();
    const json = JSON.stringify(snap);
    if (json === lastCatalog) return;
    const jsonBytes = encodeUtf8(json);

    const uni = await wt.createUnidirectionalStream();
    signal.throwIfAborted();
    const w = uni.getWriter();
    await w.write(
      encodeSubgroupHeader({
        trackAlias: ALIAS_CATALOG,
        groupId: catalogGroupId,
        priority: 0,
        hasProperties: true,
        endOfGroupOnFin: true,
      }),
    );
    signal.throwIfAborted();
    await w.write(
      encodeSubgroupObject({
        objectIdDelta: 0,
        hasProperties: true,
        properties: [],
        payload: jsonBytes,
      }),
    );
    await w.close();
    signal.throwIfAborted();
    last.set('catalog', { groupId: BigInt(catalogGroupId++), objectId: 0n });
    lastCatalog = json;
  };

  // Configuration updates can be triggered concurrently by the two codecs.
  // Only commit a catalog group and its deduplication signature after delivery.
  let catalogs = Promise.resolve();
  const publishCatalogIfNeeded = () => {
    const catalog = snapshot();
    catalogs = catalogs.then(() => sendCatalog(catalog));
    return catalogs;
  };

  let currentVideoGroup = -1;
  let videoObjId = 0;
  let videoWriter: WritableStreamDefaultWriter<Uint8Array> | null = null;
  let audioWriter: WritableStreamDefaultWriter<Uint8Array> | null = null;
  let audioGroup = -1;
  let audioObjId = 0;
  let catalogReady = false;

  // Shared capture-time monotonic clock (`performance.now() * 1000`)
  const captureOriginPerfUs = performance.now() * 1000;
  let lastVideoPtsUs = -1;
  let audioOrigin: { input: number; capture: number } | undefined;
  const drainWriters: Array<() => Promise<void>> = [];

  // A stalled WebTransport writer must not retain an unbounded chain of encoded frames.
  const sendQueue = () => {
    let chain = Promise.resolve();
    let bytes = 0;
    let frames = 0;
    drainWriters.push(() => chain);
    return (chunk: EncodedVideoChunk | EncodedAudioChunk, send: (data: Uint8Array) => Promise<void>) => {
      const size = chunk.byteLength;
      if (frames >= 120 || bytes + size > 8 * 1024 * 1024) {
        session.fail('moqBacklog');
        return;
      }
      const data = new Uint8Array(size);
      chunk.copyTo(data);
      frames++;
      bytes += size;
      chain = chain.then(() => send(data)).catch(cause => session.fail('moqSend', cause)).finally(() => {
        frames--;
        bytes -= size;
      });
    };
  };
  const enqueueVideoSend = sendQueue();
  const enqueueAudioSend = sendQueue();

  // For VP8 / VP9 / AV1, publish the initial MSF Catalog immediately so audio is never blocked
  // even when VideoEncoder omits out-of-band `decoderConfig.description`.
  if (videoCodecKind === 'vp8' || videoCodecKind === 'vp9' || videoCodecKind === 'av1') {
    await publishCatalogIfNeeded();
    signal.throwIfAborted();
    catalogReady = true;
  }

  const vEncoder = new VideoEncoder({
    output: (chunk, meta) => {
      if (signal.aborted || stopping) return;
      const isKey = chunk.type === 'key';
      const ptsUs = Math.max(0, Math.round(chunk.timestamp));

      let descBytes: Uint8Array | null = null;
      const desc = meta?.decoderConfig?.description;
      if (desc) {
        descBytes =
          desc instanceof ArrayBuffer
            ? new Uint8Array(desc)
            : new Uint8Array(desc.buffer, desc.byteOffset, desc.byteLength);
      }
      const metaCodec = meta?.decoderConfig?.codec;

      enqueueVideoSend(chunk, async (buf) => {
        if (signal.aborted) return;
        if (metaCodec) {
          activeVideoCodecStr = metaCodec;
        }
        if (descBytes && descBytes.length > 0) {
          latestVideoDesc = descBytes;
        }
        if (descBytes || !catalogReady || (isKey && metaCodec)) {
          await publishCatalogIfNeeded();
          signal.throwIfAborted();
          catalogReady = true;
        }
        if (!isKey && !videoWriter) {
          forceKeyFrame = true;
          return;
        }
        if (isKey || videoWriter === null) {
          if (videoWriter) {
            await videoWriter.close();
            signal.throwIfAborted();
          }
          currentVideoGroup += 1;
          videoObjId = 0;
          const uni = await wt.createUnidirectionalStream();
          signal.throwIfAborted();
          videoWriter = uni.getWriter();
          await videoWriter.write(
            encodeSubgroupHeader({
              trackAlias: ALIAS_VIDEO,
              groupId: currentVideoGroup,
              priority: isKey ? 96 : 128,
              hasProperties: true,
              endOfGroupOnFin: true,
            }),
          );
        }

        const props = [
          { key: LOC_PROP_TIMESCALE, varint: LOC_MICROSECOND_TIMESCALE },
          { key: LOC_PROP_VIDEO_FRAME_MARKING, bytes: Uint8Array.of(isKey ? 0xe8 : 0xc0) },
          { key: LOC_PROP_TIMESTAMP, varint: ptsUs },
          ...((videoObjId === 0 || descBytes) && latestVideoDesc
            ? [{ key: LOC_PROP_VIDEO_CONFIG, bytes: latestVideoDesc }] : []),
        ];

        signal.throwIfAborted();
        await videoWriter.write(
          encodeSubgroupObject({
            objectIdDelta: 0,
            hasProperties: true,
            properties: props,
            payload: buf,
          }),
        );
        last.set('video', { groupId: BigInt(currentVideoGroup), objectId: BigInt(videoObjId++) });
        session.progress();
      });
    },
    error: (cause) => session.fail('moqVideoEncode', cause),
  });

  signal.addEventListener('abort', () => {
    if (vEncoder.state !== 'closed') vEncoder.close();
    void videoWriter?.abort().catch(() => {});
    void audioWriter?.abort().catch(() => {});
  }, { once: true });
  try {
    vEncoder.configure(selectedVideoCfg);
  } catch (cause) {
    throw new MediaFailure('moqVideoEncode', { cause });
  }

  // Drive video frames via MediaStreamTrackProcessor if available, else Canvas pump
  const TrackProcessorCtor = (
    globalThis as unknown as {
      MediaStreamTrackProcessor?: new (init: { track: MediaStreamTrack }) => {
        readable: ReadableStream<VideoFrame>;
      };
    }
  ).MediaStreamTrackProcessor;

  let encodedFrames = 0;
  const gopInterval = Math.max(15, Math.round(opts.fps * 2));
  const encodeFrame = (frame: VideoFrame) => {
    vEncoder.encode(frame, { keyFrame: forceKeyFrame || encodedFrames % gopInterval === 0 });
    encodedFrames++;
    forceKeyFrame = false;
  };

  if (TrackProcessorCtor) {
    const proc = new TrackProcessorCtor({ track: vTrack });
    const trackReader = proc.readable.getReader();
    signal.addEventListener('abort', () => { void trackReader.cancel().catch(() => {}); }, { once: true });
    void (async () => {
      try {
        while (!signal.aborted && !stopping) {
          const { value: frame, done } = await trackReader.read();
          if (done || !frame) break;
          try {
            if (signal.aborted || stopping || vEncoder.encodeQueueSize >= 3) continue;
            const rawCapturePtsUs = Math.max(
              0,
              Math.round(performance.now() * 1000 - captureOriginPerfUs),
            );
            const capturePtsUs = Math.max(lastVideoPtsUs + 1, rawCapturePtsUs);
            lastVideoPtsUs = capturePtsUs;
            const stamped = new VideoFrame(frame, { timestamp: capturePtsUs });
            try { encodeFrame(stamped); }
            finally { stamped.close(); }

          } finally {
            frame.close();
          }
        }
        if (!stopping) session.fail('moqVideoEnded');
      } catch (cause) {
        if (!stopping) session.fail('moqVideoCapture', cause);
      }
    })();
  } else {
    const helperVideo = document.createElement('video');
    helperVideo.muted = true;
    helperVideo.playsInline = true;
    helperVideo.srcObject = new MediaStream([vTrack]);
    signal.addEventListener('abort', () => {
      helperVideo.pause();
      helperVideo.srcObject = null;
    }, { once: true });
    await helperVideo.play();
    signal.throwIfAborted();
    const videoPumpTimer = window.setInterval(() => {
      if (signal.aborted || stopping || helperVideo.readyState < 2) return;
      const rawTsUs = Math.max(0, Math.round(performance.now() * 1000 - captureOriginPerfUs));
      const tsUs = Math.max(lastVideoPtsUs + 1, rawTsUs);
      lastVideoPtsUs = tsUs;
      try {
        if (vEncoder.encodeQueueSize < 3) {
          const vf = new VideoFrame(helperVideo, { timestamp: tsUs });
          try { encodeFrame(vf); }
          finally { vf.close(); }

        }
      } catch (cause) {
        session.fail('moqVideoCapture', cause);
      }
    }, Math.max(15, Math.round(1000 / opts.fps)));
    signal.addEventListener('abort', () => window.clearInterval(videoPumpTimer), { once: true });
  }

  // Optional encoded audio, anchored on the same capture clock as video.
  if (aTrack) {
    const aEncoder = new AudioEncoder({
      output: (chunk, meta) => {
        if (signal.aborted || stopping) return;
        let aDescBytes: Uint8Array | null = null;
        const aDesc = meta?.decoderConfig?.description;
        if (aDesc) {
          aDescBytes =
            aDesc instanceof ArrayBuffer
              ? new Uint8Array(aDesc)
              : new Uint8Array(aDesc.buffer, aDesc.byteOffset, aDesc.byteLength);
        }
        if (!catalogReady && !aDescBytes) return;

        if (!audioOrigin) return;
        const ptsUs = Math.max(0, audioOrigin.capture + (chunk.timestamp - audioOrigin.input));

        enqueueAudioSend(chunk, async (abuf) => {
          if (signal.aborted) return;
          if (aDescBytes && aDescBytes.length > 0) {
            latestAudioDesc = aDescBytes;
            if (catalogReady) {
              await publishCatalogIfNeeded();
              signal.throwIfAborted();
            }
          }
          if (!catalogReady) return;
          const targetGroup = Math.max(0, currentVideoGroup);
          if (audioWriter === null || targetGroup !== audioGroup) {
            if (audioWriter) {
              await audioWriter.close();
              signal.throwIfAborted();
            }
            audioGroup = targetGroup;
            audioObjId = 0;
            const uni = await wt.createUnidirectionalStream();
            signal.throwIfAborted();
            audioWriter = uni.getWriter();
            audioStreams++;
            await audioWriter.write(
              encodeSubgroupHeader({
                trackAlias: ALIAS_AUDIO,
                groupId: audioGroup,
                priority: 32,
                hasProperties: true,
                endOfGroupOnFin: true,
              }),
            );
          }

          const props = [
            { key: LOC_PROP_TIMESCALE, varint: LOC_MICROSECOND_TIMESCALE },
            { key: LOC_PROP_TIMESTAMP, varint: ptsUs },
            ...((audioObjId === 0 || aDescBytes) && latestAudioDesc
              ? [{ key: LOC_PROP_AUDIO_CONFIG, bytes: latestAudioDesc }] : []),
          ];

          signal.throwIfAborted();
          await audioWriter.write(
            encodeSubgroupObject({
              objectIdDelta: 0,
              hasProperties: true,
              properties: props,
              payload: abuf,
            }),
          );
          last.set('audio', { groupId: BigInt(audioGroup), objectId: BigInt(audioObjId++) });
        });
      },
      error: (cause) => session.fail('moqAudioEncode', cause),
    });

    signal.addEventListener('abort', () => {
      if (aEncoder.state !== 'closed') aEncoder.close();
    }, { once: true });
    try {
      aEncoder.configure(audioConfig);
    } catch (cause) {
      throw new MediaFailure('moqAudioEncode', { cause });
    }

    const encodeAudio = (ad: AudioData, capturePerfUs: number) => {
      if (signal.aborted || stopping) return;
      if (aEncoder.encodeQueueSize >= MAX_AUDIO_BLOCKS) {
        session.fail('moqBacklog');
        return;
      }
      audioOrigin ??= {
        input: ad.timestamp,
        capture: Math.max(0, Math.round(capturePerfUs - captureOriginPerfUs)),
      };
      try { aEncoder.encode(ad); }
      catch (cause) { session.fail('moqAudioEncode', cause); }
    };

    if (worklet) {
      worklet.start(ad => encodeAudio(ad, ad.timestamp));
    } else if (AudioProcCtor) {
      const aproc = new AudioProcCtor({ track: aTrack });
      const audioTrackReader = aproc.readable.getReader();
      signal.addEventListener('abort', () => { void audioTrackReader.cancel().catch(() => {}); }, { once: true });
      void (async () => {
        try {
          while (!signal.aborted && !stopping) {
            const { value: ad, done } = await audioTrackReader.read();
            if (done || !ad) break;
            try { encodeAudio(ad, performance.now() * 1000 - ad.duration); }
            finally { ad.close(); }
          }
        } catch (cause) {
          if (!stopping) session.fail('moqAudioCapture', cause);
        }
      })();
    }
  }

  session.onStop(async () => {
    stopping = true;
    worklet?.stop();
    await Promise.all(drainWriters.map(drain => drain()));
    signal.throwIfAborted();
    await Promise.all([videoWriter?.close(), audioWriter?.close()]);
    await wt.endPublication('video', currentVideoGroup + 1);
    if (aTrack) await wt.endPublication('audio', audioStreams);
    if (catalogReady) await sendCatalog({ version: MSF_VERSION, isComplete: true, tracks: [] });
    await wt.endPublication('catalog', catalogGroupId);
  });

  opts.onStateChange?.('MoQ 推流中');
  return { drainOnStop: true as const };
}
