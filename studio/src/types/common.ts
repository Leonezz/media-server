import type { CpuOverheadSnapshot } from './cpu';

export interface ProtocolEndpointInfo {
  enabled: boolean;
  port: number;
}

export interface MoqEndpointInfo {
  enabled: boolean;
  port: number;
  webtransport_path: string;
  cert_sha256_hashes: string[];
}

export interface ObservabilityCapabilities {
  prometheus: boolean;
  cpu_stats: boolean;
  cpu_profiling: boolean;
  otlp?: boolean;
}

export interface MonitoringEndpointsInfo {
  service_name: string;
  otlp_enable: boolean;
  otlp_endpoint: string;
  prometheus_url: string;
  grafana_url: string;
  grafana_embed_url: string;
  jaeger_url: string;
}

export interface ServerProtocolsInfo {
  version: string;
  http: ProtocolEndpointInfo;
  rtmp: ProtocolEndpointInfo;
  rtsp: ProtocolEndpointInfo;
  webrtc_udp: ProtocolEndpointInfo;
  moq?: MoqEndpointInfo;
  capabilities?: ObservabilityCapabilities;
  monitoring?: MonitoringEndpointsInfo;
}

export interface OverviewReport {
  uptime_ms: number;
  active_nodes_by_kind: Record<string, number>;
  closed_archived_nodes: number;
  total_events_emitted: number;
  recent_warn_events: number;
  recent_error_events: number;
  cpu?: CpuOverheadSnapshot | null;
}

export type EventLevel = 'info' | 'warn' | 'error';

export interface EventRecord {
  seq: number;
  timestamp_unix_ms: number;
  last_seen_unix_ms: number;
  level: EventLevel;
  domain: string;
  kind: string;
  node?: string;
  stream?: string;
  occurrences: number;
  fields: Record<string, unknown>;
}

export interface NodeMeta {
  id: number;
  kind: string;
  key: string;
  labels?: Record<string, string>;
  created_unix_ms: number;
}

export type NodeLifecycle =
  | { state: 'active' }
  | { state: 'closed'; closed_unix_ms: number; reason: string };

export interface NodeReport<TSnapshot = unknown> {
  meta: NodeMeta;
  uptime_ms: number;
  lifecycle: NodeLifecycle;
  snapshot: TSnapshot;
  recent_events: EventRecord[];
}

export interface StallStats {
  stall_count: number;
  total_stall_ms: number;
  max_stall_ms: number;
  current_freeze_ms: number;
  stall_ratio_60s: number;
}

export interface LatencyStats {
  count: number;
  last_ms: number;
  min_ms: number;
  avg_ms: number;
  p95_ms: number;
  max_ms: number;
}
