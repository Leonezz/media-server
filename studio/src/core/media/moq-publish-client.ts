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

export interface MoqPublishOptions {
  httpBaseUrl: string;
  app: string;
  stream: string;
  mediaStream: MediaStream;
  width: number;
  height: number;
  fps: number;
  maxBitrateKbps: number;
  onStateChange?: (label: string) => void;
}

export interface MoqPublishHandle {
  stop: () => Promise<void>;
}

const ALIAS_CATALOG = 1;
const ALIAS_VIDEO = 2;
const ALIAS_AUDIO = 3;

export async function startMoqPublish(opts: MoqPublishOptions): Promise<MoqPublishHandle> {
  if (typeof VideoEncoder === 'undefined') {
    throw new Error('当前浏览器不支持 WebCodecs VideoEncoder API');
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

  const hasAudioTrack =
    opts.mediaStream.getAudioTracks().length > 0 && typeof AudioEncoder !== 'undefined';
  if (hasAudioTrack) {
    await announceTrack(4, 'audio', ALIAS_AUDIO);
  }

  let catalogGroupId = 0;
  let lastCatalogB64: string | null = null;
  const publishCatalogIfNeeded = async (avccBytes: Uint8Array | null) => {
    const tracks: MsfTrackDescriptor[] = [];
    if (avccBytes && avccBytes.length >= 4) {
      const pHex = avccBytes[1].toString(16).padStart(2, '0');
      const cHex = avccBytes[2].toString(16).padStart(2, '0');
      const lHex = avccBytes[3].toString(16).padStart(2, '0');
      tracks.push({
        name: 'video',
        packaging: 'loc',
        role: 'video',
        isLive: true,
        streamMapping: 'group',
        codec: `avc1.${pHex}${cHex}${lHex}`,
        width: opts.width,
        height: opts.height,
        framerate: opts.fps,
        bitrate: opts.maxBitrateKbps * 1000,
        timescale: LOC_MICROSECOND_TIMESCALE,
        initData: bytesToBase64(avccBytes),
        renderGroup: 1,
      });
    }
    if (hasAudioTrack) {
      tracks.push({
        name: 'audio',
        packaging: 'loc',
        role: 'audio',
        isLive: true,
        streamMapping: 'group',
        codec: 'opus',
        samplerate: 48000,
        channelConfig: '2',
        bitrate: 128000,
        timescale: LOC_MICROSECOND_TIMESCALE,
        renderGroup: 1,
      });
    }
    if (tracks.length === 0) return;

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

      enqueueVideoSend(async () => {
        if (stopped) return;
        if (descBytes) {
          await publishCatalogIfNeeded(descBytes);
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

  // H.264 Level 3.1 (`1f`) caps at 1280x720@30; use Level 4.2 (`2a`) for 1080p or 60fps
  const h264CodecId =
    opts.width * opts.height > 1280 * 720 || opts.fps > 30 ? 'avc1.42002a' : 'avc1.42001f';

  const baseVideoCfg: VideoEncoderConfig = {
    codec: h264CodecId,
    width: opts.width,
    height: opts.height,
    bitrate: opts.maxBitrateKbps * 1000,
    framerate: opts.fps,
    latencyMode: 'realtime',
    avc: { format: 'avc' },
  };
  let configuredHw = false;
  if (typeof VideoEncoder.isConfigSupported === 'function') {
    try {
      const hwSup = await VideoEncoder.isConfigSupported({
        ...baseVideoCfg,
        hardwareAcceleration: 'prefer-hardware',
      });
      if (hwSup.supported && hwSup.config) {
        vEncoder.configure(hwSup.config);
        configuredHw = true;
      }
    } catch {
      // fallback to default config
    }
  }
  if (!configuredHw) {
    vEncoder.configure(baseVideoCfg);
  }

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
      output: (chunk) => {
        if (stopped || !catalogReady) return;
        const abuf = new Uint8Array(chunk.byteLength);
        chunk.copyTo(abuf);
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
          // Keep sample-accurate 20ms stepping, but re-lock if WebAudio underruns > 35ms under CPU load
          ptsUs =
            Math.abs(wallStartPtsUs - expectedPtsUs) > 35_000
              ? Math.max(lastAudioPtsUs + 1_000, wallStartPtsUs)
              : expectedPtsUs;
        }
        lastAudioPtsUs = ptsUs;

        enqueueAudioSend(async () => {
          if (stopped || !catalogReady) return;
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
      codec: 'opus',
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
