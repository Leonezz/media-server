import { MediaFailure, type MoqTrackRole } from './media-error.ts';
import { moqNamespace, type StreamTarget } from './media-request.ts';
import {
  LOC_MICROSECOND_TIMESCALE, LOC_PROP_TIMESCALE, LOC_PROP_TIMESTAMP, LOC_PROP_VIDEO_FRAME_MARKING,
  LOC_PROP_AUDIO_CONFIG, LOC_PROP_VIDEO_CONFIG,
  encodeSubgroupHeader, encodeSubgroupObject, encodeUtf8, type KvpEntry, type Location,
} from './moq-wire.ts';
import { startMoqSession, type MoqConnection, type MoqSession } from './moq-session.ts';
import {
  MAX_AUDIO_BLOCKS, MOQ_AUDIO_FORMAT, canCaptureMoqAudio, prepareMoqAudioCapture,
} from './moq-audio-capture.ts';
import { MSF_VERSION, type InitSource, type MsfCatalogSnapshot, type MsfTrackDescriptor } from './moq-catalog.ts';

export type MoqVideoCodecKind = 'h264' | 'vp8' | 'vp9' | 'av1' | 'hevc';
export type MoqAudioCodecKind = 'opus' | 'aac' | 'none';

export interface MoqVideoSettings {
  width: number;
  height: number;
  fps: number;
  maxBitrateKbps: number;
}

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
  { width, height, fps, maxBitrateKbps }: MoqVideoSettings,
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
// on the first key frame. Validate the exact configuration used for publication.
async function checkAvcStart(config: VideoEncoderConfig, signal: AbortSignal | undefined, probing: boolean) {
  if (typeof VideoFrame === 'undefined') throw new MediaFailure('videoEncoding');
  let key = false;
  let failure: DOMException | undefined;
  const encoder = new VideoEncoder({
    output: chunk => { key ||= chunk.type === 'key' && chunk.byteLength > 0; },
    error: cause => { failure = cause; },
  });
  const close = () => {
    if (encoder.state !== 'closed') encoder.close();
  };
  signal?.addEventListener('abort', close, { once: true });
  // A cold encoder can outlast the picker budget. Leave it selectable but
  // require a real key frame within the session setup deadline at launch.
  let timedOut = false;
  const timer = probing ? setTimeout(() => {
    timedOut = true;
    close();
  }, 3000) : undefined;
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
    if (failure) throw failure;
    if (!key) throw new MediaFailure('videoEncoding');
  } catch (cause) {
    signal?.throwIfAborted();
    if (failure || !timedOut) throw MediaFailure.from('moqVideoEncode', failure ?? cause);
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener('abort', close);
    close();
  }
}

async function prepareVideoConfig(
  kind: MoqVideoCodecKind,
  settings: MoqVideoSettings,
  signal: AbortSignal | undefined,
  mode: 'probe' | 'publish',
) {
  signal?.throwIfAborted();
  const config = await selectVideoConfig(buildBaseVideoEncoderConfig(kind, settings), signal);
  signal?.throwIfAborted();
  if (!config) throw new MediaFailure('videoEncoding');
  if (kind === 'h264') await checkAvcStart(config, signal, mode === 'probe');
  signal?.throwIfAborted();
  return config;
}

export async function probeSupportedMoqCodecs(
  settings: MoqVideoSettings,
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
        if (signal?.aborted) return { video, audio };
        await prepareVideoConfig(kind, settings, signal, 'probe');
        video[kind] = true;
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
      if (signal?.aborted) return { video, audio };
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

export interface MoqPublishOptions extends StreamTarget, MoqVideoSettings {
  mediaStream: MediaStream;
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

// MSF §6.1. Unix microseconds survive a page reload. Keep a single high-water
// mark for fast restarts and clock rollback within this realm, without retaining
// stream names. Catalog and media advance independently from the same origin.
let highestGroup = 0n;
function groupSequence() {
  const now = BigInt(Date.now()) * 1000n;
  const first = now > highestGroup ? now : highestGroup + 1n;
  highestGroup = first;
  return (previous?: Location) => {
    const id = previous ? previous.groupId + 1n : first;
    if (id > highestGroup) highestGroup = id;
    return id;
  };
}

// A track has a single producer (the codec queue or the serialized catalog).
// Its writer stays private, including while WT is opening or closing the stream.
function trackWriter(
  wt: MoqConnection, signal: AbortSignal, alias: number, priority: number, stopCapture: () => void,
) {
  let writer: WritableStreamDefaultWriter<Uint8Array> | undefined;
  let streams = 0;
  let latest: Location | undefined;
  let pending = Promise.resolve();
  let sealed: Promise<number> | undefined;
  signal.addEventListener('abort', () => { void writer?.abort().catch(() => {}); }, { once: true });

  const write = async (groupId: bigint, payload: Uint8Array, properties: KvpEntry[]) => {
    signal.throwIfAborted();
    if (!writer || latest?.groupId !== groupId) {
      if (writer) {
        await writer.close();
        writer = undefined;
        signal.throwIfAborted();
        if (sealed) return;
      }
      const stream = await wt.createUnidirectionalStream();
      signal.throwIfAborted();
      writer = stream.getWriter();
      streams++;
      // A stream already opening when the update failed still needs its
      // identifying header. An empty subgroup counts toward Stream Count.
      await writer.write(encodeSubgroupHeader({
        trackAlias: alias, groupId, priority, hasProperties: true, endOfGroupOnFin: true,
      }));
      signal.throwIfAborted();
      if (sealed) return;
    }
    await writer.write(encodeSubgroupObject({ objectIdDelta: 0, hasProperties: true, properties, payload }));
    if (alias === ALIAS_CATALOG) {
      await writer.close();
      writer = undefined;
    }
    latest = { groupId, objectId: latest?.groupId === groupId ? latest.objectId + 1n : 0n };
  };

  return {
    latest: () => latest,
    send(groupId: bigint, payload: Uint8Array, properties: KvpEntry[]) {
      if (!sealed) pending = write(groupId, payload, properties);
      return pending;
    },
    seal() {
      stopCapture();
      return sealed ??= pending.then(async () => {
        await writer?.close();
        writer = undefined;
        return streams;
      });
    },
  };
}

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
  if (aTrack && typeof AudioEncoder === 'undefined') throw new MediaFailure('audioEncoding');
  const capture = aTrack ? await prepareMoqAudioCapture(aTrack, session) : undefined;
  const selectedVideoCfg = await prepareVideoConfig(videoCodecKind, opts, signal, 'publish').catch(cause => {
    signal.throwIfAborted();
    throw MediaFailure.from('videoEncoding', cause);
  });
  signal.throwIfAborted();

  const targetAudioCodecStr = audioCodecKind === 'aac' ? 'mp4a.40.2' : 'opus';
  const audioConfig = { codec: targetAudioCodecStr, ...MOQ_AUDIO_FORMAT };
  if (capture && typeof AudioEncoder.isConfigSupported === 'function') {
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

  let stopping = false;
  const stopCapture = () => {
    if (stopping) return;
    stopping = true;
    capture?.stop();
  };
  let forceKeyFrame = false;
  const announce = async (role: MoqTrackRole, alias: number, priority: number) => {
    const track = trackWriter(wt, signal, alias, priority, stopCapture);
    const finish = await wt.publish(role, namespace, alias, {
      latest: track.latest, seal: track.seal,
      newGroup: role === 'video' ? () => { forceKeyFrame = true; } : undefined,
    });
    return { latest: track.latest, send: track.send, finish };
  };

  const catalog = await announce('catalog', ALIAS_CATALOG, 0);
  const video = await announce('video', ALIAS_VIDEO, 96);
  const audio = capture ? await announce('audio', ALIAS_AUDIO, 32) : undefined;
  signal.throwIfAborted();

  const nextGroup = groupSequence();
  let lastCatalog: string | undefined;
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
      namespace: namespace.join('/'),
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

    if (capture) {
      const aTrackDesc: MsfTrackDescriptor = {
        namespace: namespace.join('/'),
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
    await catalog.send(nextGroup(catalog.latest()), encodeUtf8(json), []);
    signal.throwIfAborted();
    lastCatalog = json;
  };

  // Configuration updates can be triggered concurrently by the two codecs.
  // Only commit a catalog group and its deduplication signature after delivery.
  let catalogs = Promise.resolve();
  let catalogStarted = false;
  const publishCatalogIfNeeded = () => {
    const current = snapshot();
    catalogStarted = true;
    catalogs = catalogs.then(() => sendCatalog(current));
    return catalogs;
  };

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
        const groupId = isKey ? nextGroup(video.latest()) : video.latest()?.groupId;
        if (groupId === undefined) {
          forceKeyFrame = true;
          return;
        }
        await video.send(groupId, buf, [
          { key: LOC_PROP_TIMESCALE, varint: LOC_MICROSECOND_TIMESCALE },
          { key: LOC_PROP_VIDEO_FRAME_MARKING, bytes: Uint8Array.of(isKey ? 0xe8 : 0xc0) },
          { key: LOC_PROP_TIMESTAMP, varint: ptsUs },
          ...((isKey || descBytes) && latestVideoDesc
            ? [{ key: LOC_PROP_VIDEO_CONFIG, bytes: latestVideoDesc }] : []),
        ]);
        session.progress();
      });
    },
    error: (cause) => session.fail('moqVideoEncode', cause),
  });

  signal.addEventListener('abort', () => {
    if (vEncoder.state !== 'closed') vEncoder.close();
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
  if (capture && audio) {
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
            // The initial catalog may already be waiting for stream credit.
            if (catalogStarted) {
              await publishCatalogIfNeeded();
              signal.throwIfAborted();
            }
          }
          if (!catalogReady) return;
          const targetGroup = video.latest()?.groupId ?? nextGroup();
          await audio.send(targetGroup, abuf, [
            { key: LOC_PROP_TIMESCALE, varint: LOC_MICROSECOND_TIMESCALE },
            { key: LOC_PROP_TIMESTAMP, varint: ptsUs },
            ...((audio.latest()?.groupId !== targetGroup || aDescBytes) && latestAudioDesc
              ? [{ key: LOC_PROP_AUDIO_CONFIG, bytes: latestAudioDesc }] : []),
          ]);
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

    capture.start(encodeAudio);
  }

  session.onStop(async () => {
    stopCapture();
    await Promise.all(drainWriters.map(drain => drain()));
    signal.throwIfAborted();
    await Promise.all([video.finish(), audio?.finish()]);
    if (catalogReady) await sendCatalog({ version: MSF_VERSION, isComplete: true, tracks: [] });
    await catalog.finish();
  });

  opts.onStateChange?.('MoQ 推流中');
  return { drainOnStop: true as const };
}
