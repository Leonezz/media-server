import { useMemo, useState } from 'react';
import { NodeInspector } from '@/components/stream/NodeInspector';
import { cn, formatDurationMs, formatTimeClock, protocolBadgeStyle } from '@/lib/utils';
import type { NodeReport } from '@/types/observability';

export function ClosedArchiveTab({ closedNodes }: { closedNodes: NodeReport[] }) {
  const [selectedClosedId, setSelectedClosedId] = useState<string | null>(null);

  const selectedNode = useMemo(
    () =>
      closedNodes.find((n) => `${n.meta.kind}:${n.meta.key}:${n.meta.id}` === selectedClosedId) ??
      closedNodes[0] ??
      null,
    [closedNodes, selectedClosedId],
  );

  return (
    <div className="flex-1 grid grid-cols-1 lg:grid-cols-12 gap-3.5 min-h-0">
      <div className="lg:col-span-4 rounded-xl bg-[#111114] border border-zinc-800/90 overflow-y-auto p-2.5 space-y-2">
        {closedNodes.length === 0 ? (
          <div className="p-8 text-center text-xs text-zinc-500">当前暂无已关闭归档节点</div>
        ) : (
          closedNodes.map((node) => {
            const uid = `${node.meta.kind}:${node.meta.key}:${node.meta.id}`;
            const isSel =
              selectedNode &&
              `${selectedNode.meta.kind}:${selectedNode.meta.key}:${selectedNode.meta.id}` === uid;
            const closedLife = node.lifecycle.state === 'closed' ? node.lifecycle : null;

            return (
              <div
                key={uid}
                onClick={() => setSelectedClosedId(uid)}
                className={cn(
                  'p-3 rounded-lg border cursor-pointer space-y-1 text-xs mono-num',
                  isSel
                    ? 'bg-zinc-900 border-amber-500/50'
                    : 'bg-zinc-950/70 border-zinc-800 hover:border-zinc-700',
                )}
              >
                <div className="flex items-center justify-between gap-2">
                  <span
                    className={cn(
                      'px-1.5 py-0.5 rounded border text-[10px] uppercase',
                      protocolBadgeStyle(node.meta.kind),
                    )}
                  >
                    {node.meta.kind.replace('_session', '')}
                  </span>
                  <span className="text-[11px] text-zinc-500">
                    {closedLife ? formatTimeClock(closedLife.closed_unix_ms) : ''}
                  </span>
                </div>
                <div className="text-zinc-100 font-semibold break-all">{node.meta.key}</div>
                <div className="flex items-center justify-between text-[11px] text-zinc-400">
                  <span className="text-amber-300">原因: {closedLife?.reason ?? '-'}</span>
                  <span>存活 {formatDurationMs(node.uptime_ms)}</span>
                </div>
              </div>
            );
          })
        )}
      </div>

      <div className="lg:col-span-8 min-h-0">
        <NodeInspector report={selectedNode} emptyHint="选择左侧已关闭记录复盘断开前状态" />
      </div>
    </div>
  );
}
