import { readEventPages } from './event-feed';
import type {
  CpuProfileReport,
  EventPage,
  NodeReport,
  OverviewReport,
  ServerProtocolsInfo,
  StreamSnapshot,
} from '@/types/observability';
import { resolveMoqEndpoint, streamPath } from './media/media-request';

export interface ServerTarget {
  id: string;
  name: string;
  httpBaseUrl: string;
  hostOverride?: string;
  rtmpPortOverride?: number;
  rtspPortOverride?: number;
}

export interface ResolvedEndpoints {
  host: string;
  httpBaseUrl: string;
  httpPort: number;
  rtmpPort: number;
  rtspPort: number;
  webrtcUdpPort: number;
  moqPort: number;
  moqWebTransportUrl: string;
  moqCertHashes: string[];
  rtmpEnabled: boolean;
  rtspEnabled: boolean;
  webrtcEnabled: boolean;
  moqEnabled: boolean;
}

export function resolveEndpoints(
  target: ServerTarget,
  info: ServerProtocolsInfo | null,
): ResolvedEndpoints {
  let parsedHost = '127.0.0.1';
  let parsedHttpPort = 8000;
  try {
    const u = new URL(target.httpBaseUrl);
    parsedHost = u.hostname || '127.0.0.1';
    parsedHttpPort = u.port ? Number(u.port) : u.protocol === 'https:' ? 443 : 80;
  } catch {
    // fallback defaults
  }

  const host = target.hostOverride?.trim() || parsedHost;
  const moq = resolveMoqEndpoint(parsedHost, info?.moq);

  return {
    host,
    httpBaseUrl: target.httpBaseUrl.replace(/\/+$/, ''),
    httpPort: info?.http.port || parsedHttpPort,
    rtmpPort: target.rtmpPortOverride || info?.rtmp.port || 1935,
    rtspPort: target.rtspPortOverride || info?.rtsp.port || 8554,
    webrtcUdpPort: info?.webrtc_udp.port || 8000,
    moqPort: moq?.port ?? 0,
    moqWebTransportUrl: moq?.url.href ?? 'MoQ 服务不可用',
    moqCertHashes: moq?.hashes ?? [],
    rtmpEnabled: info ? info.rtmp.enabled : true,
    rtspEnabled: info ? info.rtsp.enabled : true,
    webrtcEnabled: info ? info.webrtc_udp.enabled : true,
    moqEnabled: moq !== null,
  };
}

export class AccessError extends Error {
  readonly status: 401 | 403;
  constructor(status: 401 | 403) {
    super('HTTP ' + status);
    this.status = status;
  }
}

export class YamsApiClient {
  readonly baseUrl: string;
  private readonly token: string;

  constructor(baseUrl: string, token = '') {
    this.baseUrl = baseUrl.replace(/\/+$/, '');
    this.token = token;
  }

  private async request(url: string, signal?: AbortSignal): Promise<Response> {
    const headers = this.token ? { Authorization: 'Bearer ' + this.token } : undefined;
    const res = await fetch(url, { signal, headers, cache: 'no-store', redirect: 'error', referrerPolicy: 'no-referrer' });
    if (res.status === 401 || res.status === 403) throw new AccessError(res.status);
    if (!res.ok) throw new Error('HTTP ' + res.status);
    return res;
  }

  private async getJson<T>(url: string, signal?: AbortSignal): Promise<T> {
    return (await this.request(url, signal)).json() as Promise<T>;
  }

  fetchServerInfo(signal?: AbortSignal): Promise<ServerProtocolsInfo> {
    return this.getJson<ServerProtocolsInfo>(`${this.baseUrl}/rest/v1/server-info`, signal);
  }

  fetchOverview(signal?: AbortSignal): Promise<OverviewReport> {
    return this.getJson<OverviewReport>(`${this.baseUrl}/rest/v1/overview`, signal);
  }

  fetchStreams(includeClosed = false, signal?: AbortSignal): Promise<NodeReport<StreamSnapshot>[]> {
    const q = includeClosed ? '?include_closed=true' : '';
    return this.getJson<NodeReport<StreamSnapshot>[]>(`${this.baseUrl}/rest/v1/streams${q}`, signal);
  }

  fetchStream(
    app: string,
    stream: string,
    includeClosed = true,
    signal?: AbortSignal,
  ): Promise<NodeReport<StreamSnapshot>> {
    const q = includeClosed ? '?include_closed=true' : '';
    return this.getJson<NodeReport<StreamSnapshot>>(
      `${this.baseUrl}/rest/v1/streams/${streamPath(app, stream)}${q}`,
      signal,
    );
  }

  fetchSessions(includeClosed = true, kind?: string, signal?: AbortSignal): Promise<NodeReport[]> {
    const params = new URLSearchParams();
    params.set('include_closed', String(includeClosed));
    if (kind) params.set('kind', kind);
    return this.getJson<NodeReport[]>(`${this.baseUrl}/rest/v1/sessions?${params.toString()}`, signal);
  }

  fetchSession(sessionId: string, signal?: AbortSignal): Promise<NodeReport> {
    return this.getJson<NodeReport>(
      `${this.baseUrl}/rest/v1/sessions/${encodeURIComponent(sessionId)}?include_closed=true`,
      signal,
    );
  }

  async subscribeEvents(cursor: string | null, signal: AbortSignal, apply: (page: EventPage) => void) {
    const params = new URLSearchParams();
    if (cursor) params.set('cursor', cursor);
    const res = await this.request(this.baseUrl + '/rest/v1/events/stream?' + params, signal);
    if (!res.body) throw new Error('No event stream');
    await readEventPages(res.body, apply);
  }

  async fetchPrometheusText(signal?: AbortSignal): Promise<string> {
    const res = await this.request(this.baseUrl + "/metrics", signal);
    if (!res.ok) {
      throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    }
    return res.text();
  }

  captureCpuProfile(
    seconds = 5,
    hz = 99,
    signal?: AbortSignal,
  ): Promise<CpuProfileReport> {
    return this.getJson<CpuProfileReport>(
      `${this.baseUrl}/debug/pprof/profile?seconds=${seconds}&hz=${hz}&format=json`,
      signal,
    );
  }

  cpuProfileDownloadUrl(format: 'svg' | 'folded', seconds = 5, hz = 99): string {
    return `${this.baseUrl}/debug/pprof/profile?seconds=${seconds}&hz=${hz}&format=${format}`;
  }

}
