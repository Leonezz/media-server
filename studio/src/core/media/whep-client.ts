import {
  applyVideoCodecPreference,
  getSupportedWebRtcVideoCodecs,
  normalizeWebRtcVideoCodec,
  waitIceGatheringComplete,
} from './webrtc-utils';

export interface WhepLayerSelectionInfo {
  active_layer?: string;
  target_layer?: string;
  available_layers: string[];
  switch_count: number;
}

export interface WhepPlayerHandle {
  pc: RTCPeerConnection;
  stream: MediaStream;
  sessionId: string | null;
  hasSimulcast: boolean;
  selectLayer: (encodingId: string | null) => Promise<WhepLayerSelectionInfo | null>;
  stop: () => Promise<void>;
}

export async function selectWhepSessionLayer(
  httpBaseUrl: string,
  sessionId: string,
  encodingId: string | null,
): Promise<WhepLayerSelectionInfo> {
  const url = `${httpBaseUrl.replace(/\/+$/, '')}/webrtc/v1/resource/${encodeURIComponent(sessionId)}/layer`;
  const res =
    encodingId === null
      ? await fetch(url, { method: 'DELETE' })
      : await fetch(url, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ encodingId }),
        });
  if (!res.ok) {
    throw new Error(`Layer select ${res.status}: ${await res.text()}`);
  }
  return (await res.json()) as WhepLayerSelectionInfo;
}

export async function startWhepPlay(opts: {
  httpBaseUrl: string;
  app: string;
  stream: string;
  layer?: string;
  preferredVideoCodec?: string;
  videoOnly?: boolean;
  audioOnly?: boolean;
  onStateChange?: (state: string) => void;
}): Promise<WhepPlayerHandle> {
  const {
    httpBaseUrl,
    app,
    stream,
    layer,
    preferredVideoCodec,
    videoOnly,
    audioOnly,
    onStateChange,
  } = opts;
  const normPref = normalizeWebRtcVideoCodec(preferredVideoCodec);
  if (normPref === 'H265' && !getSupportedWebRtcVideoCodecs('recv').includes('H265')) {
    throw new Error('当前浏览器 WebRTC 不支持 H.265/HEVC 解码，请使用 MoQ 或 HTTP-FLV 播放');
  }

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
    applyVideoCodecPreference(vTrans, normPref ?? 'H264', 'recv');
  }
  if (!videoOnly) {
    pc.addTransceiver('audio', { direction: 'recvonly' });
  }

  const offer = await pc.createOffer();
  await pc.setLocalDescription(offer);
  await waitIceGatheringComplete(pc, 1800);

  const query = layer ? `?layer=${encodeURIComponent(layer)}` : '';
  const endpoint = `${httpBaseUrl.replace(/\/+$/, '')}/webrtc/v1/whep/${encodeURIComponent(app)}/${encodeURIComponent(stream)}${query}`;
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
  const linkHdr = res.headers.get('Link') ?? '';
  const hasSimulcast = linkHdr.includes('urn:ietf:params:whep:ext:core:layer');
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
    hasSimulcast,
    selectLayer: async (encodingId: string | null) => {
      if (!sessionId) return null;
      return selectWhepSessionLayer(httpBaseUrl, sessionId, encodingId);
    },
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
