import { useMemo, useState } from 'react';
import type {
  NodeReport,
  StunServerSnapshot,
  TurnAllocationSnapshot,
  TurnClientSnapshot,
} from '@/types/observability';
import { NodeInspector } from '@/components/stream/NodeInspector';
import { useStudioStore } from '@/core/store';
import { cn, formatKbps } from '@/lib/utils';

type NatFilter = 'all' | 'turn_allocation' | 'turn_client' | 'stun_server';

export function TurnPage() {
  const sessions = useStudioStore((s) => s.sessions);
  const [selectedKey, setSelectedKey] = useState<string | null>(null);
  const [filter, setFilter] = useState<NatFilter>('all');

  const natNodes = useMemo(
    () =>
      sessions.filter(
        (n) =>
          n.meta.kind === 'turn_allocation' ||
          n.meta.kind === 'turn_client' ||
          n.meta.kind === 'stun_server',
      ),
    [sessions],
  );

  const visibleNodes = useMemo(
    () => (filter === 'all' ? natNodes : natNodes.filter((n) => n.meta.kind === filter)),
    [filter, natNodes],
  );

  const selectedReport = useMemo(
    () => visibleNodes.find((a) => a.meta.key === selectedKey) ?? visibleNodes[0] ?? null,
    [visibleNodes, selectedKey],
  );

  const activeAllocs = natNodes.filter(
    (n) => n.meta.kind === 'turn_allocation' && n.lifecycle.state === 'active',
  ).length;
  const activeClients = natNodes.filter(
    (n) => n.meta.kind === 'turn_client' && n.lifecycle.state === 'active',
  ).length;
  const activeStun = natNodes.filter(
    (n) => n.meta.kind === 'stun_server' && n.lifecycle.state === 'active',
  ).length;

  return (
    <div className="h-full flex flex-col p-4 gap-3.5 overflow-hidden">
      <div className="px-4 py-3 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-wrap items-center justify-between gap-3 shrink-0">
        <div>
          <h1 className="text-sm font-semibold text-zinc-100">STUN 穿透与 TURN 中继</h1>
          <p className="text-xs text-zinc-400 mt-0.5">
            查看 TURN 服务端五元组 Allocation、级联 TURN Client 中继会话与 STUN Binding 监听节点
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-4 text-xs mono-num">
          <span>
            TURN 分配: <b className="text-fuchsia-300">{activeAllocs}</b>
          </span>
          <span>
            TURN Client: <b className="text-sky-300">{activeClients}</b>
          </span>
          <span>
            STUN 监听: <b className="text-emerald-400">{activeStun}</b>
          </span>
          <span>总记录: {natNodes.length}</span>
        </div>
      </div>

      <div className="flex flex-wrap items-center gap-1.5 text-xs shrink-0">
        {(
          [
            { id: 'all', label: `全部 (${natNodes.length})` },
            { id: 'turn_allocation', label: 'TURN Allocation' },
            { id: 'turn_client', label: 'TURN Client' },
            { id: 'stun_server', label: 'STUN Server' },
          ] as const
        ).map((tab) => (
          <button
            key={tab.id}
            onClick={() => setFilter(tab.id)}
            className={cn(
              'px-2.5 py-1 rounded-md border mono-num cursor-pointer',
              filter === tab.id
                ? 'bg-zinc-800 border-zinc-700 text-zinc-100 font-medium'
                : 'bg-zinc-950 border-zinc-800 text-zinc-400 hover:text-zinc-200',
            )}
          >
            {tab.label}
          </button>
        ))}
      </div>

      <div className="flex-1 grid grid-cols-1 lg:grid-cols-12 gap-3.5 min-h-0">
        <div className="lg:col-span-4 rounded-xl bg-[#111114] border border-zinc-800/90 overflow-y-auto p-2.5 space-y-2">
          {visibleNodes.length === 0 ? (
            <div className="p-8 text-center text-xs text-zinc-500">
              当前暂无匹配的 STUN / TURN 节点
            </div>
          ) : (
            visibleNodes.map((node) => {
              const isSel = selectedReport?.meta.key === node.meta.key;
              if (node.meta.kind === 'turn_allocation') {
                const s = (node as NodeReport<TurnAllocationSnapshot>).snapshot;
                return (
                  <div
                    key={`${node.meta.key}-${node.lifecycle.state}`}
                    onClick={() => setSelectedKey(node.meta.key)}
                    className={cn(
                      'p-3 rounded-lg border cursor-pointer space-y-1 text-xs mono-num',
                      isSel
                        ? 'bg-zinc-900 border-fuchsia-500/50'
                        : 'bg-zinc-950/70 border-zinc-800 hover:border-zinc-700',
                    )}
                  >
                    <div className="flex items-center justify-between">
                      <span className="font-semibold text-fuchsia-300">
                        [TURN] {s.relayed_addr}
                      </span>
                      <span
                        className={
                          node.lifecycle.state === 'active'
                            ? 'text-emerald-400 text-[11px]'
                            : 'text-amber-300 text-[11px]'
                        }
                      >
                        {node.lifecycle.state === 'active'
                          ? `TTL ${Math.round(s.lifetime_remaining_s)}s`
                          : '已关闭'}
                      </span>
                    </div>
                    <div className="text-[11px] text-zinc-400 truncate">{s.five_tuple}</div>
                    <div className="text-[11px] text-zinc-300">
                      上行 {formatKbps(s.client_to_peer_channel_kbps + s.client_to_peer_send_kbps)}{' '}
                      · 下行 {formatKbps(s.peer_to_client_kbps)}
                    </div>
                  </div>
                );
              }
              if (node.meta.kind === 'turn_client') {
                const s = (node as NodeReport<TurnClientSnapshot>).snapshot;
                return (
                  <div
                    key={`${node.meta.key}-${node.lifecycle.state}`}
                    onClick={() => setSelectedKey(node.meta.key)}
                    className={cn(
                      'p-3 rounded-lg border cursor-pointer space-y-1 text-xs mono-num',
                      isSel
                        ? 'bg-zinc-900 border-sky-500/50'
                        : 'bg-zinc-950/70 border-zinc-800 hover:border-zinc-700',
                    )}
                  >
                    <div className="flex items-center justify-between">
                      <span className="font-semibold text-sky-300">
                        [TURN Client] {s.relayed_addr ?? s.server_addr}
                      </span>
                      <span
                        className={
                          node.lifecycle.state === 'active'
                            ? 'text-emerald-400 text-[11px]'
                            : 'text-amber-300 text-[11px]'
                        }
                      >
                        {s.state}
                      </span>
                    </div>
                    <div className="text-[11px] text-zinc-400 truncate">
                      Server {s.server_addr} · 用户 {s.username || '-'}
                    </div>
                    <div className="text-[11px] text-zinc-300">
                      TX {formatKbps(s.tx_kbps)} · RX {formatKbps(s.rx_kbps)}
                    </div>
                  </div>
                );
              }
              const s = (node as NodeReport<StunServerSnapshot>).snapshot;
              return (
                <div
                  key={`${node.meta.key}-${node.lifecycle.state}`}
                  onClick={() => setSelectedKey(node.meta.key)}
                  className={cn(
                    'p-3 rounded-lg border cursor-pointer space-y-1 text-xs mono-num',
                    isSel
                      ? 'bg-zinc-900 border-emerald-500/50'
                      : 'bg-zinc-950/70 border-zinc-800 hover:border-zinc-700',
                  )}
                >
                  <div className="flex items-center justify-between">
                    <span className="font-semibold text-emerald-400">
                      [STUN] {s.transport.toUpperCase()}://{s.listen_addr}
                    </span>
                    <span className="text-zinc-300 text-[11px]">
                      OK {s.binding_ok.toLocaleString()}
                    </span>
                  </div>
                  <div className="text-[11px] text-zinc-400">
                    入站 {formatKbps(s.rx_kbps)} · 出站 {formatKbps(s.tx_kbps)}
                  </div>
                </div>
              );
            })
          )}
        </div>

        <div className="lg:col-span-8 min-h-0">
          <NodeInspector report={selectedReport} emptyHint="选择左侧 STUN / TURN 节点查看详细指标" />
        </div>
      </div>
    </div>
  );
}
