/// <reference types="vite/client" />
import type { ServerProtocolsInfo } from '../types/common.ts';

// Node tests import store.ts without Vite. Only the static Pages build opts in.
export const hosted = import.meta.env?.MODE === 'pages';

// Do not turn a shared link, saved target, LAN host or proxy into a network probe.
// Check the original authority as well: URL accepts aliases such as 127.1 and 0x7f000001.
export function localServerOrigin(value: string): string | null {
  const input = value.trim();
  if (!/^https?:\/\/(?:127\.0\.0\.1|localhost|\[::1\])(?::\d{1,5})?\/?$/i.test(input)) return null;
  try {
    const url = new URL(input);
    return url.port === '0' ? null : url.origin;
  } catch {
    return null;
  }
}

export function hasHttpListener(info: ServerProtocolsInfo) {
  return [info.http, info.https, info.http3].some(endpoint => endpoint?.enabled === true);
}

export function isLocalServerInfo(info: ServerProtocolsInfo | null): boolean {
  if (typeof info?.version !== 'string' || !info.version.trim() || !hasHttpListener(info)) return false;
  const media = info.http_media;
  if (media !== undefined && ![media?.playback, media?.publish].every(list =>
    Array.isArray(list) && list.every(name => typeof name === 'string'))) return false;
  const optional = [info.https, info.http3, info.rtmps, info.rtsps, info.srt, info.rist, info.gb28181];
  return [info.http, info.rtmp, info.rtsp, info.webrtc_udp, ...optional.filter(e => e !== undefined)].every(endpoint =>
    typeof endpoint?.enabled === 'boolean' && Number.isInteger(endpoint.port)
    && endpoint.port >= (endpoint.enabled ? 1 : 0) && endpoint.port <= 65535);
}
