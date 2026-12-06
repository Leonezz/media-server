import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import uPlot from 'uplot';
import { Download, ExternalLink, RotateCcw, Tag, ZoomIn } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { ringSeriesStore } from '@/core/ring-series';
import { useStudioStore } from '@/core/store';
import { cn, formatTimeClock, shortId } from '@/lib/utils';
import type { EventRecord, NodeReport } from '@/types/observability';

type TimelineLens = 'overview' | 'throughput' | 'transport' | 'queues';

interface SeriesSpec {
  key: string;
  label: string;
  unit: string;
  scale: string;
  stroke: string;
  fill?: string;
  dash?: number[];
  width?: number;
  values: (number | null)[];
}

function alignToTimestamps(
  baseTs: number[],
  srcTs: number[],
  srcVals: (number | null)[] | undefined,
): (number | null)[] {
  if (!srcVals || srcTs.length === 0 || baseTs.length === 0) {
    return baseTs.map(() => null);
  }
  let j = 0;
  return baseTs.map((t) => {
    while (j + 1 < srcTs.length && Math.abs(srcTs[j + 1] - t) <= Math.abs(srcTs[j] - t)) {
      j += 1;
    }
    return Math.abs(srcTs[j] - t) < 1.8 ? (srcVals[j] ?? null) : null;
  });
}

function summarizeEventTag(ev: EventRecord): { text: string; color: string } | null {
  switch (ev.kind) {
    case 'stream.video_config_updated': {
      const w = ev.fields.width;
      const h = ev.fields.height;
      return { text: w && h ? `SPS ${w}×${h}` : 'SPS更新', color: '#38bdf8' };
    }
    case 'stream.first_video_frame':
      return { text: 'V首帧', color: '#22d3ee' };
    case 'stream.first_audio_frame':
      return { text: 'A首帧', color: '#a78bfa' };
    case 'dtls.connected':
      return { text: 'DTLS✓', color: '#38bdf8' };
    case 'rtmp.handshake_done':
      return { text: 'RTMP握手', color: '#fb923c' };
    case 'stream.published':
      return { text: '开播', color: '#10b981' };
    case 'stream.unpublished':
      return { text: '停播', color: '#f43f5e' };
    case 'stream.subscriber_joined':
      return { text: `+${String(ev.fields.protocol ?? 'sub').toUpperCase()}`, color: '#34d399' };
    case 'stream.subscriber_left':
      return { text: '-拉流离开', color: '#a1a1aa' };
    case 'rtcp.pli_sent':
      return { text: 'PLI→推流', color: '#f59e0b' };
    case 'dtls.fingerprint_mismatch':
    case 'srtp.auth_failed':
    case 'ice.auth_failed':
      return { text: ev.kind, color: '#f43f5e' };
    default:
      if (ev.level === 'error') return { text: ev.kind, color: '#f43f5e' };
      return null;
  }
}

function computeStats(vals: (number | null)[]) {
  let count = 0;
  let sum = 0;
  let max = -Infinity;
  let last: number | null = null;
  for (const v of vals) {
    if (typeof v === 'number' && Number.isFinite(v)) {
      count += 1;
      sum += v;
      if (v > max) max = v;
      last = v;
    }
  }
  return {
    last,
    avg: count > 0 ? sum / count : null,
    max: count > 0 ? max : null,
  };
}

function computeXBounds(ts: number[], zoomRange: [number, number] | null): [number, number] {
  if (zoomRange !== null) {
    return [zoomRange[0], Math.max(zoomRange[0] + 0.5, zoomRange[1])];
  }
  if (ts.length === 0) {
    const now = Date.now() / 1000;
    return [now - 10, now];
  }
  if (ts.length === 1) {
    return [ts[0] - 4, ts[0] + 1];
  }
  const minT = ts[0];
  const maxT = ts[ts.length - 1];
  if (maxT - minT < 4) {
    return [maxT - 4, maxT + 0.2];
  }
  return [minT, maxT];
}

function measureChartHost(host: HTMLElement): { width: number; height: number } {
  return {
    width: Math.max(320, Math.floor(host.clientWidth - 12)),
    height: Math.max(116, Math.floor(host.clientHeight - 6)),
  };
}

export function StreamTimeline({
  streamKey,
  selectedNodeKey,
  streamSessions,
}: {
  streamKey: string;
  selectedNodeKey: string | null;
  streamSessions: NodeReport[];
}) {
  const events = useStudioStore((s) => s.events);
  const serverInfo = useStudioStore((s) => s.serverInfo);
  const setSelectedNodeKey = useStudioStore((s) => s.setSelectedNodeKey);

  const [lens, setLens] = useState<TimelineLens>('overview');
  const [liveFollow, setLiveFollow] = useState(true);
  const [windowSec, setWindowSec] = useState<60 | 300 | 900>(300);
  const [zoomRange, setZoomRange] = useState<[number, number] | null>(null);
  const [hiddenSeries, setHiddenSeries] = useState<Set<string>>(() => new Set());
  const [showEventLabels, setShowEventLabels] = useState(true);
  const [tick, setTick] = useState(0);
  const [hoveredEvent, setHoveredEvent] = useState<EventRecord | null>(null);
  const [hoverInfo, setHoverInfo] = useState<{
    leftPx: number;
    tsMs: number;
    rows: { label: string; value: string; color: string }[];
    nearbyEvent?: string;
  } | null>(null);

  const chartHostRef = useRef<HTMLDivElement | null>(null);
  const plotRef = useRef<uPlot | null>(null);
  const zoomRangeRef = useRef<[number, number] | null>(null);
  zoomRangeRef.current = zoomRange;

  useEffect(() => {
    if (!liveFollow && !zoomRange) return;
    return ringSeriesStore.subscribe(() => setTick((v) => v + 1));
  }, [liveFollow, zoomRange]);

  const activeSessionKey = useMemo(() => {
    if (selectedNodeKey && !selectedNodeKey.startsWith('stream:')) {
      return selectedNodeKey;
    }
    const firstPlay = streamSessions.find(
      (n) =>
        n.lifecycle.state === 'active' &&
        !(n.meta.kind === 'webrtc_session' && (n.snapshot as any)?.role === 'whip_publish'),
    );
    const fallback = firstPlay ?? streamSessions.find((n) => n.lifecycle.state === 'active');
    return fallback ? `${fallback.meta.kind}:${fallback.meta.key}` : null;
  }, [selectedNodeKey, streamSessions]);

  const whipSessionKey = useMemo(() => {
    const pub = streamSessions.find(
      (n) =>
        n.meta.kind === 'webrtc_session' && (n.snapshot as any)?.role === 'whip_publish',
    );
    return pub ? `${pub.meta.kind}:${pub.meta.key}` : null;
  }, [streamSessions]);

  const bundle = useMemo(() => {
    const streamRing = ringSeriesStore.get(`stream:${streamKey}`);
    const base = streamRing
      ? streamRing.exportSeries(windowSec)
      : { timestamps: [], metrics: {} };

    const ts = base.timestamps;
    const inVideoKbps = base.metrics.video_bitrate_kbps ?? [];
    const inAudioKbps = base.metrics.audio_bitrate_kbps ?? [];
    const inFps = base.metrics.video_fps ?? [];
    const avSkew = base.metrics.av_skew_ms ?? [];
    const inFreeze = base.metrics.freeze_ms ?? [];
    const inQueueLen = base.metrics.ingest_queue_len ?? [];
    const mixQueueLen = base.metrics.mix_queue_len ?? [];
    const subQueueMax = base.metrics.sub_queue_max ?? [];

    const sRing = activeSessionKey ? ringSeriesStore.get(activeSessionKey) : undefined;
    const sExp = sRing ? sRing.exportSeries(windowSec) : { timestamps: [], metrics: {} };
    const sessBitrate = alignToTimestamps(ts, sExp.timestamps, sExp.metrics.bitrate_kbps);
    const sessP95 = alignToTimestamps(ts, sExp.timestamps, sExp.metrics.latency_ms);
    const sessAvgLat = alignToTimestamps(ts, sExp.timestamps, sExp.metrics.avg_latency_ms);
    const sessRtt = alignToTimestamps(ts, sExp.timestamps, sExp.metrics.rtt_ms);
    const sessLoss = alignToTimestamps(ts, sExp.timestamps, sExp.metrics.loss_pct);

    const wRing = whipSessionKey ? ringSeriesStore.get(whipSessionKey) : undefined;
    const wExp = wRing ? wRing.exportSeries(windowSec) : { timestamps: [], metrics: {} };
    const pubJitter = alignToTimestamps(ts, wExp.timestamps, wExp.metrics.jitter_ms);

    const lRing = ringSeriesStore.get(`local_whip:${streamKey}`);
    const lExp = lRing ? lRing.exportSeries(windowSec) : { timestamps: [], metrics: {} };
    const localTargetKbps = alignToTimestamps(ts, lExp.timestamps, lExp.metrics.target_kbps);
    const localBweKbps = alignToTimestamps(ts, lExp.timestamps, lExp.metrics.bwe_kbps);
    const localEncFps = alignToTimestamps(ts, lExp.timestamps, lExp.metrics.encode_fps);

    let specs: SeriesSpec[];
    if (lens === 'throughput') {
      specs = [
        {
          key: 'in_v_kbps',
          label: '入站视频',
          unit: 'kbps',
          scale: 'kbps',
          stroke: '#10b981',
          fill: 'rgba(16, 185, 129, 0.12)',
          width: 1.9,
          values: inVideoKbps,
        },
        {
          key: 'in_a_kbps',
          label: '入站音频',
          unit: 'kbps',
          scale: 'kbps',
          stroke: '#a78bfa',
          width: 1.4,
          values: inAudioKbps,
        },
        {
          key: 'local_bwe',
          label: 'GCC带宽估计',
          unit: 'kbps',
          scale: 'kbps',
          stroke: '#34d399',
          dash: [5, 3],
          width: 1.5,
          values: localBweKbps,
        },
        {
          key: 'local_target',
          label: '编码目标',
          unit: 'kbps',
          scale: 'kbps',
          stroke: '#22d3ee',
          dash: [2, 2],
          width: 1.5,
          values: localTargetKbps,
        },
        {
          key: 'in_fps',
          label: '入站帧率',
          unit: 'fps',
          scale: 'right',
          stroke: '#f59e0b',
          width: 1.7,
          values: inFps,
        },
        {
          key: 'enc_fps',
          label: '本地编码FPS',
          unit: 'fps',
          scale: 'right',
          stroke: '#fb7185',
          dash: [3, 3],
          width: 1.4,
          values: localEncFps,
        },
      ];
    } else if (lens === 'queues') {
      specs = [
        {
          key: 'in_queue',
          label: '入站通道队列',
          unit: '帧',
          scale: 'frames',
          stroke: '#38bdf8',
          fill: 'rgba(56, 189, 248, 0.12)',
          width: 1.8,
          values: inQueueLen,
        },
        {
          key: 'mix_queue',
          label: '音画混排队列',
          unit: '帧',
          scale: 'frames',
          stroke: '#10b981',
          width: 1.7,
          values: mixQueueLen,
        },
        {
          key: 'sub_queue_max',
          label: '下游订阅最大堆积',
          unit: '帧',
          scale: 'frames',
          stroke: '#f59e0b',
          fill: 'rgba(245, 158, 11, 0.10)',
          width: 1.8,
          values: subQueueMax,
        },
        {
          key: 'av_skew_q',
          label: '音画偏移',
          unit: 'ms',
          scale: 'ms',
          stroke: '#c084fc',
          dash: [4, 3],
          width: 1.4,
          values: avSkew,
        },
      ];
    } else if (lens === 'transport') {
      specs = [
        {
          key: 'sess_p95',
          label: '转发延迟P95',
          unit: 'ms',
          scale: 'ms',
          stroke: '#c084fc',
          fill: 'rgba(192, 132, 252, 0.10)',
          width: 1.8,
          values: sessP95,
        },
        {
          key: 'sess_avg',
          label: '转发均值',
          unit: 'ms',
          scale: 'ms',
          stroke: '#818cf8',
          dash: [3, 2],
          width: 1.4,
          values: sessAvgLat,
        },
        {
          key: 'pub_jitter',
          label: '入站RTP抖动',
          unit: 'ms',
          scale: 'ms',
          stroke: '#f59e0b',
          width: 1.6,
          values: pubJitter,
        },
        {
          key: 'sess_rtt',
          label: '会话RTT',
          unit: 'ms',
          scale: 'ms',
          stroke: '#22d3ee',
          width: 1.5,
          values: sessRtt,
        },
        {
          key: 'av_skew',
          label: '音画偏移',
          unit: 'ms',
          scale: 'ms',
          stroke: '#38bdf8',
          dash: [4, 3],
          width: 1.5,
          values: avSkew,
        },
        {
          key: 'loss_pct',
          label: '丢包率',
          unit: '%',
          scale: 'pct',
          stroke: '#f43f5e',
          width: 1.8,
          values: sessLoss,
        },
      ];
    } else {
      specs = [
        {
          key: 'in_v_kbps',
          label: '推流视频',
          unit: 'kbps',
          scale: 'kbps',
          stroke: '#10b981',
          fill: 'rgba(16, 185, 129, 0.10)',
          width: 1.9,
          values: inVideoKbps,
        },
        {
          key: 'sess_kbps',
          label: '会话码率',
          unit: 'kbps',
          scale: 'kbps',
          stroke: '#f59e0b',
          width: 1.7,
          values: sessBitrate,
        },
        {
          key: 'local_target',
          label: '本地目标',
          unit: 'kbps',
          scale: 'kbps',
          stroke: '#22d3ee',
          dash: [2, 2],
          width: 1.4,
          values: localTargetKbps,
        },
        {
          key: 'av_skew',
          label: '音画偏移',
          unit: 'ms',
          scale: 'ms',
          stroke: '#38bdf8',
          dash: [4, 3],
          width: 1.5,
          values: avSkew,
        },
        {
          key: 'sess_p95',
          label: '转发P95',
          unit: 'ms',
          scale: 'ms',
          stroke: '#c084fc',
          width: 1.5,
          values: sessP95,
        },
      ];
    }

    return {
      ts,
      inFreeze,
      specs,
    };
  }, [activeSessionKey, lens, streamKey, tick, whipSessionKey, windowSec]);

  const visibleSpan = useMemo(() => {
    const [minSec, maxSec] = computeXBounds(bundle.ts, zoomRange);
    return { minSec, maxSec, span: Math.max(0.5, maxSec - minSec) };
  }, [bundle.ts, zoomRange]);

  const streamEvents = useMemo(() => {
    const { minSec, maxSec, span } = visibleSpan;
    return events
      .filter((e) => {
        const s = e.last_seen_unix_ms / 1000;
        return e.stream === streamKey && s >= minSec && s <= maxSec + 0.5;
      })
      .slice(0, 48)
      .map((ev) => ({
        ev,
        sec: ev.last_seen_unix_ms / 1000,
        tag: summarizeEventTag(ev),
        pct: Math.max(1, Math.min(99, ((ev.last_seen_unix_ms / 1000 - minSec) / span) * 100)),
      }));
  }, [events, streamKey, visibleSpan]);

  // Refs kept fresh for uPlot draw/cursor hooks without tearing down uPlot instance
  const latestDataRef = useRef({ bundle, streamEvents, showEventLabels, hiddenSeries, lens });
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

  // Build uPlot instance ONLY when `lens` changes; update data smoothly via u.batch
  useEffect(() => {
    const host = chartHostRef.current;
    if (!host) return;

    const cur = latestDataRef.current;
    const leftScale = lens === 'transport' ? 'ms' : lens === 'queues' ? 'frames' : 'kbps';
    const rightScale = lens === 'throughput' ? 'right' : lens === 'transport' ? 'pct' : 'ms';
    const initSize = measureChartHost(host);
    const [initMinX, initMaxX] = computeXBounds(cur.bundle.ts, zoomRangeRef.current);

    const opts: uPlot.Options = {
      width: initSize.width,
      height: initSize.height,
      legend: { show: false },
      cursor: {
        drag: { x: true, y: false, dist: 6 },
        focus: { prox: 24 },
      },
      scales: {
        x: { time: true, auto: false },
        [leftScale]: { auto: true },
        [rightScale]: { auto: true },
      },
      axes: [
        {
          stroke: '#71717a',
          grid: { stroke: '#1f1f23', width: 1 },
          font: '10px "JetBrains Mono", monospace',
        },
        {
          scale: leftScale,
          stroke: leftScale === 'kbps' ? '#34d399' : '#c084fc',
          grid: { stroke: '#1f1f23', width: 1 },
          font: '10px "JetBrains Mono", monospace',
          size: 54,
          values: (_, vals) =>
            vals.map((v) =>
              leftScale === 'kbps'
                ? v >= 1000
                  ? `${(v / 1000).toFixed(1)}M`
                  : `${Math.round(v)}k`
                : leftScale === 'frames'
                  ? `${Math.round(v)}帧`
                  : `${v.toFixed(0)}ms`,
            ),
        },
        {
          scale: rightScale,
          side: 1,
          stroke: rightScale === 'right' ? '#f59e0b' : rightScale === 'pct' ? '#f43f5e' : '#38bdf8',
          grid: { show: false },
          font: '10px "JetBrains Mono", monospace',
          size: 50,
          values: (_, vals) =>
            vals.map((v) =>
              rightScale === 'right'
                ? `${v.toFixed(0)}fps`
                : rightScale === 'pct'
                  ? `${v.toFixed(1)}%`
                  : `${v.toFixed(0)}ms`,
            ),
        },
      ],
      hooks: {
        setSelect: [
          (u) => {
            if (u.select.width >= 6) {
              const min = u.posToVal(u.select.left, 'x');
              const max = u.posToVal(u.select.left + u.select.width, 'x');
              if (Number.isFinite(min) && Number.isFinite(max) && max > min) {
                setLiveFollow(false);
                setZoomRange([min, max]);
                u.setScale('x', { min, max });
              }
              u.setSelect({ left: 0, width: 0, top: 0, height: 0 }, false);
            }
          },
        ],
        drawAxes: [
          (u) => {
            const state = latestDataRef.current;
            const ctx = u.ctx;
            const xs = u.data[0];
            if (!xs || xs.length < 2) return;

            ctx.save();
            // 1. Freeze bands + inline freeze duration label
            ctx.fillStyle = 'rgba(244, 63, 94, 0.18)';
            for (let i = 0; i < xs.length; i++) {
              const fz = state.bundle.inFreeze[i];
              if (fz && fz > 0) {
                const x0 = u.valToPos(xs[Math.max(0, i - 1)], 'x', true);
                const x1 = u.valToPos(xs[i], 'x', true);
                if (x1 >= u.bbox.left && x0 <= u.bbox.left + u.bbox.width) {
                  ctx.fillRect(x0, u.bbox.top, Math.max(3, x1 - x0), u.bbox.height);
                }
              }
            }

            // 2. Reference threshold lines (30fps target or +-80ms sync tolerance)
            ctx.setLineDash([4, 4]);
            ctx.lineWidth = 1;
            if (state.lens === 'throughput') {
              const y30 = u.valToPos(30, 'right', true);
              if (y30 >= u.bbox.top && y30 <= u.bbox.top + u.bbox.height) {
                ctx.strokeStyle = 'rgba(245, 158, 11, 0.30)';
                ctx.beginPath();
                ctx.moveTo(u.bbox.left, y30);
                ctx.lineTo(u.bbox.left + u.bbox.width, y30);
                ctx.stroke();
              }
            } else if (state.lens === 'transport') {
              for (const refMs of [80, -80]) {
                const yRef = u.valToPos(refMs, 'ms', true);
                if (yRef >= u.bbox.top && yRef <= u.bbox.top + u.bbox.height) {
                  ctx.strokeStyle = 'rgba(244, 63, 94, 0.25)';
                  ctx.beginPath();
                  ctx.moveTo(u.bbox.left, yRef);
                  ctx.lineTo(u.bbox.left + u.bbox.width, yRef);
                  ctx.stroke();
                }
              }
            }
            ctx.restore();
          },
        ],
        draw: [
          (u) => {
            const state = latestDataRef.current;
            if (!state.showEventLabels) return;
            const ctx = u.ctx;
            const dpr = window.devicePixelRatio || 1;
            ctx.save();
            ctx.font = `${Math.round(10 * dpr)}px "JetBrains Mono", sans-serif`;

            let drawnIdx = 0;
            let lastLabelX = -999;
            const tagged = state.streamEvents.filter((item) => item.tag !== null);
            for (const item of tagged) {
              const x = u.valToPos(item.sec, 'x', true);
              if (x < u.bbox.left + 8 || x > u.bbox.left + u.bbox.width - 8) continue;

              // Vertical event marker line
              ctx.strokeStyle = `${item.tag!.color}66`;
              ctx.lineWidth = Math.max(1, dpr);
              ctx.setLineDash([3 * dpr, 3 * dpr]);
              ctx.beginPath();
              ctx.moveTo(x, u.bbox.top);
              ctx.lineTo(x, u.bbox.top + u.bbox.height);
              ctx.stroke();

              // Avoid crowding labels when multiple events share the same second
              if (Math.abs(x - lastLabelX) < 42 * dpr) continue;
              lastLabelX = x;

              const txt = item.tag!.text;
              const padX = 4 * dpr;
              const tw = ctx.measureText(txt).width + padX * 2;
              const th = 14 * dpr;
              const row = drawnIdx % 2;
              const bx = Math.min(
                u.bbox.left + u.bbox.width - tw - 2,
                Math.max(u.bbox.left + 2, x - tw / 2),
              );
              const by = u.bbox.top + 4 * dpr + row * (th + 3 * dpr);

              ctx.setLineDash([]);
              ctx.fillStyle = 'rgba(9, 9, 11, 0.88)';
              ctx.strokeStyle = item.tag!.color;
              ctx.lineWidth = Math.max(1, dpr * 0.9);
              ctx.beginPath();
              ctx.roundRect(bx, by, tw, th, 3 * dpr);
              ctx.fill();
              ctx.stroke();

              ctx.fillStyle = item.tag!.color;
              ctx.textBaseline = 'middle';
              ctx.fillText(txt, bx + padX, by + th / 2 + 0.5 * dpr);
              drawnIdx += 1;
            }
            ctx.restore();
          },
        ],
        setCursor: [
          (u) => {
            const idx = u.cursor.idx;
            if (idx === null || idx === undefined || u.cursor.left === undefined || u.cursor.left < 0) {
              setHoverInfo(null);
              return;
            }
            const tSec = u.data[0]?.[idx];
            if (!tSec) {
              setHoverInfo(null);
              return;
            }
            const state = latestDataRef.current;
            const rows: { label: string; value: string; color: string }[] = [];
            state.bundle.specs.forEach((sp, i) => {
              if (state.hiddenSeries.has(sp.key)) return;
              const raw = u.data[i + 1]?.[idx];
              if (raw !== null && raw !== undefined && Number.isFinite(raw)) {
                const formatted =
                  sp.unit === 'kbps'
                    ? `${Math.round(raw).toLocaleString()} kbps`
                    : `${raw.toFixed(1)} ${sp.unit}`;
                rows.push({ label: sp.label, value: formatted, color: sp.stroke });
              }
            });

            const nearby = state.streamEvents.find((e) => Math.abs(e.sec - tSec) <= 0.9);
            setHoverInfo({
              leftPx: u.cursor.left + u.bbox.left / (window.devicePixelRatio || 1),
              tsMs: tSec * 1000,
              rows,
              nearbyEvent: nearby ? `${nearby.ev.kind}` : undefined,
            });
          },
        ],
      },
      series: [
        { label: '时间' },
        ...cur.bundle.specs.map((sp) => ({
          label: sp.label,
          scale: sp.scale,
          stroke: sp.stroke,
          fill: sp.fill,
          width: sp.width ?? 1.6,
          dash: sp.dash,
          spanGaps: true,
          show: !cur.hiddenSeries.has(sp.key),
        })),
      ],
    };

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

    const ro = new ResizeObserver(() => {
      syncSize();
    });
    ro.observe(host);

    // Wheel zoom centered on cursor timestamp
    const onWheel = (ev: WheelEvent) => {
      const u = plotRef.current;
      if (!u || !u.data[0] || u.data[0].length < 3) return;
      ev.preventDefault();
      const xMin = u.scales.x.min ?? u.data[0][0];
      const xMax = u.scales.x.max ?? u.data[0][u.data[0].length - 1];
      const span = xMax - xMin;
      if (span <= 0) return;

      if (ev.shiftKey) {
        // Horizontal pan
        const shift = (ev.deltaY > 0 ? 0.15 : -0.15) * span;
        const next: [number, number] = [xMin + shift, xMax + shift];
        setLiveFollow(false);
        setZoomRange(next);
        u.setScale('x', { min: next[0], max: next[1] });
        return;
      }

      const rect = host.getBoundingClientRect();
      const dpr = window.devicePixelRatio || 1;
      const plotLeftCss = u.bbox.left / dpr;
      const plotWidthCss = u.bbox.width / dpr;
      const rel = Math.max(0, Math.min(1, (ev.clientX - rect.left - plotLeftCss) / Math.max(1, plotWidthCss)));
      const anchor = xMin + rel * span;
      const factor = ev.deltaY < 0 ? 0.78 : 1.28;
      const fullSpan = Math.max(5, u.data[0][u.data[0].length - 1] - u.data[0][0]);
      const newSpan = Math.max(2.5, Math.min(fullSpan * 1.05, span * factor));

      if (newSpan >= fullSpan && ev.deltaY > 0) {
        setZoomRange(null);
        setLiveFollow(true);
        const [min, max] = computeXBounds(Array.from(u.data[0]), null);
        u.setScale('x', { min, max });
      } else {
        const nMin = anchor - rel * newSpan;
        const nMax = nMin + newSpan;
        setLiveFollow(false);
        setZoomRange([nMin, nMax]);
        u.setScale('x', { min: nMin, max: nMax });
      }
    };

    host.addEventListener('wheel', onWheel, { passive: false });

    return () => {
      window.cancelAnimationFrame(rafId);
      host.removeEventListener('wheel', onWheel);
      ro.disconnect();
      plot.destroy();
      plotRef.current = null;
    };
  }, [lens]);

  // Atomically commit new time-series points, x-scale bounds, and series visibility in uPlot.batch()
  // NOTE: Never call bare `u.redraw()` after `u.setData()` — uPlot queues scale commits on a microtask,
  // so synchronous `u.redraw()` reads the old uncommitted `scales.x.min` (`null` on initial empty mount)
  // and overwrites `pendScales.x` back to `null`, hiding both the X-axis and all series paths!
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

  // Optional Grafana deep-link using current visible time window (localStorage override -> server config)
  const grafanaBaseUrl =
    localStorage.getItem('yams_ext_grafana_url') || serverInfo?.monitoring?.grafana_url || '';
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
      {/* Row 1: Lens Tabs + Window + Zoom Controls */}
      <div className="px-3 py-1.5 border-b border-zinc-800 bg-zinc-950/80 flex flex-wrap items-center justify-between gap-2 text-xs shrink-0">
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-semibold text-zinc-200">时间轴</span>

          {/* 3 Metric Lenses */}
          <div className="flex p-0.5 rounded bg-zinc-950 border border-zinc-800 text-[11px]">
            {(
              [
                ['overview', '综合总览'],
                ['throughput', '码率与帧率'],
                ['transport', '延迟·抖动·丢包'],
                ['queues', '队列堆积'],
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

      {/* Row 2: Interactive Click-to-Toggle / Alt+Click-to-Solo Series Label Pills */}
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

        {activeSessionKey && (
          <span className="text-[11px] text-amber-300 mono-num">
            当前对比会话: #{shortId(activeSessionKey.split(':')[1])}
          </span>
        )}
      </div>

      {/* Row 3: Discrete Event Pin Strip */}
      <div className="h-5 px-12 border-b border-zinc-900 bg-zinc-950/40 relative flex items-center shrink-0">
        <span className="absolute left-3 text-[10px] text-zinc-500 mono-num">
          {hoveredEvent
            ? `${hoveredEvent.kind} (${formatTimeClock(hoveredEvent.last_seen_unix_ms)})`
            : '事件轨'}
        </span>
        {streamEvents.map(({ ev, pct }) => (
          <button
            key={ev.seq}
            style={{ left: `${pct}%` }}
            onMouseEnter={() => setHoveredEvent(ev)}
            onMouseLeave={() => setHoveredEvent(null)}
            onClick={() => {
              if (ev.node) {
                const matched = streamSessions.find((s) => s.meta.key === ev.node);
                if (matched) setSelectedNodeKey(`${matched.meta.kind}:${matched.meta.key}`);
              }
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

      {/* Row 4: uPlot Interactive Canvas + Floating Crosshair Tooltip */}
      <div
        ref={chartHostRef}
        onDoubleClick={resetZoom}
        onMouseLeave={() => setHoverInfo(null)}
        className="flex-1 min-h-[120px] px-1.5 pt-0.5 overflow-hidden relative"
      >
        {bundle.ts.length === 0 && (
          <div className="absolute inset-0 flex items-center justify-center text-xs text-zinc-500 pointer-events-none">
            流上线后将从当前时刻开始累积多轨同步时序曲线（支持拖拽框选与滚轮缩放）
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
