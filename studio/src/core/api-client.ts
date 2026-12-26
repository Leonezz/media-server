import type { MoqEndpointInfo } from '@/types/common';
import { readEventPages } from './event-feed.ts';
import type {
  CpuProfileReport,
  EventPage,
  NodeReport,
  OverviewReport,
  ServerProtocolsInfo,
  StreamSnapshot,
} from '@/types/observability';
import { resolveMoqEndpoint, streamPath } from './media/media-request.ts';
import { HttpError, RequestError } from './request-error.ts';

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
  httpOrigin: string;
  listeners: { label: string; port: number }[];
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
  let parsedHost = '';
  let httpOrigin = '';
  let parsedHttpPort = 0;
  try {
    const u = new URL(target.httpBaseUrl);
    parsedHost = u.hostname;
    httpOrigin = u.origin;
    parsedHttpPort = u.port ? Number(u.port) : u.protocol === 'https:' ? 443 : 80;
  } catch {
    // Invalid targets have no discoverable ports.
  }

  const host = target.hostOverride?.trim() || parsedHost;
  const moq = resolveMoqEndpoint(host, info?.moq);
  const port = (endpoint?: { enabled: boolean; port: number }, override?: number) => {
    if (endpoint?.enabled === false) return 0;
    const value = override ?? (endpoint?.enabled ? endpoint.port : 0);
    return Number.isInteger(value) && value > 0 && value <= 65535 ? value : 0;
  };
  const rtmpPort = port(info?.rtmp, target.rtmpPortOverride);
  const rtspPort = port(info?.rtsp, target.rtspPortOverride);
  const webrtcUdpPort = port(info?.webrtc_udp);

  return {
    host,
    httpBaseUrl: target.httpBaseUrl.replace(/\/+$/, ''),
    // The management target may be a reverse proxy with a different port.
    httpPort: parsedHttpPort,
    httpOrigin,
    listeners: [
      { label: 'HTTP', port: port(info?.http) },
      { label: 'HTTPS', port: port(info?.https) },
      { label: 'HTTP/3', port: port(info?.http3) },
      { label: 'WebRTC UDP', port: webrtcUdpPort },
      { label: 'RTMP', port: rtmpPort },
      { label: 'RTMPS', port: port(info?.rtmps) },
      { label: 'RTSP', port: rtspPort },
      { label: 'RTSPS', port: port(info?.rtsps) },
      { label: 'MoQ', port: moq?.port ?? 0 },
      { label: 'SRT', port: port(info?.srt) },
      { label: 'RIST', port: port(info?.rist) },
      { label: 'GB28181 SIP', port: port(info?.gb28181) },
    ].filter(item => item.port > 0),
    rtmpPort,
    rtspPort,
    webrtcUdpPort,
    moqPort: moq?.port ?? 0,
    moqWebTransportUrl: moq?.url.href ?? 'MoQ 服务不可用',
    moqCertHashes: moq?.hashes ?? [],
    rtmpEnabled: rtmpPort !== 0,
    rtspEnabled: rtspPort !== 0,
    webrtcEnabled: webrtcUdpPort !== 0,
    moqEnabled: moq !== null,
  };
}

export class AccessError extends HttpError<401 | 403> {}

async function fetchChecked(url: string, init?: RequestInit): Promise<Response> {
  let response: Response;
  try {
    response = await fetch(url, init);
  } catch (cause) {
    init?.signal?.throwIfAborted();
    throw new RequestError('network', cause);
  }
  if (response.status === 401 || response.status === 403) throw new AccessError(response.status);
  if (!response.ok) throw new HttpError(response.status);
  return response;
}

async function readBody<T>(read: () => Promise<T>, signal?: AbortSignal): Promise<T> {
  try {
    return await read();
  } catch (cause) {
    signal?.throwIfAborted();
    throw new RequestError(cause instanceof SyntaxError ? 'invalidJson' : 'body', cause);
  }
}

// External monitoring queries never receive the management client's credentials.
export async function fetchPrometheusRange(url: string) {
  const response = await fetchChecked(url);
  const json = await readBody(() => response.json());
  if (json?.status === 'error') throw new RequestError('queryRejected');
  if (json?.status !== 'success' || !Array.isArray(json.data?.result)) throw new RequestError('invalidResponse');
  return json.data.result;
}

export async function fetchJaegerTraces(url: string) {
  const response = await fetchChecked(url);
  const json = await readBody(() => response.json());
  if (json?.data === null && !json.errors?.length) return [];
  if (!Array.isArray(json?.data)) throw new RequestError('invalidResponse');
  return json.data;
}

export class YamsApiClient {
  readonly baseUrl: string;
  private readonly token: string;

  constructor(baseUrl: string, token = '') {
    this.baseUrl = baseUrl.replace(/\/+$/, '');
    this.token = token;
  }

  private request(url: string, signal?: AbortSignal): Promise<Response> {
    const headers = this.token ? { Authorization: 'Bearer ' + this.token } : undefined;
    return fetchChecked(url, {
      signal, headers, credentials: 'omit', cache: 'no-store', redirect: 'error', referrerPolicy: 'no-referrer',
    });
  }

  private async getJson<T>(url: string, signal?: AbortSignal): Promise<T> {
    const response = await this.request(url, signal);
    return readBody<T>(() => response.json(), signal);
  }

  fetchMoqEndpoint(signal?: AbortSignal): Promise<MoqEndpointInfo> {
    return this.getJson<MoqEndpointInfo>(this.baseUrl + '/rest/v1/moq-endpoint', signal);
  }

  fetchServerInfo(signal?: AbortSignal): Promise<ServerProtocolsInfo> {
    return this.getJson<ServerProtocolsInfo>(`${this.baseUrl}/rest/v1/server-info`, signal);
  }

  async fetchOverview(signal?: AbortSignal): Promise<OverviewReport | null> {
    try {
      return await this.getJson<OverviewReport>(`${this.baseUrl}/rest/v1/overview`, signal);
    } catch (error) {
      // Scoped tokens may enumerate their own nodes without global metrics.
      if (error instanceof AccessError && error.status === 403) return null;
      throw error;
    }
  }

  // The REST registry caps pages at 200. Bound a poll and de-duplicate by
  // registration in case churn moved a record across the offset boundary.
  private async nodePages<T>(path: string, includeClosed: boolean, kind?: string, signal?: AbortSignal) {
    const query = new URLSearchParams({ include_closed: String(includeClosed), limit: '200' });
    if (kind) query.set('kind', kind);
    const reports = new Map<string, NodeReport<T>>();
    for (let offset = 0; offset < 1000; offset += 200) {
      signal?.throwIfAborted();
      query.set('offset', String(offset));
      const page = await this.getJson<NodeReport<T>[]>(this.baseUrl + path + '?' + query, signal);
      for (const node of page) reports.set(node.meta.instance_id, node);
      if (page.length < 200) break;
    }
    return [...reports.values()];
  }

  fetchStreams(includeClosed = false, signal?: AbortSignal): Promise<NodeReport<StreamSnapshot>[]> {
    return this.nodePages<StreamSnapshot>('/rest/v1/streams', includeClosed, undefined, signal);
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
    return this.nodePages<unknown>('/rest/v1/sessions', includeClosed, kind, signal);
  }

  fetchSession(sessionId: string, signal?: AbortSignal): Promise<NodeReport> {
    return this.getJson<NodeReport>(
      `${this.baseUrl}/rest/v1/sessions/${encodeURIComponent(sessionId)}?include_closed=true`,
      signal,
    );
  }

  // An instance ID is unique across both registries. A name lookup can return
  // a replacement publication and the regular poll is deliberately paginated.
  async fetchArchivedInstance(instanceId: string, signal: AbortSignal): Promise<NodeReport | null> {
    if (!instanceId) return null;
    const query = new URLSearchParams({ instance_id: instanceId, include_closed: 'true' });
    for (const registry of ['sessions', 'streams']) {
      signal.throwIfAborted();
      const rows = await this.getJson<NodeReport[]>(`${this.baseUrl}/rest/v1/${registry}?${query}`, signal);
      const report = rows.find(row => row.meta.instance_id === instanceId);
      if (report) return report.lifecycle.state === 'closed' && report.snapshot ? report : null;
    }
    return null;
  }

  async subscribeEvents(cursor: string | null, signal: AbortSignal, apply: (page: EventPage) => void) {
    const params = new URLSearchParams();
    if (cursor) params.set('cursor', cursor);
    const res = await this.request(this.baseUrl + '/rest/v1/events/stream?' + params, signal);
    const { body } = res;
    if (!body) throw new RequestError('eventStreamMissing');
    await readBody(() => readEventPages(body, apply), signal);
  }

  async fetchPrometheusText(signal?: AbortSignal): Promise<string> {
    const response = await this.request(this.baseUrl + '/metrics', signal);
    return readBody(() => response.text(), signal);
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

/** Bind management credentials to the exact active base path, never the WebTransport host. */
export function moqDiscovery(httpBaseUrl: string, target: ServerTarget, token: string) {
  const base = httpBaseUrl.replace(/\/+$/, '');
  if (base !== target.httpBaseUrl.replace(/\/+$/, '')) throw new RequestError('targetChanged');
  return {
    api: new YamsApiClient(base, token),
    host: target.hostOverride?.trim() || new URL(base).hostname,
  };
}
