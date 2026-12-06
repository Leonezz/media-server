import type { RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot } from '@/types/observability';
import { formatBytes, formatKbps, cn } from '@/lib/utils';

function hexSsrc(ssrc: number): string {
  return `0x${(ssrc >>> 0).toString(16).padStart(8, '0')}`;
}

export function RtpInboundTrackPanel({ track }: { track: RtpInboundTrackSnapshot }) {
  const lossPct = track.fraction_lost * 100;
  const lossColor =
    lossPct > 3 ? 'text-rose-400' : lossPct >= 1 ? 'text-amber-300' : 'text-emerald-400';

  return (
    <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2 text-xs mono-num">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <span className="font-sans font-semibold text-zinc-100">
            RTP 入站轨道 · {track.codec ?? 'Unknown'}
          </span>
          <span className="text-[11px] px-1.5 py-0.5 rounded bg-zinc-900 border border-zinc-800 text-sky-300">
            SSRC {hexSsrc(track.ssrc)}
          </span>
          {track.payload_type !== undefined && (
            <span className="text-[11px] text-zinc-400">PT {track.payload_type}</span>
          )}
          {track.rtx_payload_type !== undefined && (
            <span className="text-[11px] px-1.5 py-0.5 rounded bg-emerald-500/15 border border-emerald-500/30 text-emerald-300">
              RTX PT {track.rtx_payload_type}
              {track.rtx_ssrc !== undefined ? ` · ${hexSsrc(track.rtx_ssrc)}` : ''}
            </span>
          )}
        </div>
        <span className="text-[11px] text-zinc-500">{track.clock_rate} Hz</span>
      </div>

      <div className="grid grid-cols-2 sm:grid-cols-4 gap-2 pt-1">
        <div>
          <div className="text-[11px] text-zinc-500">入站码率</div>
          <div className="text-zinc-100 mt-0.5">{formatKbps(track.bitrate_kbps)}</div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">丢包率 (累计)</div>
          <div className={cn('mt-0.5 font-semibold', lossColor)}>
            {lossPct.toFixed(2)}% ({track.cumulative_lost})
          </div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">网络抖动 (Jitter)</div>
          <div className="text-zinc-100 mt-0.5">{track.jitter_ms.toFixed(2)} ms</div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">累计收包 / 字节</div>
          <div className="text-zinc-200 mt-0.5">
            {track.packets_rx.toLocaleString()} ({formatBytes(track.bytes_rx)})
          </div>
        </div>
      </div>

      <div className="pt-2 border-t border-zinc-900 flex flex-wrap gap-x-4 gap-y-1 text-[11px] text-zinc-400">
        <span>SR 收: {track.sr_rx_count}</span>
        <span>RR 发: {track.rr_tx_count}</span>
        <span>NACK 发: {track.nack_tx_count}</span>
        {track.rtx_payload_type !== undefined && (
          <span className="text-emerald-300">
            RTX 收/修复: {track.rtx_packets_rx ?? 0}/{track.rtx_repaired_pkts ?? 0}
            {(track.rtx_padding_pkts ?? 0) > 0 ? ` (探测 ${track.rtx_padding_pkts})` : ''}
          </span>
        )}
        <span>PLI 发: {track.pli_tx_count}</span>
        {track.remb_tx_bps !== undefined && (
          <span>REMB: {Math.round(track.remb_tx_bps / 1000)} kbps</span>
        )}
      </div>
    </div>
  );
}

export function RtpOutboundTrackPanel({ track }: { track: RtpOutboundTrackSnapshot }) {
  const lossPct = (track.peer_reported_fraction_lost ?? 0) * 100;
  const lossColor =
    lossPct >= 5 ? 'text-rose-400' : lossPct >= 1 ? 'text-amber-300' : 'text-emerald-400';

  return (
    <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2 text-xs mono-num">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <span className="font-sans font-semibold text-zinc-100">
            RTP 出站轨道 · {track.codec ?? 'Unknown'}
          </span>
          <span className="text-[11px] px-1.5 py-0.5 rounded bg-zinc-900 border border-zinc-800 text-sky-300">
            SSRC {hexSsrc(track.ssrc)}
          </span>
          {track.payload_type !== undefined && (
            <span className="text-[11px] text-zinc-400">PT {track.payload_type}</span>
          )}
          {track.rtx_payload_type !== undefined && (
            <span className="text-[11px] px-1.5 py-0.5 rounded bg-sky-500/15 border border-sky-500/30 text-sky-300">
              RTX PT {track.rtx_payload_type}
              {track.rtx_ssrc !== undefined ? ` · ${hexSsrc(track.rtx_ssrc)}` : ''}
            </span>
          )}
        </div>
        <span className="text-[11px] text-zinc-500">
          重传缓存: {track.history_buffered_pkts} pkts · {track.clock_rate} Hz
        </span>
      </div>

      <div className="grid grid-cols-2 sm:grid-cols-5 gap-2 pt-1">
        <div>
          <div className="text-[11px] text-zinc-500">出站码率</div>
          <div className="text-zinc-100 mt-0.5">{formatKbps(track.bitrate_kbps)}</div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">RTT</div>
          <div className="text-emerald-400 mt-0.5">
            {track.rtt_ms !== undefined ? `${track.rtt_ms.toFixed(1)} ms` : '-'}
          </div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">对端上报丢包</div>
          <div className={cn('mt-0.5 font-semibold', lossColor)}>
            {lossPct.toFixed(2)}% ({track.peer_reported_cumulative_lost ?? 0})
          </div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">NACK 收 / 重传</div>
          <div className="text-zinc-200 mt-0.5">
            {track.nack_rx_count} / {track.retransmitted_pkts}
          </div>
        </div>
        <div>
          <div className="text-[11px] text-zinc-500">PLI / FIR 收</div>
          <div className="text-zinc-200 mt-0.5">
            {track.pli_rx_count} / {track.fir_rx_count}
          </div>
        </div>
      </div>

      <div className="pt-2 border-t border-zinc-900 flex flex-wrap gap-x-4 gap-y-1 text-[11px] text-zinc-400">
        <span>累计发包: {track.packets_tx.toLocaleString()} ({formatBytes(track.bytes_tx)})</span>
        {track.rtx_payload_type !== undefined && (
          <span className="text-sky-300">
            RTX 重发: {(track.rtx_packets_tx ?? 0).toLocaleString()} ({formatBytes(track.rtx_bytes_tx ?? 0)})
          </span>
        )}
        <span>SR 发: {track.sr_tx_count}</span>
        <span>RR 收: {track.rr_rx_count}</span>
      </div>
    </div>
  );
}
