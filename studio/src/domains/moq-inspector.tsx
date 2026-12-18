import type { MoqSessionSnapshot, NodeReport } from '@/types/observability';
import { formatBytes, formatKbps } from '@/lib/utils';
import { LatencyCard, StallBar } from '@/components/shared/TelemetryWidgets';

export function MoqSessionInspector({
  report,
}: {
  report: NodeReport<MoqSessionSnapshot>;
}) {
  const s = report.snapshot;
  const t = s.transport;
  const c = s.control;

  return (
    <div className="space-y-3.5 text-xs">
      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3 mono-num">
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1.5">
          <div className="flex items-center justify-between">
            <span className="font-sans font-semibold text-zinc-200">QUIC / 承载层</span>
            <span className="px-1.5 py-0.5 rounded bg-violet-500/15 border border-violet-500/30 text-[10px] text-violet-300 uppercase">
              {t.underlay === 'webtransport' ? 'WebTransport (H3)' : 'Native QUIC'}
            </span>
          </div>
          <div className="text-[11px] text-zinc-300 truncate">
            ALPN: <span className="text-zinc-100">{t.alpn || '-'}</span> · {t.negotiated_version}
          </div>
          <div className="text-[11px] text-zinc-400">
            RTT: <span className="text-emerald-400">{t.rtt_ms.toFixed(1)} ms</span> · CWND:{' '}
            {formatBytes(t.cwnd_bytes)}
          </div>
          <div className="text-[11px] text-zinc-500">
            Sent: {t.sent_packets.toLocaleString()} pkts · Lost:{' '}
            <span className={t.lost_packets > 0 ? 'text-amber-400' : 'text-zinc-400'}>
              {t.lost_packets}
            </span>{' '}
            · Cong: {t.congestion_events}
          </div>
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1.5">
          <div className="flex items-center justify-between">
            <span className="font-sans font-semibold text-zinc-200">MOQT 控制与流调度</span>
            <span
              className={
                c.setup_completed ? 'text-emerald-400 text-[11px]' : 'text-amber-400 text-[11px]'
              }
            >
              {c.setup_completed
                ? `✓ SETUP (${c.setup_ms?.toFixed(1) ?? 0}ms)`
                : '等待 SETUP'}
            </span>
          </div>
          <div className="text-zinc-100 font-semibold">{formatKbps(s.bitrate_kbps)}</div>
          <div className="text-[11px] text-zinc-400">
            Req RX/TX: {c.requests_rx}/{c.requests_tx} · Sub: {c.active_subscriptions} · Pub:{' '}
            {c.active_publications}
          </div>
          <div className={c.groups_reset_dropped > 0 ? 'text-amber-400 text-[11px]' : 'text-[11px] text-zinc-500'}>
            拥塞主动跳组 (RESET_STREAM): {c.groups_reset_dropped} GOPs
          </div>
        </div>
      </div>

      {s.tracks.length > 0 && (
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2">
          <div className="font-sans font-semibold text-zinc-200">
            MSF / LOC 轨道明细 ({s.tracks.length})
          </div>
          <div className="overflow-x-auto">
            <table className="w-full text-left mono-num text-[11px]">
              <thead className="text-zinc-500 border-b border-zinc-800/80">
                <tr>
                  <th className="py-1 pr-2">Track</th>
                  <th className="py-1 pr-2">Dir</th>
                  <th className="py-1 pr-2">Alias</th>
                  <th className="py-1 pr-2">Codec</th>
                  <th className="py-1 pr-2 text-right">Groups</th>
                  <th className="py-1 pr-2 text-right">Objects</th>
                  <th className="py-1 text-right">Bytes</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-zinc-900 text-zinc-300">
                {s.tracks.map((tr) => (
                  <tr key={`${tr.direction}-${tr.alias}-${tr.name}`}>
                    <td className="py-1 pr-2 font-medium text-zinc-100">{tr.name}</td>
                    <td className="py-1 pr-2">
                      <span
                        className={
                          tr.direction === 'inbound' ? 'text-amber-300' : 'text-sky-300'
                        }
                      >
                        {tr.direction}
                      </span>
                    </td>
                    <td className="py-1 pr-2">#{tr.alias}</td>
                    <td className="py-1 pr-2 text-zinc-400">{tr.codec ?? 'msf/loc'}</td>
                    <td className="py-1 pr-2 text-right">{tr.groups_total.toLocaleString()}</td>
                    <td className="py-1 pr-2 text-right">{tr.objects_total.toLocaleString()}</td>
                    <td className="py-1 text-right">{formatBytes(tr.bytes_total)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </div>
      )}

      <LatencyCard stats={s.pipeline_latency} />
      <StallBar label="MoQ 视频推进停顿" stall={s.delivery_stall} />
    </div>
  );
}
