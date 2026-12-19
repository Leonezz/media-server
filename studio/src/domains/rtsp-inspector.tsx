import type { NodeReport, RtspSessionSnapshot, RtspUdpDropStats } from '@/types/observability';
import { cn } from '@/lib/utils';
import { LatencyCard, StallBar } from '@/components/shared/TelemetryWidgets';
import { RtpInboundTrackPanel, RtpOutboundTrackPanel } from '@/components/shared/RtpTrackPanel';

function RtspUdpDropPanel({ drops }: { drops: RtspUdpDropStats }) {
  const last = drops.last_drop;
  return (
    <div className="p-2.5 rounded bg-amber-950/30 border border-amber-500/30 text-[11px] text-amber-200 space-y-1 mono-num">
      <div className="flex flex-wrap gap-x-3 gap-y-0.5">
        <span className="font-semibold text-amber-300">UDP 发送丢弃</span>
        <span>队列过期:{drops.queue_expired}</span>
        <span>发送超时:{drops.send_timeout}</span>
        <span>短写:{drops.short}</span>
        <span>I/O失败:{drops.failed}</span>
      </div>
      {last && (
        <div className="text-amber-300/80 flex flex-wrap gap-x-3 gap-y-0.5">
          <span>最近: {last.reason} ({last.is_rtcp ? 'RTCP' : 'RTP'})</span>
          {last.sequence_number !== undefined && <span>seq={last.sequence_number}</span>}
          {last.ssrc !== undefined && (
            <span>ssrc=0x{(last.ssrc >>> 0).toString(16).padStart(8, '0')}</span>
          )}
          {last.rtp_timestamp !== undefined && <span>ts={last.rtp_timestamp}</span>}
          <span>age={last.queue_age_ms}ms</span>
          <span>depth={last.queue_depth} (入队:{last.enqueued_depth})</span>
        </div>
      )}
    </div>
  );
}

export function RtspSessionInspector({ report }: { report: NodeReport<RtspSessionSnapshot> }) {
  const s = report.snapshot;
  const states = ['init', 'ready', s.state === 'recording' ? 'recording' : 'playing', 'closed'];

  return (
    <div className="space-y-3.5 text-xs">
      <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2.5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-1.5 mono-num">
            {states.map((st, idx) => (
              <div key={st} className="flex items-center gap-1.5">
                {idx > 0 && <span className="text-zinc-600">→</span>}
                <span
                  className={cn(
                    'px-2 py-0.5 rounded uppercase text-[11px]',
                    s.state === st
                      ? 'bg-violet-500/25 text-violet-200 border border-violet-500/40 font-semibold'
                      : 'bg-zinc-900 text-zinc-500',
                  )}
                >
                  {st}
                </span>
              </div>
            ))}
          </div>
          <span className="text-[11px] text-zinc-400 mono-num">
            Session: {s.rtsp_session_id ?? '-'} · Peer: {s.peer_addr}
          </span>
        </div>

        <div className="pt-2 border-t border-zinc-900 flex flex-wrap gap-x-3 gap-y-1 text-[11px] text-zinc-400 mono-num">
          <span>OPTIONS:{s.methods.options}</span>
          <span>DESCRIBE:{s.methods.describe}</span>
          <span>ANNOUNCE:{s.methods.announce}</span>
          <span>SETUP:{s.methods.setup}</span>
          <span>PLAY:{s.methods.play}</span>
          <span>RECORD:{s.methods.record}</span>
          <span>TEARDOWN:{s.methods.teardown}</span>
          <span className={s.methods.errors > 0 ? 'text-rose-400 font-semibold' : 'text-emerald-400'}>
            错误:{s.methods.errors}
          </span>
        </div>
      </div>

      {s.tracks.length === 0 ? (
        <div className="p-4 rounded-lg bg-zinc-950/80 border border-zinc-800 text-zinc-500 text-center">
          尚未建立 SETUP 媒体轨道
        </div>
      ) : (
        s.tracks.map((tr, i) => (
          <div
            key={`${tr.media_type}-${i}`}
            className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2.5"
          >
            <div className="flex flex-wrap items-center justify-between gap-2 mono-num">
              <span className="font-semibold text-zinc-100">
                Track {i} · {tr.media_type} / {tr.codec} (PT {tr.payload_type})
              </span>
              <span className="px-2 py-0.5 rounded bg-zinc-900 border border-zinc-800 text-violet-300 text-[11px]">
                {tr.transport.transport === 'tcp_interleaved'
                  ? `TCP Interleaved $${tr.transport.rtp_channel} / $${tr.transport.rtcp_channel}`
                  : `UDP 客户端 ${tr.transport.client_rtp_port ?? '-'}/${tr.transport.client_rtcp_port ?? '-'} ↔ 服务端 ${tr.transport.server_rtp_port ?? '-'}`}
              </span>
            </div>

            {tr.media.udp_drops && <RtspUdpDropPanel drops={tr.media.udp_drops} />}

            {tr.media.direction === 'record' ? (
              <>
                <div className="text-[11px] text-zinc-400 mono-num">
                  带内配置更新: {tr.media.inband_config_updates}
                </div>
                {tr.media.rtp && <RtpInboundTrackPanel track={tr.media.rtp} />}
              </>
            ) : (
              <>
                <LatencyCard stats={tr.media.pipeline_latency} />
                {tr.media_type.toLowerCase() === 'video' && (
                  tr.media.delivery_stall
                    ? <StallBar label="视频推进停顿" stall={tr.media.delivery_stall} />
                    : <div className="text-zinc-500">视频推进暂无样本</div>
                )}
                {tr.media.rtp && <RtpOutboundTrackPanel track={tr.media.rtp} />}
              </>
            )}
          </div>
        ))
      )}
    </div>
  );
}
