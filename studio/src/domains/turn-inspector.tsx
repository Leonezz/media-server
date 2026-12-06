import type { NodeReport, TurnAllocationSnapshot } from '@/types/observability';
import { formatBytes, formatKbps, cn } from '@/lib/utils';

export function TurnAllocationInspector({
  report,
}: {
  report: NodeReport<TurnAllocationSnapshot>;
}) {
  const s = report.snapshot;
  const ttlPct = Math.max(0, Math.min(100, (s.lifetime_remaining_s / 600) * 100));

  return (
    <div className="space-y-3.5 text-xs mono-num">
      <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="font-sans font-semibold text-zinc-200">
            五元组映射 (用户: {s.username || '-'})
          </span>
          <span
            className={s.lifetime_remaining_s < 60 ? 'text-amber-300' : 'text-emerald-400'}
          >
            剩余有效期: {Math.round(s.lifetime_remaining_s)} s
          </span>
        </div>
        <div className="text-zinc-300 break-all">
          {s.five_tuple} ──▶ <span className="text-fuchsia-300 font-semibold">Relay {s.relayed_addr}</span>
        </div>
        <div className="h-1.5 rounded bg-zinc-900 overflow-hidden">
          <div
            style={{ width: `${ttlPct}%` }}
            className={s.lifetime_remaining_s < 60 ? 'h-full bg-amber-400' : 'h-full bg-emerald-500'}
          />
        </div>
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-3 gap-2.5">
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90">
          <div className="text-[11px] text-zinc-500">Client → Peer</div>
          <div className="text-zinc-100 mt-0.5">
            ChannelData: {formatKbps(s.client_to_peer_channel_kbps)}
          </div>
          <div className="text-[11px] text-zinc-400 mt-0.5">
            SendInd: {formatKbps(s.client_to_peer_send_kbps)} · {formatBytes(s.client_to_peer_total_bytes)}
          </div>
        </div>
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90">
          <div className="text-[11px] text-zinc-500">Peer → Client</div>
          <div className="text-zinc-100 mt-0.5">{formatKbps(s.peer_to_client_kbps)}</div>
          <div className="text-[11px] text-zinc-400 mt-0.5">
            累计: {formatBytes(s.peer_to_client_total_bytes)}
          </div>
        </div>
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90">
          <div className="text-[11px] text-zinc-500">未授权对端拦截</div>
          <div
            className={cn(
              'text-sm font-semibold mt-0.5',
              s.dropped_unauthorized_peer > 0 ? 'text-amber-300' : 'text-emerald-400',
            )}
          >
            {s.dropped_unauthorized_peer} pkts
          </div>
        </div>
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1.5">
          <div className="font-sans font-semibold text-zinc-200">
            Permissions ({s.sub_tables.permitted_peer_ips.length})
          </div>
          {s.sub_tables.permitted_peer_ips.length === 0 ? (
            <div className="text-zinc-500">暂无授权 IP</div>
          ) : (
            <div className="space-y-1">
              {s.sub_tables.permitted_peer_ips.map((ip) => (
                <div key={ip} className="text-zinc-300">
                  {ip}
                </div>
              ))}
            </div>
          )}
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1.5">
          <div className="font-sans font-semibold text-zinc-200">
            ChannelBindings ({s.sub_tables.channel_bindings.length})
          </div>
          {s.sub_tables.channel_bindings.length === 0 ? (
            <div className="text-zinc-500">暂无通道绑定</div>
          ) : (
            <div className="space-y-1">
              {s.sub_tables.channel_bindings.map((cb) => (
                <div key={cb.channel_number} className="text-zinc-300">
                  0x{cb.channel_number.toString(16)} ──▶ {cb.peer_addr}
                </div>
              ))}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
