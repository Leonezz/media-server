import type { LocalWhipStatsSnapshot } from '@/types/observability';
import {
  applyVideoCodecPreference,
  tuneOpusOfferSdp,
  waitIceGatheringComplete,
  type WebRtcAudioMode,
  type WebRtcVideoCodecKind,
} from './webrtc-utils';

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
  simulcast?: boolean;
  videoCodec?: WebRtcVideoCodecKind;
  audioMode?: WebRtcAudioMode;
  onStateChange?: (state: string) => void;
  onStats?: (stats: LocalWhipStatsSnapshot) => void;
}): Promise<WhipSessionHandle> {
  const {
    httpBaseUrl,
    app,
    stream,
    mediaStream,
    maxBitrateKbps = 1500,
    simulcast = false,
    videoCodec = 'H264',
    audioMode = 'opus_128k_stereo',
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
      const sendEncodings: RTCRtpEncodingParameters[] = simulcast
        ? [
            { rid: 'h', maxBitrate: configuredMaxKbps * 1000, scaleResolutionDownBy: 1 },
            {
              rid: 'm',
              maxBitrate: Math.max(250_000, Math.round(configuredMaxKbps * 450)),
              scaleResolutionDownBy: 2,
            },
            {
              rid: 'l',
              maxBitrate: Math.max(120_000, Math.round(configuredMaxKbps * 180)),
              scaleResolutionDownBy: 4,
            },
          ]
        : [{ maxBitrate: configuredMaxKbps * 1000 }];
      const transceiver = pc.addTransceiver(track, {
        direction: 'sendonly',
        streams: [mediaStream],
        sendEncodings,
      });
      videoSender = transceiver.sender;
      applyVideoCodecPreference(transceiver, videoCodec, 'send');
    } else if (track.kind === 'audio' && audioMode !== 'none') {
      const aTrans = pc.addTransceiver(track, {
        direction: 'sendonly',
        streams: [mediaStream],
        sendEncodings: [
          { maxBitrate: audioMode === 'opus_64k_mono' ? 64_000 : 128_000 },
        ],
      });
      void aTrans;
    }
  }

  onStateChange?.('offering');
  const offer = await pc.createOffer();
  const tunedOfferSdp = offer.sdp ? tuneOpusOfferSdp(offer.sdp, audioMode) : offer.sdp;
  try {
    await pc.setLocalDescription({ type: 'offer', sdp: tunedOfferSdp });
  } catch {
    await pc.setLocalDescription(offer);
  }
  await waitIceGatheringComplete(pc, 1800);

  const offerSdpText = tuneOpusOfferSdp(
    pc.localDescription?.sdp ?? tunedOfferSdp ?? offer.sdp ?? '',
    audioMode,
  );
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
        if (simulcast && params.encodings.length >= 3) {
          params.encodings[0].maxBitrate = kbps * 1000;
          params.encodings[1].maxBitrate = Math.max(250_000, Math.round(kbps * 450));
          params.encodings[2].maxBitrate = Math.max(120_000, Math.round(kbps * 180));
        } else {
          params.encodings[0].maxBitrate = kbps * 1000;
        }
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
        const vOuts: any[] = [];
        let aOut: any = null;
        let vSource: any = null;
        let activePair: any = null;
        const localCandidates = new Map<string, any>();

        report.forEach((stat: any) => {
          if (stat.type === 'outbound-rtp' && !stat.isRemote) {
            const kind = stat.kind ?? stat.mediaType;
            if (kind === 'video') vOuts.push(stat);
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

        // Pick highest-resolution video outbound-rtp as primary, while aggregating bytes/packets across all Simulcast layers
        vOuts.sort(
          (a, b) =>
            Number(b.frameWidth ?? 0) * Number(b.frameHeight ?? 0) -
            Number(a.frameWidth ?? 0) * Number(a.frameHeight ?? 0),
        );
        const vOut = vOuts[0] ?? null;
        if (vOut?.timestamp) nowTs = Number(vOut.timestamp);
        const dtSec = prevTs > 0 ? Math.max(0.05, (nowTs - prevTs) / 1000) : 0;

        const vBytes = vOuts.reduce((acc, s) => acc + Number(s?.bytesSent ?? 0), 0);
        const aBytes = Number(aOut?.bytesSent ?? 0);
        const framesEnc = Number(vOut?.framesEncoded ?? 0);
        const encTimeSec = Number(vOut?.totalEncodeTime ?? 0);
        const totalTargetBps = vOuts.reduce((acc, s) => acc + Number(s?.targetBitrate ?? 0), 0);
        const totalKeyFrames = vOuts.reduce((acc, s) => acc + Number(s?.keyFramesEncoded ?? 0), 0);
        const totalPli = vOuts.reduce((acc, s) => acc + Number(s?.pliCount ?? 0), 0);
        const totalFir = vOuts.reduce((acc, s) => acc + Number(s?.firCount ?? 0), 0);
        const totalNack = vOuts.reduce((acc, s) => acc + Number(s?.nackCount ?? 0), 0);
        const totalRtxSent = vOuts.reduce(
          (acc, s) => acc + Number(s?.retransmittedPacketsSent ?? 0),
          0,
        );
        const totalPktsSent = vOuts.reduce((acc, s) => acc + Number(s?.packetsSent ?? 0), 0);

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
          targetBitrateKbps: totalTargetBps > 0 ? totalTargetBps / 1000 : undefined,
          qualityLimitationReason: vOut?.qualityLimitationReason ?? 'none',
          qualityLimitationDurations: vOut?.qualityLimitationDurations,
          qualityLimitationResolutionChanges: vOut?.qualityLimitationResolutionChanges,
          encoderImplementation: vOut?.encoderImplementation,
          avgEncodeMs,
          framesEncoded: framesEnc,
          keyFramesEncoded: totalKeyFrames,
          pliCount: totalPli,
          firCount: totalFir,
          nackCount: totalNack,
          retransmittedPacketsSent: totalRtxSent,
          packetsSent: totalPktsSent,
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
