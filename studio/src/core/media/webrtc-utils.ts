export type WebRtcVideoCodecKind = 'H264' | 'VP8' | 'VP9' | 'AV1' | 'H265';
export type WebRtcAudioMode = 'opus_128k_stereo' | 'opus_64k_mono' | 'none';

const VIDEO_CODEC_MIMES: Record<WebRtcVideoCodecKind, string[]> = {
  H264: ['video/h264'],
  VP8: ['video/vp8'],
  VP9: ['video/vp9'],
  AV1: ['video/av1'],
  H265: ['video/h265', 'video/hevc'],
};

export function normalizeWebRtcVideoCodec(codec?: string | null): WebRtcVideoCodecKind | undefined {
  if (!codec) return undefined;
  const up = codec.trim().toUpperCase();
  if (up === 'AVC' || up === 'H264' || up === 'H.264') return 'H264';
  if (up === 'HEVC' || up === 'H265' || up === 'H.265') return 'H265';
  if (up === 'VP8') return 'VP8';
  if (up === 'VP9') return 'VP9';
  if (up === 'AV1') return 'AV1';
  return undefined;
}

export function getSupportedWebRtcVideoCodecs(
  direction: 'send' | 'recv' = 'send',
): WebRtcVideoCodecKind[] {
  try {
    const getCaps =
      direction === 'send' ? RTCRtpSender?.getCapabilities : RTCRtpReceiver?.getCapabilities;
    if (typeof getCaps === 'function') {
      const caps = getCaps.call(direction === 'send' ? RTCRtpSender : RTCRtpReceiver, 'video');
      if (caps?.codecs?.length) {
        const lowerMimes = new Set(caps.codecs.map((c) => c.mimeType.toLowerCase()));
        const out: WebRtcVideoCodecKind[] = [];
        for (const kind of ['H264', 'VP8', 'VP9', 'AV1', 'H265'] as const) {
          if (VIDEO_CODEC_MIMES[kind].some((m) => lowerMimes.has(m))) {
            out.push(kind);
          }
        }
        if (out.length > 0) return out;
      }
    }
  } catch {
    // ignore capability inspection errors
  }
  return ['H264', 'VP8', 'VP9', 'AV1'];
}

export function waitIceGatheringComplete(pc: RTCPeerConnection, timeoutMs = 2000): Promise<void> {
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

export function applyVideoCodecPreference(
  transceiver: RTCRtpTransceiver,
  preferred?: WebRtcVideoCodecKind | string | null,
  direction: 'send' | 'recv' = 'send',
) {
  try {
    const normalized = normalizeWebRtcVideoCodec(preferred) ?? 'H264';
    const targetMimes = VIDEO_CODEC_MIMES[normalized];
    const getCaps =
      direction === 'send' ? RTCRtpSender?.getCapabilities : RTCRtpReceiver?.getCapabilities;
    if (typeof getCaps === 'function' && typeof transceiver.setCodecPreferences === 'function') {
      const caps = getCaps.call(direction === 'send' ? RTCRtpSender : RTCRtpReceiver, 'video');
      if (caps?.codecs) {
        const matched = caps.codecs.filter((c) => targetMimes.includes(c.mimeType.toLowerCase()));
        const rest = caps.codecs.filter((c) => !targetMimes.includes(c.mimeType.toLowerCase()));
        if (matched.length > 0) {
          transceiver.setCodecPreferences([...matched, ...rest]);
        }
      }
    }
  } catch {
    // ignore browser-specific codec preference errors
  }
}

export function preferH264OnTransceiver(transceiver: RTCRtpTransceiver) {
  applyVideoCodecPreference(transceiver, 'H264', 'send');
}

export function tuneOpusOfferSdp(sdp: string, mode: WebRtcAudioMode): string {
  if (mode === 'none') return sdp;
  const lines = sdp.split(/\r?\n/);
  let opusPt: string | null = null;
  for (const line of lines) {
    const m = /^a=rtpmap:(\d+)\s+opus\/48000/i.exec(line);
    if (m) {
      opusPt = m[1];
      break;
    }
  }
  if (!opusPt) return sdp;

  const extraParams =
    mode === 'opus_64k_mono'
      ? 'stereo=0;sprop-stereo=0;maxaveragebitrate=64000;useinbandfec=1;usedtx=1'
      : 'stereo=1;sprop-stereo=1;maxaveragebitrate=128000;useinbandfec=1';

  const fmtpPrefix = `a=fmtp:${opusPt} `;
  let updated = false;
  const out = lines.map((line) => {
    if (line.startsWith(fmtpPrefix)) {
      updated = true;
      return `${line};${extraParams}`;
    }
    return line;
  });

  if (!updated) {
    const idx = out.findIndex((l) => l.startsWith(`a=rtpmap:${opusPt} `));
    if (idx >= 0) {
      out.splice(idx + 1, 0, `${fmtpPrefix}minptime=10;${extraParams}`);
    }
  }
  return out.join('\r\n');
}
