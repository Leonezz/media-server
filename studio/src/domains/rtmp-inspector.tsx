import type { NodeReport, RtmpSessionSnapshot } from '@/types/observability';
import { formatKbps } from '@/lib/utils';
import { LatencyCard, StallBar } from '@/components/shared/TelemetryWidgets';

export function RtmpSessionInspector({ report }: { report: NodeReport<RtmpSessionSnapshot> }) {
  const s = report.snapshot;

  return (
    <div className="space-y-3.5 text-xs mono-num">
      <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1.5">
          <div className="font-sans font-semibold text-zinc-200">握手与连接参数</div>
          <div className={s.handshake.completed ? 'text-emerald-400' : 'text-amber-300'}>
            {s.handshake.completed
              ? `C0/C1/C2 握手完成 · ${(s.handshake.handshake_ms ?? 0).toFixed(1)} ms`
              : '握手中'}
          </div>
          {s.connect ? (
            <>
              <div className="text-zinc-300 truncate" title={s.connect.tc_url}>
                tcUrl: {s.connect.tc_url}
              </div>
              <div className="text-zinc-400">
                客户端: {s.connect.flash_version || '-'} · {s.connect.object_encoding}
              </div>
              {s.connect.four_cc_list && s.connect.four_cc_list.length > 0 && (
                <div className="flex flex-wrap gap-1 pt-1">
                  {s.connect.four_cc_list.map((cc) => (
                    <span
                      key={cc}
                      className="px-1.5 py-0.5 rounded bg-orange-500/15 border border-orange-500/30 text-orange-300 text-[10px]"
                    >
                      FourCC: {cc}
                    </span>
                  ))}
                </div>
              )}
            </>
          ) : (
            <div className="text-zinc-500">等待 AMF connect 命令</div>
          )}
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1.5">
          <div className="font-sans font-semibold text-zinc-200">Chunk 流控与吞吐</div>
          <div className="grid grid-cols-2 gap-2 pt-0.5">
            <div>
              <div className="text-[11px] text-zinc-500">Chunk 入 / 出</div>
              <div className="text-zinc-200">
                {s.chunk.in_chunk_size} / {s.chunk.out_chunk_size} B
              </div>
            </div>
            <div>
              <div className="text-[11px] text-zinc-500">Window Ack</div>
              <div className="text-zinc-200">{s.chunk.window_ack_size ?? '-'}</div>
            </div>
            <div>
              <div className="text-[11px] text-zinc-500">入站速率</div>
              <div className="text-zinc-100">{formatKbps(s.io_rx_kbps)}</div>
            </div>
            <div>
              <div className="text-[11px] text-zinc-500">出站速率</div>
              <div className="text-zinc-100">{formatKbps(s.io_tx_kbps)}</div>
            </div>
          </div>
        </div>
      </div>

      {s.mode.mode === 'publish' && (
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2">
          <div className="flex flex-wrap items-center justify-between gap-2 font-sans">
            <span className="font-semibold text-zinc-200">推流媒体轨道</span>
            <div className="flex items-center gap-1.5 mono-num text-[10px]">
              {s.mode.enhanced_flv && (
                <span className="px-1.5 py-0.5 rounded bg-orange-500/15 border border-orange-500/30 text-orange-300">
                  Enhanced RTMP v2
                </span>
              )}
              {(s.mode.video_codec || s.mode.audio_codec) && (
                <span className="px-1.5 py-0.5 rounded bg-zinc-900 border border-zinc-700 text-zinc-200">
                  {s.mode.video_codec ?? '无视频'} / {s.mode.audio_codec ?? '无音频'}
                </span>
              )}
            </div>
          </div>
          <div className="grid grid-cols-2 sm:grid-cols-4 gap-2">
            <div>
              <div className="text-[11px] text-zinc-500">视频帧率</div>
              <div className="text-emerald-400 font-semibold">
                {s.mode.video_fps_rx.toFixed(1)} fps
              </div>
            </div>
            <div>
              <div className="text-[11px] text-zinc-500">音频帧率</div>
              <div className="text-zinc-200">{s.mode.audio_fps_rx.toFixed(1)} /s</div>
            </div>
            <div>
              <div className="text-[11px] text-zinc-500">序列头 (V / A)</div>
              <div className="text-zinc-200">
                {s.mode.video_sh_rx} / {s.mode.audio_sh_rx}
              </div>
            </div>
            <div>
              <div className="text-[11px] text-zinc-500">Metadata 帧</div>
              <div className="text-zinc-200">{s.mode.metadata_rx}</div>
            </div>
          </div>
        </div>
      )}

      {s.mode.mode === 'play' && (
        <div className="space-y-3 font-sans">
          {(s.mode.enhanced_flv || s.mode.video_codec || s.mode.audio_codec) && (
            <div className="px-3 py-2 rounded-lg bg-zinc-950/90 border border-zinc-800/90 flex items-center justify-between gap-2 mono-num text-[11px]">
              <span className="text-zinc-300">
                下行编码: {s.mode.video_codec ?? '无视频'} / {s.mode.audio_codec ?? '无音频'}
              </span>
              {s.mode.enhanced_flv && (
                <span className="px-1.5 py-0.5 rounded bg-orange-500/15 border border-orange-500/30 text-orange-300 text-[10px]">
                  Enhanced RTMP v2
                </span>
              )}
            </div>
          )}
          <LatencyCard stats={s.mode.pipeline_latency} />
          <StallBar label="RTMP 拉流卡顿" stall={s.mode.delivery_stall} />
        </div>
      )}
    </div>
  );
}
