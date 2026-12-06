import { useMemo, useState } from 'react';
import { Download, ExternalLink, Search } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import type { CpuProfileReport } from '@/types/observability';
import { downloadBlob, MODULE_COLORS } from './firefox-bridge';

export function ProfilerExportBar({
  report,
  onOpenFirefoxTab,
}: {
  report: CpuProfileReport;
  onOpenFirefoxTab: () => void;
}) {
  if (report.idle) return null;
  const ts = report.captured_at_unix_ms;
  return (
    <div className="flex flex-wrap items-center gap-1.5">
      {report.firefox_profile && (
        <>
          <Button
            size="xs"
            variant="secondary"
            onClick={onOpenFirefoxTab}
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
}

export function ProfilerBreakdownView({ report }: { report: CpuProfileReport }) {
  return (
    <div className="grid grid-cols-1 lg:grid-cols-12 gap-3.5 overflow-y-auto">
      <div className="lg:col-span-7 p-3.5 rounded-lg bg-zinc-950 border border-zinc-800 space-y-2.5">
        <div className="font-semibold text-zinc-200">YAMS 子系统 / 协议栈 CPU 占比归因</div>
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

      <div className="lg:col-span-5 p-3.5 rounded-lg bg-zinc-950 border border-zinc-800 space-y-2.5">
        <div className="font-semibold text-zinc-200">Tokio 工作线程 CPU 负载分布</div>
        <div className="space-y-2 mono-num">
          {report.thread_breakdown.slice(0, 12).map((t) => (
            <div key={t.thread_name} className="space-y-1">
              <div className="flex items-center justify-between text-[11px]">
                <span className="text-sky-300 truncate">{t.thread_name}</span>
                <span className="text-zinc-300">
                  <b>{t.pct.toFixed(1)}%</b> <span className="text-zinc-500">({t.samples})</span>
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
  );
}

export function ProfilerFunctionsTable({ report }: { report: CpuProfileReport }) {
  const [fnFilter, setFnFilter] = useState('');
  const filteredFunctions = useMemo(() => {
    const q = fnFilter.trim().toLowerCase();
    if (!q) return report.top_functions;
    return report.top_functions.filter(
      (f) => f.symbol.toLowerCase().includes(q) || f.module.toLowerCase().includes(q),
    );
  }, [fnFilter, report]);

  return (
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
  );
}
