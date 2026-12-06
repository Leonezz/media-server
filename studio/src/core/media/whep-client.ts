import { preferH264OnTransceiver, waitIceGatheringComplete } from './webrtc-utils';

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
