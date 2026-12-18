import type uPlot from 'uplot';
import {
  computeXBounds,
  type TaggedStreamEvent,
  type TimelineBundle,
  type TimelineLens,
} from './timeline-series';

export interface TimelineLatestState {
  bundle: TimelineBundle;
  streamEvents: TaggedStreamEvent[];
  showEventLabels: boolean;
  hiddenSeries: Set<string>;
  lens: TimelineLens;
}

export interface HoverInfoState {
  leftPx: number;
  tsMs: number;
  rows: { label: string; value: string; color: string }[];
  nearbyEvent?: string;
}

export function buildTimelineUplotOptions(params: {
  lens: TimelineLens;
  initSize: { width: number; height: number };
  latestDataRef: React.RefObject<TimelineLatestState>;
  onZoomSelect: (range: [number, number]) => void;
  onHoverChange: (info: HoverInfoState | null) => void;
}): uPlot.Options {
  const { lens, initSize, latestDataRef, onZoomSelect, onHoverChange } = params;
  const cur = latestDataRef.current;
  const leftScale = lens === 'protocol' ? 'count' : lens === 'transport' ? 'ms' : lens === 'queues' ? 'frames' : 'kbps';
  const rightScale = lens === 'protocol' ? 'kbps' : lens === 'throughput' ? 'right' : lens === 'transport' ? 'pct' : 'ms';

  return {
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
            leftScale === 'count' ? Math.round(v).toLocaleString() : leftScale === 'kbps'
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
        show: cur.bundle.specs.some((spec) => spec.scale === rightScale),
        stroke: rightScale === 'right' ? '#f59e0b' : rightScale === 'pct' ? '#f43f5e' : '#38bdf8',
        grid: { show: false },
        font: '10px "JetBrains Mono", monospace',
        size: 50,
        values: (_, vals) =>
          vals.map((v) =>
            rightScale === 'kbps' ? `${Math.round(v)}k` : rightScale === 'right'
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
              onZoomSelect([min, max]);
              u.setScale('x', { min, max });
            }
            u.setSelect({ left: 0, width: 0, top: 0, height: 0 }, false);
          }
        },
      ],
      drawAxes: [
        (u) => {
          const state = latestDataRef.current;
          if (!state) return;
          const ctx = u.ctx;
          const xs = u.data[0];
          if (!xs || xs.length < 2) return;

          ctx.save();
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
          if (!state || !state.showEventLabels) return;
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

            ctx.strokeStyle = `${item.tag!.color}66`;
            ctx.lineWidth = Math.max(1, dpr);
            ctx.setLineDash([3 * dpr, 3 * dpr]);
            ctx.beginPath();
            ctx.moveTo(x, u.bbox.top);
            ctx.lineTo(x, u.bbox.top + u.bbox.height);
            ctx.stroke();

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
            onHoverChange(null);
            return;
          }
          const tSec = u.data[0]?.[idx];
          if (!tSec) {
            onHoverChange(null);
            return;
          }
          const state = latestDataRef.current;
          if (!state) return;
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
          onHoverChange({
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
}

export function attachTimelineWheelZoom(params: {
  host: HTMLElement;
  plotRef: React.RefObject<uPlot | null>;
  onZoomChange: (range: [number, number] | null, follow: boolean) => void;
}): () => void {
  const { host, plotRef, onZoomChange } = params;
  const onWheel = (ev: WheelEvent) => {
    const u = plotRef.current;
    if (!u || !u.data[0] || u.data[0].length < 3) return;
    ev.preventDefault();
    const xMin = u.scales.x.min ?? u.data[0][0];
    const xMax = u.scales.x.max ?? u.data[0][u.data[0].length - 1];
    const span = xMax - xMin;
    if (span <= 0) return;

    if (ev.shiftKey) {
      const shift = (ev.deltaY > 0 ? 0.15 : -0.15) * span;
      const next: [number, number] = [xMin + shift, xMax + shift];
      onZoomChange(next, false);
      u.setScale('x', { min: next[0], max: next[1] });
      return;
    }

    const rect = host.getBoundingClientRect();
    const dpr = window.devicePixelRatio || 1;
    const plotLeftCss = u.bbox.left / dpr;
    const plotWidthCss = u.bbox.width / dpr;
    const rel = Math.max(
      0,
      Math.min(1, (ev.clientX - rect.left - plotLeftCss) / Math.max(1, plotWidthCss)),
    );
    const anchor = xMin + rel * span;
    const factor = ev.deltaY < 0 ? 0.78 : 1.28;
    const fullSpan = Math.max(5, u.data[0][u.data[0].length - 1] - u.data[0][0]);
    const newSpan = Math.max(2.5, Math.min(fullSpan * 1.05, span * factor));

    if (newSpan >= fullSpan && ev.deltaY > 0) {
      onZoomChange(null, true);
      const [min, max] = computeXBounds(Array.from(u.data[0]), null);
      u.setScale('x', { min, max });
    } else {
      const nMin = anchor - rel * newSpan;
      const nMax = nMin + newSpan;
      onZoomChange([nMin, nMax], false);
      u.setScale('x', { min: nMin, max: nMax });
    }
  };

  host.addEventListener('wheel', onWheel, { passive: false });
  return () => host.removeEventListener('wheel', onWheel);
}
