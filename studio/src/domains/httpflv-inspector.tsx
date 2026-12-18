import type { HttpFlvSessionSnapshot, NodeReport } from '@/types/observability';
import { formatBytes, formatKbps } from '@/lib/utils';
import { LatencyCard, StallBar } from '@/components/shared/TelemetryWidgets';

export function HttpFlvSessionInspector({
  report,
}: {
  report: NodeReport<HttpFlvSessionSnapshot>;
}) {
  const s = report.snapshot;
  const totalTags = Math.max(1, s.video_tags + s.audio_tags + s.script_tags);
  const vPct = (s.video_tags / totalTags) * 100;
  const aPct = (s.audio_tags / totalTags) * 100;

  return (
    <div className="space-y-3.5 text-xs">
      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3 mono-num">
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1.5">
          <div className="flex items-center justify-between gap-1.5">
            <span className="font-sans font-semibold text-zinc-200">序列头状态</span>
            {s.enhanced_flv && (
              <span className="px-1.5 py-0.5 rounded bg-teal-500/15 border border-teal-500/30 text-teal-300 text-[10px]">
                Enhanced FLV{s.mod_ex_enabled ? '+ModEx' : ''}
              </span>
            )}
          </div>
          <div className={s.video_sh_sent ? 'text-emerald-400' : 'text-zinc-500'}>
            {s.video_sh_sent
              ? `✓ 视频序列头已发${s.video_codec ? ` (${s.video_codec})` : ''}`
              : s.has_video
                ? '等待视频序列头'
                : '无视频轨'}
          </div>
          <div className={s.audio_sh_sent ? 'text-emerald-400' : 'text-zinc-500'}>
            {s.audio_sh_sent
              ? `✓ 音频序列头已发${s.audio_codec ? ` (${s.audio_codec})` : ''}`
              : s.has_audio
                ? '等待音频序列头'
                : '无音频轨'}
          </div>
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1.5">
          <div className="font-sans font-semibold text-zinc-200">出站吞吐</div>
          <div className="text-zinc-100 font-semibold">{formatKbps(s.tx_bitrate_kbps)}</div>
          <div className="text-[11px] text-zinc-400">
            累计: {formatBytes(s.tx_bytes_total)} · Chunk: {s.chunk_size} B
          </div>
          <div className={s.channel_closed_errors > 0 ? 'text-rose-400' : 'text-zinc-500'}>
            通道关闭错误: {s.channel_closed_errors}
          </div>
        </div>
      </div>

      <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2 mono-num">
        <div className="flex justify-between text-[11px] text-zinc-300">
          <span>Video Tags: {s.video_tags.toLocaleString()}</span>
          <span>Audio Tags: {s.audio_tags.toLocaleString()}</span>
          <span>Script Tags: {s.script_tags.toLocaleString()}</span>
        </div>
        <div className="h-2 rounded bg-zinc-900 overflow-hidden flex">
          <div style={{ width: `${vPct}%` }} className="bg-teal-400" />
          <div style={{ width: `${aPct}%` }} className="bg-sky-400" />
        </div>
      </div>

      <LatencyCard stats={s.pipeline_latency} />
      {s.delivery_stall ? <StallBar label="服务端视频推进停顿" stall={s.delivery_stall} />
        : <p className="text-xs text-zinc-400">{s.has_video ? '暂无视频节奏样本' : '暂无视频轨道'}</p>}
    </div>
  );
}
