import { useMemo, useState } from 'react';
import { Check, Copy, Download, Play, RefreshCw, Search } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import {
  InteractiveSeriesChart,
  type InlineSeriesDef,
} from '@/components/shared/TelemetryWidgets';
import { fetchPrometheusRange } from '@/core/api-client';
import { monitoringBaseUrl } from '@/core/url-safety';
import { hosted } from '@/core/hosted';
import { requestErrorText } from '@/core/request-error';
import { cn } from '@/lib/utils';
import {
  PALETTE, PROMQL_PRESETS, prometheusScrapeConfig,
  type ParsedMetricFamily, type PrometheusDeployment,
} from './prom-utils';

export function PrometheusTab({
  promText,
  parsedFamilies,
  promFilter,
  setPromFilter,
  promLoading,
  onReloadPrometheus,
  onExportDiagnostics,
  extPromUrl,
  setExtPromUrl,
  onSaveUrls,
  httpBaseUrl,
}: {
  promText: string;
  parsedFamilies: ParsedMetricFamily[];
  promFilter: string;
  setPromFilter: (v: string) => void;
  promLoading: boolean;
  onReloadPrometheus: () => void;
  onExportDiagnostics: () => void;
  extPromUrl: string;
  setExtPromUrl: (v: string) => void;
  onSaveUrls: () => void;
  httpBaseUrl: string;
}) {
  const [promViewMode, setPromViewMode] = useState<'workbench' | 'visual' | 'raw' | 'config'>(
    hosted ? 'visual' : 'workbench',
  );
  const [promQl, setPromQl] = useState(PROMQL_PRESETS[0].expr);
  const [promRangeMin, setPromRangeMin] = useState<15 | 60 | 360>(60);
  const [promQueryBusy, setPromQueryBusy] = useState(false);
  const [promQueryErr, setPromQueryErr] = useState<string | null>(null);
  const [promChartTs, setPromChartTs] = useState<number[]>([]);
  const [promChartSeries, setPromChartSeries] = useState<InlineSeriesDef[]>([]);
  const [deployment, setDeployment] = useState<PrometheusDeployment>('compose');
  const [copiedCfg, setCopiedCfg] = useState(false);

  const filteredPromLines = useMemo(() => {
    const q = promFilter.trim().toLowerCase();
    const lines = promText.split('\n');
    if (!q) return lines;
    return lines.filter((l) => l.toLowerCase().includes(q));
  }, [promFilter, promText]);

  const prometheusYaml = useMemo(
    () => prometheusScrapeConfig(httpBaseUrl, deployment),
    [httpBaseUrl, deployment],
  );

  const base = monitoringBaseUrl(extPromUrl);
  const runPromQlQuery = async () => {
    if (!base || promQueryBusy) return;
    setPromQueryBusy(true);
    setPromQueryErr(null);
    try {
      const endSec = Math.floor(Date.now() / 1000);
      const startSec = endSec - promRangeMin * 60;
      const stepSec = Math.max(5, Math.floor((promRangeMin * 60) / 180));
      const isLocalDefault =
        base === 'http://127.0.0.1:9090' || base === 'http://localhost:9090';
      const prefix = isLocalDefault ? '/ext-proxy/prom' : base;
      const url = `${prefix}/api/v1/query_range?query=${encodeURIComponent(promQl)}&start=${startSec}&end=${endSec}&step=${stepSec}`;

      const result: any[] = await fetchPrometheusRange(url);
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
      setPromQueryErr(requestErrorText('prometheus', err));
    } finally {
      setPromQueryBusy(false);
    }
  };

  return (
    <div className="flex-1 flex flex-col rounded-xl bg-[#111114] border border-zinc-800/90 overflow-hidden min-h-0">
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
            ).filter(([key]) => !hosted || key === 'visual' || key === 'raw').map(([k, label]) => (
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
          <Button size="xs" variant="outline" onClick={onExportDiagnostics}>
            <Download className="w-3 h-3" />
            <span>导出诊断 JSON</span>
          </Button>
          <Button size="xs" variant="outline" onClick={onReloadPrometheus}>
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
              {!base && <span role="alert" className="text-amber-400">请输入有效的 Prometheus 地址</span>}
              <Button size="xs" variant="outline" disabled={!base} onClick={onSaveUrls}>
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
            <Button size="sm" variant="primary" disabled={!base || promQueryBusy} onClick={() => void runPromQlQuery()}>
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
          <div className="flex flex-wrap items-center justify-between gap-2">
            <label className="flex items-center gap-2 text-zinc-200">
              Prometheus 运行位置
              <select
                className="rounded border border-zinc-700 bg-zinc-900 px-2 py-1 text-xs"
                value={deployment}
                onChange={(event) => {
                  setDeployment(event.target.value === 'native' ? 'native' : 'compose');
                  setCopiedCfg(false);
                }}
              >
                <option value="compose">Docker Compose</option>
                <option value="native">本机进程</option>
              </select>
            </label>
            <Button
              size="xs"
              variant="outline"
              disabled={!prometheusYaml}
              onClick={() => {
                if (!prometheusYaml) return;
                void navigator.clipboard.writeText(prometheusYaml);
                setCopiedCfg(true);
                window.setTimeout(() => setCopiedCfg(false), 1500);
              }}
            >
              {copiedCfg ? <Check className="w-3 h-3 text-emerald-400" /> : <Copy className="w-3 h-3" />}
              <span>{copiedCfg ? '已复制' : '复制配置'}</span>
            </Button>
          </div>
          <p className="text-zinc-400">
            {deployment === 'compose'
              ? '用于 config/monitoring/prometheus.yml。本机回环地址会替换为 host.docker.internal，请确保容器能访问管理端口。'
              : 'Prometheus 在本机运行，直接使用当前管理端点。'}
          </p>
          <pre className="p-3 rounded-lg bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-300 mono-num overflow-x-auto m-0">
            {prometheusYaml ?? '请先选择有效的管理端点'}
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
    </div>
  );
}
