import { useId, useState } from 'react';
import type { LatencyStats, StallStats } from '@/types/observability';
import { cn } from '@/lib/utils';

export function LatencyCard({
  title = '转发延迟',
  stats,
  warnMs,
  dangerMs,
}: {
  title?: string;
  stats: LatencyStats;
  warnMs?: number;
  dangerMs?: number;
}) {
  if (!stats.count) return <p className="text-xs text-zinc-400">{title} · 暂无样本</p>;
  // A GOP flush, RTP send, ICE probe and PLI recovery have different budgets.
  // Use a neutral scale unless this call site supplies an actual threshold.
  const level = dangerMs !== undefined && stats.p95_ms >= dangerMs ? 'danger'
    : warnMs !== undefined && stats.p95_ms >= warnMs ? 'warn'
    : warnMs !== undefined || dangerMs !== undefined ? 'ok' : 'measured';
  const colors = {
    danger: ['text-rose-400', 'bg-rose-500/40', 'bg-rose-400'],
    warn: ['text-amber-300', 'bg-amber-400/40', 'bg-amber-300'],
    ok: ['text-emerald-400', 'bg-emerald-500/40', 'bg-emerald-400'],
    measured: ['text-sky-300', 'bg-sky-600/30', 'bg-sky-200'],
  }[level];

  const scaleMax = Math.max(stats.max_ms, (dangerMs ?? warnMs ?? 0) * 1.25, 1);
  const minPct = Math.max(0, Math.min(98, (stats.min_ms / scaleMax) * 100));
  const avgPct = Math.max(minPct, Math.min(99, (stats.avg_ms / scaleMax) * 100));
  const p95Pct = Math.max(avgPct, Math.min(100, (stats.p95_ms / scaleMax) * 100));
  const warnPct = warnMs === undefined ? null : Math.min(100, (warnMs / scaleMax) * 100);

  return (
    <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2.5">
      <div className="flex items-center justify-between text-xs">
        <span className="font-semibold text-zinc-200">{title}</span>
        <span className="text-[11px] text-zinc-500 mono-num">
          样本: {stats.count.toLocaleString()}
        </span>
      </div>

      <div className="space-y-1">
        <div className="relative h-2.5 rounded-full bg-zinc-900 border border-zinc-800/90 overflow-hidden">
          {warnPct !== null && <div
            style={{ left: `${warnPct}%` }}
            title={`告警阈值 ${warnMs}ms`}
            className="absolute inset-y-0 w-px bg-amber-500/40"
          />}
          <div
            style={{
              left: `${minPct}%`,
              width: `${Math.max(2, p95Pct - minPct)}%`,
            }}
            className={cn(
              'absolute inset-y-0 rounded-full',
              colors[1],
            )}
          />
          <div
            style={{ left: `${avgPct}%` }}
            title={`均值 ${stats.avg_ms.toFixed(1)} ms`}
            className="absolute inset-y-0 w-1 bg-sky-400 rounded-full -translate-x-1/2"
          />
          <div
            style={{ left: `${p95Pct}%` }}
            title={`P95 ${stats.p95_ms.toFixed(1)} ms`}
            className={cn(
              'absolute inset-y-0 w-1.5 rounded-full -translate-x-1/2',
              colors[2],
            )}
          />
        </div>
      </div>

      <div className="grid grid-cols-4 gap-2 text-xs mono-num">
        <div>
          <div className="text-[11px] text-zinc-500">最新</div>
          <div className="text-zinc-200 mt-0.5">{stats.last_ms.toFixed(1)} ms</div>
        </div>
        <div>
          <div className="text-[11px] text-sky-400/90">均值</div>
          <div className="text-zinc-200 mt-0.5">{stats.avg_ms.toFixed(1)} ms</div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">P95</div>
          <div className={cn('font-semibold mt-0.5', colors[0])}>{stats.p95_ms.toFixed(1)} ms</div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">峰值</div>
          <div className="text-zinc-200 mt-0.5">{stats.max_ms.toFixed(1)} ms</div>
        </div>
      </div>
    </div>
  );
}

export function StallBar({
  label = '卡顿统计',
  stall,
}: {
  label?: string;
  stall?: StallStats;
}) {
  if (!stall) return <p className="text-xs text-zinc-400">{label} · 暂无视频节奏样本</p>;
  const isFreezing = stall.current_freeze_ms > 0;
  const ratioPct = (stall.stall_ratio_60s * 100).toFixed(1);
  const isWarn = !isFreezing && stall.stall_ratio_60s >= 0.01;

  return (
    <div
      className={cn(
        'px-3 py-2 rounded-lg border flex flex-wrap items-center justify-between gap-2 text-xs mono-num',
        isFreezing
          ? 'bg-rose-500/15 border-rose-500/50 text-rose-200'
          : isWarn
            ? 'bg-amber-500/10 border-amber-500/40 text-amber-200'
            : 'bg-zinc-950/80 border-zinc-800/90 text-zinc-300',
      )}
    >
      <div className="flex items-center gap-2">
        <span
          className={cn(
            'w-2 h-2 rounded-full',
            isFreezing ? 'bg-rose-500 animate-ping' : isWarn ? 'bg-amber-400' : 'bg-emerald-400',
          )}
        />
        <span className="font-sans font-medium">{label}</span>
        {isFreezing ? (
          <span className="font-semibold text-rose-300">正在冻结 {stall.current_freeze_ms} ms</span>
        ) : (
          <span className="text-emerald-400">流畅无冻结</span>
        )}
      </div>
      <div className="flex items-center gap-3 text-[11px] text-zinc-400">
        <span>60s 卡顿率: {ratioPct}%</span>
        <span>累计次数: {stall.stall_count}</span>
        <span>最大单次: {stall.max_stall_ms} ms</span>
      </div>
    </div>
  );
}

export function Sparkline({
  values,
  color = '#38bdf8',
  width = 116,
  height = 28,
  unit = '',
}: {
  values: number[];
  color?: string;
  width?: number;
  height?: number;
  unit?: string;
}) {
  const gradId = useId().replace(/:/g, '');
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);

  if (values.length < 2) {
    return (
      <svg width={width} height={height} className="opacity-40">
        <line
          x1={0}
          y1={height - 4}
          x2={width}
          y2={height - 4}
          stroke="#3f3f46"
          strokeDasharray="2 2"
        />
      </svg>
    );
  }
  const max = Math.max(...values, 1);
  const min = Math.min(...values, 0);
  const span = Math.max(max - min, 1);

  const coords = values.map((v, i) => {
    const x = (i / (values.length - 1)) * width;
    const y = height - 3 - ((v - min) / span) * (height - 7);
    return { x, y, v };
  });
  const pts = coords.map((c) => `${c.x.toFixed(1)},${c.y.toFixed(1)}`).join(' ');
  const areaPts = `0,${height - 2} ${pts} ${width},${height - 2}`;

  const active = hoverIdx !== null ? coords[hoverIdx] : null;

  return (
    <div className="relative inline-flex items-center shrink-0">
      <svg
        width={width}
        height={height}
        className="overflow-visible cursor-crosshair"
        onMouseMove={(e) => {
          const rect = e.currentTarget.getBoundingClientRect();
          const rel = Math.max(0, Math.min(1, (e.clientX - rect.left) / Math.max(1, width)));
          setHoverIdx(Math.round(rel * (values.length - 1)));
        }}
        onMouseLeave={() => setHoverIdx(null)}
      >
        <defs>
          <linearGradient id={gradId} x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor={color} stopOpacity={0.28} />
            <stop offset="100%" stopColor={color} stopOpacity={0.0} />
          </linearGradient>
        </defs>
        <polygon fill={`url(#${gradId})`} points={areaPts} />
        <polyline fill="none" stroke={color} strokeWidth={1.6} points={pts} />
        {active && (
          <>
            <line
              x1={active.x}
              y1={0}
              x2={active.x}
              y2={height}
              stroke="#71717a"
              strokeDasharray="2 2"
              strokeWidth={1}
            />
            <circle cx={active.x} cy={active.y} r={2.8} fill={color} stroke="#09090b" strokeWidth={1} />
          </>
        )}
      </svg>
      {active && (
        <div className="absolute -top-6 right-0 px-1.5 py-0.5 rounded bg-zinc-950 border border-zinc-700 text-[10px] text-zinc-100 mono-num pointer-events-none whitespace-nowrap shadow">
          {Math.round(active.v).toLocaleString()}
          {unit ? ` ${unit}` : ''}
        </div>
      )}
    </div>
  );
}
