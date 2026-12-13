import type {
  CpuProfileReport,
  EventRecord,
  NodeReport,
  OverviewReport,
  ServerProtocolsInfo,
  StreamSnapshot,
} from '@/types/observability';
import { moqTransportUrl, streamPath } from './media/media-request';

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
  const moqPort = info?.moq?.port || 4443;
  const moqPath = info?.moq?.webtransport_path || '/moq';

  return {
    host,
    httpBaseUrl: target.httpBaseUrl.replace(/\/+$/, ''),
    httpPort: info?.http.port || parsedHttpPort,
    rtmpPort: target.rtmpPortOverride || info?.rtmp.port || 1935,
    rtspPort: target.rtspPortOverride || info?.rtsp.port || 8554,
    webrtcUdpPort: info?.webrtc_udp.port || 8000,
    moqPort,
    moqWebTransportUrl: moqTransportUrl(parsedHost, moqPort, moqPath)?.href ?? '服务端 MoQ 地址无效',
    moqCertHashes: info?.moq?.cert_sha256_hashes ?? [],
    rtmpEnabled: info ? info.rtmp.enabled : true,
    rtspEnabled: info ? info.rtsp.enabled : true,
    webrtcEnabled: info ? info.webrtc_udp.enabled : true,
    moqEnabled: info?.moq ? info.moq.enabled : true,
  };
}

async function getJson<T>(url: string, signal?: AbortSignal): Promise<T> {
  const res = await fetch(url, { signal, redirect: 'error', referrerPolicy: 'no-referrer' });
  if (!res.ok) {
    throw new Error(`HTTP ${res.status}`);
  }
  return (await res.json()) as T;
}

export class YamsApiClient {
  readonly baseUrl: string;

  constructor(baseUrl: string) {
    this.baseUrl = baseUrl.replace(/\/+$/, '');
  }

  fetchServerInfo(signal?: AbortSignal): Promise<ServerProtocolsInfo> {
    return getJson<ServerProtocolsInfo>(`${this.baseUrl}/rest/v1/server-info`, signal);
  }

  fetchOverview(signal?: AbortSignal): Promise<OverviewReport> {
    return getJson<OverviewReport>(`${this.baseUrl}/rest/v1/overview`, signal);
  }

  fetchStreams(includeClosed = false, signal?: AbortSignal): Promise<NodeReport<StreamSnapshot>[]> {
    const q = includeClosed ? '?include_closed=true' : '';
    return getJson<NodeReport<StreamSnapshot>[]>(`${this.baseUrl}/rest/v1/streams${q}`, signal);
  }

  fetchStream(
    app: string,
    stream: string,
    includeClosed = true,
    signal?: AbortSignal,
  ): Promise<NodeReport<StreamSnapshot>> {
    const q = includeClosed ? '?include_closed=true' : '';
    return getJson<NodeReport<StreamSnapshot>>(
      `${this.baseUrl}/rest/v1/streams/${streamPath(app, stream)}${q}`,
      signal,
    );
  }

  fetchSessions(includeClosed = true, kind?: string, signal?: AbortSignal): Promise<NodeReport[]> {
    const params = new URLSearchParams();
    params.set('include_closed', String(includeClosed));
    if (kind) params.set('kind', kind);
    return getJson<NodeReport[]>(`${this.baseUrl}/rest/v1/sessions?${params.toString()}`, signal);
  }

  fetchSession(sessionId: string, signal?: AbortSignal): Promise<NodeReport> {
    return getJson<NodeReport>(
      `${this.baseUrl}/rest/v1/sessions/${encodeURIComponent(sessionId)}?include_closed=true`,
      signal,
    );
  }

  fetchEvents(limit = 200, signal?: AbortSignal): Promise<EventRecord[]> {
    return getJson<EventRecord[]>(`${this.baseUrl}/rest/v1/events?limit=${limit}`, signal);
  }

  async fetchPrometheusText(signal?: AbortSignal): Promise<string> {
    const res = await fetch(`${this.baseUrl}/metrics`, { signal });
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
    return getJson<CpuProfileReport>(
      `${this.baseUrl}/debug/pprof/profile?seconds=${seconds}&hz=${hz}&format=json`,
      signal,
    );
  }

  cpuProfileDownloadUrl(format: 'svg' | 'folded', seconds = 5, hz = 99): string {
    return `${this.baseUrl}/debug/pprof/profile?seconds=${seconds}&hz=${hz}&format=${format}`;
  }

  eventsSseUrl(sinceSeq?: number): string {
    const params = new URLSearchParams();
    if (sinceSeq !== undefined && sinceSeq > 0) {
      params.set('since_seq', String(sinceSeq));
    }
    const qs = params.toString();
    return `${this.baseUrl}/rest/v1/events/stream${qs ? `?${qs}` : ''}`;
  }
}
