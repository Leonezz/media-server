import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  Copy,
  Cpu,
  Download,
  ExternalLink,
  Flame,
  Maximize2,
  Minimize2,
  Play,
  Search,
} from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { InteractiveSeriesChart } from '@/components/shared/TelemetryWidgets';
import { ringSeriesStore } from '@/core/ring-series';
import { useStudioStore } from '@/core/store';
import { useActiveApiClient } from '@/core/telemetry-poller';
import type { CpuProfileReport } from '@/types/observability';
import { cn, formatTimeClock } from '@/lib/utils';

const BUILD_CMD =
  'RUSTFLAGS="-C force-frame-pointers=yes" cargo build --profile profiling --features cpu-profiling';

const FIREFOX_PROFILER_ORIGIN = 'https://profiler.firefox.com';
const FIREFOX_PROFILER_EMBED_URL = 'https://profiler.firefox.com/from-post-message/';

const MODULE_COLORS: Record<string, string> = {
  crypto: '#f43f5e',
  webrtc: '#38bdf8',
  rtp: '#22d3ee',
  rtsp: '#a78bfa',
  rtmp: '#fb923c',
  http: '#2dd4bf',
  streamcenter: '#10b981',
  codec: '#f59e0b',
  ice_turn: '#e879f9',
  observability: '#818cf8',
  tokio: '#60a5fa',
  sys: '#71717a',
};

/**
 * Performs the official Firefox Profiler `/from-post-message/` handshake
 * (`ready:request` -> `ready:response` -> `inject-profile`) against an iframe or popup window.
 */
function injectFirefoxProfileToWindow(
  targetWin: Window,
  profile: Record<string, unknown>,
  onDone?: () => void,
): () => void {
  let injected = false;
  let attempts = 0;

  const onMessage = (ev: MessageEvent) => {
    if (ev.origin !== FIREFOX_PROFILER_ORIGIN) return;
    if (ev.source !== targetWin) return;
    if (ev.data && ev.data.name === 'ready:response' && !injected) {
      injected = true;
      window.clearInterval(pollTimer);
      window.removeEventListener('message', onMessage);
      targetWin.postMessage({ name: 'inject-profile', profile }, FIREFOX_PROFILER_ORIGIN);
      onDone?.();
    }
  };

  window.addEventListener('message', onMessage);

  const pollTimer = window.setInterval(() => {
    if (injected || attempts > 80) {
      window.clearInterval(pollTimer);
      window.removeEventListener('message', onMessage);
      return;
    }
    attempts += 1;
    try {
      targetWin.postMessage({ name: 'ready:request' }, FIREFOX_PROFILER_ORIGIN);
    } catch {
      // target still navigating
    }
  }, 150);

  return () => {
    window.clearInterval(pollTimer);
    window.removeEventListener('message', onMessage);
  };
}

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
  const [fnFilter, setFnFilter] = useState('');
  const [copiedCmd, setCopiedCmd] = useState(false);

  const fxIframeRef = useRef<HTMLIFrameElement | null>(null);

  useEffect(() => {
    return ringSeriesStore.subscribe(() => setRingTick((v) => v + 1));
  }, []);

  // ESC exits fullscreen flamegraph/profiler modal
  useEffect(() => {
    if (!fullscreen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setFullscreen(false);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [fullscreen]);

  // Create real `image/svg+xml` Blob URL so Inferno's fluid SVG (`width="100%"` + `<![CDATA[...]]>`)
  // stretches across 100% of the viewport width instead of collapsing to HTML's 300px fallback.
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

  // Inject captured profile into embedded Firefox Profiler iframe via `postMessage`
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
      injectFirefoxProfileToWindow(popup, report.firefox_profile);
    }
  }, [report?.firefox_profile]);

  const caps = serverInfo?.capabilities;
  const cpuSnap = overview?.cpu ?? null;
  const cpuStatsEnabled = Boolean(caps?.cpu_stats || cpuSnap);
  const cpuProfEnabled = Boolean(caps?.cpu_profiling);

  const activeStreamsCount = useMemo(
    () => streams.filter((s) => s.lifecycle.state === 'active').length,
    [streams],
  );

  const globalSeries = useMemo(() => {
    const gRing = ringSeriesStore.get('overview:global');
    return gRing ? gRing.exportSeries(300) : { timestamps: [], metrics: {} };
  }, [overview, ringSeriesStore.version]);

  const totalThroughputMbps = useMemo(() => {
    const inArr = globalSeries.metrics.in_kbps ?? [];
    const outArr = globalSeries.metrics.out_kbps ?? [];
    const lastIn = inArr.length > 0 ? (inArr[inArr.length - 1] ?? 0) : 0;
    const lastOut = outArr.length > 0 ? (outArr[outArr.length - 1] ?? 0) : 0;
    return (lastIn + lastOut) / 1000;
  }, [globalSeries]);

  const runCapture = async () => {
    setCapturing(true);
    setProfileErr(null);
    setRemainSec(durationSec);
    const countdown = window.setInterval(() => {
      setRemainSec((s) => Math.max(0, s - 1));
    }, 1000);

    try {
      const res = await client.captureCpuProfile(durationSec, freqHz);
      setReport(res);
      setFxIframeNonce((n) => n + 1);
      if (res.idle) {
        setSubView('breakdown');
      } else if (subView === 'breakdown' || subView === 'functions') {
        setSubView('flamegraph');
      }
    } catch (err) {
      setProfileErr(err instanceof Error ? err.message : String(err));
    } finally {
      window.clearInterval(countdown);
      setCapturing(false);
      setRemainSec(0);
    }
  };

  const downloadBlob = (filename: string, content: string, mime: string) => {
    const blob = new Blob([content], { type: mime });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = filename;
    a.click();
    URL.revokeObjectURL(url);
  };

  const filteredFunctions = useMemo(() => {
    if (!report) return [];
    const q = fnFilter.trim().toLowerCase();
    if (!q) return report.top_functions;
    return report.top_functions.filter(
      (f) => f.symbol.toLowerCase().includes(q) || f.module.toLowerCase().includes(q),
    );
  }, [fnFilter, report]);

  const userShareWidth =
    cpuSnap && cpuSnap.total_cpu_pct > 0
      ? Math.min(100, (cpuSnap.user_cpu_pct / cpuSnap.total_cpu_pct) * 100)
      : 50;

  const renderExportButtons = () => {
    if (!report || report.idle) return null;
    const ts = report.captured_at_unix_ms;
    return (
      <div className="flex flex-wrap items-center gap-1.5">
        {report.firefox_profile && (
          <>
            <Button
              size="xs"
              variant="secondary"
              onClick={openInFirefoxProfilerTab}
              title="在新浏览器标签页打开 profiler.firefox.com 并通过 postMessage 自动注入当前剖析数据"
            >
              <ExternalLink className="w-3 h-3 text-orange-300" />
              <span>在 Firefox Profiler 打开</span>
            </Button>
            <Button
              size="xs"
              variant="outline"
              onClick={() =>
                downloadBlob(
                  `yams-firefox-profile-${ts}.json`,
                  JSON.stringify(report.firefox_profile),
                  'application/json',
                )
              }
              title="导出 Mozilla Firefox Profiler 原生 Processed Profile JSON 文件"
            >
              <Download className="w-3 h-3 text-orange-300" />
              <span>导出 Firefox JSON</span>
            </Button>
          </>
        )}

        {report.flamegraph_svg && (
          <Button
            size="xs"
            variant="outline"
            onClick={() =>
              downloadBlob(
                `yams-flamegraph-${ts}.svg`,
                report.flamegraph_svg,
                'image/svg+xml;charset=utf-8',
              )
            }
          >
            <Download className="w-3 h-3 text-emerald-300" />
            <span>导出 SVG 火焰图</span>
          </Button>
        )}

        <Button
          size="xs"
          variant="outline"
          onClick={() =>
            downloadBlob(`yams-stacks-${ts}.folded`, report.folded_stacks, 'text/plain;charset=utf-8')
          }
          title="兼容 Speedscope (speedscope.app) / Grafana Pyroscope / FlameGraph"
        >
          <Download className="w-3 h-3 text-sky-300" />
          <span>导出 Folded 栈</span>
        </Button>

        <Button
          size="xs"
          variant="outline"
          onClick={() =>
            downloadBlob(
              `yams-cpu-report-${ts}.json`,
              JSON.stringify(report, null, 2),
              'application/json',
            )
          }
        >
          <Download className="w-3 h-3" />
          <span>导出完整报告</span>
        </Button>
      </div>
    );
  };

  return (
    <div className="space-y-3.5 text-xs">
      {/* 1. Feature Flag & Compile-Time Capability Header */}
      <div className="p-3.5 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-wrap items-center justify-between gap-3">
        <div className="space-y-1">
          <div className="flex flex-wrap items-center gap-2">
            <Cpu className="w-4 h-4 text-sky-400" />
            <span className="font-semibold text-zinc-100">
              编译期可选 CPU 开销遥测与 Firefox Profiler / 火焰图剖析
            </span>
            <span
              className={cn(
                'px-2 py-0.5 rounded border text-[10px] mono-num',
                cpuStatsEnabled
                  ? 'bg-emerald-500/15 border-emerald-500/35 text-emerald-300'
                  : 'bg-zinc-900 border-zinc-800 text-zinc-500',
              )}
            >
              cpu-stats: {cpuStatsEnabled ? '● 已编译开启' : '○ 未开启'}
            </span>
            <span
              className={cn(
                'px-2 py-0.5 rounded border text-[10px] mono-num',
                cpuProfEnabled
                  ? 'bg-sky-500/15 border-sky-500/35 text-sky-300'
                  : 'bg-zinc-900 border-zinc-800 text-zinc-500',
              )}
            >
              cpu-profiling (pprof + fxprof): {cpuProfEnabled ? '● 已编译开启' : '○ 未开启'}
            </span>
          </div>
          <p className="text-[11px] text-zinc-400">
            支持全宽流体交互 SVG 火焰图、直接内嵌或导出{' '}
            <code className="text-orange-300 mono-num">profiler.firefox.com</code> 原生多色分类格式，以及 Speedscope 折叠栈导出
          </p>
        </div>

        <div className="flex items-center gap-2">
          <code className="hidden xl:block px-2.5 py-1 rounded bg-zinc-950 border border-zinc-800 text-[10px] text-amber-200/90 mono-num">
            {BUILD_CMD}
          </code>
          <Button
            size="xs"
            variant="outline"
            onClick={() => {
              void navigator.clipboard.writeText(BUILD_CMD);
              setCopiedCmd(true);
              window.setTimeout(() => setCopiedCmd(false), 1500);
            }}
          >
            {copiedCmd ? <Check className="w-3 h-3 text-emerald-400" /> : <Copy className="w-3 h-3" />}
            <span>{copiedCmd ? '已复制编译命令' : '复制编译命令'}</span>
          </Button>
        </div>
      </div>

      {/* 2. Real-Time Process CPU & Memory Overhead Cards */}
      {cpuSnap ? (
        <div className="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-6 gap-2.5">
          <div className="p-3 rounded-xl bg-[#111114] border border-zinc-800/90">
            <div className="text-[11px] text-zinc-400">进程总 CPU 开销</div>
            <div className="text-lg font-bold text-emerald-400 mono-num mt-0.5">
              {cpuSnap.total_cpu_pct.toFixed(1)}%
            </div>
            <div className="text-[10px] text-zinc-500 mono-num mt-0.5">
              整机归一 {cpuSnap.normalized_cpu_pct.toFixed(2)}% ({cpuSnap.logical_cores} 核)
            </div>
          </div>

          <div className="p-3 rounded-xl bg-[#111114] border border-zinc-800/90">
            <div className="text-[11px] text-zinc-400">用户态 vs 内核态</div>
            <div className="text-sm font-bold text-zinc-100 mono-num mt-1 flex items-center justify-between">
              <span className="text-sky-300">U {cpuSnap.user_cpu_pct.toFixed(1)}%</span>
              <span className="text-amber-300">S {cpuSnap.system_cpu_pct.toFixed(1)}%</span>
            </div>
            <div className="h-1.5 rounded-full bg-zinc-900 overflow-hidden flex mt-1.5">
              <div style={{ width: `${userShareWidth}%` }} className="bg-sky-400 h-full" />
              <div style={{ width: `${100 - userShareWidth}%` }} className="bg-amber-400 h-full" />
            </div>
          </div>

          <div className="p-3 rounded-xl bg-[#111114] border border-zinc-800/90">
            <div className="text-[11px] text-zinc-400">单路流均摊 CPU</div>
            <div className="text-lg font-bold text-zinc-100 mono-num mt-0.5">
              {activeStreamsCount > 0
                ? `${(cpuSnap.total_cpu_pct / activeStreamsCount).toFixed(2)}%`
                : '-'}
            </div>
            <div className="text-[10px] text-zinc-500 mono-num mt-0.5">
              当前活跃 {activeStreamsCount} 路流
            </div>
          </div>

          <div className="p-3 rounded-xl bg-[#111114] border border-zinc-800/90">
            <div className="text-[11px] text-zinc-400">百兆吞吐 CPU 成本</div>
            <div className="text-lg font-bold text-cyan-300 mono-num mt-0.5">
              {totalThroughputMbps >= 0.1
                ? `${((cpuSnap.total_cpu_pct / totalThroughputMbps) * 100).toFixed(1)}%`
                : '-'}
            </div>
            <div className="text-[10px] text-zinc-500 mono-num mt-0.5">
              每 100Mbps · 当前 {totalThroughputMbps.toFixed(2)} Mbps
            </div>
          </div>

          <div className="p-3 rounded-xl bg-[#111114] border border-zinc-800/90">
            <div className="text-[11px] text-zinc-400">常驻内存 RSS / 线程</div>
            <div className="text-lg font-bold text-purple-300 mono-num mt-0.5">
              {(cpuSnap.rss_bytes / (1024 * 1024)).toFixed(1)} MiB
            </div>
            <div className="text-[10px] text-zinc-500 mono-num mt-0.5">
              峰值 {(cpuSnap.peak_rss_bytes / (1024 * 1024)).toFixed(1)}M ·{' '}
              {cpuSnap.thread_count > 0 ? `${cpuSnap.thread_count} 线程` : '多线程'}
            </div>
          </div>

          <div className="p-3 rounded-xl bg-[#111114] border border-zinc-800/90">
            <div className="text-[11px] text-zinc-400">OS 上下文切换</div>
            <div className="text-lg font-bold text-zinc-100 mono-num mt-0.5">
              {Math.round(cpuSnap.voluntary_csw_per_sec)}/s
            </div>
            <div className="text-[10px] text-zinc-500 mono-num mt-0.5">
              抢占切换 {cpuSnap.involuntary_csw_per_sec.toFixed(1)}/s
            </div>
          </div>
        </div>
      ) : (
        <div className="p-4 rounded-xl bg-zinc-950/70 border border-dashed border-zinc-800 text-zinc-400">
          当前连接的 `yam_server` 实例未开启 `cpu-stats` / `cpu-profiling` 编译选项。请使用上方命令重新编译启动。
        </div>
      )}

      {/* 3. Real-Time CPU Overhead Time-Series Chart */}
      {cpuSnap && (
        <InteractiveSeriesChart
          title="进程 CPU 开销实时曲线 — 用户态 (编码/SRTP) vs 内核态 (UDP/TCP 系统调用)"
          timestamps={globalSeries.timestamps}
          height={132}
          series={[
            {
              key: 'cpu_total',
              label: '总 CPU',
              color: '#10b981',
              unit: '%',
              values: globalSeries.metrics.cpu_total_pct ?? [],
              area: true,
            },
            {
              key: 'cpu_user',
              label: '用户态 CPU',
              color: '#38bdf8',
              unit: '%',
              values: globalSeries.metrics.cpu_user_pct ?? [],
            },
            {
              key: 'cpu_sys',
              label: '内核态 CPU',
              color: '#f59e0b',
              unit: '%',
              values: globalSeries.metrics.cpu_sys_pct ?? [],
              dashed: true,
            },
          ]}
        />
      )}

      {/* 4. On-Demand Profiler Workbench (Supports Normal & Fullscreen Modal Layout) */}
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
                已合并跨工作线程相同调用栈生成 100% 全宽火焰图，并原生生成 Mozilla Firefox Profiler 多色分类剖析包
              </div>
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <div className="flex items-center gap-1 bg-zinc-950 border border-zinc-800 rounded p-0.5 mono-num">
              {([3, 5, 10, 20] as const).map((sec) => (
                <button
                  key={sec}
                  type="button"
                  disabled={capturing}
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
              disabled={capturing}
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
              disabled={capturing || !cpuProfEnabled}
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
            {/* Summary Strip + Export Bar + Sub-View Switcher */}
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

              {renderExportButtons()}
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
                    target="_blank"
                    rel="noreferrer"
                    className="text-sky-400 hover:underline flex items-center gap-1 shrink-0"
                  >
                    <span>新标签原尺寸打开</span>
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

                {subView === 'breakdown' && (
                  <div className="grid grid-cols-1 lg:grid-cols-12 gap-3.5 overflow-y-auto">
                    {/* Module Attribution */}
                    <div className="lg:col-span-7 p-3.5 rounded-lg bg-zinc-950 border border-zinc-800 space-y-2.5">
                      <div className="font-semibold text-zinc-200">
                        YAMS 子系统 / 协议栈 CPU 占比归因
                      </div>
                      <div className="space-y-2 mono-num">
                        {report.module_breakdown.map((m) => {
                          const color = MODULE_COLORS[m.module] ?? '#38bdf8';
                          return (
                            <div key={m.module} className="space-y-1">
                              <div className="flex items-center justify-between text-[11px]">
                                <span className="text-zinc-200 font-sans">{m.label}</span>
                                <span className="text-zinc-300">
                                  <b>{m.pct.toFixed(1)}%</b>{' '}
                                  <span className="text-zinc-500">({m.samples} samples)</span>
                                </span>
                              </div>
                              <div className="h-2 rounded-full bg-zinc-900 overflow-hidden">
                                <div
                                  style={{
                                    width: `${Math.max(1.5, m.pct)}%`,
                                    backgroundColor: color,
                                  }}
                                  className="h-full rounded-full"
                                />
                              </div>
                            </div>
                          );
                        })}
                      </div>
                    </div>

                    {/* Worker Thread Load Balance */}
                    <div className="lg:col-span-5 p-3.5 rounded-lg bg-zinc-950 border border-zinc-800 space-y-2.5">
                      <div className="font-semibold text-zinc-200">
                        Tokio 工作线程 CPU 负载分布
                      </div>
                      <div className="space-y-2 mono-num">
                        {report.thread_breakdown.slice(0, 12).map((t) => (
                          <div key={t.thread_name} className="space-y-1">
                            <div className="flex items-center justify-between text-[11px]">
                              <span className="text-sky-300 truncate">{t.thread_name}</span>
                              <span className="text-zinc-300">
                                <b>{t.pct.toFixed(1)}%</b>{' '}
                                <span className="text-zinc-500">({t.samples})</span>
                              </span>
                            </div>
                            <div className="h-1.5 rounded-full bg-zinc-900 overflow-hidden">
                              <div
                                style={{ width: `${Math.max(1.5, t.pct)}%` }}
                                className="h-full rounded-full bg-sky-500/75"
                              />
                            </div>
                          </div>
                        ))}
                      </div>
                    </div>
                  </div>
                )}

                {subView === 'functions' && (
                  <div className="space-y-2 overflow-y-auto">
                    <div className="relative w-80 max-w-full">
                      <Search className="w-3.5 h-3.5 text-zinc-500 absolute left-2.5 top-1/2 -translate-y-1/2" />
                      <input
                        value={fnFilter}
                        onChange={(e) => setFnFilter(e.target.value)}
                        placeholder="过滤函数名或子系统 (如 aes, srtp, h264, session)…"
                        className="w-full h-7 pl-8 pr-2.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] text-zinc-200 mono-num focus:outline-none focus:border-sky-500"
                      />
                    </div>
                    <div className="rounded-lg border border-zinc-800 overflow-hidden">
                      <table className="w-full text-left border-collapse text-[11px] mono-num">
                        <thead>
                          <tr className="bg-zinc-950 text-zinc-400 border-b border-zinc-800">
                            <th className="py-2 px-2.5 w-24">Self CPU</th>
                            <th className="py-2 px-2.5 w-28">含子调用 Cum%</th>
                            <th className="py-2 px-2.5 w-24">归属模块</th>
                            <th className="py-2 px-2.5">Rust / 系统函数符号</th>
                          </tr>
                        </thead>
                        <tbody className="divide-y divide-zinc-800/70 bg-zinc-950/50">
                          {filteredFunctions.map((fn) => (
                            <tr key={fn.symbol} className="hover:bg-zinc-900/60">
                              <td className="py-1.5 px-2.5 text-orange-300 font-semibold">
                                {fn.self_pct.toFixed(1)}%{' '}
                                <span className="text-zinc-500 font-normal">({fn.self_samples})</span>
                              </td>
                              <td className="py-1.5 px-2.5 text-sky-300">
                                {fn.cumulative_pct.toFixed(1)}%{' '}
                                <span className="text-zinc-500">({fn.cumulative_samples})</span>
                              </td>
                              <td className="py-1.5 px-2.5">
                                <span className="px-1.5 py-0.5 rounded bg-zinc-900 border border-zinc-800 text-[10px] text-zinc-300">
                                  {fn.module}
                                </span>
                              </td>
                              <td className="py-1.5 px-2.5 text-zinc-200 break-all">{fn.symbol}</td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  </div>
                )}
              </>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
