import { useLayoutEffect, useRef } from 'react';
import { Handle, Position, type Node, type NodeProps } from '@xyflow/react';
import { cn, protocolBadgeStyle } from '@/lib/utils';
import type { CardNodeData, ColumnRole, MetricCell } from './types';

function useCardSizeObserver(
  ref: React.RefObject<HTMLDivElement | null>,
  role: ColumnRole,
  onMeasure?: (role: ColumnRole, widthPx: number, heightPx: number) => void,
) {
  const cbRef = useRef(onMeasure);
  cbRef.current = onMeasure;

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const report = () => {
      const w = Math.ceil(el.offsetWidth);
      const h = Math.ceil(el.offsetHeight);
      if (w > 0 && h > 0) {
        cbRef.current?.(role, w, h);
      }
    };
    report();
    const ro = new ResizeObserver(report);
    ro.observe(el);
    return () => ro.disconnect();
  }, [ref, role]);
}

function cellToneClass(tone: MetricCell['tone']): string {
  switch (tone) {
    case 'ok':
      return 'text-emerald-400';
    case 'warn':
      return 'text-amber-300 font-semibold';
    case 'err':
      return 'text-rose-400 font-semibold';
    case 'accent':
      return 'text-sky-300';
    default:
      return 'text-zinc-100';
  }
}

export function EndpointNodeCard({ data }: NodeProps<Node<CardNodeData>>) {
  const cardRef = useRef<HTMLDivElement | null>(null);
  useCardSizeObserver(cardRef, data.columnRole, data.onMeasure);

  const borderCol =
    data.status === 'err'
      ? 'border-rose-500'
      : data.status === 'closed'
        ? 'border-amber-500/60 border-dashed opacity-75'
        : data.selected
          ? 'border-sky-400 ring-2 ring-sky-500/30'
          : 'border-zinc-700/90 hover:border-zinc-500';

  return (
    <div
      ref={cardRef}
      style={{ minWidth: data.minWidthPx }}
      className={cn(
        'w-max rounded-lg bg-[#141418] border p-2.5 text-xs mono-num shadow-md relative',
        borderCol,
      )}
    >
      <Handle type="target" position={Position.Left} className="!bg-zinc-500 !w-2 !h-2" />
      <Handle type="source" position={Position.Right} className="!bg-zinc-500 !w-2 !h-2" />

      <div className="flex items-center justify-between gap-3 whitespace-nowrap">
        <span
          className={cn(
            'px-1.5 py-0.5 rounded border text-[10px] font-semibold uppercase',
            protocolBadgeStyle(data.badge),
          )}
        >
          {data.badge}
        </span>
        <div className="flex items-center gap-1.5">
          {data.turnRelayed && (
            <span className="px-1 py-0.5 rounded bg-fuchsia-500/20 text-fuchsia-300 text-[9px]">
              TURN
            </span>
          )}
          <span className="text-[11px] text-zinc-400">{data.title}</span>
          <span
            className={cn(
              'w-2 h-2 rounded-full shrink-0',
              data.status === 'err'
                ? 'bg-rose-500'
                : data.status === 'warn' || data.status === 'closed'
                  ? 'bg-amber-400'
                  : 'bg-emerald-400',
            )}
          />
        </div>
      </div>

      <div className="text-[11px] text-zinc-400 whitespace-nowrap mt-1">{data.subtitle}</div>

      <div className="grid grid-cols-2 gap-1.5 mt-2">
        {data.cells.map((cell) => (
          <div
            key={cell.label}
            className="px-2 py-1 rounded bg-zinc-900/90 border border-zinc-800/90 whitespace-nowrap"
          >
            <div className="text-[9px] text-zinc-500 leading-tight">{cell.label}</div>
            <div className={cn('text-[11px] leading-snug mt-0.5', cellToneClass(cell.tone))}>
              {cell.value}
            </div>
          </div>
        ))}
      </div>

      {(data.footerLeft || data.footerRight) && (
        <div className="flex items-center justify-between gap-3 text-[10px] text-zinc-400 whitespace-nowrap mt-1.5 pt-1 border-t border-zinc-800/70">
          <span>{data.footerLeft}</span>
          <span className="text-zinc-500">{data.footerRight}</span>
        </div>
      )}
    </div>
  );
}

export function HubNodeCard({ data }: NodeProps<Node<CardNodeData>>) {
  const cardRef = useRef<HTMLDivElement | null>(null);
  useCardSizeObserver(cardRef, data.columnRole, data.onMeasure);

  return (
    <div
      ref={cardRef}
      style={{ minWidth: data.minWidthPx }}
      className={cn(
        'w-max rounded-xl bg-[#16161d] border-2 p-3 text-xs mono-num shadow-lg relative',
        data.pliThrottleFlash
          ? 'border-amber-400 ring-4 ring-amber-400/25'
          : data.selected
            ? 'border-sky-400 ring-2 ring-sky-500/30'
            : 'border-sky-500/50 hover:border-sky-400',
      )}
    >
      <Handle type="target" position={Position.Left} className="!bg-sky-400 !w-2.5 !h-2.5" />
      <Handle type="source" position={Position.Right} className="!bg-sky-400 !w-2.5 !h-2.5" />

      <div className="flex items-center justify-between gap-3 whitespace-nowrap">
        <span className="text-[11px] font-bold text-sky-400">StreamCenter 中枢</span>
        <span className="text-[11px] text-zinc-200 font-semibold">{data.title}</span>
      </div>

      <div className="text-[11px] text-zinc-300 whitespace-nowrap mt-1">{data.subtitle}</div>

      <div className="grid grid-cols-2 gap-1.5 mt-2">
        {data.cells.map((cell) => (
          <div
            key={cell.label}
            className="px-2 py-1 rounded bg-zinc-950 border border-zinc-800 whitespace-nowrap"
          >
            <div className="text-[9px] text-zinc-500 leading-tight">{cell.label}</div>
            <div className={cn('text-[11px] leading-snug mt-0.5', cellToneClass(cell.tone))}>
              {cell.value}
            </div>
          </div>
        ))}
      </div>

      {(data.footerLeft || data.footerRight) && (
        <div className="flex items-center justify-between gap-3 text-[10px] whitespace-nowrap mt-2 pt-1.5 border-t border-zinc-800/80">
          <span className="text-zinc-300">{data.footerLeft}</span>
          <span className="text-sky-300">{data.footerRight}</span>
        </div>
      )}
    </div>
  );
}

export const topologyNodeTypes = {
  endpointCard: EndpointNodeCard,
  hubCard: HubNodeCard,
};
