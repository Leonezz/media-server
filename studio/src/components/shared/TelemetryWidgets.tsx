import { useEffect, useId, useMemo, useRef, useState } from 'react';
import { RotateCcw } from 'lucide-react';
import type { LatencyStats, StallStats } from '@/types/observability';
import { cn, formatTimeClock } from '@/lib/utils';

export function LatencyCard({
  title = '转发延迟',
  stats,
  warnMs = 15,
  dangerMs = 50,
}: {
  title?: string;
  stats: LatencyStats;
  warnMs?: number;
  dangerMs?: number;
}) {
  const p95Color =
    stats.count === 0
      ? 'text-zinc-400'
      : stats.p95_ms >= dangerMs
        ? 'text-rose-400'
        : stats.p95_ms >= warnMs
          ? 'text-amber-300'
          : 'text-emerald-400';

  const scaleMax = Math.max(stats.max_ms, dangerMs * 1.25, 1);
  const minPct = Math.max(0, Math.min(98, (stats.min_ms / scaleMax) * 100));
  const avgPct = Math.max(minPct, Math.min(99, (stats.avg_ms / scaleMax) * 100));
  const p95Pct = Math.max(avgPct, Math.min(100, (stats.p95_ms / scaleMax) * 100));
  const warnPct = Math.min(100, (warnMs / scaleMax) * 100);

  return (
    <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2.5">
      <div className="flex items-center justify-between text-xs">
        <span className="font-semibold text-zinc-200">{title}</span>
        <span className="text-[11px] text-zinc-500 mono-num">
          样本: {stats.count.toLocaleString()}
        </span>
      </div>

      {/* Visual Percentile Spectrum Bar (Min ── Avg ── P95 ── Max) */}
      <div className="space-y-1">
        <div className="relative h-2.5 rounded-full bg-zinc-900 border border-zinc-800/90 overflow-hidden">
          <div
            style={{ left: `${warnPct}%` }}
            title={`告警阈值 ${warnMs}ms`}
            className="absolute inset-y-0 w-px bg-amber-500/40"
          />
          {stats.count > 0 && (
            <>
              <div
                style={{
                  left: `${minPct}%`,
                  width: `${Math.max(2, p95Pct - minPct)}%`,
                }}
                className={cn(
                  'absolute inset-y-0 rounded-full',
                  stats.p95_ms >= dangerMs
                    ? 'bg-rose-500/40'
                    : stats.p95_ms >= warnMs
                      ? 'bg-amber-400/40'
                      : 'bg-emerald-500/40',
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
                  stats.p95_ms >= dangerMs
                    ? 'bg-rose-400'
                    : stats.p95_ms >= warnMs
                      ? 'bg-amber-300'
                      : 'bg-emerald-400',
                )}
              />
            </>
          )}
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
          <div className={cn('font-semibold mt-0.5', p95Color)}>{stats.p95_ms.toFixed(1)} ms</div>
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
  stall: StallStats;
}) {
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

// ============================================================================
// Rich Interactive Inline Series Chart (Drag-Zoom, Click-to-Toggle Labels,
// Peak Callout, Threshold Reference Line & Hover Crosshair)
// ============================================================================
export interface InlineSeriesDef {
  key: string;
  label: string;
  color: string;
  unit: string;
  values: (number | null)[];
  area?: boolean;
  dashed?: boolean;
}

export function InteractiveSeriesChart({
  title,
  timestamps,
  series,
  height = 128,
  referenceLine,
}: {
  title: string;
  timestamps: number[];
  series: InlineSeriesDef[];
  height?: number;
  referenceLine?: { value: number; label: string; color?: string };
}) {
  const baseGradId = useId().replace(/:/g, '');
  const hostRef = useRef<HTMLDivElement | null>(null);
  const svgRef = useRef<SVGSVGElement | null>(null);

  const [measuredWidth, setMeasuredWidth] = useState(760);
  const [hidden, setHidden] = useState<Set<string>>(() => new Set());
  const [zoomIdx, setZoomIdx] = useState<[number, number] | null>(null);
  const [dragStartIdx, setDragStartIdx] = useState<number | null>(null);
  const [dragCurIdx, setDragCurIdx] = useState<number | null>(null);
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);

  useEffect(() => {
    const el = hostRef.current;
    if (!el) return;
    const sync = () => {
      const w = Math.floor(el.clientWidth);
      if (w >= 120) setMeasuredWidth(w);
    };
    sync();
    const ro = new ResizeObserver(sync);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const totalLen = timestamps.length;
  const startI = zoomIdx ? Math.max(0, Math.min(zoomIdx[0], totalLen - 1)) : 0;
  const endI = zoomIdx ? Math.max(startI + 1, Math.min(zoomIdx[1], totalLen - 1)) : totalLen - 1;
  const sliceLen = Math.max(0, endI - startI + 1);

  const visibleSeries = useMemo(
    () => series.filter((s) => !hidden.has(s.key)),
    [hidden, series],
  );

  const yDomain = useMemo(() => {
    let maxV = referenceLine ? referenceLine.value * 1.1 : 1;
    let minV = 0;
    for (const s of visibleSeries) {
      for (let i = startI; i <= endI; i++) {
        const v = s.values[i];
        if (typeof v === 'number' && Number.isFinite(v)) {
          if (v > maxV) maxV = v;
          if (v < minV) minV = v;
        }
      }
    }
    if (maxV === minV) maxV = minV + 1;
    return { minV, maxV: maxV * 1.08 };
  }, [endI, referenceLine, startI, visibleSeries]);

  const W = Math.max(240, measuredWidth);
  const H = height;
  const padL = 44;
  const padR = 10;
  const padT = 14;
  const padB = 18;
  const plotW = Math.max(40, W - padL - padR);
  const plotH = Math.max(20, H - padT - padB);

  const xAt = (idxInFull: number) => {
    if (sliceLen <= 1) return padL;
    return padL + ((idxInFull - startI) / (sliceLen - 1)) * plotW;
  };
  const yAt = (val: number) => {
    const span = Math.max(1e-6, yDomain.maxV - yDomain.minV);
    return padT + plotH - ((val - yDomain.minV) / span) * plotH;
  };

  // Since `W === hostRef.clientWidth` and `H === height` (1:1 CSS pixels == SVG units),
  // `clientX - rect.left` maps directly without any preserveAspectRatio letterbox offset!
  const clientXToDataIdx = (clientX: number): number => {
    const svg = svgRef.current;
    if (!svg || sliceLen <= 1) return startI;
    const rect = svg.getBoundingClientRect();
    const relPx = clientX - rect.left;
    const clamped = Math.max(0, Math.min(1, (relPx - padL) / plotW));
    return startI + Math.round(clamped * (sliceLen - 1));
  };

  const toggleSeries = (key: string, solo: boolean) => {
    setHidden((prev) => {
      if (solo) {
        const others = series.filter((s) => s.key !== key).map((s) => s.key);
        const isSolo = others.every((k) => prev.has(k)) && !prev.has(key);
        return isSolo ? new Set() : new Set(others);
      }
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  // Find peak coordinate of primary visible series for inline peak label
  const primaryPeak = useMemo(() => {
    const first = visibleSeries[0];
    if (!first || sliceLen < 2) return null;
    let bestVal = -Infinity;
    let bestIdx = -1;
    for (let i = startI; i <= endI; i++) {
      const v = first.values[i];
      if (typeof v === 'number' && Number.isFinite(v) && v > bestVal) {
        bestVal = v;
        bestIdx = i;
      }
    }
    if (bestIdx < 0 || bestVal <= 0) return null;
    return {
      idx: bestIdx,
      val: bestVal,
      unit: first.unit,
      color: first.color,
    };
  }, [endI, sliceLen, startI, visibleSeries]);

  return (
    <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2 select-none">
      {/* Header + Interactive Label Pills */}
      <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
        <div className="flex items-center gap-2">
          <span className="font-semibold text-zinc-200">{title}</span>
          {zoomIdx && (
            <button
              type="button"
              onClick={() => setZoomIdx(null)}
              className="px-1.5 py-0.5 rounded bg-sky-500/15 border border-sky-500/35 text-sky-300 text-[10px] mono-num flex items-center gap-1 cursor-pointer"
            >
              <RotateCcw className="w-2.5 h-2.5" />
              <span>复位缩放</span>
            </button>
          )}
        </div>

        <div className="flex flex-wrap items-center gap-1.5">
          {series.map((s) => {
            const isHidden = hidden.has(s.key);
            const lastVal = totalLen > 0 ? s.values[endI] : null;
            const formatted =
              typeof lastVal === 'number' && Number.isFinite(lastVal)
                ? s.unit === 'kbps'
                  ? `${Math.round(lastVal).toLocaleString()}k`
                  : `${lastVal.toFixed(1)}${s.unit}`
                : '-';

            return (
              <button
                key={s.key}
                type="button"
                onClick={(e) => toggleSeries(s.key, e.altKey || e.shiftKey || e.metaKey)}
                onDoubleClick={() => toggleSeries(s.key, true)}
                title="单击开关曲线；Shift/双击单独聚焦 (Solo)"
                className={cn(
                  'px-2 py-0.5 rounded border text-[11px] mono-num flex items-center gap-1 cursor-pointer transition',
                  isHidden
                    ? 'bg-zinc-950 border-zinc-800/70 text-zinc-600 line-through opacity-60'
                    : 'bg-zinc-900 border-zinc-800 text-zinc-200 hover:border-zinc-600',
                )}
              >
                <span className="w-2 h-2 rounded-full" style={{ backgroundColor: s.color }} />
                <span className="font-sans">{s.label}</span>
                <span className="font-semibold text-zinc-100">{formatted}</span>
              </button>
            );
          })}
        </div>
      </div>

      {/* SVG Canvas (1:1 pixel-matched responsive width) */}
      <div ref={hostRef} className="relative w-full">
        {sliceLen < 2 ? (
          <div
            style={{ height }}
            className="flex items-center justify-center text-[11px] text-zinc-500 border border-dashed border-zinc-800/70 rounded"
          >
            正在采样实时曲线数据…
          </div>
        ) : (
          <svg
            ref={svgRef}
            width={W}
            height={H}
            viewBox={`0 0 ${W} ${H}`}
            style={{ height }}
            className="w-full block overflow-visible cursor-crosshair"
            onDoubleClick={() => setZoomIdx(null)}
            onMouseDown={(e) => {
              const idx = clientXToDataIdx(e.clientX);
              setDragStartIdx(idx);
              setDragCurIdx(idx);
            }}
            onMouseMove={(e) => {
              const idx = clientXToDataIdx(e.clientX);
              setHoverIdx(idx);
              if (dragStartIdx !== null) {
                setDragCurIdx(idx);
              }
            }}
            onMouseUp={() => {
              if (dragStartIdx !== null && dragCurIdx !== null && Math.abs(dragCurIdx - dragStartIdx) >= 3) {
                const lo = Math.min(dragStartIdx, dragCurIdx);
                const hi = Math.max(dragStartIdx, dragCurIdx);
                setZoomIdx([lo, hi]);
              }
              setDragStartIdx(null);
              setDragCurIdx(null);
            }}
            onMouseLeave={() => {
              setHoverIdx(null);
              setDragStartIdx(null);
              setDragCurIdx(null);
            }}
            onWheel={(e) => {
              if (totalLen < 6) return;
              e.preventDefault();
              const center = hoverIdx ?? Math.floor((startI + endI) / 2);
              const curSpan = endI - startI;
              const factor = e.deltaY < 0 ? 0.75 : 1.35;
              const nextSpan = Math.max(4, Math.round(curSpan * factor));
              if (nextSpan >= totalLen - 1 && e.deltaY > 0) {
                setZoomIdx(null);
                return;
              }
              const half = Math.floor(nextSpan / 2);
              const lo = Math.max(0, Math.min(totalLen - nextSpan - 1, center - half));
              const hi = Math.min(totalLen - 1, lo + nextSpan);
              setZoomIdx([lo, hi]);
            }}
          >
            <defs>
              {visibleSeries.map((s) => (
                <linearGradient key={s.key} id={`${baseGradId}-${s.key}`} x1="0" y1="0" x2="0" y2="1">
                  <stop offset="0%" stopColor={s.color} stopOpacity={0.25} />
                  <stop offset="100%" stopColor={s.color} stopOpacity={0.01} />
                </linearGradient>
              ))}
            </defs>

            {/* Horizontal Y Grid Lines & Labels */}
            {[0, 0.5, 1].map((frac) => {
              const val = yDomain.minV + (yDomain.maxV - yDomain.minV) * frac;
              const y = yAt(val);
              return (
                <g key={frac}>
                  <line x1={padL} y1={y} x2={W - padR} y2={y} stroke="#1f1f23" strokeWidth={1} />
                  <text
                    x={padL - 5}
                    y={y + 3}
                    textAnchor="end"
                    fill="#71717a"
                    fontSize={9.5}
                    fontFamily="JetBrains Mono, monospace"
                  >
                    {val >= 1000 ? `${(val / 1000).toFixed(1)}k` : val.toFixed(0)}
                  </text>
                </g>
              );
            })}

            {/* Time Axis Start / End Labels */}
            <text
              x={padL}
              y={H - 3}
              textAnchor="start"
              fill="#71717a"
              fontSize={9.5}
              fontFamily="JetBrains Mono, monospace"
            >
              {formatTimeClock(timestamps[startI] * 1000)}
            </text>
            <text
              x={W - padR}
              y={H - 3}
              textAnchor="end"
              fill="#71717a"
              fontSize={9.5}
              fontFamily="JetBrains Mono, monospace"
            >
              {formatTimeClock(timestamps[endI] * 1000)}
            </text>

            {/* Optional Reference Line */}
            {referenceLine &&
              referenceLine.value >= yDomain.minV &&
              referenceLine.value <= yDomain.maxV && (
                <g>
                  <line
                    x1={padL}
                    y1={yAt(referenceLine.value)}
                    x2={W - padR}
                    y2={yAt(referenceLine.value)}
                    stroke={referenceLine.color ?? '#f59e0b'}
                    strokeOpacity={0.45}
                    strokeDasharray="4 3"
                    strokeWidth={1}
                  />
                  <text
                    x={W - padR - 2}
                    y={yAt(referenceLine.value) - 3}
                    textAnchor="end"
                    fill={referenceLine.color ?? '#fbbf24'}
                    fontSize={9}
                    fontFamily="JetBrains Mono, monospace"
                  >
                    {referenceLine.label}
                  </text>
                </g>
              )}

            {/* Series Paths */}
            {visibleSeries.map((s) => {
              const pts: { x: number; y: number }[] = [];
              for (let i = startI; i <= endI; i++) {
                const v = s.values[i];
                if (typeof v === 'number' && Number.isFinite(v)) {
                  pts.push({ x: xAt(i), y: yAt(v) });
                }
              }
              if (pts.length < 2) return null;
              const poly = pts.map((p) => `${p.x.toFixed(1)},${p.y.toFixed(1)}`).join(' ');
              const area = `${pts[0].x.toFixed(1)},${(padT + plotH).toFixed(1)} ${poly} ${pts[pts.length - 1].x.toFixed(1)},${(padT + plotH).toFixed(1)}`;
              return (
                <g key={s.key}>
                  {s.area && <polygon fill={`url(#${baseGradId}-${s.key})`} points={area} />}
                  <polyline
                    fill="none"
                    stroke={s.color}
                    strokeWidth={1.7}
                    strokeDasharray={s.dashed ? '4 3' : undefined}
                    points={poly}
                  />
                </g>
              );
            })}

            {/* Peak Callout Badge */}
            {primaryPeak && (
              <g>
                <circle
                  cx={xAt(primaryPeak.idx)}
                  cy={yAt(primaryPeak.val)}
                  r={2.8}
                  fill={primaryPeak.color}
                />
                <text
                  x={Math.min(W - padR - 4, Math.max(padL + 4, xAt(primaryPeak.idx)))}
                  y={Math.max(10, yAt(primaryPeak.val) - 5)}
                  textAnchor="middle"
                  fill={primaryPeak.color}
                  fontSize={9}
                  fontFamily="JetBrains Mono, monospace"
                >
                  峰 {primaryPeak.unit === 'kbps' ? `${Math.round(primaryPeak.val)}k` : primaryPeak.val.toFixed(1)}
                </text>
              </g>
            )}

            {/* Drag Selection Box */}
            {dragStartIdx !== null && dragCurIdx !== null && dragStartIdx !== dragCurIdx && (
              <rect
                x={Math.min(xAt(dragStartIdx), xAt(dragCurIdx))}
                y={padT}
                width={Math.abs(xAt(dragCurIdx) - xAt(dragStartIdx))}
                height={plotH}
                fill="rgba(56, 189, 248, 0.16)"
                stroke="#38bdf8"
                strokeWidth={1}
              />
            )}

            {/* Hover Crosshair & Active Dots */}
            {hoverIdx !== null && hoverIdx >= startI && hoverIdx <= endI && (
              <g>
                <line
                  x1={xAt(hoverIdx)}
                  y1={padT}
                  x2={xAt(hoverIdx)}
                  y2={padT + plotH}
                  stroke="#71717a"
                  strokeDasharray="2 2"
                  strokeWidth={1}
                />
                {visibleSeries.map((s) => {
                  const v = s.values[hoverIdx];
                  if (typeof v !== 'number' || !Number.isFinite(v)) return null;
                  return (
                    <circle
                      key={s.key}
                      cx={xAt(hoverIdx)}
                      cy={yAt(v)}
                      r={3.2}
                      fill={s.color}
                      stroke="#09090b"
                      strokeWidth={1.2}
                    />
                  );
                })}
              </g>
            )}
          </svg>
        )}

        {/* Hover Floating Label Card */}
        {hoverIdx !== null && hoverIdx >= startI && hoverIdx <= endI && timestamps[hoverIdx] && (
          <div className="absolute top-1 left-12 z-10 px-2 py-1 rounded bg-zinc-950/95 border border-zinc-700 text-[10px] mono-num flex flex-wrap items-center gap-2.5 pointer-events-none shadow-lg">
            <span className="text-zinc-300 font-semibold">
              {formatTimeClock(timestamps[hoverIdx] * 1000)}
            </span>
            {visibleSeries.map((s) => {
              const v = s.values[hoverIdx];
              if (typeof v !== 'number' || !Number.isFinite(v)) return null;
              return (
                <span key={s.key} style={{ color: s.color }}>
                  {s.label}:{' '}
                  <b>
                    {s.unit === 'kbps' ? `${Math.round(v).toLocaleString()} kbps` : `${v.toFixed(1)} ${s.unit}`}
                  </b>
                </span>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}
