import { useEffect, useMemo, useState } from 'react';
import { useSearchParams } from 'react-router-dom';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/primitives';
import { useBrowserPublishStore } from '@/components/drawer/browser-publish-store';
import { CpuProfilerPanel } from '@/components/shared/CpuProfilerPanel';
import { downloadBlob } from '@/components/shared/profiler/firefox-bridge';
import { resolveEndpoints } from '@/core/api-client';
import { hosted } from '@/core/hosted';
import { requestErrorText } from '@/core/request-error';
import { monitoringUrl } from '@/core/url-safety';
import { useStudioStore } from '@/core/store';
import { useActiveApiClient } from '@/core/telemetry-poller';
import { ClosedArchiveTab } from './history/ClosedArchiveTab';
import { GrafanaTab } from './history/GrafanaTab';
import { OpenTelemetryTab } from './history/OpenTelemetryTab';
import { PrometheusTab } from './history/PrometheusTab';
import { diagnosticsSnapshot } from './history/diagnostics';
import { parsePrometheusText } from './history/prom-utils';

export function HistoryPage() {
  const generation = useStudioStore((s) => s.generation);
  const revision = useStudioStore((s) => s.discoveryRevision);
  // A token change or server restart may keep the same URL. Drop all local
  // reports, chart selections and pending captures before showing this scope.
  return <HistoryView key={`${generation}:${revision}`} />;
}

function useMonitoringUrl(key: string, configured: string | undefined, fallback: string) {
  // An explicit local edit wins over late discovery updates. Keep rejected
  // settings distinct from the empty string without exposing the original URL.
  const [draft, setDraft] = useState<string | null | undefined>(() => {
    if (hosted) return '';
    const stored = localStorage.getItem(key);
    return stored === null ? undefined : monitoringUrl(stored);
  });
  const value = draft === undefined ? monitoringUrl(configured ?? fallback) : draft;
  const clean = value === null ? null : monitoringUrl(value);
  function save() {
    if (hosted || clean === null) return;
    localStorage.setItem(key, clean);
    setDraft(clean);
  }
  return { value, setDraft, valid: clean !== null, save };
}

function HistoryView() {
  const [searchParams, setSearchParams] = useSearchParams();
  const rawTab = searchParams.get('tab') || 'cpu';
  // Hosted Studio has no development proxy or authority to open other local services.
  const activeTab = hosted
    ? (rawTab === 'closed' ? 'closed' : 'prometheus')
    : (rawTab === 'external' ? 'grafana' : rawTab);

  const streams = useStudioStore((s) => s.streams);
  const sessions = useStudioStore((s) => s.sessions);
  const targets = useStudioStore((s) => s.targets);
  const activeTargetId = useStudioStore((s) => s.activeTargetId);
  const serverInfo = useStudioStore((s) => s.serverInfo);
  const client = useActiveApiClient();
  const accessDenied = useStudioStore((s) => s.accessDenied);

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
  const [promRefresh, setPromRefresh] = useState(0);
  const [savedFlag, setSavedFlag] = useState(false);

  const mon = serverInfo?.monitoring;
  const prom = useMonitoringUrl('yams_ext_prom_url', mon?.prometheus_url,
    import.meta.env.VITE_PROMETHEUS_URL || 'http://127.0.0.1:9090');
  const grafana = useMonitoringUrl('yams_ext_grafana_url', mon?.grafana_url,
    import.meta.env.VITE_GRAFANA_URL || 'http://127.0.0.1:3000');
  const embed = useMonitoringUrl('yams_ext_grafana_embed', mon?.grafana_embed_url, '');
  const jaeger = useMonitoringUrl('yams_ext_jaeger_url', mon?.jaeger_url,
    import.meta.env.VITE_JAEGER_URL || 'http://127.0.0.1:16686');
  const [otelService, setOtelService] = useState(
    () => serverInfo?.monitoring?.service_name || 'yam_server',
  );

  useEffect(() => {
    if (!hosted && mon?.service_name) setOtelService(mon.service_name);
  }, [mon?.service_name]);

  const closedNodes = useMemo(() => {
    const all = [...streams, ...sessions].filter((n) => n.lifecycle.state === 'closed');
    return all.sort((a, b) => {
      const ta = a.lifecycle.state === 'closed' ? a.lifecycle.closed_unix_ms : 0;
      const tb = b.lifecycle.state === 'closed' ? b.lifecycle.closed_unix_ms : 0;
      return tb - ta;
    });
  }, [sessions, streams]);

  useEffect(() => {
    if (accessDenied) return;
    const controller = new AbortController();
    const { signal } = controller;
    setPromLoading(true);
    void client.fetchPrometheusText(signal)
      .then(txt => { if (!signal.aborted) setPromText(txt); })
      .catch(err => {
        if (!signal.aborted) setPromText(`# ${requestErrorText('metrics', err)}`);
      })
      .finally(() => { if (!signal.aborted) setPromLoading(false); });
    return () => controller.abort();
  }, [client, accessDenied, promRefresh]);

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

  const saveGrafana = () => {
    if (!grafana.valid || !embed.valid) return;
    grafana.save();
    embed.save();
    setSavedFlag(true);
    window.setTimeout(() => setSavedFlag(false), 1500);
  };

  const exportDiagnostics = () => {
    const dump = {
      format: 'yams-studio-diagnostics-v1',
      exportedAt: new Date().toISOString(),
      server: endpoints.httpBaseUrl,
      ...diagnosticsSnapshot(useStudioStore.getState(), useBrowserPublishStore.getState()),
    };
    downloadBlob(`yams-diagnostics-${Date.now()}.json`, JSON.stringify(dump, null, 2), 'application/json');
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
            {hosted ? '本机服务指标与会话归档' : '深度剖析与外部可观测工作台'}
          </h1>
          <p className="text-xs text-zinc-400 mt-0.5">
            {hosted ? '在线版直接读取 YAMS 的 /metrics。外部监控服务和性能剖析请使用本地 Studio。'
              : '独立页签切换 CPU 火焰图、Grafana 看板、OpenTelemetry 调用链、Prometheus 时序指标与已关闭会话复盘'}
          </p>
        </div>
        <TabsList>
          {!hosted && <>
            <TabsTrigger value="cpu">CPU 火焰图</TabsTrigger>
            <TabsTrigger value="grafana">Grafana</TabsTrigger>
            <TabsTrigger value="otel">OpenTelemetry</TabsTrigger>
          </>}
          <TabsTrigger value="prometheus">Prometheus ({parsedFamilies.length})</TabsTrigger>
          <TabsTrigger value="closed">已关闭归档 ({closedNodes.length})</TabsTrigger>
        </TabsList>
      </div>

      <TabsContent value="cpu" className="flex-1 overflow-y-auto pr-1 focus:outline-none">
        <CpuProfilerPanel />
      </TabsContent>

      <TabsContent value="grafana" className="flex-1 flex flex-col min-h-0 focus:outline-none">
        <GrafanaTab
          extGrafanaUrl={grafana.value ?? ''}
          setExtGrafanaUrl={grafana.setDraft}
          extGrafanaEmbedUrl={embed.value}
          setExtGrafanaEmbedUrl={embed.setDraft}
          savedFlag={savedFlag}
          onSaveUrls={saveGrafana}
        />
      </TabsContent>

      <TabsContent value="otel" className="flex-1 flex flex-col min-h-0 focus:outline-none">
        <OpenTelemetryTab
          active={activeTab === 'otel'}
          otlpCompiled={Boolean(serverInfo?.capabilities?.otlp)}
          extJaegerUrl={jaeger.value ?? ''}
          setExtJaegerUrl={jaeger.setDraft}
          onSaveUrls={jaeger.save}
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
          onReloadPrometheus={() => setPromRefresh(n => n + 1)}
          onExportDiagnostics={exportDiagnostics}
          extPromUrl={prom.value ?? ''}
          setExtPromUrl={prom.setDraft}
          onSaveUrls={prom.save}
          httpBaseUrl={endpoints.httpBaseUrl}
        />
      </TabsContent>

      <TabsContent value="closed" className="flex-1 flex flex-col min-h-0 focus:outline-none">
        <ClosedArchiveTab
          closedNodes={closedNodes}
          client={accessDenied ? null : client}
          instance={searchParams.get('instance')}
          onSelect={(instance) => setSearchParams({ tab: 'closed', instance }, { replace: true })}
        />
      </TabsContent>
    </Tabs>
  );
}
