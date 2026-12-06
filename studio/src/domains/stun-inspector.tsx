import type { NodeReport, StunServerSnapshot } from '@/types/observability';
import { formatBytes, formatKbps, cn } from '@/lib/utils';

export function StunServerInspector({
  report,
}: {
  report: NodeReport<StunServerSnapshot>;
}) {
  const s = report.snapshot;
  const totalErr =
    s.err_400 + s.err_401 + (s.err_403 ?? 0) + s.err_420 + s.err_438;
  const totalDrop =
    s.dropped_bad_fingerprint + s.dropped_malformed + s.dropped_non_request;

  return (
    <div className="space-y-3.5 text-xs mono-num">
      <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 flex flex-wrap items-center justify-between gap-2">
        <div className="space-y-0.5">
          <div className="font-sans font-semibold text-zinc-200">
            RFC 8489 STUN Binding 服务监听
          </div>
          <div className="text-fuchsia-300 font-semibold">
            {s.transport.toUpperCase()}://{s.listen_addr}
          </div>
        </div>
        <div className="text-right">
          <div className="text-emerald-400 font-semibold">
            Binding 成功: {s.binding_ok.toLocaleString()}
          </div>
          <div className="text-[11px] text-zinc-400">
            入站 {formatKbps(s.rx_kbps)} ({formatBytes(s.rx_total_bytes)}) · 出站{' '}
            {formatKbps(s.tx_kbps)} ({formatBytes(s.tx_total_bytes)})
          </div>
        </div>
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2">
          <div className="flex items-center justify-between">
            <span className="font-sans font-semibold text-zinc-200">
              协议错误响应统计
            </span>
            <span
              className={cn(
                'text-[11px] font-semibold',
                totalErr > 0 ? 'text-amber-300' : 'text-emerald-400',
              )}
            >
              合计 {totalErr.toLocaleString()}
            </span>
          </div>
          <div className="grid grid-cols-2 gap-1.5 text-[11px]">
            <div className="flex justify-between text-zinc-300">
              <span className="text-zinc-500">400 Bad Request:</span>
              <span>{s.err_400}</span>
            </div>
            <div className="flex justify-between text-zinc-300">
              <span className="text-zinc-500">401 Unauth:</span>
              <span>{s.err_401}</span>
            </div>
            <div className="flex justify-between text-zinc-300">
              <span className="text-zinc-500">403 Forbidden:</span>
              <span>{s.err_403 ?? 0}</span>
            </div>
            <div className="flex justify-between text-zinc-300">
              <span className="text-zinc-500">420 Unknown Attr:</span>
              <span>{s.err_420}</span>
            </div>
            <div className="flex justify-between text-zinc-300">
              <span className="text-zinc-500">438 Stale Nonce:</span>
              <span>{s.err_438}</span>
            </div>
          </div>
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2">
          <div className="flex items-center justify-between">
            <span className="font-sans font-semibold text-zinc-200">
              静默丢弃统计 (Silent Discard)
            </span>
            <span
              className={cn(
                'text-[11px] font-semibold',
                totalDrop > 0 ? 'text-amber-300' : 'text-emerald-400',
              )}
            >
              合计 {totalDrop.toLocaleString()}
            </span>
          </div>
          <div className="space-y-1 text-[11px]">
            <div className="flex justify-between text-zinc-300">
              <span className="text-zinc-500">CRC32 指纹错误 (Bad Fingerprint):</span>
              <span>{s.dropped_bad_fingerprint}</span>
            </div>
            <div className="flex justify-between text-zinc-300">
              <span className="text-zinc-500">畸形报文 (Malformed):</span>
              <span>{s.dropped_malformed}</span>
            </div>
            <div className="flex justify-between text-zinc-300">
              <span className="text-zinc-500">非请求类报文 (Non-Request):</span>
              <span>{s.dropped_non_request}</span>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
