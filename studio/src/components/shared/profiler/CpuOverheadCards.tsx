import { InteractiveSeriesChart } from '@/components/shared/TelemetryWidgets';
import type { CpuOverheadSnapshot } from '@/types/observability';

export function CpuOverheadCards({
  cpuSnap,
  statsEnabled,
  activeStreamsCount,
  totalThroughputMbps,
  globalSeries,
}: {
  cpuSnap: CpuOverheadSnapshot | null;
  statsEnabled: boolean;
  activeStreamsCount: number;
  totalThroughputMbps: number;
  globalSeries: { timestamps: number[]; metrics: Record<string, (number | null)[]> };
}) {
  if (!cpuSnap) {
    return (
      <div className="p-4 rounded-xl bg-zinc-950/70 border border-dashed border-zinc-800 text-zinc-400">
        {statsEnabled ? '暂未收到进程 CPU 和内存统计样本。' : '当前实例暂未提供进程 CPU 和内存统计。'}
      </div>
    );
  }

  const userShareWidth =
    cpuSnap.total_cpu_pct > 0
      ? Math.min(100, (cpuSnap.user_cpu_pct / cpuSnap.total_cpu_pct) * 100)
      : 50;

  return (
    <>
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
    </>
  );
}
