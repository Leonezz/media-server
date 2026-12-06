import type {
  HttpFlvSessionSnapshot,
  NodeReport,
  RtmpSessionSnapshot,
  RtspSessionSnapshot,
  TurnAllocationSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';
import { formatBytes, formatKbps, cn } from '@/lib/utils';
import { InteractiveSeriesChart, LatencyCard, StallBar } from '@/components/shared/TelemetryWidgets';
import { RtpInboundTrackPanel, RtpOutboundTrackPanel } from '@/components/shared/RtpTrackPanel';
import { LocalWhipPublisherPanel } from '@/components/shared/LocalWhipPublisherPanel';
import { useBrowserPublishStore } from '@/components/drawer/StreamDrawer';
import { ringSeriesStore } from '@/core/ring-series';

// ======================== WebRTC Session Inspector ========================
export function WebRtcSessionInspector({
  report,
}: {
  report: NodeReport<WebRtcSessionSnapshot>;
}) {
  const s = report.snapshot;
  const dtlsOk = s.dtls.stage === 'connected';
  const srtpFail = (s.srtp?.rtp_auth_fail ?? 0) + (s.srtp?.rtcp_auth_fail ?? 0);
  const pubState = useBrowserPublishStore();
  const isLocalWhipSession =
    s.role === 'whip_publish' &&
    pubState.active &&
    pubState.localStats !== null &&
    (pubState.sessionId === report.meta.key ||
      `${pubState.app}/${pubState.stream}` === s.stream_id);

  return (
    <div className="space-y-3.5 text-xs">
      {/* 1. 4-Step Connection Stages */}
      <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5 mono-num">
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1">
          <div className="flex items-center justify-between gap-1.5">
            <span className="font-sans font-semibold text-emerald-400">
              1. 信令 ({s.role === 'whip_publish' ? 'WHIP 推流' : 'WHEP 拉流'})
            </span>
            {s.signaling.transport_cc !== undefined && (
              <span
                className={cn(
                  'px-1.5 py-0.5 rounded text-[10px] border',
                  s.signaling.transport_cc
                    ? 'bg-emerald-500/15 text-emerald-300 border-emerald-500/30'
                    : 'bg-amber-500/15 text-amber-300 border-amber-500/30',
                )}
              >
                {s.signaling.transport_cc
                  ? `TWCC ext=#${s.signaling.extmap?.transport_wide_cc ?? '-'}`
                  : '仅 REMB'}
              </span>
            )}
          </div>
          <div className="text-zinc-200">
            ETag: "{s.signaling.etag}"
            {s.signaling.dtls_setup ? ` · setup:${s.signaling.dtls_setup}` : ''}
          </div>
          <div className="text-[11px] text-zinc-400">
            V: mid={s.signaling.video_mid ?? '-'} PT={s.signaling.video_pt ?? '-'} · A: mid=
            {s.signaling.audio_mid ?? '-'} PT={s.signaling.audio_pt ?? '-'}
          </div>
          {s.signaling.video_fmtp && (
            <div className="text-[10px] text-zinc-500 truncate" title={s.signaling.video_fmtp}>
              fmtp: {s.signaling.video_fmtp}
            </div>
          )}
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1">
          <div
            className={cn(
              'font-sans font-semibold',
              s.ice.peer_addr ? 'text-emerald-400' : 'text-amber-300',
            )}
          >
            2. ICE-Lite
          </div>
          <div className="text-zinc-200">
            {s.ice.peer_addr ?? '等待 STUN Binding'}{' '}
            {s.ice.bind_latency_ms !== undefined ? `(${s.ice.bind_latency_ms.toFixed(1)} ms)` : ''}
          </div>
          <div className="text-[11px] text-zinc-400">
            STUN 收/发: {s.ice.stun_rx}/{s.ice.stun_tx} ·{' '}
            <span className={s.ice.auth_fail > 0 ? 'text-rose-400 font-semibold' : ''}>
              鉴权失败: {s.ice.auth_fail}
            </span>
          </div>
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1">
          <div
            className={cn(
              'font-sans font-semibold',
              dtlsOk ? 'text-emerald-400' : 'text-amber-300',
            )}
          >
            3. DTLS ({s.dtls.stage})
          </div>
          {s.dtls.stage === 'connected' ? (
            <>
              <div className="text-zinc-200">
                耗时 {s.dtls.handshake_ms.toFixed(1)} ms · 指纹校验{' '}
                {s.dtls.fingerprint_verified ? '✓' : '✗'}
              </div>
              <div className="text-[11px] text-zinc-400 truncate" title={s.dtls.profile}>
                {s.dtls.profile}
              </div>
            </>
          ) : (
            <div className="text-zinc-500">DTLS 握手中或已关闭</div>
          )}
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1">
          <div
            className={cn(
              'font-sans font-semibold',
              s.srtp ? (srtpFail > 0 ? 'text-rose-400' : 'text-emerald-400') : 'text-zinc-500',
            )}
          >
            4. SRTP
          </div>
          {s.srtp ? (
            <>
              <div className="text-zinc-200">
                RTP 正常: {s.srtp.rtp_ok.toLocaleString()} · RTCP: {s.srtp.rtcp_ok.toLocaleString()}
              </div>
              <div className={cn('text-[11px]', srtpFail > 0 ? 'text-rose-400' : 'text-zinc-400')}>
                解密失败 RTP/RTCP: {s.srtp.rtp_auth_fail} / {s.srtp.rtcp_auth_fail}
              </div>
            </>
          ) : (
            <div className="text-zinc-500">尚未导出密钥</div>
          )}
        </div>
      </div>

      {/* 2. Role-Branched Media */}
      {s.media.mode === 'whip_publish' ? (
        <div className="space-y-3">
          {isLocalWhipSession && pubState.localStats && (
            <LocalWhipPublisherPanel stats={pubState.localStats} />
          )}
          <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 flex flex-wrap items-center justify-between gap-2 mono-num">
            <span>服务端入站总码率: {formatKbps(s.media.rx_bitrate_kbps)}</span>
            <span className="text-zinc-400">
              TWCC 收包 / 反馈:{' '}
              <b className="text-zinc-200">{(s.media.twcc_pkts_rx ?? 0).toLocaleString()}</b> /{' '}
              <b className="text-emerald-300">{(s.media.twcc_feedback_tx ?? 0).toLocaleString()}</b>{' '}
              · 带内 SPS/PPS 更新: {s.media.sps_pps_updates}
            </span>
          </div>
          {(() => {
            const sRing = ringSeriesStore.get(`webrtc_session:${report.meta.key}`);
            const sExp = sRing ? sRing.exportSeries(300) : { timestamps: [], metrics: {} };
            const lRing = ringSeriesStore.get(`local_whip:${s.stream_id}`);
            const lExp = lRing ? lRing.exportSeries(300) : { timestamps: [], metrics: {} };
            const ts = sExp.timestamps;
            let j = 0;
            const alignLocal = (vals?: (number | null)[]) =>
              !vals || lExp.timestamps.length === 0
                ? ts.map(() => null)
                : ts.map((t) => {
                    while (
                      j + 1 < lExp.timestamps.length &&
                      Math.abs(lExp.timestamps[j + 1] - t) <= Math.abs(lExp.timestamps[j] - t)
                    ) {
                      j += 1;
                    }
                    return Math.abs(lExp.timestamps[j] - t) < 1.8 ? (vals[j] ?? null) : null;
                  });
            const alignedTarget = alignLocal(lExp.metrics.target_kbps);
            j = 0;
            const alignedBwe = alignLocal(lExp.metrics.bwe_kbps);
            return (
              <InteractiveSeriesChart
                title="WHIP 带宽估计 vs 编码目标 vs 服务端实收码率"
                timestamps={ts}
                height={124}
                series={[
                  {
                    key: 'rx_kbps',
                    label: '服务端实收',
                    color: '#10b981',
                    unit: 'kbps',
                    values: sExp.metrics.bitrate_kbps ?? [],
                    area: true,
                  },
                  {
                    key: 'target_kbps',
                    label: '本地目标',
                    color: '#22d3ee',
                    unit: 'kbps',
                    values: alignedTarget,
                    dashed: true,
                  },
                  {
                    key: 'bwe_kbps',
                    label: 'GCC估计',
                    color: '#34d399',
                    unit: 'kbps',
                    values: alignedBwe,
                    dashed: true,
                  },
                ]}
              />
            );
          })()}
          {s.media.tracks.map((t) => (
            <RtpInboundTrackPanel key={t.ssrc} track={t} />
          ))}
        </div>
      ) : (
        <div className="space-y-3">
          {(() => {
            const sRing = ringSeriesStore.get(`webrtc_session:${report.meta.key}`);
            const sExp = sRing ? sRing.exportSeries(300) : { timestamps: [], metrics: {} };
            return (
              <InteractiveSeriesChart
                title="WHEP 下行码率与转发延迟趋势"
                timestamps={sExp.timestamps}
                height={118}
                series={[
                  {
                    key: 'tx_kbps',
                    label: '发送码率',
                    color: '#38bdf8',
                    unit: 'kbps',
                    values: sExp.metrics.bitrate_kbps ?? [],
                    area: true,
                  },
                  {
                    key: 'lat_p95',
                    label: '延迟P95',
                    color: '#c084fc',
                    unit: 'ms',
                    values: sExp.metrics.latency_ms ?? [],
                    dashed: true,
                  },
                ]}
              />
            );
          })()}
          <div className="grid grid-cols-1 md:grid-cols-2 gap-3">
            <LatencyCard title="转发延迟 (pipeline_latency)" stats={s.media.pipeline_latency} />
            <LatencyCard
              title="PLI 关键帧恢复耗时"
              stats={s.media.pli_freeze_recovery}
              warnMs={200}
              dangerMs={600}
            />
          </div>
          <StallBar label="下行拉流卡顿" stall={s.media.delivery_stall} />
          {s.media.tracks.map((t) => (
            <RtpOutboundTrackPanel key={t.ssrc} track={t} />
          ))}
        </div>
      )}
    </div>
  );
}

// ======================== RTSP Session Inspector ========================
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
            key={`${tr.control_uri}-${i}`}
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

            {tr.media.direction === 'record' ? (
              <>
                <div className="text-[11px] text-zinc-400 mono-num">
                  control: {tr.control_uri} · 带内配置更新: {tr.media.inband_config_updates}
                </div>
                {tr.media.rtp && <RtpInboundTrackPanel track={tr.media.rtp} />}
              </>
            ) : (
              <>
                <LatencyCard stats={tr.media.pipeline_latency} />
                <StallBar label="轨道卡顿" stall={tr.media.delivery_stall} />
                {tr.media.rtp && <RtpOutboundTrackPanel track={tr.media.rtp} />}
              </>
            )}
          </div>
        ))
      )}
    </div>
  );
}

// ======================== RTMP Session Inspector ========================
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
        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 grid grid-cols-2 sm:grid-cols-4 gap-2">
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
      )}

      {s.mode.mode === 'play' && (
        <div className="space-y-3 font-sans">
          <LatencyCard stats={s.mode.pipeline_latency} />
          <StallBar label="RTMP 拉流卡顿" stall={s.mode.delivery_stall} />
        </div>
      )}
    </div>
  );
}

// ======================== HTTP-FLV Session Inspector ========================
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
          <div className="font-sans font-semibold text-zinc-200">序列头状态</div>
          <div className={s.video_sh_sent ? 'text-emerald-400' : 'text-zinc-500'}>
            {s.video_sh_sent ? '✓ 视频序列头已发' : s.has_video ? '等待视频序列头' : '无视频轨'}
          </div>
          <div className={s.audio_sh_sent ? 'text-emerald-400' : 'text-zinc-500'}>
            {s.audio_sh_sent ? '✓ 音频序列头已发' : s.has_audio ? '等待音频序列头' : '无音频轨'}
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
      <StallBar label="HTTP-FLV 拉流卡顿" stall={s.delivery_stall} />
    </div>
  );
}

// ======================== TURN Allocation Inspector ========================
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
