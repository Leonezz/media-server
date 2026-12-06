import type { NodeReport, WebRtcSessionSnapshot } from '@/types/observability';
import { formatKbps, cn } from '@/lib/utils';
import { InteractiveSeriesChart, LatencyCard, StallBar } from '@/components/shared/TelemetryWidgets';
import { RtpInboundTrackPanel, RtpOutboundTrackPanel } from '@/components/shared/RtpTrackPanel';
import { LocalWhipPublisherPanel } from '@/components/shared/LocalWhipPublisherPanel';
import { useBrowserPublishStore } from '@/components/drawer/browser-publish-store';
import { ringSeriesStore } from '@/core/ring-series';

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
            V: mid={s.signaling.video_mid ?? '-'} PT={s.signaling.video_pt ?? '-'}
            {s.signaling.video_rtx_pt !== undefined ? `+RTX(${s.signaling.video_rtx_pt})` : ''} · A:
            mid={s.signaling.audio_mid ?? '-'} PT={s.signaling.audio_pt ?? '-'}
          </div>
          {(s.signaling.video_msid || s.signaling.audio_msid) && (
            <div
              className="text-[10px] text-zinc-400 truncate"
              title={`msid-semantic=${s.signaling.msid_semantic ?? '-'} · V=${s.signaling.video_msid ?? '-'} · A=${s.signaling.audio_msid ?? '-'}`}
            >
              msid: {s.signaling.video_msid ? `V(${s.signaling.video_msid})` : ''}
              {s.signaling.video_msid && s.signaling.audio_msid ? ' · ' : ''}
              {s.signaling.audio_msid ? `A(${s.signaling.audio_msid})` : ''}
            </div>
          )}
          {s.signaling.video_fmtp && (
            <div className="text-[10px] text-zinc-500 truncate" title={s.signaling.video_fmtp}>
              fmtp: {s.signaling.video_fmtp}
            </div>
          )}
        </div>

        <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-1">
          <div className="flex items-center justify-between gap-1.5">
            <span
              className={cn(
                'font-sans font-semibold',
                s.ice.state === 'failed' || s.ice.state === 'disconnected'
                  ? 'text-rose-400'
                  : s.ice.peer_addr
                    ? 'text-emerald-400'
                    : 'text-amber-300',
              )}
            >
              2. {s.ice.mode === 'full' ? 'Full ICE' : 'ICE-Lite'}
              {s.ice.state ? ` (${s.ice.state})` : ''}
            </span>
            <div className="flex items-center gap-1">
              {s.ice.selected_transport && (
                <span className="px-1.5 py-0.5 rounded text-[10px] border bg-sky-500/15 text-sky-300 border-sky-500/30 uppercase">
                  {s.ice.selected_transport === 'turn_relay' ? 'TURN' : s.ice.selected_transport}
                </span>
              )}
              {s.ice.role && (
                <span className="px-1.5 py-0.5 rounded text-[10px] border bg-zinc-900 text-zinc-300 border-zinc-700">
                  {s.ice.role === 'controlling' ? 'Ctrl' : 'Ctld'}
                </span>
              )}
            </div>
          </div>
          <div className="text-zinc-200 truncate" title={s.ice.peer_addr}>
            {s.ice.peer_addr ?? '等待 STUN 连通性校验'}{' '}
            {s.ice.bind_latency_ms !== undefined ? `(${s.ice.bind_latency_ms.toFixed(1)} ms)` : ''}
            {s.ice.selected_pair_types ? ` · ${s.ice.selected_pair_types}` : ''}
            {s.ice.nominated ? ' ★' : ''}
          </div>
          <div className="text-[11px] text-zinc-400 flex flex-wrap items-center gap-x-1.5">
            <span>
              STUN 收/发: {s.ice.stun_rx}/{s.ice.stun_tx}
            </span>
            <span>·</span>
            <span className={s.ice.auth_fail > 0 ? 'text-rose-400 font-semibold' : ''}>
              鉴权失败: {s.ice.auth_fail}
            </span>
            {s.ice.consent_age_ms !== undefined && (
              <>
                <span>·</span>
                <span className={s.ice.consent_age_ms > 15_000 ? 'text-amber-300' : ''}>
                  保活 {(s.ice.consent_age_ms / 1000).toFixed(1)}s
                </span>
              </>
            )}
            {(s.ice.restart_count ?? 0) > 0 && (
              <>
                <span>·</span>
                <span className="text-sky-300">重启 ×{s.ice.restart_count}</span>
              </>
            )}
            {(s.ice.tcp_tx_dropped ?? 0) > 0 && (
              <>
                <span>·</span>
                <span className="text-amber-300 font-semibold">
                  TCP丢包 {s.ice.tcp_tx_dropped}
                </span>
              </>
            )}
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

      {/* 1.5 Full-ICE Candidate Checklist & STUN RTT */}
      {(s.ice.checklist || (s.ice.stun_rtt && s.ice.stun_rtt.count > 0)) && (
        <div className="space-y-2.5 mono-num">
          {s.ice.stun_rtt && s.ice.stun_rtt.count > 0 && (
            <LatencyCard
              title="ICE STUN 连通性探测 RTT (stun_rtt)"
              stats={s.ice.stun_rtt}
              warnMs={80}
              dangerMs={250}
            />
          )}
          {s.ice.checklist && (
            <div className="p-3 rounded-lg bg-zinc-950/90 border border-zinc-800/90 space-y-2">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="font-sans font-semibold text-zinc-200">
                  Full-ICE 候选对检查表 (Checklist · {s.ice.checklist.pairs.length} pairs)
                </span>
                <div className="flex items-center gap-2 text-[11px]">
                  <span className="text-emerald-400">成功 {s.ice.checklist.succeeded}</span>
                  <span className="text-sky-300">进行中 {s.ice.checklist.in_progress}</span>
                  <span className="text-zinc-400">等待 {s.ice.checklist.waiting}</span>
                  <span
                    className={
                      s.ice.checklist.failed > 0 ? 'text-rose-400' : 'text-zinc-500'
                    }
                  >
                    失败 {s.ice.checklist.failed}
                  </span>
                </div>
              </div>
              {s.ice.checklist.pairs.length > 0 && (
                <div className="overflow-x-auto">
                  <table className="w-full text-[11px] text-left">
                    <thead className="text-zinc-500 border-b border-zinc-800/80">
                      <tr>
                        <th className="py-1 pr-2">本地候选</th>
                        <th className="py-1 pr-2">远端候选</th>
                        <th className="py-1 pr-2">类型配对</th>
                        <th className="py-1 pr-2">状态</th>
                        <th className="py-1">提名</th>
                      </tr>
                    </thead>
                    <tbody className="divide-y divide-zinc-900">
                      {s.ice.checklist.pairs.map((p, idx) => (
                        <tr
                          key={`${p.local}-${p.remote}-${idx}`}
                          className={cn(p.nominated && 'bg-emerald-500/5')}
                        >
                          <td className="py-1 pr-2 text-zinc-200">{p.local}</td>
                          <td className="py-1 pr-2 text-zinc-300">{p.remote}</td>
                          <td className="py-1 pr-2 text-zinc-400">
                            {p.local_type} → {p.remote_type}
                          </td>
                          <td className="py-1 pr-2">
                            <span
                              className={cn(
                                p.state === 'succeeded'
                                  ? 'text-emerald-400'
                                  : p.state === 'in_progress'
                                    ? 'text-sky-300'
                                    : p.state === 'failed'
                                      ? 'text-rose-400'
                                      : 'text-zinc-400',
                              )}
                            >
                              {p.state}
                            </span>
                          </td>
                          <td className="py-1">
                            {p.nominated ? (
                              <span className="text-emerald-400 font-semibold">★ Nominated</span>
                            ) : (
                              <span className="text-zinc-600">-</span>
                            )}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </div>
          )}
        </div>
      )}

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
