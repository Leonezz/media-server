import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  Copy,
  Cpu,
  ExternalLink,
  Flame,
  Maximize2,
  Minimize2,
  Play,
} from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { requestErrorText } from '@/core/request-error';
import { ringSeriesStore } from '@/core/ring-series';
import { useStudioStore } from '@/core/store';
import { useActiveApiClient } from '@/core/telemetry-poller';
import type { CpuProfileReport } from '@/types/observability';
import { cn, formatTimeClock } from '@/lib/utils';
import { CpuOverheadCards } from './profiler/CpuOverheadCards';
import {
  cpuSupport,
  FIREFOX_PROFILER_EMBED_URL,
  injectFirefoxProfileToWindow,
} from './profiler/firefox-bridge';
import {
  ProfilerBreakdownView,
  ProfilerExportBar,
  ProfilerFunctionsTable,
} from './profiler/ProfilerReportViews';

export function CpuProfilerPanel() {
  const client = useActiveApiClient();
  const overview = useStudioStore((s) => s.overview);
  const serverInfo = useStudioStore((s) => s.serverInfo);
  const streams = useStudioStore((s) => s.streams);

  const [, setRingTick] = useState(0);
  const [durationSec, setDurationSec] = useState<3 | 5 | 10 | 20>(5);
  const [freqHz, setFreqHz] = useState<99 | 199 | 499>(99);
  const [capturing, setCapturing] = useState(false);
  const [remainSec, setRemainSec] = useState(0);
  const [profileErr, setProfileErr] = useState<string | null>(null);
  const [report, setReport] = useState<CpuProfileReport | null>(null);
  const [subView, setSubView] = useState<'firefox' | 'flamegraph' | 'breakdown' | 'functions'>(
    'flamegraph',
  );
  const [fullscreen, setFullscreen] = useState(false);
  const [fxReady, setFxReady] = useState(false);
  const [fxIframeNonce, setFxIframeNonce] = useState(0);
  const [copiedCmd, setCopiedCmd] = useState(false);

  const fxIframeRef = useRef<HTMLIFrameElement | null>(null);
  const captureRef = useRef<AbortController | null>(null);
  const stopPopup = useRef<(() => void) | null>(null);

  useEffect(() => () => {
    captureRef.current?.abort();
    stopPopup.current?.();
  }, []);

  useEffect(() => {
    return ringSeriesStore.subscribe(() => setRingTick((v) => v + 1));
  }, []);

  useEffect(() => {
    if (!fullscreen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setFullscreen(false);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [fullscreen]);

  const svgBlobUrl = useMemo(() => {
    if (!report?.flamegraph_svg) return null;
    const blob = new Blob([report.flamegraph_svg], { type: 'image/svg+xml;charset=utf-8' });
    return URL.createObjectURL(blob);
  }, [report?.flamegraph_svg]);

  useEffect(() => {
    return () => {
      if (svgBlobUrl) URL.revokeObjectURL(svgBlobUrl);
    };
  }, [svgBlobUrl]);

  useEffect(() => {
    if (subView !== 'firefox' || !report?.firefox_profile) return;
    const iframeEl = fxIframeRef.current;
    if (!iframeEl?.contentWindow) return;
    setFxReady(false);
    return injectFirefoxProfileToWindow(iframeEl.contentWindow, report.firefox_profile, () => {
      setFxReady(true);
    });
  }, [fxIframeNonce, fullscreen, report?.captured_at_unix_ms, report?.firefox_profile, subView]);

  const openInFirefoxProfilerTab = useCallback(() => {
    if (!report?.firefox_profile) return;
    const popup = window.open(FIREFOX_PROFILER_EMBED_URL, '_blank');
    if (popup) {
      stopPopup.current?.();
      stopPopup.current = injectFirefoxProfileToWindow(popup, report.firefox_profile);
    }
  }, [report?.firefox_profile]);

  const caps = serverInfo?.capabilities;
  const cpuSnap = overview?.cpu ?? null;
  const { statsEnabled, profileEnabled, profileLabel, buildCommand } = cpuSupport(caps, !!cpuSnap);

  const activeStreamsCount = useMemo(
    () => streams.filter((s) => s.lifecycle.state === 'active').length,
    [streams],
  );

  const globalSeries = useMemo(() => {
    const gRing = ringSeriesStore.get('overview:global');
    return gRing ? gRing.exportSeries(300) : { timestamps: [], metrics: {} };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [overview, ringSeriesStore.version]);

  const totalThroughputMbps = useMemo(() => {
    const inArr = globalSeries.metrics.in_kbps ?? [];
    const outArr = globalSeries.metrics.out_kbps ?? [];
    const lastIn = inArr.length > 0 ? (inArr[inArr.length - 1] ?? 0) : 0;
    const lastOut = outArr.length > 0 ? (outArr[outArr.length - 1] ?? 0) : 0;
    return (lastIn + lastOut) / 1000;
  }, [globalSeries]);

  const runCapture = async () => {
    if (!profileEnabled || captureRef.current) return;
    const controller = new AbortController();
    captureRef.current = controller;
    const { signal } = controller;
    setCapturing(true);
    setProfileErr(null);
    setRemainSec(durationSec);
    const countdown = window.setInterval(() => {
      setRemainSec((s) => Math.max(0, s - 1));
    }, 1000);
    const stopCountdown = () => window.clearInterval(countdown);
    signal.addEventListener('abort', stopCountdown, { once: true });

    try {
      const res = await client.captureCpuProfile(durationSec, freqHz, signal);
      if (signal.aborted) return;
      setReport(res);
      setFxIframeNonce((n) => n + 1);
      if (res.idle) {
        setSubView('breakdown');
      } else if (subView === 'breakdown' || subView === 'functions') {
        setSubView('flamegraph');
      }
    } catch (err) {
      if (!signal.aborted) setProfileErr(requestErrorText('profile', err));
    } finally {
      stopCountdown();
      captureRef.current = null;
      if (!signal.aborted) {
        setCapturing(false);
        setRemainSec(0);
      }
    }
  };

  return (
    <div className="space-y-3.5 text-xs">
      <div className="p-3.5 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-wrap items-center justify-between gap-3">
        <div className="space-y-1">
          <div className="flex flex-wrap items-center gap-2">
            <Cpu className="w-4 h-4 text-sky-400" />
            <span className="font-semibold text-zinc-100">
              CPU 与内存统计及调用栈采样
            </span>
            <span
              className={cn(
                'px-2 py-0.5 rounded border text-[10px] mono-num',
                statsEnabled
                  ? 'bg-emerald-500/15 border-emerald-500/35 text-emerald-300'
                  : 'bg-zinc-900 border-zinc-800 text-zinc-500',
              )}
            >
              CPU 与内存统计 {statsEnabled ? '● 可用' : '○ 暂不可用'}
            </span>
            <span
              className={cn(
                'px-2 py-0.5 rounded border text-[10px] mono-num',
                profileEnabled
                  ? 'bg-sky-500/15 border-sky-500/35 text-sky-300'
                  : 'bg-zinc-900 border-zinc-800 text-zinc-500',
              )}
            >
              调用栈采样 {profileEnabled ? '●' : '○'} {profileLabel}
            </span>
          </div>
          <p className="text-[11px] text-zinc-400">
            {profileEnabled
              ? '通过授权后可生成 SVG 火焰图，或导出 Firefox Profiler 和 Speedscope 报告。'
              : 'CPU 和内存统计可以独立于调用栈采样使用。'}
          </p>
        </div>

        {buildCommand && (
          <div className="flex items-center gap-2">
            <code className="hidden xl:block px-2.5 py-1 rounded bg-zinc-950 border border-zinc-800 text-[10px] text-amber-200/90 mono-num">
              {buildCommand}
            </code>
            <Button
              size="xs"
              variant="outline"
              onClick={() => {
                void navigator.clipboard.writeText(buildCommand);
                setCopiedCmd(true);
                window.setTimeout(() => setCopiedCmd(false), 1500);
              }}
            >
              {copiedCmd ? <Check className="w-3 h-3 text-emerald-400" /> : <Copy className="w-3 h-3" />}
              <span>{copiedCmd ? '已复制编译命令' : '复制编译命令'}</span>
            </Button>
          </div>
        )}
      </div>

      <CpuOverheadCards
        cpuSnap={statsEnabled ? cpuSnap : null}
        statsEnabled={statsEnabled}
        activeStreamsCount={activeStreamsCount}
        totalThroughputMbps={totalThroughputMbps}
        globalSeries={globalSeries}
      />

      <div
        className={cn(
          'rounded-xl bg-[#111114] border border-zinc-800/90 space-y-3',
          fullscreen
            ? 'fixed inset-2.5 z-50 p-4 flex flex-col shadow-2xl border-sky-500/40 bg-zinc-950'
            : 'p-4',
        )}
      >
        <div className="flex flex-wrap items-center justify-between gap-3 shrink-0">
          <div className="flex items-center gap-2">
            <Flame className="w-4 h-4 text-orange-400" />
            <div>
              <div className="font-semibold text-zinc-100">
                按需 CPU 调用栈采样与火焰图 (`GET /debug/pprof/profile`)
              </div>
              <div className="text-[11px] text-zinc-400">
                {profileEnabled ? '采样时会合并不同工作线程中相同的调用栈。' : profileLabel}
              </div>
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <div className="flex items-center gap-1 bg-zinc-950 border border-zinc-800 rounded p-0.5 mono-num">
              {([3, 5, 10, 20] as const).map((sec) => (
                <button
                  key={sec}
                  type="button"
                  disabled={capturing || !profileEnabled}
                  onClick={() => setDurationSec(sec)}
                  className={cn(
                    'px-2 py-0.5 rounded text-[11px] cursor-pointer',
                    durationSec === sec ? 'bg-zinc-800 text-zinc-100' : 'text-zinc-400',
                  )}
                >
                  {sec}s
                </button>
              ))}
            </div>

            <select
              value={freqHz}
              disabled={capturing || !profileEnabled}
              onChange={(e) => setFreqHz(Number(e.target.value) as 99 | 199 | 499)}
              className="h-7 px-2 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num"
            >
              <option value={99}>99 Hz (低开销推荐)</option>
              <option value={199}>199 Hz (高精度)</option>
              <option value={499}>499 Hz (深度剖析)</option>
            </select>

            <Button
              size="sm"
              variant="primary"
              disabled={capturing || !profileEnabled}
              onClick={() => void runCapture()}
            >
              <Play className="w-3.5 h-3.5" />
              <span>
                {capturing ? `正在采样 (${remainSec}s)…` : `采集 ${durationSec}s CPU 火焰图`}
              </span>
            </Button>

            {report && !report.idle && (
              <Button
                size="sm"
                variant="outline"
                onClick={() => setFullscreen((v) => !v)}
                title={fullscreen ? '退出全屏 (ESC)' : '全屏放大查看火焰图 / Firefox Profiler'}
              >
                {fullscreen ? (
                  <>
                    <Minimize2 className="w-3.5 h-3.5 text-sky-300" />
                    <span>退出全屏</span>
                  </>
                ) : (
                  <>
                    <Maximize2 className="w-3.5 h-3.5 text-sky-300" />
                    <span>全屏展开</span>
                  </>
                )}
              </Button>
            )}
          </div>
        </div>

        {capturing && (
          <div className="space-y-1.5 shrink-0">
            <div className="h-1.5 w-full rounded-full bg-zinc-900 overflow-hidden">
              <div
                style={{
                  width: `${Math.min(100, ((durationSec - remainSec) / durationSec) * 100)}%`,
                }}
                className="h-full bg-sky-500 transition-all duration-500"
              />
            </div>
            <div className="text-[11px] text-sky-300 mono-num">
              正在通过 SIGPROF @ {freqHz}Hz 采样活跃线程寄存器栈… 此时保持推拉流负载可捕获最完整热点
            </div>
          </div>
        )}

        {profileErr && (
          <div className="p-3 rounded-lg bg-rose-500/15 border border-rose-500/40 text-rose-200 mono-num text-[11px] shrink-0">
            {profileErr}
          </div>
        )}

        {report && (
          <div className={cn('space-y-3 pt-1', fullscreen && 'flex-1 flex flex-col min-h-0')}>
            <div className="flex flex-wrap items-center justify-between gap-2 pb-2 border-b border-zinc-800/80 shrink-0">
              <div className="flex flex-wrap items-center gap-3 text-[11px] text-zinc-400 mono-num">
                <span>采集: {formatTimeClock(report.captured_at_unix_ms)}</span>
                <span>
                  {(report.duration_ms / 1000).toFixed(2)}s @ {report.frequency_hz}Hz
                </span>
                <span className="text-emerald-300 font-semibold">
                  活跃样本: {report.total_samples.toLocaleString()}
                </span>
                {report.cpu_after && (
                  <span>采样期 CPU: {report.cpu_after.total_cpu_pct.toFixed(1)}%</span>
                )}
              </div>

              <ProfilerExportBar report={report} onOpenFirefoxTab={openInFirefoxProfilerTab} />
            </div>

            <div className="flex flex-wrap items-center justify-between gap-2 shrink-0">
              <div className="flex p-0.5 rounded bg-zinc-950 border border-zinc-800 text-[11px]">
                {(
                  [
                    ['flamegraph', '全宽交互火焰图 (SVG)'],
                    ['firefox', 'Firefox Profiler 内嵌分析器'],
                    ['breakdown', '子系统与线程归因'],
                    ['functions', `Top 热点函数 (${report.top_functions.length})`],
                  ] as const
                ).map(([k, label]) => (
                  <button
                    key={k}
                    type="button"
                    onClick={() => setSubView(k)}
                    className={cn(
                      'px-2.5 py-1 rounded cursor-pointer transition',
                      subView === k
                        ? 'bg-sky-500/20 text-sky-300 font-medium border border-sky-500/30'
                        : 'text-zinc-400 hover:text-zinc-200',
                    )}
                  >
                    {label}
                  </button>
                ))}
              </div>

              {subView === 'flamegraph' && svgBlobUrl && (
                <div className="flex items-center gap-3 text-[11px] text-zinc-400">
                  <span>单击任意横条放大子树 · 左上 Reset Zoom 复位 · 右上 Search 正则高亮</span>
                  <a
                    href={svgBlobUrl}
                    download="yams-cpu-flamegraph.svg"
                    className="text-sky-400 hover:underline flex items-center gap-1 shrink-0"
                  >
                    <span>下载原尺寸 SVG</span>
                    <ExternalLink className="w-3 h-3" />
                  </a>
                </div>
              )}

              {subView === 'firefox' && (
                <div className="flex items-center gap-3 text-[11px] text-zinc-400">
                  <span className={fxReady ? 'text-emerald-400' : 'text-amber-300'}>
                    {fxReady
                      ? '● 已通过 postMessage 注入当前剖析包（支持 Call Tree / Flame Graph / 倒置栈 / 线程时间轴）'
                      : '正在连接 profiler.firefox.com 并注入剖析数据…'}
                  </span>
                </div>
              )}
            </div>

            {report.idle ? (
              <div className="p-6 rounded-lg bg-zinc-950 border border-zinc-800 text-center text-zinc-400">
                采样窗口内捕获到 <b className="text-zinc-200">0</b> 个活跃 CPU 样本（`yam_server` 处于空闲态，消耗 0% CPU）。请先发起推拉流后再次点击采集！
              </div>
            ) : (
              <>
                {subView === 'flamegraph' && svgBlobUrl && (
                  <iframe
                    key={svgBlobUrl}
                    title="YAMS Full-Width Interactive CPU Flamegraph"
                    src={svgBlobUrl}
                    sandbox="allow-scripts"
                    className={cn(
                      'w-full rounded-lg border border-zinc-800 bg-[#eeeeee]',
                      fullscreen ? 'flex-1 min-h-0' : 'h-[680px]',
                    )}
                  />
                )}

                {subView === 'firefox' && report.firefox_profile && (
                  <iframe
                    key={`fx-${fxIframeNonce}`}
                    ref={fxIframeRef}
                    title="Embedded Mozilla Firefox Profiler"
                    src={FIREFOX_PROFILER_EMBED_URL}
                    className={cn(
                      'w-full rounded-lg border border-zinc-800 bg-zinc-950',
                      fullscreen ? 'flex-1 min-h-0' : 'h-[720px]',
                    )}
                  />
                )}

                {subView === 'breakdown' && <ProfilerBreakdownView report={report} />}

                {subView === 'functions' && <ProfilerFunctionsTable report={report} />}
              </>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
