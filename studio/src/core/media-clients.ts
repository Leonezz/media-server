/**
 * Browser-native media protocol clients for YAMS:
 * - WebRTC WHIP Publisher (`POST /webrtc/v1/whip/{app}/{stream}` + `DELETE /webrtc/v1/resource/{id}`)
 * - WebRTC WHEP Player (`POST /webrtc/v1/whep/{app}/{stream}` + `DELETE`)
 * - HTTP-FLV Player via `mpegts.js` (`GET /live_stream/v1/{app}/{stream}.flv?backtrackGopCnt=...`)
 * - WebAudio Stereo VU Meter (`AnalyserNode` L/R dBFS)
 */
import mpegts from 'mpegts.js';
import type { LocalWhipStatsSnapshot } from '@/types/observability';

function waitIceGatheringComplete(pc: RTCPeerConnection, timeoutMs = 2000): Promise<void> {
  if (pc.iceGatheringState === 'complete') return Promise.resolve();
  return new Promise((resolve) => {
    const timer = window.setTimeout(() => {
      pc.removeEventListener('icegatheringstatechange', onState);
      resolve();
    }, timeoutMs);
    function onState() {
      if (pc.iceGatheringState === 'complete') {
        window.clearTimeout(timer);
        pc.removeEventListener('icegatheringstatechange', onState);
        resolve();
      }
    }
    pc.addEventListener('icegatheringstatechange', onState);
  });
}

function preferH264OnTransceiver(transceiver: RTCRtpTransceiver) {
  try {
    if (typeof RTCRtpSender.getCapabilities === 'function') {
      const caps = RTCRtpSender.getCapabilities('video');
      if (caps?.codecs && typeof transceiver.setCodecPreferences === 'function') {
        const h264 = caps.codecs.filter((c) => c.mimeType.toLowerCase() === 'video/h264');
        const rest = caps.codecs.filter((c) => c.mimeType.toLowerCase() !== 'video/h264');
        if (h264.length > 0) {
          transceiver.setCodecPreferences([...h264, ...rest]);
        }
      }
    }
  } catch {
    // ignore browser-specific codec preference errors
  }
}

export interface WhipSessionHandle {
  pc: RTCPeerConnection;
  resourceUrl: string | null;
  sessionId: string | null;
  etag: string | null;
  setMaxBitrateKbps: (kbps: number) => Promise<void>;
  stop: () => Promise<void>;
}

export async function startWhipPublish(opts: {
  httpBaseUrl: string;
  app: string;
  stream: string;
  mediaStream: MediaStream;
  maxBitrateKbps?: number;
  onStateChange?: (state: string) => void;
  onStats?: (stats: LocalWhipStatsSnapshot) => void;
}): Promise<WhipSessionHandle> {
  const {
    httpBaseUrl,
    app,
    stream,
    mediaStream,
    maxBitrateKbps = 1500,
    onStateChange,
    onStats,
  } = opts;
  let configuredMaxKbps = maxBitrateKbps;
  const pc = new RTCPeerConnection();

  pc.addEventListener('connectionstatechange', () => {
    onStateChange?.(pc.connectionState);
  });

  let videoSender: RTCRtpSender | null = null;
  for (const track of mediaStream.getTracks()) {
    if (track.kind === 'video') {
      const transceiver = pc.addTransceiver(track, {
        direction: 'sendonly',
        streams: [mediaStream],
        sendEncodings: [{ maxBitrate: configuredMaxKbps * 1000 }],
      });
      videoSender = transceiver.sender;
      preferH264OnTransceiver(transceiver);
    } else {
      pc.addTransceiver(track, {
        direction: 'sendonly',
        streams: [mediaStream],
      });
    }
  }

  onStateChange?.('offering');
  const offer = await pc.createOffer();
  await pc.setLocalDescription(offer);
  await waitIceGatheringComplete(pc, 1800);

  const offerSdpText = pc.localDescription?.sdp ?? offer.sdp ?? '';
  const endpoint = `${httpBaseUrl.replace(/\/+$/, '')}/webrtc/v1/whip/${encodeURIComponent(app)}/${encodeURIComponent(stream)}`;
  const res = await fetch(endpoint, {
    method: 'POST',
    headers: { 'Content-Type': 'application/sdp' },
    body: offerSdpText,
  });

  if (!res.ok) {
    pc.close();
    throw new Error(`WHIP ${res.status}: ${await res.text()}`);
  }

  const answerSdp = await res.text();
  const locationHdr = res.headers.get('Location');
  const etag = res.headers.get('ETag')?.replace(/"/g, '') ?? null;
  const resourceUrl = locationHdr
    ? locationHdr.startsWith('http')
      ? locationHdr
      : `${httpBaseUrl.replace(/\/+$/, '')}${locationHdr}`
    : null;
  const sessionId = locationHdr ? locationHdr.split('/').pop() ?? null : null;

  await pc.setRemoteDescription({ type: 'answer', sdp: answerSdp });

  const applyVideoMaxBitrate = async (kbps: number) => {
    configuredMaxKbps = kbps;
    if (!videoSender) return;
    try {
      const params = videoSender.getParameters();
      if (params.encodings && params.encodings.length > 0) {
        params.encodings[0].maxBitrate = kbps * 1000;
        await videoSender.setParameters(params);
      }
    } catch {
      // ignore browser parameter update errors
    }
  };
  await applyVideoMaxBitrate(configuredMaxKbps);

  onStateChange?.(pc.connectionState || 'connecting');

  const negotiatedTwcc =
    answerSdp.includes('transport-cc') ||
    answerSdp.includes('draft-holmer-rmcat-transport-wide-cc-extensions-01');

  let statsTimer: number | undefined;
  if (onStats) {
    let prevTs = 0;
    let prevVideoBytes = 0;
    let prevAudioBytes = 0;
    let prevFramesEncoded = 0;
    let prevEncodeTimeSec = 0;

    const sampleStats = async () => {
      if (pc.connectionState === 'closed') return;
      try {
        const report = await pc.getStats();
        let nowTs = performance.now();
        let vOut: any = null;
        let aOut: any = null;
        let vSource: any = null;
        let activePair: any = null;
        const localCandidates = new Map<string, any>();

        report.forEach((stat: any) => {
          if (stat.type === 'outbound-rtp' && !stat.isRemote) {
            const kind = stat.kind ?? stat.mediaType;
            if (kind === 'video') vOut = stat;
            else if (kind === 'audio') aOut = stat;
          } else if (stat.type === 'media-source' && stat.kind === 'video') {
            vSource = stat;
          } else if (stat.type === 'candidate-pair') {
            if (stat.nominated || stat.state === 'succeeded') {
              activePair = stat;
            }
          } else if (stat.type === 'local-candidate') {
            localCandidates.set(stat.id, stat);
          }
        });

        if (vOut?.timestamp) nowTs = Number(vOut.timestamp);
        const dtSec = prevTs > 0 ? Math.max(0.05, (nowTs - prevTs) / 1000) : 0;

        const vBytes = Number(vOut?.bytesSent ?? 0);
        const aBytes = Number(aOut?.bytesSent ?? 0);
        const framesEnc = Number(vOut?.framesEncoded ?? 0);
        const encTimeSec = Number(vOut?.totalEncodeTime ?? 0);

        const videoBitrateKbps =
          dtSec > 0 && prevTs > 0 ? Math.max(0, ((vBytes - prevVideoBytes) * 8) / 1000 / dtSec) : 0;
        const audioBitrateKbps =
          dtSec > 0 && prevTs > 0 ? Math.max(0, ((aBytes - prevAudioBytes) * 8) / 1000 / dtSec) : 0;

        const deltaFrames = Math.max(0, framesEnc - prevFramesEncoded);
        const encodeFps =
          typeof vOut?.framesPerSecond === 'number'
            ? vOut.framesPerSecond
            : dtSec > 0 && prevTs > 0
              ? deltaFrames / dtSec
              : 0;
        const avgEncodeMs =
          deltaFrames > 0 && encTimeSec >= prevEncodeTimeSec
            ? ((encTimeSec - prevEncodeTimeSec) * 1000) / deltaFrames
            : undefined;

        prevTs = nowTs;
        prevVideoBytes = vBytes;
        prevAudioBytes = aBytes;
        prevFramesEncoded = framesEnc;
        prevEncodeTimeSec = encTimeSec;

        const localCand = activePair?.localCandidateId
          ? localCandidates.get(activePair.localCandidateId)
          : undefined;

        onStats({
          sampledAtMs: Date.now(),
          maxBitrateKbps: configuredMaxKbps,
          captureWidth: vSource?.width,
          captureHeight: vSource?.height,
          captureFps: vSource?.framesPerSecond,
          availableOutgoingBitrateKbps:
            typeof activePair?.availableOutgoingBitrate === 'number'
              ? activePair.availableOutgoingBitrate / 1000
              : undefined,
          rttMs:
            typeof activePair?.currentRoundTripTime === 'number'
              ? activePair.currentRoundTripTime * 1000
              : undefined,
          localCandidateType: localCand?.candidateType,
          encodedWidth: vOut?.frameWidth,
          encodedHeight: vOut?.frameHeight,
          encodeFps,
          videoBitrateKbps,
          targetBitrateKbps:
            typeof vOut?.targetBitrate === 'number' ? vOut.targetBitrate / 1000 : undefined,
          qualityLimitationReason: vOut?.qualityLimitationReason ?? 'none',
          qualityLimitationDurations: vOut?.qualityLimitationDurations,
          qualityLimitationResolutionChanges: vOut?.qualityLimitationResolutionChanges,
          encoderImplementation: vOut?.encoderImplementation,
          avgEncodeMs,
          framesEncoded: framesEnc,
          keyFramesEncoded: Number(vOut?.keyFramesEncoded ?? 0),
          pliCount: Number(vOut?.pliCount ?? 0),
          firCount: Number(vOut?.firCount ?? 0),
          nackCount: Number(vOut?.nackCount ?? 0),
          retransmittedPacketsSent: Number(vOut?.retransmittedPacketsSent ?? 0),
          packetsSent: Number(vOut?.packetsSent ?? 0),
          audioBitrateKbps,
          audioPacketsSent: Number(aOut?.packetsSent ?? 0),
          negotiatedTwcc,
          offerSdp: offerSdpText,
          answerSdp,
        });
      } catch {
        // ignore transient stats errors during teardown
      }
    };

    void sampleStats();
    statsTimer = window.setInterval(() => void sampleStats(), 800);
  }

  let stopped = false;
  return {
    pc,
    resourceUrl,
    sessionId,
    etag,
    setMaxBitrateKbps: applyVideoMaxBitrate,
    stop: async () => {
      if (stopped) return;
      stopped = true;
      if (statsTimer !== undefined) window.clearInterval(statsTimer);
      if (resourceUrl) {
        try {
          await fetch(resourceUrl, { method: 'DELETE' });
        } catch {
          // ignore network teardown errors
        }
      }
      pc.close();
    },
  };
}

export interface WhepPlayerHandle {
  pc: RTCPeerConnection;
  stream: MediaStream;
  sessionId: string | null;
  stop: () => Promise<void>;
}

export async function startWhepPlay(opts: {
  httpBaseUrl: string;
  app: string;
  stream: string;
  videoOnly?: boolean;
  audioOnly?: boolean;
  onStateChange?: (state: string) => void;
}): Promise<WhepPlayerHandle> {
  const { httpBaseUrl, app, stream, videoOnly, audioOnly, onStateChange } = opts;
  const pc = new RTCPeerConnection();
  const remoteStream = new MediaStream();

  pc.addEventListener('track', (ev) => {
    remoteStream.addTrack(ev.track);
  });
  pc.addEventListener('connectionstatechange', () => {
    onStateChange?.(pc.connectionState);
  });

  if (!audioOnly) {
    const vTrans = pc.addTransceiver('video', { direction: 'recvonly' });
    preferH264OnTransceiver(vTrans);
  }
  if (!videoOnly) {
    pc.addTransceiver('audio', { direction: 'recvonly' });
  }

  const offer = await pc.createOffer();
  await pc.setLocalDescription(offer);
  await waitIceGatheringComplete(pc, 1800);

  const endpoint = `${httpBaseUrl.replace(/\/+$/, '')}/webrtc/v1/whep/${encodeURIComponent(app)}/${encodeURIComponent(stream)}`;
  const res = await fetch(endpoint, {
    method: 'POST',
    headers: { 'Content-Type': 'application/sdp' },
    body: pc.localDescription?.sdp ?? offer.sdp ?? '',
  });

  if (!res.ok) {
    pc.close();
    throw new Error(`WHEP ${res.status}: ${await res.text()}`);
  }

  const answerSdp = await res.text();
  const locationHdr = res.headers.get('Location');
  const resourceUrl = locationHdr
    ? locationHdr.startsWith('http')
      ? locationHdr
      : `${httpBaseUrl.replace(/\/+$/, '')}${locationHdr}`
    : null;
  const sessionId = locationHdr ? locationHdr.split('/').pop() ?? null : null;

  await pc.setRemoteDescription({ type: 'answer', sdp: answerSdp });

  let stopped = false;
  return {
    pc,
    stream: remoteStream,
    sessionId,
    stop: async () => {
      if (stopped) return;
      stopped = true;
      if (resourceUrl) {
        try {
          await fetch(resourceUrl, { method: 'DELETE' });
        } catch {
          // ignore
        }
      }
      pc.close();
    },
  };
}

export interface HttpFlvPlayerHandle {
  url: string;
  stop: () => void;
}

export function startHttpFlvPlay(opts: {
  httpBaseUrl: string;
  app: string;
  stream: string;
  videoElement: HTMLVideoElement;
  backtrackGopCnt?: number;
  videoOnly?: boolean;
  audioOnly?: boolean;
  onError?: (err: string) => void;
}): HttpFlvPlayerHandle {
  const {
    httpBaseUrl,
    app,
    stream,
    videoElement,
    backtrackGopCnt = 1,
    videoOnly = false,
    audioOnly = false,
    onError,
  } = opts;

  const q = new URLSearchParams();
  q.set('backtrackGopCnt', String(backtrackGopCnt));
  if (videoOnly) q.set('videoOnly', 'true');
  if (audioOnly) q.set('audioOnly', 'true');
  const url = `${httpBaseUrl.replace(/\/+$/, '')}/live_stream/v1/${encodeURIComponent(app)}/${encodeURIComponent(stream)}.flv?${q.toString()}`;

  if (!mpegts.isSupported()) {
    onError?.('当前浏览器不支持 MSE / HTTP-FLV 播放');
    return { url, stop: () => {} };
  }

  const mediaDataSource: mpegts.MediaDataSource = {
    type: 'flv',
    isLive: true,
    url,
  };
  if (audioOnly) mediaDataSource.hasVideo = false;
  if (videoOnly) mediaDataSource.hasAudio = false;

  const player = mpegts.createPlayer(mediaDataSource, {
    enableWorker: false,
    enableStashBuffer: false,
    lazyLoad: false,
    liveBufferLatencyChasing: true,
    liveBufferLatencyMaxLatency: 1.5,
    liveBufferLatencyMinRemain: 0.3,
  });

  player.on(mpegts.Events.ERROR, (errType: string, errDetail: string) => {
    onError?.(`${errType}: ${errDetail}`);
  });

  videoElement.autoplay = true;
  player.attachMediaElement(videoElement);
  player.load();
  const tryPlay = () => {
    void videoElement.play().catch(() => {});
  };
  videoElement.addEventListener('loadedmetadata', tryPlay, { once: true });
  videoElement.addEventListener('canplay', tryPlay, { once: true });
  void Promise.resolve(player.play()).catch(() => {});

  // Automatically jump over any initial MSE buffered start gap (even <50ms at t=0 when audio/video
  // first tags have slightly different DTS) and recover if currentTime stalls behind buffered range.
  let lastCurrentTime = -1;
  let stalledTicks = 0;
  const syncTimer = window.setInterval(() => {
    try {
      if (videoElement.buffered && videoElement.buffered.length > 0) {
        const idx = videoElement.buffered.length - 1;
        const start = videoElement.buffered.start(idx);
        const end = videoElement.buffered.end(idx);
        const cur = videoElement.currentTime;

        if (cur < start) {
          videoElement.currentTime = Math.min(end, Math.max(start + 0.01, end - 0.25));
          stalledTicks = 0;
          void videoElement.play().catch(() => {});
        } else if (end - cur > 0.15 && Math.abs(cur - lastCurrentTime) < 0.001) {
          stalledTicks += 1;
          if (stalledTicks >= 2) {
            videoElement.currentTime = Math.max(start + 0.01, end - 0.25);
            stalledTicks = 0;
            void videoElement.play().catch(() => {});
          }
        } else {
          stalledTicks = 0;
          if (videoElement.paused && end > start) {
            void videoElement.play().catch(() => {});
          }
        }
        lastCurrentTime = videoElement.currentTime;
      }
    } catch {
      // ignore detached element errors
    }
  }, 200);

  let destroyed = false;
  return {
    url,
    stop: () => {
      if (destroyed) return;
      destroyed = true;
      window.clearInterval(syncTimer);
      try {
        player.pause();
        player.unload();
        player.detachMediaElement();
        player.destroy();
      } catch {
        // ignore
      }
    },
  };
}

export function createAudioLevelMeter(
  source: MediaStream | HTMLMediaElement,
  onLevel: (leftDb: number, rightDb: number) => void,
): () => void {
  let ctx: AudioContext | null = null;
  let timer: number | undefined;
  try {
    ctx = new AudioContext();
    const splitter = ctx.createChannelSplitter(2);
    const leftAn = ctx.createAnalyser();
    const rightAn = ctx.createAnalyser();
    leftAn.fftSize = 256;
    rightAn.fftSize = 256;

    if (source instanceof MediaStream) {
      if (source.getAudioTracks().length === 0) {
        void ctx.close();
        return () => {};
      }
      const node = ctx.createMediaStreamSource(source);
      node.connect(splitter);
    } else {
      const node = ctx.createMediaElementSource(source);
      node.connect(splitter);
      node.connect(ctx.destination);
    }

    splitter.connect(leftAn, 0);
    splitter.connect(rightAn, 1);

    const bufL = new Float32Array(leftAn.fftSize);
    const bufR = new Float32Array(rightAn.fftSize);

    const calcDb = (arr: Float32Array): number => {
      let sum = 0;
      for (let i = 0; i < arr.length; i++) sum += arr[i] * arr[i];
      const rms = Math.sqrt(sum / arr.length);
      if (rms < 1e-5) return -60;
      return Math.max(-60, Math.min(0, 20 * Math.log10(rms)));
    };

    timer = window.setInterval(() => {
      if (ctx?.state === 'suspended') void ctx.resume().catch(() => {});
      leftAn.getFloatTimeDomainData(bufL);
      rightAn.getFloatTimeDomainData(bufR);
      const l = calcDb(bufL);
      const r = calcDb(bufR);
      onLevel(l, r <= -59.5 ? l : r);
    }, 100);
  } catch {
    // ignore AudioContext capture restrictions
  }

  return () => {
    if (timer !== undefined) window.clearInterval(timer);
    if (ctx && ctx.state !== 'closed') void ctx.close().catch(() => {});
  };
}
