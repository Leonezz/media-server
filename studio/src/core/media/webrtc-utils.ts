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

class SignalingError extends Error {}

// A redirect could forward the SDP or repeat a mutation outside the configured origin.
export async function signalingRequest(url: URL, init: RequestInit): Promise<Response> {
  const timeout = AbortSignal.timeout(init.method === 'DELETE' ? 3000 : 12000);
  const response = await fetch(url, {
    ...init,
    redirect: 'error',
    credentials: 'omit',
    referrerPolicy: 'no-referrer',
    signal: init.signal ? AbortSignal.any([timeout, init.signal]) : timeout,
  }).catch(() => {
    throw new SignalingError('WebRTC 信令请求失败');
  });
  if (!response.ok) throw new SignalingError(`WebRTC 信令请求失败 (HTTP ${response.status})`);
  return response;
}

function scopedUrl(value: string, base: URL, origin: string): URL {
  const url = new URL(value, base);
  if (url.origin !== origin || url.protocol !== base.protocol || url.username || url.password ||
      url.hash) {
    throw new SignalingError('WebRTC 会话资源地址无效');
  }
  return url;
}

function layerLink(headers: Headers, base: URL, origin: string): URL | null {
  const links = headers.get('Link') ?? '';
  for (const [, value, params] of links.matchAll(/<([^>]+)>([^,]*)/g)) {
    const rel = params.match(/;\s*rel\s*=\s*"([^"]+)"/i)?.[1];
    if (rel?.split(/\s+/).includes('urn:ietf:params:whep:ext:core:layer')) {
      return scopedUrl(value, base, origin);
    }
  }
  return null;
}

// Register the validated Location before consuming the SDP. One owner covers
// setup failure, cancellation by the caller and normal teardown.
export async function openWebRtcResource(
  pc: RTCPeerConnection,
  endpoint: string,
  prepareOffer: () => Promise<string>,
  role: 'whep' | 'whip',
  signal?: AbortSignal,
) {
  const initial = new URL(endpoint);
  let resource: URL | undefined;
  let proof: string | null = null;
  // Keep the proof private to these two validated URLs. It is not a target
  // credential and must never be shared with the session inspector.
  const control = (url: URL, init: RequestInit) => {
    const headers = new Headers(init.headers);
    if (proof) headers.set('Authorization', 'Bearer ' + proof);
    return signalingRequest(url, { ...init, headers });
  };
  let closing: Promise<void> | undefined;
  const closeOnce = async () => {
    const url = resource;
    resource = undefined;
    // Closing DTLS first can retire the server's resource before DELETE
    // reaches it. Signaling has its own bounded timeout, including on abort.
    try {
      if (url) await control(url, { method: 'DELETE' }).catch(() => {});
    } finally {
      proof = null;
      pc.close();
    }
  };
  const close = () => (closing ??= closeOnce());

  try {
    signal?.throwIfAborted();
    const offer = await prepareOffer();
    signal?.throwIfAborted();
    const response = await signalingRequest(initial, {
      method: 'POST', signal,
      headers: { 'Content-Type': 'application/sdp' },
      body: offer,
    });
    const base = scopedUrl(response.url || endpoint, initial, initial.origin);
    const location = response.headers.get('Location');
    if (!location?.trim()) throw new SignalingError('WebRTC 响应缺少 Location');
    const candidate = scopedUrl(location, base, initial.origin);
    const sessionId = candidate.pathname.split('/').pop();
    if (!sessionId || candidate.pathname === base.pathname) {
      throw new SignalingError('WebRTC 会话 ID 无效');
    }
    resource = candidate;
    if (role === 'whep') {
      const value = response.headers.get('WHEP-Resource-Token');
      if (value !== null && !/^[A-Za-z0-9_-]{43}$/.test(value)) {
        throw new SignalingError('WHEP 会话凭证无效');
      }
      proof = value;
    }
    signal?.throwIfAborted();
    const layerUrl = layerLink(response.headers, base, initial.origin);
    const sdp = await response.text();
    signal?.throwIfAborted();
    await pc.setRemoteDescription({ type: 'answer', sdp });
    signal?.throwIfAborted();
    const transportCc = sdp.includes('transport-cc')
      || sdp.includes('draft-holmer-rmcat-transport-wide-cc-extensions-01');
    const requestLayer = async (init: RequestInit) => {
      if (!resource || !layerUrl) throw new SignalingError('WHEP 会话不可切层');
      return control(layerUrl, init);
    };
    return { sessionId, layerUrl: layerUrl && new URL(layerUrl.href), close, requestLayer, transportCc };
  } catch (error) {
    await close();
    // Browser SDP errors may quote an entire SDP line, including ICE credentials.
    if (error instanceof SignalingError) throw error;
    throw new SignalingError('WebRTC 会话协商失败');
  }
}
