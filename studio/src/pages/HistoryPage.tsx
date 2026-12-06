import { useEffect, useMemo, useState } from 'react';
import { useSearchParams } from 'react-router-dom';
import { Check, Copy, Download, ExternalLink, Play, RefreshCw, Search } from 'lucide-react';
import { Button, Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/primitives';
import { useBrowserPublishStore } from '@/components/drawer/StreamDrawer';
import { CpuProfilerPanel } from '@/components/shared/CpuProfilerPanel';
import { InteractiveSeriesChart, type InlineSeriesDef } from '@/components/shared/TelemetryWidgets';
import { NodeInspector } from '@/components/stream/NodeInspector';
import { resolveEndpoints } from '@/core/api-client';
import { useActiveApiClient } from '@/core/telemetry-poller';
import { useStudioStore } from '@/core/store';
import { cn, formatDurationMs, formatTimeClock, protocolBadgeStyle } from '@/lib/utils';

interface ParsedSample {
  labels: string;
  value: number;
}

interface ParsedMetricFamily {
  name: string;
  type: string;
  help: string;
  samples: ParsedSample[];
  buckets: { le: string; leNum: number; count: number }[];
  sum?: number;
  count?: number;
}

interface JaegerSpanView {
  spanID: string;
  operationName: string;
  startTimeUs: number;
  durationUs: number;
  serviceName: string;
  hasError: boolean;
}

interface JaegerTraceView {
  traceID: string;
  rootOp: string;
  totalDurationMs: number;
  startTimeMs: number;
  spans: JaegerSpanView[];
}

function parsePrometheusText(raw: string): ParsedMetricFamily[] {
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

    const match = line.match(/^([a-zA-Z_:][a-zA-Z0-9_:]*)(\{[^}]*\})?\s+([-+0-9.eE]+|NaN|\+Inf|-Inf)/);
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

const PROMQL_PRESETS = [
  { label: '进程 CPU 开销 (%)', expr: 'yams_process_cpu_usage_percent' },
  { label: '用户态 vs 内核态 CPU (%)', expr: '{__name__=~"yams_process_cpu_(user|system)_percent"}' },
  { label: '常驻物理内存 RSS (MiB)', expr: 'yams_process_resident_memory_bytes / 1048576' },
  { label: '活跃协议会话数', expr: 'yams_sessions_active' },
  { label: '活跃媒体流数', expr: 'yams_streams_active' },
  { label: 'RTCP 反馈包速率 (TWCC/PLI/NACK)', expr: 'rate(yams_webrtc_rtcp_feedback_total[1m])' },
  {
    label: 'DTLS 握手 P95 耗时',
    expr: 'histogram_quantile(0.95, rate(yams_webrtc_dtls_handshake_ms_bucket[5m]))',
  },
];

const PALETTE = ['#10b981', '#38bdf8', '#f59e0b', '#c084fc', '#fb7185', '#22d3ee'];

export function HistoryPage() {
  const [searchParams, setSearchParams] = useSearchParams();
  const rawTab = searchParams.get('tab') || 'cpu';
  const activeTab = rawTab === 'external' ? 'grafana' : rawTab;

  const streams = useStudioStore((s) => s.streams);
  const sessions = useStudioStore((s) => s.sessions);
  const targets = useStudioStore((s) => s.targets);
  const activeTargetId = useStudioStore((s) => s.activeTargetId);
  const serverInfo = useStudioStore((s) => s.serverInfo);
  const client = useActiveApiClient();
  const pubState = useBrowserPublishStore();

  const activeTarget = useMemo(
    () => targets.find((t) => t.id === activeTargetId) ?? targets[0],
    [targets, activeTargetId],
  );
  const endpoints = useMemo(
    () => resolveEndpoints(activeTarget, serverInfo),
    [activeTarget, serverInfo],
  );

  const [selectedClosedId, setSelectedClosedId] = useState<string | null>(null);
  const [promText, setPromText] = useState<string>('');
  const [promFilter, setPromFilter] = useState('');
  const [promViewMode, setPromViewMode] = useState<'workbench' | 'visual' | 'raw' | 'config'>(
    'workbench',
  );
  const [promLoading, setPromLoading] = useState(false);

  // External Endpoints (priority: user localStorage override -> yam_server CLI/config -> Vite env -> default)
  const [extPromUrl, setExtPromUrl] = useState(
    () =>
      localStorage.getItem('yams_ext_prom_url') ||
      serverInfo?.monitoring?.prometheus_url ||
      (import.meta as any).env?.VITE_PROMETHEUS_URL ||
      'http://127.0.0.1:9090',
  );
  const [extGrafanaUrl, setExtGrafanaUrl] = useState(
    () =>
      localStorage.getItem('yams_ext_grafana_url') ||
      serverInfo?.monitoring?.grafana_url ||
      (import.meta as any).env?.VITE_GRAFANA_URL ||
      'http://127.0.0.1:3000',
  );
  const [extGrafanaEmbedUrl, setExtGrafanaEmbedUrl] = useState(
    () =>
      localStorage.getItem('yams_ext_grafana_embed') ||
      serverInfo?.monitoring?.grafana_embed_url ||
      '',
  );
  const [extJaegerUrl, setExtJaegerUrl] = useState(
    () =>
      localStorage.getItem('yams_ext_jaeger_url') ||
      serverInfo?.monitoring?.jaeger_url ||
      (import.meta as any).env?.VITE_JAEGER_URL ||
      'http://127.0.0.1:16686',
  );

  // OpenTelemetry Tab state
  const [otelService, setOtelService] = useState(
    () => serverInfo?.monitoring?.service_name || 'yam_server',
  );

  // Sync from yam_server `/rest/v1/server-info` (`[observability]` / CLI flags) when no local override is saved
  useEffect(() => {
    const mon = serverInfo?.monitoring;
    if (!mon) return;
    if (!localStorage.getItem('yams_ext_prom_url') && mon.prometheus_url) {
      setExtPromUrl(mon.prometheus_url);
    }
    if (!localStorage.getItem('yams_ext_grafana_url') && mon.grafana_url) {
      setExtGrafanaUrl(mon.grafana_url);
    }
    if (!localStorage.getItem('yams_ext_grafana_embed') && mon.grafana_embed_url) {
      setExtGrafanaEmbedUrl(mon.grafana_embed_url);
    }
    if (!localStorage.getItem('yams_ext_jaeger_url') && mon.jaeger_url) {
      setExtJaegerUrl(mon.jaeger_url);
    }
    if (mon.service_name) {
      setOtelService(mon.service_name);
    }
  }, [serverInfo?.monitoring]);
  const [otelMode, setOtelMode] = useState<'waterfall' | 'jaeger_iframe'>('waterfall');
  const [tracesBusy, setTracesBusy] = useState(false);
  const [tracesErr, setTracesErr] = useState<string | null>(null);
  const [traces, setTraces] = useState<JaegerTraceView[]>([]);
  const [selectedTraceId, setSelectedTraceId] = useState<string | null>(null);

  // PromQL Query state
  const [promQl, setPromQl] = useState(PROMQL_PRESETS[0].expr);
  const [promRangeMin, setPromRangeMin] = useState<15 | 60 | 360>(60);
  const [promQueryBusy, setPromQueryBusy] = useState(false);
  const [promQueryErr, setPromQueryErr] = useState<string | null>(null);
  const [promChartTs, setPromChartTs] = useState<number[]>([]);
  const [promChartSeries, setPromChartSeries] = useState<InlineSeriesDef[]>([]);
  const [copiedId, setCopiedId] = useState<string | null>(null);

  const closedNodes = useMemo(() => {
    const all = [...streams, ...sessions].filter((n) => n.lifecycle.state === 'closed');
    return all.sort((a, b) => {
      const ta = a.lifecycle.state === 'closed' ? a.lifecycle.closed_unix_ms : 0;
      const tb = b.lifecycle.state === 'closed' ? b.lifecycle.closed_unix_ms : 0;
      return tb - ta;
    });
  }, [sessions, streams]);

  const selectedNode = useMemo(
    () =>
      closedNodes.find((n) => `${n.meta.kind}:${n.meta.key}:${n.meta.id}` === selectedClosedId) ??
      closedNodes[0] ??
      null,
    [closedNodes, selectedClosedId],
  );

  const loadPrometheus = async () => {
    setPromLoading(true);
    try {
      const txt = await client.fetchPrometheusText();
      setPromText(txt);
    } catch (err) {
      setPromText(`# 无法拉取 /metrics: ${err instanceof Error ? err.message : String(err)}`);
    } finally {
      setPromLoading(false);
    }
  };

  useEffect(() => {
    void loadPrometheus();
  }, [client]);

  const parsedFamilies = useMemo(() => {
    const all = parsePrometheusText(promText);
    const q = promFilter.trim().toLowerCase();
    if (!q) return all;
    return all.filter(
      (f) =>
        f.name.toLowerCase().includes(q) ||
        f.help.toLowerCase().includes(q) ||
        f.samples.some((s) => s.labels.toLowerCase().includes(q)),
    );
  }, [promFilter, promText]);

  const filteredPromLines = useMemo(() => {
    const q = promFilter.trim().toLowerCase();
    const lines = promText.split('\n');
    if (!q) return lines;
    return lines.filter((l) => l.toLowerCase().includes(q));
  }, [promFilter, promText]);

  const saveExternalUrls = () => {
    localStorage.setItem('yams_ext_prom_url', extPromUrl.trim());
    localStorage.setItem('yams_ext_grafana_url', extGrafanaUrl.trim());
    localStorage.setItem('yams_ext_grafana_embed', extGrafanaEmbedUrl.trim());
    localStorage.setItem('yams_ext_jaeger_url', extJaegerUrl.trim());
    setCopiedId('saved');
    window.setTimeout(() => setCopiedId(null), 1500);
  };

  const fetchOtelTraces = async () => {
    setTracesBusy(true);
    setTracesErr(null);
    try {
      const base = extJaegerUrl.trim().replace(/\/+$/, '');
      const qs = `service=${encodeURIComponent(otelService)}&limit=25&lookback=1h`;
      const isLocalDefault =
        base === 'http://127.0.0.1:16686' || base === 'http://localhost:16686';
      const url = isLocalDefault
        ? `/ext-proxy/jaeger/api/traces?${qs}`
        : `${base}/api/traces?${qs}`;
      const res = await fetch(url);
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const json = await res.json();
      const rawTraces: any[] = json.data ?? [];
      const parsed: JaegerTraceView[] = rawTraces.map((tr) => {
        const procs: Record<string, any> = tr.processes ?? {};
        const spans: JaegerSpanView[] = (tr.spans ?? [])
          .map((sp: any) => ({
            spanID: String(sp.spanID ?? ''),
            operationName: String(sp.operationName ?? 'span'),
            startTimeUs: Number(sp.startTime ?? 0),
            durationUs: Number(sp.duration ?? 0),
            serviceName: String(procs[sp.processID]?.serviceName ?? otelService),
            hasError:
              Array.isArray(sp.tags) &&
              sp.tags.some((t: any) => t.key === 'error' && t.value === true),
          }))
          .sort((a: JaegerSpanView, b: JaegerSpanView) => a.startTimeUs - b.startTimeUs);
        const minUs = spans.length > 0 ? spans[0].startTimeUs : 0;
        const maxUs = spans.reduce((m, s) => Math.max(m, s.startTimeUs + s.durationUs), minUs);
        return {
          traceID: String(tr.traceID ?? ''),
          rootOp: spans[0]?.operationName ?? 'trace',
          totalDurationMs: (maxUs - minUs) / 1000,
          startTimeMs: minUs / 1000,
          spans,
        };
      });
      setTraces(parsed);
      if (parsed.length > 0) setSelectedTraceId(parsed[0].traceID);
      else setTracesErr(`已连接 Jaeger (${base})，当前暂无 service="${otelService}" 的 Trace 数据`);
    } catch (err) {
      setTracesErr(
        `无法请求 OpenTelemetry / Jaeger API (${extJaegerUrl}): ${err instanceof Error ? err.message : String(err)}`,
      );
    } finally {
      setTracesBusy(false);
    }
  };

  useEffect(() => {
    if (activeTab === 'otel' && traces.length === 0 && !tracesBusy) {
      void fetchOtelTraces();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeTab]);

  const runPromQlQuery = async () => {
    setPromQueryBusy(true);
    setPromQueryErr(null);
    try {
      const base = extPromUrl.trim().replace(/\/+$/, '');
      const endSec = Math.floor(Date.now() / 1000);
      const startSec = endSec - promRangeMin * 60;
      const stepSec = Math.max(5, Math.floor((promRangeMin * 60) / 180));
      const isLocalDefault =
        base === 'http://127.0.0.1:9090' || base === 'http://localhost:9090';
      const prefix = isLocalDefault ? '/ext-proxy/prom' : base;
      const url = `${prefix}/api/v1/query_range?query=${encodeURIComponent(promQl)}&start=${startSec}&end=${endSec}&step=${stepSec}`;

      const res = await fetch(url);
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const json = await res.json();
      if (json.status !== 'success') {
        throw new Error(json.error || 'PromQL 查询失败');
      }
      const result: any[] = json.data?.result ?? [];
      if (result.length === 0) {
        setPromChartTs([]);
        setPromChartSeries([]);
        setPromQueryErr('查询成功，但当前时间范围内暂无匹配序列数据');
        return;
      }

      const tsSet = new Set<number>();
      for (const r of result) {
        for (const [t] of r.values ?? []) tsSet.add(Number(t));
      }
      const tsSorted = Array.from(tsSet).sort((a, b) => a - b);

      const defs: InlineSeriesDef[] = result.slice(0, 8).map((r, idx) => {
        const metricLabels = Object.entries(r.metric ?? {})
          .filter(([k]) => k !== '__name__')
          .map(([k, v]) => `${k}=${v}`)
          .join(',');
        const valMap = new Map<number, number>();
        for (const [t, v] of r.values ?? []) {
          valMap.set(Number(t), Number(v));
        }
        return {
          key: `s_${idx}`,
          label: metricLabels || r.metric?.__name__ || `series_${idx + 1}`,
          color: PALETTE[idx % PALETTE.length],
          unit: '',
          values: tsSorted.map((t) => valMap.get(t) ?? null),
          area: idx === 0,
        };
      });

      setPromChartTs(tsSorted);
      setPromChartSeries(defs);
    } catch (err) {
      setPromQueryErr(
        `无法连接 Prometheus (${extPromUrl}): ${err instanceof Error ? err.message : String(err)}`,
      );
    } finally {
      setPromQueryBusy(false);
    }
  };

  const prometheusYaml = useMemo(
    () => `global:
  scrape_interval: 5s
  evaluation_interval: 5s

scrape_configs:
  - job_name: "yam_server"
    metrics_path: "/metrics"
    static_configs:
      - targets: ["host.docker.internal:${endpoints.httpPort}"]
        labels:
          service: "yam_server"
          env: "local"`,
    [endpoints.httpPort],
  );

  const copySnippet = (id: string, text: string) => {
    void navigator.clipboard.writeText(text);
    setCopiedId(id);
    window.setTimeout(() => setCopiedId(false as any), 1500);
  };

  const exportRtcStatsDump = () => {
    const dump = {
      format: 'yams-studio-webrtc-diagnostics-v1',
      exportedAt: new Date().toISOString(),
      server: endpoints.httpBaseUrl,
      localWhipPublisher: pubState.localStats,
      activeStreams: streams,
      activeSessions: sessions,
    };
    const blob = new Blob([JSON.stringify(dump, null, 2)], { type: 'application/json' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `yams-webrtc-diagnostics-${Date.now()}.json`;
    a.click();
    URL.revokeObjectURL(url);
  };

  const selectedTrace = useMemo(
    () => traces.find((t) => t.traceID === selectedTraceId) ?? traces[0] ?? null,
    [selectedTraceId, traces],
  );

  const resolvedGrafanaIframeUrl = useMemo(() => {
    if (extGrafanaEmbedUrl.trim()) return extGrafanaEmbedUrl.trim();
    return `${extGrafanaUrl.trim().replace(/\/+$/, '')}/d/yams-overview/yams-media-server?orgId=1&kiosk&theme=dark&refresh=5s`;
  }, [extGrafanaEmbedUrl, extGrafanaUrl]);

  const resolvedJaegerIframeUrl = useMemo(() => {
    const base = extJaegerUrl.trim().replace(/\/+$/, '');
    return `${base}/search?service=${encodeURIComponent(otelService)}&lookback=1h&limit=20&uiEmbed=v0`;
  }, [extJaegerUrl, otelService]);

  return (
    <Tabs
      value={activeTab}
      onValueChange={(next) => setSearchParams({ tab: next }, { replace: true })}
      className="h-full flex flex-col p-4 gap-3 overflow-hidden"
    >
      <div className="flex flex-wrap items-center justify-between gap-3 shrink-0">
        <div>
          <h1 className="text-sm font-semibold text-zinc-100">
            深度剖析与外部可观测工作台
          </h1>
          <p className="text-xs text-zinc-400 mt-0.5">
            独立页签切换 CPU 火焰图、Grafana 看板、OpenTelemetry 调用链、Prometheus 时序指标与已关闭会话复盘
          </p>
        </div>
        <TabsList>
          <TabsTrigger value="cpu">CPU 火焰图</TabsTrigger>
          <TabsTrigger value="grafana">Grafana</TabsTrigger>
          <TabsTrigger value="otel">OpenTelemetry</TabsTrigger>
          <TabsTrigger value="prometheus">Prometheus ({parsedFamilies.length})</TabsTrigger>
          <TabsTrigger value="closed">已关闭归档 ({closedNodes.length})</TabsTrigger>
        </TabsList>
      </div>

      {/* ==================== Tab 1: CPU Flamegraph & Overhead ==================== */}
      <TabsContent value="cpu" className="flex-1 overflow-y-auto pr-1 focus:outline-none">
        <CpuProfilerPanel />
      </TabsContent>

      {/* ==================== Tab 2: Dedicated Grafana Tab ==================== */}
      <TabsContent
        value="grafana"
        className="flex-1 flex flex-col gap-3 min-h-0 focus:outline-none"
      >
        <div className="p-3 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-wrap items-center justify-between gap-2.5 text-xs shrink-0">
          <div className="flex flex-wrap items-center gap-2 flex-1 min-w-[280px] mono-num">
            <span className="font-sans font-semibold text-zinc-200 shrink-0">Grafana 地址:</span>
            <input
              value={extGrafanaUrl}
              onChange={(e) => setExtGrafanaUrl(e.target.value)}
              placeholder="http://127.0.0.1:3000"
              className="h-7 w-48 px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-200"
            />
            <span className="font-sans text-zinc-400 shrink-0">指定嵌入面板 URL:</span>
            <input
              value={extGrafanaEmbedUrl}
              onChange={(e) => setExtGrafanaEmbedUrl(e.target.value)}
              placeholder="留空默认加载预置 YAMS Media Server 大盘 (?kiosk&theme=dark)"
              className="h-7 flex-1 min-w-[220px] px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-200"
            />
          </div>

          <div className="flex items-center gap-2">
            <Button size="xs" variant="primary" onClick={saveExternalUrls}>
              {copiedId === 'saved' ? <Check className="w-3 h-3" /> : null}
              <span>{copiedId === 'saved' ? '已保存' : '保存地址'}</span>
            </Button>
            <a
              href={resolvedGrafanaIframeUrl}
              target="_blank"
              rel="noreferrer"
              className="h-7 px-2.5 rounded border border-zinc-700 bg-zinc-900 text-zinc-200 hover:bg-zinc-800 flex items-center gap-1 text-xs"
            >
              <span>新窗口打开</span>
              <ExternalLink className="w-3 h-3" />
            </a>
          </div>
        </div>

        <iframe
          src={resolvedGrafanaIframeUrl}
          title="Grafana Embedded Dashboard"
          className="flex-1 w-full min-h-0 rounded-xl border border-zinc-800 bg-zinc-950"
        />
      </TabsContent>

      {/* ==================== Tab 3: Dedicated OpenTelemetry Tab ==================== */}
      <TabsContent
        value="otel"
        className="flex-1 flex flex-col gap-3 min-h-0 focus:outline-none"
      >
        <div className="p-3 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-wrap items-center justify-between gap-2.5 text-xs shrink-0">
          <div className="flex flex-wrap items-center gap-2 mono-num">
            <span
              className={cn(
                'px-2 py-0.5 rounded border text-[10px]',
                serverInfo?.capabilities?.otlp
                  ? 'bg-emerald-500/15 border-emerald-500/35 text-emerald-300'
                  : 'bg-zinc-900 border-zinc-800 text-zinc-500',
              )}
            >
              otlp 编译项: {serverInfo?.capabilities?.otlp ? '● 已开启' : '○ 未开启'}
            </span>
            <span className="font-sans text-zinc-400">Jaeger 地址:</span>
            <input
              value={extJaegerUrl}
              onChange={(e) => setExtJaegerUrl(e.target.value)}
              placeholder="http://127.0.0.1:16686"
              className="h-7 w-48 px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-200"
            />
            <span className="font-sans text-zinc-400">Service:</span>
            <input
              value={otelService}
              onChange={(e) => setOtelService(e.target.value)}
              className="h-7 w-32 px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-200"
            />
            <Button size="xs" variant="primary" onClick={() => void fetchOtelTraces()}>
              <RefreshCw className={cn('w-3 h-3', tracesBusy && 'animate-spin')} />
              <span>刷新 Traces</span>
            </Button>
          </div>

          <div className="flex items-center gap-2">
            <div className="flex p-0.5 rounded bg-zinc-950 border border-zinc-800 text-[11px]">
              <button
                type="button"
                onClick={() => setOtelMode('waterfall')}
                className={cn(
                  'px-2.5 py-1 rounded cursor-pointer',
                  otelMode === 'waterfall'
                    ? 'bg-sky-500/20 text-sky-300 font-medium'
                    : 'text-zinc-400 hover:text-zinc-200',
                )}
              >
                原生 Span 瀑布图 ({traces.length})
              </button>
              <button
                type="button"
                onClick={() => setOtelMode('jaeger_iframe')}
                className={cn(
                  'px-2.5 py-1 rounded cursor-pointer',
                  otelMode === 'jaeger_iframe'
                    ? 'bg-sky-500/20 text-sky-300 font-medium'
                    : 'text-zinc-400 hover:text-zinc-200',
                )}
              >
                Jaeger UI 内嵌 (?uiEmbed=v0)
              </button>
            </div>
            <a
              href={resolvedJaegerIframeUrl}
              target="_blank"
              rel="noreferrer"
              className="h-7 px-2.5 rounded border border-zinc-700 bg-zinc-900 text-zinc-200 hover:bg-zinc-800 flex items-center gap-1 text-xs"
            >
              <span>Jaeger</span>
              <ExternalLink className="w-3 h-3" />
            </a>
          </div>
        </div>

        {otelMode === 'jaeger_iframe' ? (
          <iframe
            src={resolvedJaegerIframeUrl}
            title="Jaeger OpenTelemetry Embedded UI"
            className="flex-1 w-full min-h-0 rounded-xl border border-zinc-800 bg-zinc-950"
          />
        ) : (
          <div className="flex-1 grid grid-cols-1 lg:grid-cols-12 gap-3 min-h-0">
            <div className="lg:col-span-4 rounded-xl bg-[#111114] border border-zinc-800/90 overflow-y-auto p-2.5 space-y-1.5">
              {tracesErr && (
                <div className="p-2.5 rounded bg-amber-500/10 border border-amber-500/30 text-amber-200 text-[11px] mono-num">
                  {tracesErr}
                </div>
              )}
              {traces.length === 0 && !tracesErr ? (
                <div className="p-8 text-center text-xs text-zinc-500">
                  点击上方「刷新 Traces」拉取最近 OTLP 调用链
                </div>
              ) : (
                traces.map((tr) => (
                  <button
                    key={tr.traceID}
                    type="button"
                    onClick={() => setSelectedTraceId(tr.traceID)}
                    className={cn(
                      'w-full p-2.5 rounded-lg border text-left mono-num cursor-pointer',
                      selectedTrace?.traceID === tr.traceID
                        ? 'bg-zinc-900 border-sky-500/50 text-zinc-100'
                        : 'bg-zinc-950/70 border-zinc-800 text-zinc-400 hover:text-zinc-200',
                    )}
                  >
                    <div className="flex items-center justify-between text-xs">
                      <span className="font-semibold truncate">{tr.rootOp}</span>
                      <span className="text-sky-300 shrink-0 ml-2">
                        {tr.totalDurationMs.toFixed(2)} ms
                      </span>
                    </div>
                    <div className="text-[10px] text-zinc-500 mt-1 flex justify-between">
                      <span>#{tr.traceID.slice(0, 14)}</span>
                      <span>
                        {tr.spans.length} spans · {formatTimeClock(tr.startTimeMs)}
                      </span>
                    </div>
                  </button>
                ))
              )}
            </div>

            <div className="lg:col-span-8 rounded-xl bg-[#111114] border border-zinc-800/90 overflow-y-auto p-3.5 space-y-2.5">
              {!selectedTrace ? (
                <div className="h-full flex items-center justify-center text-xs text-zinc-500">
                  在左侧选择一条 Trace 查看跨协议信令与媒体生命周期瀑布图
                </div>
              ) : (
                <>
                  <div className="flex items-center justify-between text-xs mono-num text-zinc-200 pb-2 border-b border-zinc-800">
                    <span className="font-semibold">
                      Trace #{selectedTrace.traceID} ({selectedTrace.spans.length} Spans)
                    </span>
                    <span className="text-sky-300">
                      总跨度 {selectedTrace.totalDurationMs.toFixed(2)} ms
                    </span>
                  </div>
                  {(() => {
                    const baseUs = selectedTrace.spans[0]?.startTimeUs ?? 0;
                    const totalUs = Math.max(1, selectedTrace.totalDurationMs * 1000);
                    return selectedTrace.spans.map((sp) => {
                      const leftPct = Math.min(96, ((sp.startTimeUs - baseUs) / totalUs) * 100);
                      const widthPct = Math.max(
                        1.2,
                        Math.min(100 - leftPct, (sp.durationUs / totalUs) * 100),
                      );
                      const offsetMs = (sp.startTimeUs - baseUs) / 1000;
                      return (
                        <div key={sp.spanID} className="space-y-1 mono-num text-[11px]">
                          <div className="flex items-center justify-between gap-2 text-zinc-300">
                            <span className="break-all">
                              <span className="text-zinc-500 mr-1.5">[{sp.serviceName}]</span>
                              {sp.operationName}
                            </span>
                            <span className="shrink-0 text-zinc-400">
                              +{offsetMs.toFixed(1)}ms ·{' '}
                              <b className={sp.hasError ? 'text-rose-400' : 'text-emerald-300'}>
                                {(sp.durationUs / 1000).toFixed(2)} ms
                              </b>
                            </span>
                          </div>
                          <div className="relative h-2 rounded bg-zinc-900 overflow-hidden">
                            <div
                              style={{ left: `${leftPct}%`, width: `${widthPct}%` }}
                              className={cn(
                                'absolute inset-y-0 rounded',
                                sp.hasError ? 'bg-rose-500' : 'bg-sky-500/80',
                              )}
                            />
                          </div>
                        </div>
                      );
                    });
                  })()}
                </>
              )}
            </div>
          </div>
        )}
      </TabsContent>

      {/* ==================== Tab 4: Dedicated Prometheus Tab ==================== */}
      <TabsContent
        value="prometheus"
        className="flex-1 flex flex-col rounded-xl bg-[#111114] border border-zinc-800/90 overflow-hidden min-h-0 focus:outline-none"
      >
        <div className="px-3.5 py-2.5 border-b border-zinc-800 bg-zinc-950/70 flex flex-wrap items-center justify-between gap-2 shrink-0">
          <div className="flex flex-wrap items-center gap-2">
            <div className="flex p-0.5 rounded bg-zinc-950 border border-zinc-800 text-xs">
              {(
                [
                  ['workbench', 'PromQL 时序查询台'],
                  ['visual', `/metrics 卡片 (${parsedFamilies.length})`],
                  ['raw', 'OpenMetrics 原文'],
                  ['config', '抓取配置模板'],
                ] as const
              ).map(([k, label]) => (
                <button
                  key={k}
                  onClick={() => setPromViewMode(k)}
                  className={cn(
                    'px-2.5 py-1 rounded cursor-pointer',
                    promViewMode === k ? 'bg-zinc-800 text-zinc-100 font-medium' : 'text-zinc-400',
                  )}
                >
                  {label}
                </button>
              ))}
            </div>

            {(promViewMode === 'visual' || promViewMode === 'raw') && (
              <div className="relative w-64 max-w-full">
                <Search className="w-3.5 h-3.5 text-zinc-500 absolute left-2.5 top-1/2 -translate-y-1/2" />
                <input
                  value={promFilter}
                  onChange={(e) => setPromFilter(e.target.value)}
                  placeholder="过滤指标 (如 cpu, webrtc, twcc)…"
                  className="w-full h-8 pl-8 pr-2.5 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num focus:outline-none focus:border-sky-500"
                />
              </div>
            )}
          </div>

          <div className="flex items-center gap-2">
            <Button size="xs" variant="outline" onClick={exportRtcStatsDump}>
              <Download className="w-3 h-3" />
              <span>导出诊断 JSON</span>
            </Button>
            <Button size="xs" variant="outline" onClick={() => void loadPrometheus()}>
              <RefreshCw className={cn('w-3 h-3', promLoading && 'animate-spin')} />
              <span>刷新 /metrics</span>
            </Button>
          </div>
        </div>

        {promViewMode === 'workbench' && (
          <div className="flex-1 overflow-y-auto p-4 space-y-3.5 text-xs">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex items-center gap-2 mono-num">
                <span className="font-sans text-zinc-400">Prometheus 地址:</span>
                <input
                  value={extPromUrl}
                  onChange={(e) => setExtPromUrl(e.target.value)}
                  className="h-7 w-52 px-2 rounded bg-zinc-950 border border-zinc-800 text-zinc-200"
                />
                <Button size="xs" variant="outline" onClick={saveExternalUrls}>
                  保存
                </Button>
              </div>
              <div className="flex items-center gap-1.5">
                {([15, 60, 360] as const).map((m) => (
                  <button
                    key={m}
                    onClick={() => setPromRangeMin(m)}
                    className={cn(
                      'px-2 py-0.5 rounded border text-[11px] mono-num cursor-pointer',
                      promRangeMin === m
                        ? 'bg-zinc-800 border-zinc-700 text-zinc-100'
                        : 'bg-zinc-950 border-zinc-800 text-zinc-400',
                    )}
                  >
                    近 {m >= 60 ? `${m / 60}h` : `${m}m`}
                  </button>
                ))}
              </div>
            </div>

            <div className="flex flex-wrap gap-1.5">
              {PROMQL_PRESETS.map((p) => (
                <button
                  key={p.expr}
                  onClick={() => setPromQl(p.expr)}
                  className={cn(
                    'px-2 py-1 rounded border text-[11px] cursor-pointer transition',
                    promQl === p.expr
                      ? 'bg-sky-500/15 border-sky-500/40 text-sky-300'
                      : 'bg-zinc-950 border-zinc-800 text-zinc-400 hover:text-zinc-200',
                  )}
                >
                  {p.label}
                </button>
              ))}
            </div>

            <div className="flex gap-2">
              <input
                value={promQl}
                onChange={(e) => setPromQl(e.target.value)}
                onKeyDown={(e) => e.key === 'Enter' && void runPromQlQuery()}
                className="flex-1 h-8 px-3 rounded bg-zinc-950 border border-zinc-800 text-xs text-zinc-100 mono-num focus:outline-none focus:border-sky-500"
              />
              <Button size="sm" variant="primary" onClick={() => void runPromQlQuery()}>
                <Play className="w-3.5 h-3.5" />
                <span>{promQueryBusy ? '查询中…' : '执行查询'}</span>
              </Button>
            </div>

            {promQueryErr && (
              <div className="p-2.5 rounded bg-amber-500/10 border border-amber-500/30 text-amber-200 text-[11px] mono-num">
                {promQueryErr}
              </div>
            )}

            {promChartTs.length > 1 && (
              <InteractiveSeriesChart
                title={`PromQL: ${promQl}`}
                timestamps={promChartTs}
                series={promChartSeries}
                height={220}
              />
            )}
          </div>
        )}

        {promViewMode === 'raw' && (
          <pre className="flex-1 overflow-auto p-4 text-xs mono-num text-zinc-300 leading-relaxed m-0">
            {filteredPromLines.join('\n')}
          </pre>
        )}

        {promViewMode === 'config' && (
          <div className="flex-1 overflow-y-auto p-4 space-y-2 text-xs">
            <div className="flex items-center justify-between">
              <span className="font-semibold text-zinc-200">
                `config/monitoring/prometheus.yml` 抓取配置
              </span>
              <Button
                size="xs"
                variant="outline"
                onClick={() => copySnippet('prom_yml', prometheusYaml)}
              >
                {copiedId === 'prom_yml' ? (
                  <Check className="w-3 h-3 text-emerald-400" />
                ) : (
                  <Copy className="w-3 h-3" />
                )}
                <span>{copiedId === 'prom_yml' ? '已复制' : '复制配置'}</span>
              </Button>
            </div>
            <pre className="p-3 rounded-lg bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-300 mono-num overflow-x-auto m-0">
              {prometheusYaml}
            </pre>
          </div>
        )}

        {promViewMode === 'visual' && (
          <div className="flex-1 overflow-y-auto p-3.5 grid grid-cols-1 md:grid-cols-2 gap-3 content-start">
            {parsedFamilies.map((fam) => {
              const bucketDeltas = fam.buckets.map((b, i) => ({
                le: b.le,
                delta: Math.max(0, b.count - (i > 0 ? fam.buckets[i - 1].count : 0)),
              }));
              const maxBucketDelta = Math.max(1, ...bucketDeltas.map((b) => b.delta));
              const maxSample = Math.max(1, ...fam.samples.map((s) => Math.abs(s.value)));

              return (
                <div
                  key={fam.name}
                  className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2.5 text-xs"
                >
                  <div className="flex items-start justify-between gap-2">
                    <div className="min-w-0">
                      <div className="font-semibold text-sky-300 mono-num break-all">{fam.name}</div>
                      {fam.help && <div className="text-[11px] text-zinc-500 mt-0.5">{fam.help}</div>}
                    </div>
                    <span className="px-1.5 py-0.5 rounded bg-zinc-900 border border-zinc-800 text-[10px] uppercase text-zinc-400 mono-num shrink-0">
                      {fam.type}
                    </span>
                  </div>

                  {fam.buckets.length > 0 ? (
                    <div className="space-y-2 mono-num">
                      <div className="flex items-center justify-between text-[11px] text-zinc-400">
                        <span>样本总数: {fam.count ?? 0}</span>
                        <span>
                          均值:{' '}
                          {fam.count && fam.sum !== undefined
                            ? (fam.sum / fam.count).toFixed(2)
                            : '-'}
                        </span>
                      </div>
                      <div className="h-24 flex items-end gap-1 pt-3 px-1 rounded bg-zinc-900/50 border border-zinc-800/70">
                        {bucketDeltas.slice(0, 14).map((b) => {
                          const hPct = Math.max(3, (b.delta / maxBucketDelta) * 100);
                          return (
                            <div
                              key={b.le}
                              className="flex-1 flex flex-col items-center justify-end h-full group relative"
                            >
                              {b.delta > 0 && (
                                <span className="text-[9px] text-zinc-400 mb-0.5">{b.delta}</span>
                              )}
                              <div
                                style={{ height: `${hPct}%` }}
                                title={`le <= ${b.le}: ${b.delta}`}
                                className="w-full rounded-t bg-sky-500/70 group-hover:bg-sky-400 transition-all"
                              />
                              <span className="text-[8px] text-zinc-500 truncate max-w-full mt-0.5">
                                ≤{b.le}
                              </span>
                            </div>
                          );
                        })}
                      </div>
                    </div>
                  ) : (
                    <div className="space-y-1.5 mono-num">
                      {fam.samples.map((s, idx) => {
                        const pct = Math.max(2, Math.min(100, (Math.abs(s.value) / maxSample) * 100));
                        return (
                          <div key={`${s.labels}-${idx}`} className="space-y-0.5">
                            <div className="flex items-center justify-between gap-2 text-[11px]">
                              <span className="text-zinc-300 break-all">{s.labels}</span>
                              <span className="text-emerald-300 font-semibold shrink-0">
                                {Number.isInteger(s.value) ? s.value.toLocaleString() : s.value.toFixed(2)}
                              </span>
                            </div>
                            <div className="h-1.5 rounded-full bg-zinc-900 overflow-hidden">
                              <div
                                style={{ width: `${pct}%` }}
                                className="h-full rounded-full bg-emerald-500/60"
                              />
                            </div>
                          </div>
                        );
                      })}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}
      </TabsContent>

      {/* ==================== Tab 5: Closed Nodes Archive ==================== */}
      <TabsContent
        value="closed"
        className="flex-1 grid grid-cols-1 lg:grid-cols-12 gap-3.5 min-h-0 focus:outline-none"
      >
        <div className="lg:col-span-4 rounded-xl bg-[#111114] border border-zinc-800/90 overflow-y-auto p-2.5 space-y-2">
          {closedNodes.length === 0 ? (
            <div className="p-8 text-center text-xs text-zinc-500">当前暂无已关闭归档节点</div>
          ) : (
            closedNodes.map((node) => {
              const uid = `${node.meta.kind}:${node.meta.key}:${node.meta.id}`;
              const isSel =
                selectedNode &&
                `${selectedNode.meta.kind}:${selectedNode.meta.key}:${selectedNode.meta.id}` === uid;
              const closedLife = node.lifecycle.state === 'closed' ? node.lifecycle : null;

              return (
                <div
                  key={uid}
                  onClick={() => setSelectedClosedId(uid)}
                  className={cn(
                    'p-3 rounded-lg border cursor-pointer space-y-1 text-xs mono-num',
                    isSel
                      ? 'bg-zinc-900 border-amber-500/50'
                      : 'bg-zinc-950/70 border-zinc-800 hover:border-zinc-700',
                  )}
                >
                  <div className="flex items-center justify-between gap-2">
                    <span
                      className={cn(
                        'px-1.5 py-0.5 rounded border text-[10px] uppercase',
                        protocolBadgeStyle(node.meta.kind),
                      )}
                    >
                      {node.meta.kind.replace('_session', '')}
                    </span>
                    <span className="text-[11px] text-zinc-500">
                      {closedLife ? formatTimeClock(closedLife.closed_unix_ms) : ''}
                    </span>
                  </div>
                  <div className="text-zinc-100 font-semibold break-all">{node.meta.key}</div>
                  <div className="flex items-center justify-between text-[11px] text-zinc-400">
                    <span className="text-amber-300">原因: {closedLife?.reason ?? '-'}</span>
                    <span>存活 {formatDurationMs(node.uptime_ms)}</span>
                  </div>
                </div>
              );
            })
          )}
        </div>

        <div className="lg:col-span-8 min-h-0">
          <NodeInspector report={selectedNode} emptyHint="选择左侧已关闭记录复盘断开前状态" />
        </div>
      </TabsContent>
    </Tabs>
  );
}
