import type { MoqEndpointInfo } from '../../types/common';

export type TrackSelection = 'auto' | 'audio' | 'video';
export type FlvMode = 'enhanced' | 'standard' | 'enhanced-modex';
export type PlayProto = 'whep' | 'moq' | 'httpflv';
export const MAX_REPLAY_GOPS = 100;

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
  if (!validSegment(app) || !validSegment(stream)) throw new Error('应用名或流名无效');
  return `${encodeURIComponent(app)}/${encodeURIComponent(stream)}`;
}

export function moqNamespace({ app, stream }: StreamTarget): string[] {
  if (!validSegment(app) || !validSegment(stream)) throw new Error('应用名或流名无效');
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
  return value.length > 0 && !/[\s\p{Cc}]/u.test(value);
}

export function playbackQuery(options: PlaybackOptions = {}): URLSearchParams {
  const { tracks = 'auto', replayGops = 1, layer } = options;
  if (!Number.isInteger(replayGops) || replayGops < 0 || replayGops > MAX_REPLAY_GOPS) {
    throw new Error(`GOP 回放数量必须为 0 到 ${MAX_REPLAY_GOPS} 的整数`);
  }
  const query = new URLSearchParams({ tracks, replayGops: String(replayGops) });
  if (layer !== undefined) {
    if (!validLayer(layer) || tracks === 'audio') throw new Error('视频层 RID 无效');
    query.set('layer', layer);
  }
  return query;
}

export function mediaUrl(
  protocol: 'whip' | 'whep' | 'httpflv',
  { httpBaseUrl, app, stream }: StreamTarget,
  options: PlaybackOptions = {},
): string {
  if (!validHttpBase(httpBaseUrl)) throw new Error('HTTP 服务地址无效');
  const base = httpBaseUrl.replace(/\/+$/, '');
  const path = streamPath(app, stream);
  if (protocol === 'whip') return `${base}/webrtc/v1/whip/${path}`;

  const query = playbackQuery(options);
  if (protocol === 'whep') return `${base}/webrtc/v1/whep/${path}?${query}`;
  query.set('flv', options.flv ?? 'enhanced');
  return `${base}/live_stream/v1/${path}.flv?${query}`;
}
