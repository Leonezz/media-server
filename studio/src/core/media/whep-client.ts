import { MediaFailure } from './media-error.ts';
import {
  mediaUrl,
  validHttpBase,
  validLayer,
  validSegment,
  type PlaybackOptions,
  type StreamTarget,
} from './media-request.ts';
import {
  applyVideoCodecPreference,
  getSupportedWebRtcVideoCodecs,
  normalizeWebRtcVideoCodec,
  openWebRtcResource,
  signalingRequest,
  waitIceGatheringComplete,
} from './webrtc-utils.ts';

export interface WhepLayerSelectionInfo {
  active_layer?: string;
  target_layer?: string;
  available_layers: string[];
  switch_count: number;
}

export interface WhepPlayerHandle {
  pc: RTCPeerConnection;
  stream: MediaStream;
  sessionId: string;
  hasSimulcast: boolean;
  selectLayer: (layer: string | null) => Promise<WhepLayerSelectionInfo | null>;
  stop: () => Promise<void>;
}

async function selectLayer(
  send: (init: RequestInit) => Promise<Response>,
  layer: string | null,
): Promise<WhepLayerSelectionInfo> {
  if (layer !== null && !validLayer(layer)) throw new MediaFailure('invalidLayer');
  const res = await send(layer === null
    ? { method: 'DELETE' }
    : {
        method: 'PATCH',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ layer }),
      });
  return res.json().catch((cause) => { throw new MediaFailure('layerResponse', { cause }); });
}

// The inspector controls an existing YAMS session by its trusted server and ID.
// A locally opened player uses the validated Link from its own POST response.
export function selectWhepSessionLayer(
  httpBaseUrl: string,
  sessionId: string,
  layer: string | null,
): Promise<WhepLayerSelectionInfo> {
  if (!validHttpBase(httpBaseUrl) || !validSegment(sessionId)) throw new MediaFailure('sessionAddress');
  const base = httpBaseUrl.replace(/\/+$/, '');
  const url = new URL(`${base}/webrtc/v1/resource/${encodeURIComponent(sessionId)}/layer`);
  return selectLayer((init) => signalingRequest(url, init), layer);
}

export async function startWhepPlay(opts: StreamTarget & PlaybackOptions & {
  preferredVideoCodec?: string;
  signal?: AbortSignal;
  onStateChange?: (state: string) => void;
}): Promise<WhepPlayerHandle> {
  const { tracks, preferredVideoCodec, onStateChange } = opts;
  const endpoint = mediaUrl('whep', opts, opts);
  const normPref = normalizeWebRtcVideoCodec(preferredVideoCodec);
  if (tracks !== 'audio' && normPref === 'H265' && !getSupportedWebRtcVideoCodecs('recv').includes('H265')) {
    throw new MediaFailure('hevcUnsupported');
  }

  const pc = new RTCPeerConnection();
  const remoteStream = new MediaStream();
  pc.addEventListener('track', (ev) => remoteStream.addTrack(ev.track));
  pc.addEventListener('connectionstatechange', () => onStateChange?.(pc.connectionState));

  const resource = await openWebRtcResource(pc, endpoint, async () => {
    if (tracks !== 'audio') {
      const video = pc.addTransceiver('video', { direction: 'recvonly' });
      applyVideoCodecPreference(video, normPref ?? 'H264', 'recv');
    }
    if (tracks !== 'video') pc.addTransceiver('audio', { direction: 'recvonly' });
    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    await waitIceGatheringComplete(pc, 1800);
    return pc.localDescription?.sdp ?? offer.sdp ?? '';
  }, 'whep', opts.signal);
  const layerUrl = tracks === 'audio' ? null : resource.layerUrl;
  return {
    pc,
    stream: remoteStream,
    sessionId: resource.sessionId,
    hasSimulcast: layerUrl !== null,
    selectLayer: async (layer) => layerUrl ? selectLayer(resource.requestLayer, layer) : null,
    stop: resource.close,
  };
}
