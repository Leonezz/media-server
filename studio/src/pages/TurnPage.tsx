import { useMemo, useState } from 'react';
import type { NodeReport, TurnAllocationSnapshot } from '@/types/observability';
import { NodeInspector } from '@/components/stream/NodeInspector';
import { useStudioStore } from '@/core/store';
import { cn, formatKbps } from '@/lib/utils';

export function TurnPage() {
  const sessions = useStudioStore((s) => s.sessions);
  const [selectedKey, setSelectedKey] = useState<string | null>(null);

  const allocations = useMemo(
    () =>
      sessions.filter(
        (n): n is NodeReport<TurnAllocationSnapshot> => n.meta.kind === 'turn_allocation',
      ),
    [sessions],
  );

  const selectedReport = useMemo(
    () => allocations.find((a) => a.meta.key === selectedKey) ?? allocations[0] ?? null,
    [allocations, selectedKey],
  );

  const activeCount = allocations.filter((a) => a.lifecycle.state === 'active').length;

  return (
    <div className="h-full flex flex-col p-4 gap-3.5 overflow-hidden">
      <div className="px-4 py-3 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-wrap items-center justify-between gap-3 shrink-0">
        <div>
          <h1 className="text-sm font-semibold text-zinc-100">TURN 中继分配</h1>
          <p className="text-xs text-zinc-400 mt-0.5">
            查看活跃与历史五元组 Allocation、授权对端 IP 表、ChannelBinding 与中继速率
          </p>
        </div>
        <div className="flex items-center gap-4 text-xs mono-num">
          <span>
            活跃分配: <b className="text-fuchsia-300">{activeCount}</b>
          </span>
          <span>总记录: {allocations.length}</span>
        </div>
      </div>

      <div className="flex-1 grid grid-cols-1 lg:grid-cols-12 gap-3.5 min-h-0">
        <div className="lg:col-span-4 rounded-xl bg-[#111114] border border-zinc-800/90 overflow-y-auto p-2.5 space-y-2">
          {allocations.length === 0 ? (
            <div className="p-8 text-center text-xs text-zinc-500">
              当前暂无活跃 TURN Allocation 节点
            </div>
          ) : (
            allocations.map((alloc) => {
              const s = alloc.snapshot;
              const isSel = selectedReport?.meta.key === alloc.meta.key;
              return (
                <div
                  key={`${alloc.meta.key}-${alloc.lifecycle.state}`}
                  onClick={() => setSelectedKey(alloc.meta.key)}
                  className={cn(
                    'p-3 rounded-lg border cursor-pointer space-y-1 text-xs mono-num',
                    isSel
                      ? 'bg-zinc-900 border-fuchsia-500/50'
                      : 'bg-zinc-950/70 border-zinc-800 hover:border-zinc-700',
                  )}
                >
                  <div className="flex items-center justify-between">
                    <span className="font-semibold text-fuchsia-300">{s.relayed_addr}</span>
                    <span
                      className={
                        alloc.lifecycle.state === 'active'
                          ? 'text-emerald-400 text-[11px]'
                          : 'text-amber-300 text-[11px]'
                      }
                    >
                      {alloc.lifecycle.state === 'active'
                        ? `TTL ${Math.round(s.lifetime_remaining_s)}s`
                        : '已关闭'}
                    </span>
                  </div>
                  <div className="text-[11px] text-zinc-400 truncate">{s.five_tuple}</div>
                  <div className="text-[11px] text-zinc-300">
                    上行 {formatKbps(s.client_to_peer_channel_kbps + s.client_to_peer_send_kbps)} ·
                    下行 {formatKbps(s.peer_to_client_kbps)}
                  </div>
                </div>
              );
            })
          )}
        </div>

        <div className="lg:col-span-8 min-h-0">
          <NodeInspector report={selectedReport} emptyHint="选择左侧 TURN Allocation 查看五元组与通道表" />
        </div>
      </div>
    </div>
  );
}
