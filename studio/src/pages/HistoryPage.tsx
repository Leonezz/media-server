import { useEffect, useMemo, useState } from 'react';
import { useSearchParams } from 'react-router-dom';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/primitives';
import { useBrowserPublishStore } from '@/components/drawer/browser-publish-store';
import { CpuProfilerPanel } from '@/components/shared/CpuProfilerPanel';
import { resolveEndpoints } from '@/core/api-client';
import { useStudioStore } from '@/core/store';
import { useActiveApiClient } from '@/core/telemetry-poller';
import { ClosedArchiveTab } from './history/ClosedArchiveTab';
import { GrafanaTab } from './history/GrafanaTab';
import { OpenTelemetryTab } from './history/OpenTelemetryTab';
import { PrometheusTab } from './history/PrometheusTab';
import { parsePrometheusText } from './history/prom-utils';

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

  const [promText, setPromText] = useState<string>('');
  const [promFilter, setPromFilter] = useState('');
  const [promLoading, setPromLoading] = useState(false);
  const [savedFlag, setSavedFlag] = useState(false);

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
  const [otelService, setOtelService] = useState(
    () => serverInfo?.monitoring?.service_name || 'yam_server',
  );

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

  const closedNodes = useMemo(() => {
    const all = [...streams, ...sessions].filter((n) => n.lifecycle.state === 'closed');
    return all.sort((a, b) => {
      const ta = a.lifecycle.state === 'closed' ? a.lifecycle.closed_unix_ms : 0;
      const tb = b.lifecycle.state === 'closed' ? b.lifecycle.closed_unix_ms : 0;
      return tb - ta;
    });
  }, [sessions, streams]);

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
    // eslint-disable-next-line react-hooks/exhaustive-deps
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

  const saveExternalUrls = () => {
    localStorage.setItem('yams_ext_prom_url', extPromUrl.trim());
    localStorage.setItem('yams_ext_grafana_url', extGrafanaUrl.trim());
    localStorage.setItem('yams_ext_grafana_embed', extGrafanaEmbedUrl.trim());
    localStorage.setItem('yams_ext_jaeger_url', extJaegerUrl.trim());
    setSavedFlag(true);
    window.setTimeout(() => setSavedFlag(false), 1500);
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

      <TabsContent value="cpu" className="flex-1 overflow-y-auto pr-1 focus:outline-none">
        <CpuProfilerPanel />
      </TabsContent>

      <TabsContent value="grafana" className="flex-1 flex flex-col min-h-0 focus:outline-none">
        <GrafanaTab
          extGrafanaUrl={extGrafanaUrl}
          setExtGrafanaUrl={setExtGrafanaUrl}
          extGrafanaEmbedUrl={extGrafanaEmbedUrl}
          setExtGrafanaEmbedUrl={setExtGrafanaEmbedUrl}
          savedFlag={savedFlag}
          onSaveUrls={saveExternalUrls}
        />
      </TabsContent>

      <TabsContent value="otel" className="flex-1 flex flex-col min-h-0 focus:outline-none">
        <OpenTelemetryTab
          active={activeTab === 'otel'}
          otlpCompiled={Boolean(serverInfo?.capabilities?.otlp)}
          extJaegerUrl={extJaegerUrl}
          setExtJaegerUrl={setExtJaegerUrl}
          otelService={otelService}
          setOtelService={setOtelService}
        />
      </TabsContent>

      <TabsContent value="prometheus" className="flex-1 flex flex-col min-h-0 focus:outline-none">
        <PrometheusTab
          promText={promText}
          parsedFamilies={parsedFamilies}
          promFilter={promFilter}
          setPromFilter={setPromFilter}
          promLoading={promLoading}
          onReloadPrometheus={() => void loadPrometheus()}
          onExportDiagnostics={exportRtcStatsDump}
          extPromUrl={extPromUrl}
          setExtPromUrl={setExtPromUrl}
          onSaveUrls={saveExternalUrls}
          httpPort={endpoints.httpPort}
        />
      </TabsContent>

      <TabsContent value="closed" className="flex-1 flex flex-col min-h-0 focus:outline-none">
        <ClosedArchiveTab closedNodes={closedNodes} />
      </TabsContent>
    </Tabs>
  );
}
