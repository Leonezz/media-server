import {
  LOC_MICROSECOND_TIMESCALE,
  LOC_PROP_TIMESCALE,
  LOC_PROP_TIMESTAMP,
  LOC_PROP_VIDEO_FRAME_MARKING,
  MSG_PUBLISH_OK,
  MSG_REQUEST_ERROR,
  MoqStreamReader,
  bytesToBase64,
  connectMoqSession,
  encodePublishRequest,
  encodeSubgroupHeader,
  encodeSubgroupObject,
  encodeUtf8,
  tryDecodeVarInt,
  type MsfCatalogSnapshot,
  type MsfTrackDescriptor,
} from './moq-wire';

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

export async function probeSupportedMoqCodecs(
  width = 1280,
  height = 720,
  fps = 30,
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
        const res = await VideoEncoder.isConfigSupported(base);
        video[kind] = Boolean(res.supported);
      } catch {
        video[kind] = false;
      }
    }
  }

  if (typeof AudioEncoder !== 'undefined' && typeof AudioEncoder.isConfigSupported === 'function') {
    for (const [k, codec] of [
      ['opus', 'opus'],
      ['aac', 'mp4a.40.2'],
    ] as const) {
      try {
        const res = await AudioEncoder.isConfigSupported({
          codec,
          sampleRate: 48000,
          numberOfChannels: 2,
          bitrate: 128000,
        });
        audio[k] = Boolean(res.supported);
      } catch {
        audio[k] = false;
      }
    }
  }

  return { video, audio };
}

export interface MoqPublishOptions {
  httpBaseUrl: string;
  app: string;
  stream: string;
  mediaStream: MediaStream;
  width: number;
  height: number;
  fps: number;
  maxBitrateKbps: number;
  videoCodec?: MoqVideoCodecKind;
  audioCodec?: MoqAudioCodecKind;
  onStateChange?: (label: string) => void;
}

export interface MoqPublishHandle {
  stop: () => Promise<void>;
}

const ALIAS_CATALOG = 1;
const ALIAS_VIDEO = 2;
const ALIAS_AUDIO = 3;

// Standard 2-byte ISO/IEC 14496-3 AudioSpecificConfig for AAC-LC (AOT=2), 48kHz (idx=3), Stereo (ch=2)
const DEFAULT_AAC_LC_48K_STEREO_ASC = new Uint8Array([0x11, 0x90]);

export async function startMoqPublish(opts: MoqPublishOptions): Promise<MoqPublishHandle> {
  if (typeof VideoEncoder === 'undefined') {
    throw new Error('当前浏览器不支持 WebCodecs VideoEncoder API');
  }

  const videoCodecKind: MoqVideoCodecKind = opts.videoCodec ?? 'h264';
  const audioCodecKind: MoqAudioCodecKind = opts.audioCodec ?? 'opus';
  const baseVideoCfg = buildBaseVideoEncoderConfig(
    videoCodecKind,
    opts.width,
    opts.height,
    opts.fps,
    opts.maxBitrateKbps,
  );

  let selectedVideoCfg: VideoEncoderConfig = baseVideoCfg;
  if (typeof VideoEncoder.isConfigSupported === 'function') {
    let supported = false;
    try {
      const hwSup = await VideoEncoder.isConfigSupported({
        ...baseVideoCfg,
        hardwareAcceleration: 'prefer-hardware',
      });
      if (hwSup.supported && hwSup.config) {
        selectedVideoCfg = hwSup.config;
        supported = true;
      }
    } catch {
      // try default acceleration below
    }
    if (!supported) {
      const swSup = await VideoEncoder.isConfigSupported(baseVideoCfg).catch(() => ({
        supported: false,
        config: undefined,
      }));
      if (!swSup.supported) {
        throw new Error(
          `当前浏览器 WebCodecs VideoEncoder 不支持 ${videoCodecKind.toUpperCase()} (${baseVideoCfg.codec}) 编码`,
        );
      }
      if (swSup.config) selectedVideoCfg = swSup.config;
    }
  }

  const wantsAudio =
    audioCodecKind !== 'none' &&
    opts.mediaStream.getAudioTracks().length > 0 &&
    typeof AudioEncoder !== 'undefined';
  const targetAudioCodecStr = audioCodecKind === 'aac' ? 'mp4a.40.2' : 'opus';
  if (wantsAudio && typeof AudioEncoder.isConfigSupported === 'function') {
    const aSup = await AudioEncoder.isConfigSupported({
      codec: targetAudioCodecStr,
      sampleRate: 48000,
      numberOfChannels: 2,
      bitrate: 128000,
    }).catch(() => ({ supported: false }));
    if (!aSup.supported) {
      throw new Error(
        `当前浏览器 WebCodecs AudioEncoder 不支持 ${audioCodecKind.toUpperCase()} (${targetAudioCodecStr}) 编码，请切换为 Opus 或无音频`,
      );
    }
  }

  opts.onStateChange?.('WebTransport 握手中...');
  const { wt } = await connectMoqSession(opts.httpBaseUrl, opts.app, opts.stream);
  const namespace = ['yams', opts.app, opts.stream];
  let stopped = false;

  const announceTrack = async (reqId: number, trackName: string, alias: number) => {
    const reqStream = await wt.createBidirectionalStream();
    const w = reqStream.writable.getWriter();
    await w.write(
      encodePublishRequest({
        requestId: reqId,
        namespace,
        trackName,
        trackAlias: alias,
      }),
    );
    w.releaseLock();
    const r = new MoqStreamReader(reqStream.readable);
    const resp = await r.readControlFrame();
    if (!resp) {
      throw new Error(`PUBLISH '${trackName}' 未收到服务端响应`);
    }
    if (resp.msgType === MSG_REQUEST_ERROR) {
      const idVi = tryDecodeVarInt(resp.payload, 0);
      const codeVi = idVi ? tryDecodeVarInt(resp.payload, idVi.bytesRead) : null;
      throw new Error(`PUBLISH '${trackName}' 被拒绝 (code=${codeVi?.value ?? -1})`);
    }
    if (resp.msgType !== MSG_PUBLISH_OK) {
      throw new Error(`PUBLISH '${trackName}' 非预期响应 (${resp.msgType})`);
    }
  };

  await announceTrack(0, 'catalog', ALIAS_CATALOG);
  await announceTrack(2, 'video', ALIAS_VIDEO);

  const hasAudioTrack = wantsAudio;
  if (hasAudioTrack) {
    await announceTrack(4, 'audio', ALIAS_AUDIO);
  }

  let catalogGroupId = 0;
  let lastCatalogB64: string | null = null;
  let activeVideoCodecStr = selectedVideoCfg.codec;
  let latestVideoDesc: Uint8Array | null = null;
  let latestAudioDesc: Uint8Array | null =
    audioCodecKind === 'aac' ? DEFAULT_AAC_LC_48K_STEREO_ASC : null;

  const publishCatalogIfNeeded = async () => {
    const tracks: MsfTrackDescriptor[] = [];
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
      streamMapping: 'group',
      codec: vCodec,
      width: opts.width,
      height: opts.height,
      framerate: opts.fps,
      bitrate: opts.maxBitrateKbps * 1000,
      timescale: LOC_MICROSECOND_TIMESCALE,
      renderGroup: 1,
    };
    if (latestVideoDesc && latestVideoDesc.length > 0) {
      vTrackDesc.initData = bytesToBase64(latestVideoDesc);
    }
    tracks.push(vTrackDesc);

    if (hasAudioTrack) {
      const aTrackDesc: MsfTrackDescriptor = {
        name: 'audio',
        packaging: 'loc',
        role: 'audio',
        isLive: true,
        streamMapping: 'group',
        codec: targetAudioCodecStr,
        samplerate: 48000,
        channelConfig: '2',
        bitrate: 128000,
        timescale: LOC_MICROSECOND_TIMESCALE,
        renderGroup: 1,
      };
      if (latestAudioDesc && latestAudioDesc.length > 0) {
        aTrackDesc.initData = bytesToBase64(latestAudioDesc);
      }
      tracks.push(aTrackDesc);
    }

    const snap: MsfCatalogSnapshot = {
      version: 1,
      isComplete: true,
      tracks,
    };
    const jsonBytes = encodeUtf8(JSON.stringify(snap));
    const sig = bytesToBase64(jsonBytes);
    if (sig === lastCatalogB64) return;
    lastCatalogB64 = sig;

    const uni = await wt.createUnidirectionalStream();
    const w = uni.getWriter();
    await w.write(
      encodeSubgroupHeader({
        trackAlias: ALIAS_CATALOG,
        groupId: catalogGroupId++,
        priority: 0,
        hasProperties: true,
        endOfGroupOnFin: true,
      }),
    );
    await w.write(
      encodeSubgroupObject({
        objectIdDelta: 0,
        hasProperties: true,
        properties: [],
        payload: jsonBytes,
      }),
    );
    await w.close();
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
  let lastAudioPtsUs: number | null = null;

  let videoSendChain = Promise.resolve();
  let audioSendChain = Promise.resolve();
  const enqueueVideoSend = (fn: () => Promise<void>) => {
    videoSendChain = videoSendChain.then(fn).catch(() => {});
  };
  const enqueueAudioSend = (fn: () => Promise<void>) => {
    audioSendChain = audioSendChain.then(fn).catch(() => {});
  };

  // For VP8 / VP9 / AV1, publish the initial MSF Catalog immediately so audio is never blocked
  // even when VideoEncoder omits out-of-band `decoderConfig.description`.
  if (videoCodecKind === 'vp8' || videoCodecKind === 'vp9' || videoCodecKind === 'av1') {
    await publishCatalogIfNeeded();
    catalogReady = true;
  }

  const vEncoder = new VideoEncoder({
    output: (chunk, meta) => {
      if (stopped) return;
      const buf = new Uint8Array(chunk.byteLength);
      chunk.copyTo(buf);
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

      enqueueVideoSend(async () => {
        if (stopped) return;
        if (metaCodec) {
          activeVideoCodecStr = metaCodec;
        }
        if (descBytes && descBytes.length > 0) {
          latestVideoDesc = descBytes;
        }
        if (descBytes || !catalogReady || (isKey && metaCodec)) {
          await publishCatalogIfNeeded();
          catalogReady = true;
        }
        if (isKey || videoWriter === null) {
          if (videoWriter) {
            await videoWriter.close().catch(() => {});
          }
          currentVideoGroup += 1;
          videoObjId = 0;
          const uni = await wt.createUnidirectionalStream();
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

        const props = [];
        if (videoObjId === 0) {
          props.push({ key: LOC_PROP_TIMESCALE, varint: LOC_MICROSECOND_TIMESCALE });
        }
        props.push({
          key: LOC_PROP_VIDEO_FRAME_MARKING,
          bytes: new Uint8Array([isKey ? 0xe8 : 0xc0]),
        });
        props.push({ key: LOC_PROP_TIMESTAMP, varint: ptsUs });

        await videoWriter.write(
          encodeSubgroupObject({
            objectIdDelta: videoObjId === 0 ? 0 : 0,
            hasProperties: true,
            properties: props,
            payload: buf,
          }),
        );
        videoObjId += 1;
      });
    },
    error: (err) => {
      console.error('MoQ VideoEncoder error:', err);
    },
  });

  vEncoder.configure(selectedVideoCfg);

  // Drive video frames via MediaStreamTrackProcessor if available, else Canvas pump
  let videoPumpTimer: number | null = null;
  let trackReader: ReadableStreamDefaultReader<VideoFrame> | null = null;
  const vTrack = opts.mediaStream.getVideoTracks()[0];
  const TrackProcessorCtor = (
    globalThis as unknown as {
      MediaStreamTrackProcessor?: new (init: { track: MediaStreamTrack }) => {
        readable: ReadableStream<VideoFrame>;
      };
    }
  ).MediaStreamTrackProcessor;

  let encodedFrames = 0;
  const gopInterval = Math.max(15, Math.round(opts.fps * 2));

  if (vTrack && TrackProcessorCtor) {
    const proc = new TrackProcessorCtor({ track: vTrack });
    trackReader = proc.readable.getReader();
    void (async () => {
      try {
        while (!stopped) {
          const { value: frame, done } = await trackReader!.read();
          if (done || !frame) break;
          if (vEncoder.encodeQueueSize < 3) {
            const rawCapturePtsUs = Math.max(
              0,
              Math.round(performance.now() * 1000 - captureOriginPerfUs),
            );
            const capturePtsUs = Math.max(lastVideoPtsUs + 1, rawCapturePtsUs);
            lastVideoPtsUs = capturePtsUs;
            const stamped = new VideoFrame(frame, { timestamp: capturePtsUs });
            vEncoder.encode(stamped, { keyFrame: encodedFrames % gopInterval === 0 });
            stamped.close();
            encodedFrames += 1;
          }
          frame.close();
        }
      } catch {
        // stopped
      }
    })();
  } else if (vTrack) {
    const helperVideo = document.createElement('video');
    helperVideo.muted = true;
    helperVideo.playsInline = true;
    helperVideo.srcObject = new MediaStream([vTrack]);
    await helperVideo.play().catch(() => {});
    videoPumpTimer = window.setInterval(() => {
      if (stopped || helperVideo.readyState < 2) return;
      const rawTsUs = Math.max(0, Math.round(performance.now() * 1000 - captureOriginPerfUs));
      const tsUs = Math.max(lastVideoPtsUs + 1, rawTsUs);
      lastVideoPtsUs = tsUs;
      const vf = new VideoFrame(helperVideo, { timestamp: tsUs });
      if (vEncoder.encodeQueueSize < 3) {
        vEncoder.encode(vf, { keyFrame: encodedFrames % gopInterval === 0 });
        encodedFrames += 1;
      }
      vf.close();
    }, Math.max(15, Math.round(1000 / opts.fps)));
  }

  // Optional Opus Audio encoding
  let aEncoder: AudioEncoder | null = null;
  let audioTrackReader: ReadableStreamDefaultReader<AudioData> | null = null;
  const aTrack = opts.mediaStream.getAudioTracks()[0];
  const AudioProcCtor = (
    globalThis as unknown as {
      MediaStreamTrackProcessor?: new (init: { track: MediaStreamTrack }) => {
        readable: ReadableStream<AudioData>;
      };
    }
  ).MediaStreamTrackProcessor;

  if (hasAudioTrack && aTrack && AudioProcCtor) {
    aEncoder = new AudioEncoder({
      output: (chunk, meta) => {
        if (stopped) return;
        const abuf = new Uint8Array(chunk.byteLength);
        chunk.copyTo(abuf);
        let aDescBytes: Uint8Array | null = null;
        const aDesc = meta?.decoderConfig?.description;
        if (aDesc) {
          aDescBytes =
            aDesc instanceof ArrayBuffer
              ? new Uint8Array(aDesc)
              : new Uint8Array(aDesc.buffer, aDesc.byteOffset, aDesc.byteLength);
        }
        if (!catalogReady && !aDescBytes) return;

        const frameDurUs = chunk.duration && chunk.duration > 0 ? chunk.duration : 20_000;
        const wallStartPtsUs = Math.max(
          0,
          Math.round(performance.now() * 1000 - captureOriginPerfUs - frameDurUs),
        );
        let ptsUs: number;
        if (lastAudioPtsUs === null) {
          ptsUs = wallStartPtsUs;
        } else {
          const expectedPtsUs = lastAudioPtsUs + frameDurUs;
          // Keep sample-accurate stepping, but re-lock if WebAudio underruns > 35ms under CPU load
          ptsUs =
            Math.abs(wallStartPtsUs - expectedPtsUs) > 35_000
              ? Math.max(lastAudioPtsUs + 1_000, wallStartPtsUs)
              : expectedPtsUs;
        }
        lastAudioPtsUs = ptsUs;

        enqueueAudioSend(async () => {
          if (stopped) return;
          if (aDescBytes && aDescBytes.length > 0) {
            latestAudioDesc = aDescBytes;
            if (catalogReady) {
              await publishCatalogIfNeeded();
            }
          }
          if (!catalogReady) return;
          const targetGroup = Math.max(0, currentVideoGroup);
          if (audioWriter === null || targetGroup !== audioGroup) {
            if (audioWriter) {
              await audioWriter.close().catch(() => {});
            }
            audioGroup = targetGroup;
            audioObjId = 0;
            const uni = await wt.createUnidirectionalStream();
            audioWriter = uni.getWriter();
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

          const props = [];
          if (audioObjId === 0) {
            props.push({ key: LOC_PROP_TIMESCALE, varint: LOC_MICROSECOND_TIMESCALE });
          }
          props.push({ key: LOC_PROP_TIMESTAMP, varint: ptsUs });

          await audioWriter.write(
            encodeSubgroupObject({
              objectIdDelta: 0,
              hasProperties: true,
              properties: props,
              payload: abuf,
            }),
          );
          audioObjId += 1;
        });
      },
      error: (err) => console.error('MoQ AudioEncoder error:', err),
    });

    aEncoder.configure({
      codec: targetAudioCodecStr,
      sampleRate: 48000,
      numberOfChannels: 2,
      bitrate: 128000,
    });

    const aproc = new AudioProcCtor({ track: aTrack });
    audioTrackReader = aproc.readable.getReader();
    void (async () => {
      try {
        while (!stopped) {
          const { value: ad, done } = await audioTrackReader!.read();
          if (done || !ad) break;
          aEncoder!.encode(ad);
          ad.close();
        }
      } catch {
        // stopped
      }
    })();
  }

  opts.onStateChange?.('MoQ 推流中');

  return {
    stop: async () => {
      if (stopped) return;
      stopped = true;
      if (videoPumpTimer !== null) window.clearInterval(videoPumpTimer);
      await trackReader?.cancel().catch(() => {});
      await audioTrackReader?.cancel().catch(() => {});
      try {
        if (vEncoder.state !== 'closed') vEncoder.close();
      } catch {
        // ignore
      }
      try {
        if (aEncoder && aEncoder.state !== 'closed') aEncoder.close();
      } catch {
        // ignore
      }
      await videoWriter?.close().catch(() => {});
      await audioWriter?.close().catch(() => {});
      wt.close({ closeCode: 0, reason: 'publisher stopped' });
    },
  };
}
