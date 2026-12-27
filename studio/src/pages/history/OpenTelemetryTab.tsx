import { useEffect, useMemo, useState } from 'react';
import { ExternalLink, RefreshCw } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { fetchJaegerTraces } from '@/core/api-client';
import { noJaegerTraces, requestErrorText } from '@/core/request-error';
import { monitoringBaseUrl } from '@/core/url-safety';
import { cn, formatTimeClock } from '@/lib/utils';
import type { JaegerSpanView, JaegerTraceView } from './prom-utils';

export function OpenTelemetryTab({
  active,
  otlpCompiled,
  extJaegerUrl,
  setExtJaegerUrl,
  onSaveUrls,
  otelService,
  setOtelService,
}: {
  active: boolean;
  otlpCompiled: boolean;
  extJaegerUrl: string;
  setExtJaegerUrl: (v: string) => void;
  onSaveUrls: () => void;
  otelService: string;
  setOtelService: (v: string) => void;
}) {
  const [otelMode, setOtelMode] = useState<'waterfall' | 'jaeger_iframe'>('waterfall');
  const [tracesBusy, setTracesBusy] = useState(false);
  const [tracesErr, setTracesErr] = useState<string | null>(null);
  const [traces, setTraces] = useState<JaegerTraceView[]>([]);
  const [selectedTraceId, setSelectedTraceId] = useState<string | null>(null);

  const base = monitoringBaseUrl(extJaegerUrl);
  const fetchOtelTraces = async () => {
    if (!base || tracesBusy) return;
    setTracesBusy(true);
    setTracesErr(null);
    try {
      const qs = `service=${encodeURIComponent(otelService)}&limit=25&lookback=1h`;
      const isLocalDefault =
        base === 'http://127.0.0.1:16686' || base === 'http://localhost:16686';
      const url = isLocalDefault
        ? `/ext-proxy/jaeger/api/traces?${qs}`
        : `${base}/api/traces?${qs}`;
      const rawTraces: any[] = await fetchJaegerTraces(url);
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
      else setTracesErr(noJaegerTraces);
    } catch (err) {
      setTracesErr(requestErrorText('jaeger', err));
    } finally {
      setTracesBusy(false);
    }
  };

  useEffect(() => {
    if (active && base && traces.length === 0 && !tracesBusy) {
      void fetchOtelTraces();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [active]);

  const selectedTrace = useMemo(
    () => traces.find((t) => t.traceID === selectedTraceId) ?? traces[0] ?? null,
    [selectedTraceId, traces],
  );

  const resolvedJaegerIframeUrl = useMemo(() => {
    if (!base) return '';
    return `${base}/search?service=${encodeURIComponent(otelService)}&lookback=1h&limit=20&uiEmbed=v0`;
  }, [base, otelService]);

  return (
    <div className="flex-1 flex flex-col gap-3 min-h-0">
      <div className="p-3 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-wrap items-center justify-between gap-2.5 text-xs shrink-0">
        <div className="flex flex-wrap items-center gap-2 mono-num">
          <span
            className={cn(
              'px-2 py-0.5 rounded border text-[10px]',
              otlpCompiled
                ? 'bg-emerald-500/15 border-emerald-500/35 text-emerald-300'
                : 'bg-zinc-900 border-zinc-800 text-zinc-500',
            )}
          >
            otlp 编译项: {otlpCompiled ? '● 已开启' : '○ 未开启'}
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
          {!base && <span role="alert" className="text-amber-400">请输入有效的 Jaeger 地址</span>}
          <Button size="xs" variant="outline" disabled={!base} onClick={onSaveUrls}>保存地址</Button>
          <Button size="xs" variant="primary" disabled={!base || tracesBusy} onClick={() => void fetchOtelTraces()}>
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
          {resolvedJaegerIframeUrl ? (
            <a
              href={resolvedJaegerIframeUrl}
              target="_blank"
              rel="noreferrer"
              className="h-7 px-2.5 rounded border border-zinc-700 bg-zinc-900 text-zinc-200 hover:bg-zinc-800 flex items-center gap-1 text-xs"
            >
              <span>Jaeger</span>
              <ExternalLink className="w-3 h-3" />
            </a>
          ) : (
            <span className="h-7 px-2.5 rounded border border-zinc-800 bg-zinc-950 text-zinc-500 flex items-center gap-1 text-xs">
              <span>Jaeger</span>
              <ExternalLink className="w-3 h-3" />
            </span>
          )}
        </div>
      </div>

      {otelMode === 'jaeger_iframe' ? (
        resolvedJaegerIframeUrl ? (
          <iframe
            src={resolvedJaegerIframeUrl}
            title="Jaeger OpenTelemetry Embedded UI"
            className="flex-1 w-full min-h-0 rounded-xl border border-zinc-800 bg-zinc-950"
          />
        ) : (
          <div className="flex-1 w-full min-h-0 rounded-xl border border-zinc-800 bg-zinc-950 flex items-center justify-center text-xs text-zinc-500 px-6 text-center">
            请输入有效的 http:// 或 https:// Jaeger 地址（不允许内嵌凭据或其他协议）
          </div>
        )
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
    </div>
  );
}
