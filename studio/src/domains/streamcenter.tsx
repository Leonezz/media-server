import type { NodeReport, StreamSnapshot, SubscriberEndpointSnapshot } from '@/types/observability';
import { formatKbps, protocolBadgeStyle, shortId, cn } from '@/lib/utils';
import { InteractiveSeriesChart, StallBar } from '@/components/shared/TelemetryWidgets';
import { ringSeriesStore } from '@/core/ring-series';
import { useStudioStore } from '@/core/store';
import { isPackager, nodeKey, subscriberFor, subscriptionCounts } from './association';
import { audioFormat } from './telemetry';
import { frameAudioCodec } from '@/core/media/audio-codec';

export function StreamCenterInspector({ report }: { report: NodeReport<StreamSnapshot> }) {
  const s = report.snapshot;
  const setSelectedNodeKey = useStudioStore((st) => st.setSelectedNodeKey);
  const sessions = useStudioStore((st) => st.sessions);

  const vc = s.video_config;
  const ac = s.audio_config;
  const gs = s.gop_and_sync;
  const skew = gs.av_skew_ms ?? 0;
  // Map -150ms..+150ms to 0%..100%
  const skewPct = Math.max(2, Math.min(98, 50 + (skew / 300) * 100));
  const skewColor =
    Math.abs(skew) >= 80
      ? 'text-rose-400'
      : Math.abs(skew) >= 40
        ? 'text-amber-300'
        : 'text-emerald-400';

  const metaMismatch =
    s.metadata &&
    vc &&
    ((s.metadata.width && vc.width > 0 && s.metadata.width !== vc.width) ||
      (s.metadata.height && vc.height > 0 && s.metadata.height !== vc.height));

  const { players, windows } = subscriptionCounts(s.topology.subscribers);
  const jumpToSession = (sub: SubscriberEndpointSnapshot) => {
    const found = sessions.find((node) => subscriberFor(node, report) === sub);
    if (found) setSelectedNodeKey(nodeKey(found));
  };

  return (
    <div className="space-y-3.5 text-xs">
      {/* 1. Codec Specification Cards */}
      <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2">
          <div className="flex items-center justify-between">
            <span className="font-semibold text-zinc-200">视频编码规格</span>
            <span className="text-[11px] text-zinc-500 mono-num">
              配置帧更新: {vc?.update_count ?? 0}
            </span>
          </div>
          {vc ? (
            <div className="grid grid-cols-3 gap-2 mono-num">
              <div>
                <div className="text-[11px] text-zinc-500">编码 / Profile</div>
                <div className="text-zinc-100 mt-0.5">
                  {vc.codec} · {vc.profile_name}
                </div>
              </div>
              <div>
                <div className="text-[11px] text-zinc-500">分辨率 / Level</div>
                <div className="text-zinc-100 mt-0.5">
                  {vc.width}×{vc.height}
                  {vc.level_label
                    ? ` · L${vc.level_label}${vc.tier === 'High' ? ' (High)' : ''}`
                    : vc.codec === 'H264' && vc.level_idc > 0
                      ? ` · L${(vc.level_idc / 10).toFixed(1)}`
                      : ''}
                </div>
              </div>
              <div>
                <div className="text-[11px] text-zinc-500">参数集 / 位深</div>
                <div className="text-zinc-200 mt-0.5">
                  {vc.codec === 'HEVC'
                    ? `${vc.vps_present ? 'VPS ✓' : 'VPS ✗'} · ${vc.pps_present ? 'PPS ✓' : 'PPS ✗'}`
                    : vc.codec === 'H264'
                      ? vc.pps_present
                        ? 'PPS ✓'
                        : 'PPS ✗'
                      : vc.codec === 'AV1'
                        ? 'av1C ✓'
                        : 'vpcC ✓'}{' '}
                  · {vc.bit_depth_luma}-bit
                </div>
              </div>
            </div>
          ) : (
            <div className="text-zinc-500 py-1">尚未收到视频编码配置帧</div>
          )}
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2">
          <div className="flex items-center justify-between">
            <span className="font-semibold text-zinc-200">音频编码规格</span>
            <span className="text-[11px] text-zinc-500 mono-num">
              更新: {ac?.update_count ?? 0}
            </span>
          </div>
          {ac ? (
            <div className="grid grid-cols-3 gap-2 mono-num">
              <div>
                <div className="text-[11px] text-zinc-500">编码</div>
                <div className="text-zinc-100 mt-0.5">{frameAudioCodec(ac.codec) ?? ac.codec}</div>
              </div>
              <div className="col-span-2">
                <div className="text-[11px] text-zinc-500">采样率 / 声道 / 帧规格</div>
                <div className="text-zinc-100 mt-0.5">
                  {audioFormat(ac)}
                </div>
              </div>
              <div className="col-span-3">
                <div className="text-[11px] text-zinc-500">Profile</div>
                <div className="text-zinc-200 mt-0.5 break-words">
                  {ac.profile}
                </div>
              </div>
            </div>
          ) : (
            <div className="text-zinc-500 py-1">无音频轨道或尚未解析出音频配置</div>
          )}
        </div>
      </div>

      {metaMismatch && (
        <div className="px-3 py-1.5 rounded bg-amber-500/10 border border-amber-500/30 text-amber-300 text-[11px] mono-num">
          Metadata 声明分辨率 ({s.metadata?.width}×{s.metadata?.height}) 与码流头实测 ({vc?.width}×
          {vc?.height}) 不一致，系统以码流头实测为准
        </div>
      )}

      {/* 2. Ingest Rate & Stall */}
      <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2.5">
        <div className="grid grid-cols-2 sm:grid-cols-4 gap-2 mono-num">
          <div>
            <div className="text-[11px] text-zinc-500">视频入站码率</div>
            <div className="text-zinc-100 font-semibold mt-0.5">
              {formatKbps(s.video_bitrate_kbps)}
            </div>
          </div>
          <div>
            <div className="text-[11px] text-zinc-500">视频实时帧率</div>
            <div className="text-emerald-400 font-semibold mt-0.5">
              {s.video_fps.toFixed(1)} fps
            </div>
          </div>
          <div>
            <div className="text-[11px] text-zinc-500">音频码率 / 帧率</div>
            <div className="text-zinc-200 mt-0.5">
              {formatKbps(s.audio_bitrate_kbps)} · {s.audio_fps.toFixed(1)}/s
            </div>
          </div>
          <div>
            <div className="text-[11px] text-zinc-500">累计入站帧 (V / A)</div>
            <div className="text-zinc-300 mt-0.5">
              {s.video_frames_total.toLocaleString()} / {s.audio_frames_total.toLocaleString()}
            </div>
          </div>
        </div>
        <StallBar label="视频推流节拍" stall={s.ingest_stall} />
      </div>

      {/* 2.5 Interactive Ingest Bitrate & FPS Chart */}
      {(() => {
        const ring = ringSeriesStore.get(nodeKey(report), report.meta.instance_id);
        const exp = ring ? ring.exportSeries(300) : { timestamps: [], metrics: {} };
        return (
          <InteractiveSeriesChart
            title="入站码率与帧率趋势 (拖拽缩放 / 点击标签筛选)"
            timestamps={exp.timestamps}
            height={122}
            series={[
              {
                key: 'v_kbps',
                label: '视频码率',
                color: '#10b981',
                unit: 'kbps',
                values: exp.metrics.video_bitrate_kbps ?? [],
                area: true,
              },
              {
                key: 'a_kbps',
                label: '音频码率',
                color: '#a78bfa',
                unit: 'kbps',
                values: exp.metrics.audio_bitrate_kbps ?? [],
              },
              {
                key: 'v_fps',
                label: '视频帧率',
                color: '#f59e0b',
                unit: 'fps',
                values: exp.metrics.video_fps ?? [],
                dashed: true,
              },
            ]}
          />
        );
      })()}

      {/* 3. GOP Cache & A/V Sync */}
      <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2 mono-num">
          <div className="flex items-center justify-between font-sans">
            <span className="font-semibold text-zinc-200">GOP 缓存</span>
            <span className="text-[11px] text-zinc-400 mono-num">
              距上个关键帧:{' '}
              {gs.last_keyframe_ms_ago !== undefined ? `${gs.last_keyframe_ms_ago} ms` : '-'}
            </span>
          </div>
          <div className="grid grid-cols-3 gap-2">
            <div>
              <div className="text-[11px] text-zinc-500">缓存 GOP 数</div>
              <div className="text-zinc-100 mt-0.5">{gs.cached_gops}</div>
            </div>
            <div>
              <div className="text-[11px] text-zinc-500">缓存帧 (V/A)</div>
              <div className="text-zinc-100 mt-0.5">
                {gs.buffered_video_frames} / {gs.buffered_audio_frames}
              </div>
            </div>
            <div>
              <div className="text-[11px] text-zinc-500">当前 GOP 时长</div>
              <div className="text-zinc-100 mt-0.5">
                {Math.round(gs.current_gop_duration_ms)} ms
              </div>
            </div>
          </div>
          <div className="pt-1.5 border-t border-zinc-900 flex flex-wrap justify-between gap-2 text-[11px] text-zinc-400">
            <span>非关键帧丢弃: {gs.non_keyframe_drops}</span>
            <span>
              PLI 转发 / 限流: {gs.keyframe_requests_forwarded} /{' '}
              <b className="text-amber-300">{gs.keyframe_requests_throttled}</b>
            </span>
          </div>
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2 mono-num">
          <div className="flex items-center justify-between font-sans">
            <span className="font-semibold text-zinc-200">音画同步 (av_skew_ms)</span>
            <span className={cn('font-semibold mono-num', skewColor)}>
              {gs.av_skew_ms !== undefined
                ? `${skew >= 0 ? '+' : ''}${skew.toFixed(1)} ms`
                : '单轨免同步'}
            </span>
          </div>
          <div className="relative h-5 rounded bg-zinc-900 border border-zinc-800 flex items-center overflow-hidden">
            <div className="absolute left-[36.6%] right-[36.6%] inset-y-0 bg-emerald-500/10 border-x border-dashed border-emerald-500/40" />
            <div className="absolute left-1/2 inset-y-0 w-px bg-zinc-500" />
            {gs.av_skew_ms !== undefined && (
              <div
                style={{ left: `${skewPct}%` }}
                className={cn(
                  'absolute w-2.5 h-3.5 rounded-xs -translate-x-1/2 transition-all',
                  Math.abs(skew) >= 80
                    ? 'bg-rose-500'
                    : Math.abs(skew) >= 40
                      ? 'bg-amber-400'
                      : 'bg-emerald-400',
                )}
              />
            )}
          </div>
          <div className="flex justify-between text-[10px] text-zinc-500">
            <span>-150ms</span>
            <span>-40ms</span>
            <span>0ms</span>
            <span>+40ms</span>
            <span>+150ms</span>
          </div>
          <div className="pt-1 border-t border-zinc-900 flex justify-between text-[11px] text-zinc-400">
            <span>混排队列: {gs.mix_queue_len}</span>
            <span>
              同步修正 (V/A): {gs.av_sync_adjustments_video} / {gs.av_sync_adjustments_audio}
            </span>
          </div>
        </div>
      </div>

      {/* 3.5 Queue Backlog & Backpressure Card */}
      <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2 mono-num">
        <div className="flex items-center justify-between font-sans">
          <span className="font-semibold text-zinc-200">全链路队列堆积与背压监控</span>
          <span className="text-[11px] text-zinc-400 mono-num">
            首帧 V:{s.first_video_frame_ms !== undefined ? `${s.first_video_frame_ms.toFixed(0)}ms` : '-'} · A:
            {s.first_audio_frame_ms !== undefined ? `${s.first_audio_frame_ms.toFixed(0)}ms` : '-'}
          </span>
        </div>
        <div className="grid grid-cols-1 sm:grid-cols-3 gap-2">
          <div className="p-2 rounded bg-zinc-900/70 border border-zinc-800/80">
            <div className="text-[10px] text-zinc-500 font-sans">推流 → StreamSource 入站队列</div>
            <div
              className={cn(
                'mt-0.5 font-semibold',
                (gs.ingest_queue_len ?? 0) >= 16 ? 'text-amber-300' : 'text-emerald-400',
              )}
            >
              {gs.ingest_queue_len ?? 0} / {gs.ingest_queue_capacity ?? 128} 帧
            </div>
            <div className="text-[10px] text-zinc-500">历史峰值: {gs.ingest_queue_peak ?? 0} 帧</div>
          </div>

          <div className="p-2 rounded bg-zinc-900/70 border border-zinc-800/80">
            <div className="text-[10px] text-zinc-500 font-sans">音画同步混排队列 (MixQueue)</div>
            <div
              className={cn(
                'mt-0.5 font-semibold',
                gs.mix_queue_len >= 24 ? 'text-amber-300' : 'text-sky-300',
              )}
            >
              {gs.mix_queue_len} 帧
            </div>
            <div className="text-[10px] text-zinc-500">历史峰值: {gs.mix_queue_peak ?? 0} 帧</div>
          </div>

          <div className="p-2 rounded bg-zinc-900/70 border border-zinc-800/80">
            <div className="text-[10px] text-zinc-500 font-sans">下游订阅最大堆积</div>
            <div
              className={cn(
                'mt-0.5 font-semibold',
                (gs.subscriber_queue_max_backlog ?? 0) >= 16 ? 'text-amber-300' : 'text-emerald-400',
              )}
            >
              {gs.subscriber_queue_max_backlog ?? 0} 帧
            </div>
            <div className="text-[10px] text-zinc-500">
              在线订阅数: {s.topology.subscribers.length} 路
            </div>
          </div>
        </div>
      </div>

      {/* 4. Downstream Subscribers Table */}
      <div className="rounded-lg bg-zinc-950/90 border border-zinc-800/90 overflow-hidden">
        <div className="px-3 py-2 border-b border-zinc-800/80 flex items-center justify-between">
          <span className="font-semibold text-zinc-200">
            下游订阅 · 拉流 {players} · CMAF 窗口 {windows}
          </span>
          <span className="text-[11px] text-zinc-500 mono-num">
            推流端: {s.topology.publisher.protocol.toUpperCase()}{' '}
            {s.topology.publisher.peer_addr ?? ''}
          </span>
        </div>
        {s.topology.subscribers.length === 0 ? (
          <div className="p-3 text-zinc-500 text-center">当前暂无下游订阅</div>
        ) : (
          <div className="divide-y divide-zinc-900 mono-num">
            {s.topology.subscribers.map((sub) => (
              <div
                key={sub.subscribe_id}
                onClick={() => jumpToSession(sub)}
                className="px-3 py-2 flex flex-wrap items-center justify-between gap-2 hover:bg-zinc-900/60 cursor-pointer"
              >
                <div className="flex items-center gap-2 min-w-0">
                  <span
                    className={cn(
                      'px-1.5 py-0.5 rounded border text-[10px] uppercase',
                      protocolBadgeStyle(sub.protocol),
                    )}
                  >
                    {isPackager(sub) ? 'CMAF 窗口' : sub.protocol}
                  </span>
                  <span className="text-sky-400">#{shortId(sub.session_id ?? sub.subscribe_id)}</span>
                  <span className="text-zinc-500 truncate">{sub.peer_addr ?? ''}</span>
                </div>
                <div className="flex items-center gap-3 text-[11px] shrink-0">
                  <span
                    className={cn(
                      (sub.queue_backlog ?? 0) >= 16 ? 'text-amber-300 font-semibold' : 'text-emerald-400',
                    )}
                  >
                    队列 {sub.queue_backlog ?? 0}/{sub.queue_capacity ?? 256}
                  </span>
                  <span className="text-zinc-300">
                    V:{sub.video_frames_sent} · A:{sub.audio_frames_sent}
                  </span>
                  <span
                    className={sub.send_failures > 0 ? 'text-rose-400 font-semibold' : 'text-zinc-500'}
                  >
                    失败:{sub.send_failures}
                  </span>
                </div>
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  );
}
