import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import uPlot from 'uplot';
import { Download, ExternalLink, RotateCcw, Tag, ZoomIn } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { hosted } from '@/core/hosted';
import { ringSeriesStore } from '@/core/ring-series';
import { sanitizeExternalHttpUrl } from '@/core/url-safety';
import { useStudioStore } from '@/core/store';
import { cn, formatTimeClock, shortId } from '@/lib/utils';
import { eventOwner, nodeKey } from '@/domains/association';
import { domainFor } from '@/domains/telemetry';
import type { EventRecord, NodeReport, StreamSnapshot } from '@/types/observability';
import {
  buildTimelineBundle,
  computeStats,
  computeXBounds,
  measureChartHost,
  summarizeEventTag,
  timelineSessions,
  type TimelineLens,
} from './timeline/timeline-series';
import {
  attachTimelineWheelZoom,
  buildTimelineUplotOptions,
  type HoverInfoState,
  type TimelineLatestState,
} from './timeline/uplot-options';

export function StreamTimeline({
  streamKey,
  streamReport,
  selectedNodeKey,
  streamSessions,
}: {
  streamKey: string;
  streamReport: NodeReport<StreamSnapshot> | null;
  selectedNodeKey: string | null;
  streamSessions: NodeReport[];
}) {
  const events = useStudioStore((s) => s.events);
  const serverInfo = useStudioStore((s) => s.serverInfo);
  const setSelectedNodeKey = useStudioStore((s) => s.setSelectedNodeKey);

  const [requestedLens, setLens] = useState<TimelineLens>('overview');
  const [liveFollow, setLiveFollow] = useState(true);
  const [windowSec, setWindowSec] = useState<60 | 300 | 900>(300);
  const [zoomRange, setZoomRange] = useState<[number, number] | null>(null);
  const [hiddenSeries, setHiddenSeries] = useState<Set<string>>(() => new Set());
  const [showEventLabels, setShowEventLabels] = useState(true);
  const [tick, setTick] = useState(0);
  const [hoveredEvent, setHoveredEvent] = useState<EventRecord | null>(null);
  const [hoverInfo, setHoverInfo] = useState<HoverInfoState | null>(null);

  const chartHostRef = useRef<HTMLDivElement | null>(null);
  const plotRef = useRef<uPlot | null>(null);
  const zoomRangeRef = useRef<[number, number] | null>(null);
  zoomRangeRef.current = zoomRange;

  useEffect(() => {
    if (!liveFollow && !zoomRange) return;
    return ringSeriesStore.subscribe(() => setTick((v) => v + 1));
  }, [liveFollow, zoomRange]);

  const { session, whip } = useMemo(
    () => timelineSessions(streamSessions, selectedNodeKey, streamReport?.snapshot.topology.publisher.session_id),
    [selectedNodeKey, streamReport, streamSessions],
  );
  const descriptor = session ? domainFor(session.meta.kind) : undefined;
  const lens = requestedLens === 'protocol' && !descriptor?.timeline ? 'overview' : requestedLens;
  const protocolKind = lens === 'protocol' ? session?.meta.kind : undefined;
  const bundle = useMemo(
    () => buildTimelineBundle({ stream: streamReport, windowSec, lens, session, whip }),
    // Keep a paused chart stable across polls of the same instances.
    [streamReport?.meta.instance_id, session?.meta.instance_id, whip?.meta.instance_id, lens, tick, windowSec],
  );

  useEffect(() => {
    setHoveredEvent(null);
    setHoverInfo(null);
  }, [session?.meta.instance_id, lens]);

  const visibleSpan = useMemo(() => {
    const [minSec, maxSec] = computeXBounds(bundle.ts, zoomRange);
    return { minSec, maxSec, span: Math.max(0.5, maxSec - minSec) };
  }, [bundle.ts, zoomRange]);

  const ownerOf = useMemo(
    () => eventOwner(streamReport, lens === 'protocol' && session ? [session] : streamSessions),
    [streamReport, streamSessions, lens, session],
  );
  const streamEvents = useMemo(() => {
    const { minSec, maxSec, span } = visibleSpan;
    const visible = new Map<string, EventRecord>();
    for (const ev of [...(streamReport?.recent_events ?? []), ...(session?.recent_events ?? []), ...events]) {
      const sec = ev.last_seen_unix_ms / 1000;
      if (sec < minSec || sec > maxSec + 0.5 || !ownerOf(ev)) continue;
      visible.set(`${ev.runtime_id}.${ev.seq}`, ev);
    }
    return Array.from(visible.values())
      .sort((a, b) => b.last_seen_unix_ms - a.last_seen_unix_ms)
      .slice(0, 48)
      .map((ev) => ({
        ev,
        sec: ev.last_seen_unix_ms / 1000,
        tag: summarizeEventTag(ev),
        pct: Math.max(1, Math.min(99, ((ev.last_seen_unix_ms / 1000 - minSec) / span) * 100)),
      }));
  }, [events, ownerOf, session, streamReport, visibleSpan]);

  const latestDataRef = useRef<TimelineLatestState>({
    bundle,
    streamEvents,
    showEventLabels,
    hiddenSeries,
    lens,
  });
  latestDataRef.current = { bundle, streamEvents, showEventLabels, hiddenSeries, lens };

  const resetZoom = useCallback(() => {
    setZoomRange(null);
    setLiveFollow(true);
    const u = plotRef.current;
    if (u) {
      const [min, max] = computeXBounds(latestDataRef.current.bundle.ts, null);
      u.setScale('x', { min, max });
    }
  }, []);

  useEffect(() => {
    const host = chartHostRef.current;
    if (!host) return;

    const cur = latestDataRef.current;
    const initSize = measureChartHost(host);
    const [initMinX, initMaxX] = computeXBounds(cur.bundle.ts, zoomRangeRef.current);

    const opts = buildTimelineUplotOptions({
      lens,
      initSize,
      latestDataRef,
      onZoomSelect: (range) => {
        setLiveFollow(false);
        setZoomRange(range);
      },
      onHoverChange: setHoverInfo,
    });

    const aligned: uPlot.AlignedData = [
      cur.bundle.ts,
      ...cur.bundle.specs.map((sp) => sp.values),
    ];
    const plot = new uPlot(opts, aligned, host);
    plotRef.current = plot;

    plot.batch(() => {
      plot.setScale('x', { min: initMinX, max: initMaxX });
    });

    const syncSize = () => {
      if (!plotRef.current) return;
      const next = measureChartHost(host);
      if (plotRef.current.width !== next.width || plotRef.current.height !== next.height) {
        plotRef.current.setSize(next);
      }
    };
    const rafId = window.requestAnimationFrame(syncSize);
    const ro = new ResizeObserver(syncSize);
    ro.observe(host);

    const detachWheel = attachTimelineWheelZoom({
      host,
      plotRef,
      onZoomChange: (range, follow) => {
        setLiveFollow(follow);
        setZoomRange(range);
      },
    });

    return () => {
      window.cancelAnimationFrame(rafId);
      detachWheel();
      ro.disconnect();
      plot.destroy();
      plotRef.current = null;
    };
  }, [lens, protocolKind]);

  useEffect(() => {
    const u = plotRef.current;
    if (!u) return;
    const aligned: uPlot.AlignedData = [bundle.ts, ...bundle.specs.map((sp) => sp.values)];
    const [xMin, xMax] = computeXBounds(bundle.ts, zoomRange);

    u.batch(() => {
      bundle.specs.forEach((sp, i) => {
        const wantShow = !hiddenSeries.has(sp.key);
        if (u.series[i + 1] && u.series[i + 1].show !== wantShow) {
          u.setSeries(i + 1, { show: wantShow }, false);
        }
      });
      u.setData(aligned, false);
      u.setScale('x', { min: xMin, max: xMax });
    });
  }, [bundle, hiddenSeries, showEventLabels, streamEvents, zoomRange]);

  const toggleSeries = (key: string, solo: boolean) => {
    setHiddenSeries((prev) => {
      if (solo) {
        const others = bundle.specs.filter((s) => s.key !== key).map((s) => s.key);
        const alreadySolo = others.every((k) => prev.has(k)) && !prev.has(key);
        return alreadySolo ? new Set() : new Set(others);
      }
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const exportTimelineJson = () => {
    const payload = {
      stream: streamKey,
      streamInstance: streamReport?.meta.instance_id,
      sessionInstance: session?.meta.instance_id,
      exportedAt: new Date().toISOString(),
      lens,
      zoomRange,
      timestamps: bundle.ts,
      series: Object.fromEntries(bundle.specs.map((s) => [s.key, s.values])),
      events: streamEvents.map((e) => e.ev),
    };
    const blob = new Blob([JSON.stringify(payload, null, 2)], { type: 'application/json' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `yams-timeline-${streamKey.replace('/', '_')}-${Date.now()}.json`;
    a.click();
    URL.revokeObjectURL(url);
  };

  const grafanaBaseUrl = hosted
    ? ''
    : sanitizeExternalHttpUrl(
        localStorage.getItem('yams_ext_grafana_url') || serverInfo?.monitoring?.grafana_url || '',
      );
  const grafanaLink = useMemo(() => {
    if (!grafanaBaseUrl) return null;
    const fromMs = Math.round(visibleSpan.minSec * 1000);
    const toMs = Math.round(visibleSpan.maxSec * 1000);
    const base = grafanaBaseUrl.replace(/\/+$/, '');
    return `${base}/explore?left=${encodeURIComponent(
      JSON.stringify({
        range: { from: String(fromMs), to: String(toMs) },
        queries: [{ expr: `{stream="${streamKey}"}` }],
      }),
    )}`;
  }, [grafanaBaseUrl, streamKey, visibleSpan.maxSec, visibleSpan.minSec]);

  return (
    <div className="h-full rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-col overflow-hidden select-none">
      <div className="px-3 py-1.5 border-b border-zinc-800 bg-zinc-950/80 flex flex-wrap items-center justify-between gap-2 text-xs shrink-0">
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-semibold text-zinc-200">时间轴</span>

          <div className="flex p-0.5 rounded bg-zinc-950 border border-zinc-800 text-[11px]">
            {(
              [
                ['overview', '综合总览'],
                ['throughput', '码率与帧率'],
                ['transport', '延迟·抖动·丢包'],
                ['queues', '队列堆积'],
                ...(descriptor?.timeline ? [['protocol', descriptor.label] as const] : []),
              ] as const
            ).map(([k, title]) => (
              <button
                key={k}
                onClick={() => {
                  setLens(k);
                  setHiddenSeries(new Set());
                }}
                className={cn(
                  'px-2 py-0.5 rounded cursor-pointer transition',
                  lens === k
                    ? 'bg-sky-500/20 text-sky-300 font-medium border border-sky-500/30'
                    : 'text-zinc-400 hover:text-zinc-200',
                )}
              >
                {title}
              </button>
            ))}
          </div>

          <Button
            size="xs"
            variant={liveFollow && !zoomRange ? 'secondary' : 'danger'}
            onClick={() => {
              if (zoomRange) {
                resetZoom();
              } else {
                setLiveFollow((v) => !v);
              }
            }}
          >
            <span className="mono-num">
              {zoomRange
                ? `🔍 已缩放 ${(zoomRange[1] - zoomRange[0]).toFixed(1)}s (点击复位)`
                : liveFollow
                  ? '● 实时跟随'
                  : '⏸ 已暂停'}
            </span>
          </Button>

          <div className="flex p-0.5 rounded bg-zinc-950 border border-zinc-800 text-[11px] mono-num">
            {(
              [
                [60, '1m'],
                [300, '5m'],
                [900, '15m'],
              ] as const
            ).map(([sec, label]) => (
              <button
                key={sec}
                onClick={() => {
                  setWindowSec(sec);
                  setZoomRange(null);
                  setLiveFollow(true);
                }}
                className={cn(
                  'px-2 py-0.5 rounded cursor-pointer',
                  windowSec === sec && !zoomRange ? 'bg-zinc-800 text-zinc-100' : 'text-zinc-500',
                )}
              >
                {label}
              </button>
            ))}
          </div>

          <button
            type="button"
            onClick={() => setShowEventLabels((v) => !v)}
            title="在曲线上叠加关键事件垂直线与文字标签"
            className={cn(
              'px-2 py-0.5 rounded border text-[11px] flex items-center gap-1 cursor-pointer',
              showEventLabels
                ? 'bg-zinc-900 border-zinc-700 text-zinc-200'
                : 'bg-zinc-950 border-zinc-800 text-zinc-500',
            )}
          >
            <Tag className="w-3 h-3 text-sky-400" />
            <span>事件 Label</span>
          </button>
        </div>

        <div className="flex items-center gap-2 text-[11px] text-zinc-400 mono-num">
          <span className="hidden xl:inline text-zinc-500">
            <ZoomIn className="w-3 h-3 inline mr-1" />
            拖拽框选 / 滚轮缩放 / Shift+滚轮平移 / 双击复位
          </span>
          {zoomRange && (
            <Button size="xs" variant="ghost" onClick={resetZoom} title="重置缩放">
              <RotateCcw className="w-3 h-3" />
            </Button>
          )}
          <Button size="xs" variant="ghost" onClick={exportTimelineJson} title="导出当前时序 JSON">
            <Download className="w-3 h-3" />
          </Button>
          {grafanaLink && (
            <a
              href={grafanaLink}
              target="_blank"
              rel="noreferrer"
              className="px-2 py-0.5 rounded bg-orange-500/15 border border-orange-500/30 text-orange-300 hover:bg-orange-500/25 flex items-center gap-1"
              title="携带当前时间范围跳转到 Grafana"
            >
              <span>Grafana</span>
              <ExternalLink className="w-3 h-3" />
            </a>
          )}
        </div>
      </div>

      <div className="px-3 py-1 border-b border-zinc-900 bg-zinc-950/60 flex flex-wrap items-center justify-between gap-2 shrink-0">
        <div className="flex flex-wrap items-center gap-1.5">
          {bundle.specs.map((sp) => {
            const hidden = hiddenSeries.has(sp.key);
            const st = computeStats(sp.values);
            const lastStr =
              st.last !== null
                ? sp.unit === 'kbps'
                  ? `${Math.round(st.last)}k`
                  : `${st.last.toFixed(1)}${sp.unit}`
                : '-';
            const maxStr =
              st.max !== null
                ? sp.unit === 'kbps'
                  ? `${Math.round(st.max)}k`
                  : `${st.max.toFixed(1)}`
                : '-';

            return (
              <button
                key={sp.key}
                type="button"
                onClick={(e) => toggleSeries(sp.key, e.altKey || e.metaKey || e.shiftKey)}
                onDoubleClick={() => toggleSeries(sp.key, true)}
                title="单击显示/隐藏该曲线；Shift/Alt+单击或双击单独高亮 (Solo)"
                className={cn(
                  'px-2 py-0.5 rounded border text-[11px] mono-num flex items-center gap-1.5 cursor-pointer transition',
                  hidden
                    ? 'bg-zinc-950 border-zinc-800/70 text-zinc-600 line-through opacity-60'
                    : 'bg-zinc-900/90 border-zinc-800 text-zinc-200 hover:border-zinc-600',
                )}
              >
                <span
                  className="w-2.5 h-2 rounded-xs shrink-0"
                  style={{ backgroundColor: sp.stroke }}
                />
                <span className="font-sans">{sp.label}</span>
                <span className="text-zinc-100 font-semibold">{lastStr}</span>
                {!hidden && st.max !== null && (
                  <span className="text-[10px] text-zinc-500">峰:{maxStr}</span>
                )}
              </button>
            );
          })}
        </div>

        {session && (
          <span className="text-[11px] text-amber-300 mono-num">
            {descriptor?.label ?? session.meta.kind} #{shortId(session.meta.key)}
          </span>
        )}
      </div>

      <div className="h-5 px-12 border-b border-zinc-900 bg-zinc-950/40 relative flex items-center shrink-0">
        <span className="absolute left-3 text-[10px] text-zinc-500 mono-num">
          {hoveredEvent
            ? `${hoveredEvent.kind} (${formatTimeClock(hoveredEvent.last_seen_unix_ms)})`
            : '事件轨'}
        </span>
        {streamEvents.map(({ ev, pct }) => (
          <button
            key={`${ev.runtime_id}.${ev.seq}`}
            style={{ left: `${pct}%` }}
            onMouseEnter={() => setHoveredEvent(ev)}
            onMouseLeave={() => setHoveredEvent(null)}
            onClick={() => {
              const matched = ownerOf(ev);
              if (matched) setSelectedNodeKey(nodeKey(matched));
            }}
            className={cn(
              'absolute -translate-x-1/2 w-2.5 h-2.5 rounded-full border border-zinc-950 cursor-pointer transition hover:scale-125',
              ev.level === 'error'
                ? 'bg-rose-500'
                : ev.level === 'warn'
                  ? 'bg-amber-400'
                  : 'bg-sky-400',
            )}
          />
        ))}
      </div>

      <div
        ref={chartHostRef}
        onDoubleClick={resetZoom}
        onMouseLeave={() => setHoverInfo(null)}
        className="flex-1 min-h-[120px] px-1.5 pt-0.5 overflow-hidden relative"
      >
        {bundle.ts.length === 0 && (
          <div className="absolute inset-0 flex items-center justify-center text-xs text-zinc-500 pointer-events-none">
            当前实例暂无可用时序样本
          </div>
        )}

        {hoverInfo && hoverInfo.rows.length > 0 && (
          <div
            style={{
              left:
                chartHostRef.current && hoverInfo.leftPx > chartHostRef.current.clientWidth * 0.62
                  ? Math.max(8, hoverInfo.leftPx - 196)
                  : hoverInfo.leftPx + 14,
            }}
            className="absolute top-2 z-20 w-[184px] p-2 rounded-lg bg-zinc-950/95 border border-zinc-700/90 shadow-xl pointer-events-none text-[11px] mono-num space-y-1"
          >
            <div className="text-zinc-300 font-semibold border-b border-zinc-800 pb-1 flex items-center justify-between">
              <span>{formatTimeClock(hoverInfo.tsMs)}</span>
              {hoverInfo.nearbyEvent && (
                <span className="text-[10px] text-sky-400 truncate max-w-[92px]">
                  {hoverInfo.nearbyEvent}
                </span>
              )}
            </div>
            {hoverInfo.rows.map((r) => (
              <div key={r.label} className="flex items-center justify-between gap-2">
                <span className="flex items-center gap-1.5 text-zinc-400 font-sans truncate">
                  <span
                    className="w-2 h-2 rounded-full shrink-0"
                    style={{ backgroundColor: r.color }}
                  />
                  {r.label}
                </span>
                <span className="text-zinc-100 font-medium">{r.value}</span>
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  );
}
