import { monitoringBaseUrl } from '../../core/url-safety.ts';

export type PrometheusDeployment = 'compose' | 'native';

export function prometheusScrapeConfig(
  httpBaseUrl: string,
  deployment: PrometheusDeployment,
): string | null {
  const base = monitoringBaseUrl(httpBaseUrl);
  if (!base) return null;
  const endpoint = new URL(base + '/metrics');
  // The bundled Compose service maps this name to the host gateway.
  const loopback = /^(?:localhost\.?|127(?:\.\d+){3}|\[::1\])$/.test(endpoint.hostname);
  if (deployment === 'compose' && loopback) endpoint.hostname = 'host.docker.internal';
  return `global:
  scrape_interval: 5s
  evaluation_interval: 5s

scrape_configs:
  - job_name: "yam_server"
    scheme: ${endpoint.protocol.slice(0, -1)}
    metrics_path: ${JSON.stringify(endpoint.pathname)}
    static_configs:
      - targets: [${JSON.stringify(endpoint.host)}]
        labels:
          service: "yam_server"
          env: "local"`;
}

export interface ParsedSample {
  labels: string;
  value: number;
}

export interface ParsedMetricFamily {
  name: string;
  type: string;
  help: string;
  samples: ParsedSample[];
  buckets: { le: string; leNum: number; count: number }[];
  sum?: number;
  count?: number;
}

export interface JaegerSpanView {
  spanID: string;
  operationName: string;
  startTimeUs: number;
  durationUs: number;
  serviceName: string;
  hasError: boolean;
}

export interface JaegerTraceView {
  traceID: string;
  rootOp: string;
  totalDurationMs: number;
  startTimeMs: number;
  spans: JaegerSpanView[];
}

export function parsePrometheusText(raw: string): ParsedMetricFamily[] {
  const map = new Map<string, ParsedMetricFamily>();
  const ensure = (name: string): ParsedMetricFamily => {
    let f = map.get(name);
    if (!f) {
      f = { name, type: 'untyped', help: '', samples: [], buckets: [] };
      map.set(name, f);
    }
    return f;
  };

  for (const rawLine of raw.split('\n')) {
    const line = rawLine.trim();
    if (!line) continue;
    if (line.startsWith('# HELP ')) {
      const rest = line.slice(7);
      const sp = rest.indexOf(' ');
      if (sp > 0) {
        ensure(rest.slice(0, sp)).help = rest.slice(sp + 1);
      }
      continue;
    }
    if (line.startsWith('# TYPE ')) {
      const parts = line.slice(7).split(/\s+/);
      if (parts.length >= 2) {
        ensure(parts[0]).type = parts[1];
      }
      continue;
    }
    if (line.startsWith('#')) continue;

    const match = line.match(
      /^([a-zA-Z_:][a-zA-Z0-9_:]*)(\{[^}]*\})?\s+([-+0-9.eE]+|NaN|\+Inf|-Inf)/,
    );
    if (!match) continue;
    const [, fullName, rawLabels, rawVal] = match;
    const val = Number(rawVal);
    if (!Number.isFinite(val)) continue;

    if (fullName.endsWith('_bucket')) {
      const base = fullName.slice(0, -7);
      const fam = ensure(base);
      fam.type = 'histogram';
      const leMatch = rawLabels?.match(/le="([^"]+)"/);
      const leStr = leMatch ? leMatch[1] : '+Inf';
      const leNum = leStr === '+Inf' ? Infinity : Number(leStr);
      fam.buckets.push({ le: leStr, leNum, count: val });
    } else if (fullName.endsWith('_sum')) {
      const base = fullName.slice(0, -4);
      ensure(base).sum = val;
    } else if (fullName.endsWith('_count')) {
      const base = fullName.slice(0, -6);
      ensure(base).count = val;
    } else {
      const fam = ensure(fullName);
      fam.samples.push({
        labels: rawLabels ? rawLabels.slice(1, -1) : 'default',
        value: val,
      });
    }
  }

  return Array.from(map.values()).sort((a, b) => a.name.localeCompare(b.name));
}

export const PROMQL_PRESETS = [
  { label: '进程 CPU 开销 (%)', expr: 'yams_process_cpu_usage_percent' },
  { label: '用户态 vs 内核态 CPU (%)', expr: '{__name__=~"yams_process_cpu_(user|system)_percent"}' },
  { label: '常驻物理内存 RSS (MiB)', expr: 'yams_process_resident_memory_bytes / 1048576' },
  { label: '活跃协议会话数', expr: 'yams_sessions_active{role!="package"}' },
  { label: '共享打包器', expr: 'yams_sessions_active{protocol="cmaf_packager",role="package"}' },
  { label: 'HTTP 媒体正文 (kbps)', expr: 'rate(yams_http_body_bytes_total[1m]) * 8 / 1000' },
  { label: 'HTTP 首块耗时 P95 (ms)', expr: 'yams_http_body_first_byte_ms{quantile="0.95"}' },
  { label: 'HTTP 响应前取消', expr: 'rate(yams_http_requests_cancelled_before_headers_total[1m])' },
  { label: 'HTTP 正文结束原因', expr: 'rate(yams_http_bodies_total[1m])' },
  { label: 'HLS 响应状态', expr: 'rate(yams_hls_requests_total[1m])' },
  { label: 'DASH 响应状态', expr: 'rate(yams_dash_requests_total[1m])' },
  { label: 'CMAF 封装产量 (kbps)', expr: 'rate(yams_cmaf_produced_bytes_total[1m]) * 8 / 1000' },
  { label: 'CMAF 分片生成速率', expr: 'rate(yams_cmaf_segments_total[1m])' },
  { label: 'HLS-TS 封装产量 (kbps)', expr: 'rate(yams_hls_ts_produced_bytes_total[1m]) * 8 / 1000' },
  { label: 'HLS-TS 分片生成速率', expr: 'rate(yams_hls_ts_segments_total[1m])' },
  { label: 'DASH ISO BMFF 封装产量 (kbps)', expr: 'rate(yams_dash_isoff_produced_bytes_total[1m]) * 8 / 1000' },
  { label: 'DASH ISO BMFF 分片生成速率', expr: 'rate(yams_dash_isoff_segments_total[1m])' },
  { label: 'DASH ISO BMFF 媒体片段生成速率', expr: 'rate(yams_dash_isoff_fragments_total[1m])' },
  { label: 'CMAF 部分分片生成速率', expr: 'rate(yams_cmaf_parts_total[1m])' },
  { label: '活跃媒体流数', expr: 'yams_streams_active' },
  { label: 'RTCP 反馈包速率 (TWCC/PLI/NACK)', expr: 'rate(yams_webrtc_rtcp_feedback_total[1m])' },
  { label: 'WebRTC RTX 重传与探测包速率', expr: 'rate(yams_webrtc_rtx_packets_total[1m])' },
  { label: 'Simulcast 无缝切层累计次数', expr: 'yams_webrtc_simulcast_layer_switches_total' },
  {
    label: 'DTLS 握手 P95 耗时',
    expr: 'histogram_quantile(0.95, rate(yams_webrtc_dtls_handshake_ms_bucket[5m]))',
  },
  {
    label: 'ICE 连通绑定 P95 耗时 (ms)',
    expr: 'histogram_quantile(0.95, rate(yams_ice_bind_duration_ms_bucket[5m]))',
  },
  {
    label: 'ICE STUN 探测 RTT P95 (ms)',
    expr: 'histogram_quantile(0.95, rate(yams_ice_stun_rtt_ms_bucket[5m]))',
  },
  {
    label: 'ICE 重启与保活超时计数',
    expr: '{__name__=~"yams_ice_(restarts|consent_expirations|role_conflicts)_total"}',
  },
  {
    label: 'TURN 客户端活跃中继分配数',
    expr: 'yams_turn_client_allocations_active',
  },
  {
    label: 'STUN Binding 请求吞吐速率',
    expr: 'rate(yams_stun_requests_total[1m])',
  },
];

export const PALETTE = ['#10b981', '#38bdf8', '#f59e0b', '#c084fc', '#fb7185', '#22d3ee'];
