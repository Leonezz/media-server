import { useEffect, useId, useMemo, useRef, useState } from 'react';
import { RotateCcw } from 'lucide-react';
import { cn, formatTimeClock } from '@/lib/utils';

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
              if (
                dragStartIdx !== null &&
                dragCurIdx !== null &&
                Math.abs(dragCurIdx - dragStartIdx) >= 3
              ) {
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
