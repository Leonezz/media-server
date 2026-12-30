import { hasHttpListener } from '../hosted.ts';
import { MediaFailure } from './media-error.ts';
import type { MoqEndpointInfo, ServerProtocolsInfo } from '../../types/common';

export type TrackSelection = 'auto' | 'audio' | 'video';
export type FlvMode = 'enhanced' | 'standard' | 'enhanced-modex';
/** Resource URLs select a packaging profile. Delivery counters remain grouped by protocol. */
export const SEGMENT_PLAYBACK = {
  hls: { label: 'HLS', hint: 'M3U8 · LL-HLS', format: 'cmaf', delivery: 'hls', replay: false, layer: true, path: (p: string) => `hls/v1/${p}/master.m3u8` },
  'hls-ts': { label: 'HLS-TS', hint: 'M3U8 · MPEG-TS', format: 'mpegts', delivery: 'hls', replay: false, layer: true, path: (p: string) => `hls/v1/${p}/index-ts.m3u8` },
  dash: { label: 'DASH', hint: 'MPD · CMAF', format: 'cmaf', delivery: 'dash', replay: false, layer: true, path: (p: string) => `dash/v1/${p}/manifest.mpd` },
  'dash-isoff': { label: 'DASH ISO BMFF', hint: 'MPD · 完整分片', format: 'dash-isoff', delivery: 'dash', replay: false, layer: true, path: (p: string) => `dash/v1/${p}/manifest-isoff.mpd` },
} as const;

/** The same catalogue drives launch controls, URL generation, preview and comparison. */
export const HTTP_PLAYBACK = {
  httpflv: { label: 'HTTP-FLV', hint: 'FLV · MSE', replay: true, layer: true, path: (p: string) => `live_stream/v1/${p}.flv` },
  httpfmp4: { label: 'HTTP-fMP4', hint: '连续分片 · MSE', replay: true, layer: true, path: (p: string) => `fmp4/v1/${p}.mp4` },
  ...SEGMENT_PLAYBACK,
} as const;
export const PLAYBACK = {
  whep: { label: 'WHEP', hint: 'WebRTC · UDP', replay: true, layer: true, path: (p: string) => `webrtc/v1/whep/${p}` },
  moq: { label: 'MoQ', hint: 'WebTransport', replay: false, layer: false },
  ...HTTP_PLAYBACK,
} as const;
export type PlayProto = keyof typeof PLAYBACK;
export const PLAY_PROTOCOLS = Object.keys(PLAYBACK) as PlayProto[];

export function availablePlayback(proto: PlayProto, info: ServerProtocolsInfo | null) {
  if (!info) return true; // An unavailable management endpoint does not preclude media access.
  if (proto === 'moq') return info.moq?.enabled === true;
  return info.http_media?.playback.includes(proto)
    ?? (hasHttpListener(info) && (proto !== 'whep' || info.webrtc_udp?.enabled === true));
}

export function availablePublish(proto: 'cmaf' | 'whip', info: ServerProtocolsInfo | null) {
  if (!info) return true;
  return info.http_media?.publish.includes(proto)
    ?? (hasHttpListener(info) && (proto !== 'whip' || info.webrtc_udp?.enabled === true));
}
export const MAX_REPLAY_GOPS = 100;

export function compareRequest(params: URLSearchParams) {
  const protocol = PLAY_PROTOCOLS.find((key) => key === params.get('protocol'));
  if (!protocol) return null;
  const tracks = params.get('tracks');
  const options: PlaybackOptions = { tracks: tracks === 'audio' || tracks === 'video' ? tracks : 'auto' };
  const layer = params.get('layer');
  if (PLAYBACK[protocol].layer && tracks !== 'audio' && layer && validLayer(layer)) options.layer = layer;
  const replay = params.get('replayGops');
  if (PLAYBACK[protocol].replay && replay && /^\d+$/.test(replay) && Number(replay) <= MAX_REPLAY_GOPS) {
    options.replayGops = Number(replay);
  }
  const flv = params.get('flv');
  if (protocol === 'httpflv' && (flv === 'standard' || flv === 'enhanced' || flv === 'enhanced-modex')) options.flv = flv;
  return { protocol, options };
}

export interface StreamTarget {
  httpBaseUrl: string;
  app: string;
  stream: string;
}

export interface PlaybackOptions {
  tracks?: TrackSelection;
  replayGops?: number;
  layer?: string;
  flv?: FlvMode;
}

export interface PlayRequest extends StreamTarget {
  protocol: PlayProto;
  options: PlaybackOptions;
}

export function validHttpBase(value: string): boolean {
  try {
    const url = new URL(value);
    return ['http:', 'https:'].includes(url.protocol)
      && !url.username && !url.password && !/[?#]/.test(value);
  } catch {
    return false;
  }
}

export function validSegment(value: string): boolean {
  return value.length > 0 && value !== '.' && value !== '..' && !/[\\/?#\p{Cc}]/u.test(value);
}

export function streamPath(app: string, stream: string): string {
  if (!validSegment(app) || !validSegment(stream)) throw new MediaFailure('invalidStream');
  return `${encodeURIComponent(app)}/${encodeURIComponent(stream)}`;
}

export function streamHref(app: string, stream: string) {
  return `/streams/${streamPath(app, stream)}`;
}

export function parseStreamKey(key: string) {
  const parts = key.split('/');
  if (parts.length !== 2 || !parts.every(validSegment)) return null;
  return { app: parts[0], stream: parts[1] };
}

// Decode path segments exactly once, including literal "%2F" in a stream name.
export function currentStreamRoute(pathname: string) {
  const parts = /^\/streams\/([^/]+)\/([^/]+)\/?$/.exec(pathname);
  if (!parts) return null;
  try {
    return parseStreamKey(decodeURIComponent(parts[1]) + '/' + decodeURIComponent(parts[2]));
  } catch { return null; }
}

export function moqNamespace({ app, stream }: StreamTarget): string[] {
  if (!validSegment(app) || !validSegment(stream)) throw new MediaFailure('invalidStream');
  // MOQT tuples carry the original UTF-8 values, not URL-encoded path segments.
  return ['yams', app, stream];
}

/** Use one discovery response for the address and every pin. */
export function resolveMoqEndpoint(host: string, endpoint?: MoqEndpointInfo) {
  if (endpoint?.enabled !== true || typeof endpoint.webtransport_path !== 'string') return null;
  const url = moqTransportUrl(host, endpoint.port, endpoint.webtransport_path);
  const pins = endpoint.cert_sha256_hashes;
  if (!url || !Array.isArray(pins) ||
      pins.some((pin) => typeof pin !== 'string' || !/^[0-9a-f]{64}$/i.test(pin))) return null;
  return { url, port: endpoint.port, hashes: [...pins] };
}

export function moqTransportUrl(host: string, port: number, path: string): URL | null {
  if (!Number.isInteger(port) || port < 1 || port > 65535 ||
      !path.startsWith('/') || path.startsWith('//') || /[\\?#\p{Cc}]/u.test(path)) return null;
  try {
    const url = new URL(`https://${host}:${port}${path}`);
    return !url.username && !url.password && url.hostname === host ? url : null;
  } catch {
    return null;
  }
}

export function validLayer(value: string): boolean {
  return value.length > 0 && value !== '.' && value !== '..' &&
    !/[\s\p{Cc}]/u.test(value) && new TextEncoder().encode(value).byteLength <= 256;
}

export function playbackQuery(options: PlaybackOptions = {}, replay = true): URLSearchParams {
  const { tracks = 'auto', replayGops = 1, layer } = options;
  const query = new URLSearchParams({ tracks });
  if (replay) {
    if (!Number.isInteger(replayGops) || replayGops < 0 || replayGops > MAX_REPLAY_GOPS) {
      throw MediaFailure.replayLimit(MAX_REPLAY_GOPS);
    }
    query.set('replayGops', String(replayGops));
  }
  if (layer !== undefined) {
    if (!validLayer(layer) || tracks === 'audio') throw new MediaFailure('invalidLayer');
    query.set('layer', layer);
  }
  return query;
}

/** YAMS manifests address only this stream's own playlists and fragments. */
export function checkAssetUrl(manifest: string, child: string) {
  const asset = new URL(child, manifest);
  const base = new URL('.', manifest);
  const parts = asset.pathname.slice(base.pathname.length).split('/');
  // An encoded slash is legal inside a layer ID. It must stay in that
  // component when resolving the child against the requested stream.
  const encodedSeparator = parts.some((part, i) =>
    /%2f|%5c/i.test(part) && !(i === 1 && parts[0] === 'layers' && validLayer(decodeURIComponent(part))));
  if (asset.origin !== base.origin || asset.username || asset.password ||
      !asset.pathname.startsWith(base.pathname) || asset.hash ||
      encodedSeparator ||
      [...asset.searchParams.keys()].some(key => !['tracks', 'layer', '_HLS_msn', '_HLS_part'].includes(key))) {
    throw new MediaFailure('assetScope');
  }
  return asset.href;
}

export function assetRequest(manifest: string, child: string, init: RequestInit): Request {
  return new Request(checkAssetUrl(manifest, child), {
    ...init, credentials: 'omit', redirect: 'error', referrerPolicy: 'no-referrer',
  });
}

export function mediaUrl(
  protocol: 'whip' | 'cmaf' | Exclude<PlayProto, 'moq'>,
  { httpBaseUrl, app, stream }: StreamTarget,
  options: PlaybackOptions = {},
): string {
  if (!validHttpBase(httpBaseUrl)) throw new MediaFailure('invalidHttpBase');
  const base = httpBaseUrl.replace(/\/+$/, '');
  const path = streamPath(app, stream);
  if (protocol === 'whip') return `${base}/webrtc/v1/whip/${path}`;

  if (protocol === 'cmaf') return `${base}/cmaf/v1/${path}`;

  const descriptor = PLAYBACK[protocol];
  const query = playbackQuery(options, descriptor.replay);
  if (protocol === 'httpflv') query.set('flv', options.flv ?? 'enhanced');
  return `${base}/${descriptor.path(path)}?${query}`;
}
