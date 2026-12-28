import { useEffect, useState } from 'react';
import { Check, Copy, Film, Radio, Volume2, X } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { formatBytes, formatDurationMs, formatTimeClock, protocolBadgeStyle, cn } from '@/lib/utils';
import { isPackager } from '@/domains/association';
import { audioFormat, flvAudioHeader, packagerProfile, videoFormat, videoSize } from '@/domains/telemetry';
import { frameAudioCodec } from '@/core/media/audio-codec';
import type {
  CmafIngestSessionSnapshot,
  CmafPackagerSnapshot,
  HttpFlvSessionSnapshot,
  HttpFmp4SessionSnapshot,
  NodeReport,
  RtmpSessionSnapshot,
  RtspSessionSnapshot,
  StreamSnapshot,
  StunServerSnapshot,
  SubscriberEndpointSnapshot,
  TurnAllocationSnapshot,
  TurnClientSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';

interface KvItem {
  label: string;
  value: string;
  fullWidth?: boolean;
  highlight?: 'ok' | 'warn' | 'err' | 'accent';
}

function KvGrid({ items }: { items: KvItem[] }) {
  return (
    <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-2.5 mono-num text-xs">
      {items.map((it) => (
        <div
          key={it.label}
          className={cn(
            'p-2.5 rounded-md bg-zinc-950 border border-zinc-800/90 space-y-0.5',
            it.fullWidth && 'sm:col-span-2 lg:col-span-3',
          )}
        >
          <div className="text-[10px] text-zinc-500 font-sans">{it.label}</div>
          <div
            className={cn(
              'break-all leading-snug',
              it.highlight === 'ok'
                ? 'text-emerald-400 font-semibold'
                : it.highlight === 'warn'
                  ? 'text-amber-300 font-semibold'
                  : it.highlight === 'err'
                    ? 'text-rose-400 font-semibold'
                    : it.highlight === 'accent'
                      ? 'text-sky-300'
                      : 'text-zinc-100',
            )}
          >
            {it.value}
          </div>
        </div>
      ))}
    </div>
  );
}

export function MediaChannelConfigModal({
  open,
  onClose,
  report,
  parentStream,
  subscriberSnap,
}: {
  open: boolean;
  onClose: () => void;
  report: NodeReport;
  parentStream?: NodeReport<StreamSnapshot> | null;
  subscriberSnap?: SubscriberEndpointSnapshot | null;
}) {
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    if (!open) return;
    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose, open]);

  if (!open) return null;

  const streamSnap: StreamSnapshot | undefined =
    report.meta.kind === 'stream'
      ? (report.snapshot as StreamSnapshot)
      : parentStream?.snapshot;

  const vc = streamSnap?.video_config;
  const ac = streamSnap?.audio_config;
  const md = streamSnap?.metadata;
  const gs = streamSnap?.gop_and_sync;

  // 1. Build Video Config Items
  const videoItems: KvItem[] = [];
  if (vc) {
    const video = videoFormat(vc);
    videoItems.push(
      { label: '视频编码标准', value: vc.codec, highlight: 'ok' },
      { label: 'Profile / IDC', value: vc.profile_name ? `${vc.profile_name} (profile_idc=${vc.profile_idc})` : '未声明' },
      { label: 'Level', value: video.levelDetail },
      { label: '配置分辨率', value: video.dimensions, highlight: 'accent' },
      { label: '色度采样 / 位深', value: `${vc.chroma_format ?? '未声明'} · ${video.depth}` },
      {
        label: '声明帧率 / 实测帧率',
        value: `${vc.fps_from_sps ? `${vc.fps_from_sps.toFixed(2)} fps` : '未声明'} / 实测 ${(streamSnap?.video_fps ?? 0).toFixed(1)} fps`,
      },
      { label: '配置内容', value: vc.sps_bits > 0 ? `SPS ${vc.sps_bits} bits · ${video.parameters}` : video.parameters },
      { label: '配置更新次数', value: `${vc.update_count} 次` },
    );
  }
  if (md && (md.video_codec || md.width || md.video_data_rate)) {
    videoItems.push({
      label: '容器 Metadata 声明 (onMetaData)',
      value: `codec=${md.video_codec ?? '-'} · ${videoSize(md)} · fps=${md.frame_rate ?? '-'} · rate=${md.video_data_rate ?? '-'}kbps`,
    });
  }
  if (gs) {
    videoItems.push(
      {
        label: 'GOP 缓存规格',
        value: `${gs.cached_gops} 个 GOP · 缓存视频 ${gs.buffered_video_frames} 帧 · 当前时长 ${Math.round(gs.current_gop_duration_ms)} ms`,
      },
      {
        label: '流视频首帧 / 首 IDR 耗时',
        value: `首帧 ${streamSnap?.first_video_frame_ms !== undefined ? `${streamSnap.first_video_frame_ms.toFixed(1)} ms` : '-'} · 首关键帧 ${streamSnap?.first_keyframe_ms !== undefined ? `${streamSnap.first_keyframe_ms.toFixed(1)} ms` : '-'}`,
      },
    );
  }
  if (report.meta.kind === 'webrtc_session') {
    const w = report.snapshot as WebRtcSessionSnapshot;
    const vt =
      w.media.mode === 'whip_publish'
        ? w.media.tracks.find((t) => t.clock_rate === 90000)
        : w.media.tracks.find((t) => t.clock_rate === 90000);
    videoItems.push(
      {
        label: 'WebRTC 视频 RTP / RTX / MSID 协商',
        value: `mid=${w.signaling.video_mid ?? '-'} · PT=${w.signaling.video_pt ?? '-'} · SSRC=${w.signaling.video_ssrc !== undefined ? `0x${w.signaling.video_ssrc.toString(16)}` : '-'} · RTX=${w.signaling.video_rtx_pt !== undefined ? `PT ${w.signaling.video_rtx_pt}${w.signaling.video_rtx_ssrc !== undefined ? ` (FID 0x${w.signaling.video_rtx_ssrc.toString(16)})` : ''}` : '未协商'} · msid=${w.signaling.video_msid ?? '未声明'} · Clock=${vt?.clock_rate ?? 90000}Hz`,
      },
    );
  } else if (report.meta.kind === 'rtsp_session') {
    const r = report.snapshot as RtspSessionSnapshot;
    const vt = r.tracks.find((t) => t.media_type.toLowerCase().includes('video'));
    if (vt) {
      videoItems.push({
        label: 'RTSP 视频轨道',
        value: `${vt.codec} · PT=${vt.payload_type}`,
        fullWidth: true,
      });
    }
  }

  // 2. Build Audio Config Items
  const audioItems: KvItem[] = [];
  if (ac) {
    const codec = frameAudioCodec(ac.codec);
    audioItems.push(
      { label: '音频编码标准', value: codec ?? ac.codec, highlight: 'ok' },
      { label: '音频配置更新次数', value: `${ac.update_count} 次` },
      { label: 'GOP 音频帧缓存', value: `${gs?.buffered_audio_frames ?? 0} 帧` },
      { label: 'Profile / 规格明细', value: ac.profile, fullWidth: Boolean(codec) },
      {
        label: '采样率 / 声道 / 帧规格',
        value: audioFormat(ac) + (!codec && ac.bit_depth > 0 ? ` · ${ac.bit_depth}-bit` : ''),
        highlight: 'accent', fullWidth: Boolean(codec),
      },
      {
        label: '流音频首帧耗时 / 实时帧率',
        fullWidth: Boolean(codec),
        value: `${streamSnap?.first_audio_frame_ms !== undefined ? `${streamSnap.first_audio_frame_ms.toFixed(1)} ms` : '-'} · ${(streamSnap?.audio_fps ?? 0).toFixed(1)} 帧/s`,
      },
    );
  }
  if (report.meta.kind === 'webrtc_session') {
    const w = report.snapshot as WebRtcSessionSnapshot;
    audioItems.push(
      {
        label: 'WebRTC 音频 RTP / MSID 协商',
        value: `mid=${w.signaling.audio_mid ?? '-'} · PT=${w.signaling.audio_pt ?? '-'} · SSRC=${w.signaling.audio_ssrc !== undefined ? `0x${w.signaling.audio_ssrc.toString(16)} (${w.signaling.audio_ssrc})` : '-'} · msid=${w.signaling.audio_msid ?? '未声明'}`,
      },
    );
  } else if (report.meta.kind === 'rtsp_session') {
    const r = report.snapshot as RtspSessionSnapshot;
    const at = r.tracks.find((t) => t.media_type.toLowerCase().includes('audio'));
    if (at) {
      audioItems.push({
        label: 'RTSP 音频轨道',
        value: `${at.codec} · PT=${at.payload_type}`,
        fullWidth: true,
      });
    }
  }

  // 3. Build Channel, Transport & Queue Config Items
  const channelItems: KvItem[] = [
    { label: '节点类型 / 标识 Key', value: `${report.meta.kind} · ${report.meta.key}`, highlight: 'accent' },
    {
      label: '建联时刻 / 存活时长',
      value: `${formatTimeClock(report.meta.created_unix_ms)} · ${formatDurationMs(report.uptime_ms)}`,
    },
    {
      label: '生命周期状态',
      value:
        report.lifecycle.state === 'active'
          ? 'ACTIVE (运行中)'
          : `CLOSED (${report.lifecycle.reason})`,
      highlight: report.lifecycle.state === 'active' ? 'ok' : 'warn',
    },
  ];

  if (gs) {
    const inQ = gs.ingest_queue_len ?? 0;
    const inCap = gs.ingest_queue_capacity ?? 128;
    const inPeak = gs.ingest_queue_peak ?? 0;
    const mixQ = gs.mix_queue_len ?? 0;
    const mixPeak = gs.mix_queue_peak ?? 0;
    const subMax = gs.subscriber_queue_max_backlog ?? 0;
    channelItems.push(
      {
        label: '推流 → StreamSource 入站队列',
        value: `当前 ${inQ} / ${inCap} 帧 (历史峰值 ${inPeak} 帧)`,
        highlight: inQ >= 16 ? 'warn' : 'ok',
      },
      {
        label: 'StreamCenter 音画混排队列 (MixQueue)',
        value: `当前 ${mixQ} 帧 (峰值 ${mixPeak} 帧) · AV偏移 ${gs.av_skew_ms !== undefined ? `${gs.av_skew_ms.toFixed(1)}ms` : '单轨'}`,
        highlight: mixQ >= 24 ? 'warn' : 'ok',
      },
      {
        label: '下游订阅最大队列堆积',
        value: `最大积压 ${subMax} 帧 · PLI 转发/限流 ${gs.keyframe_requests_forwarded}/${gs.keyframe_requests_throttled}`,
        highlight: subMax >= 16 ? 'warn' : 'ok',
      },
    );
  }

  if (subscriberSnap) {
    const qb = subscriberSnap.queue_backlog ?? 0;
    const qc = subscriberSnap.queue_capacity ?? 256;
    channelItems.push({
      label: isPackager(subscriberSnap) ? '打包输入队列' : '当前拉流会话专属发送队列 (mpsc)',
      value: `积压 ${qb} / 容量 ${qc} 帧 · 已发 V:${subscriberSnap.video_frames_sent} A:${subscriberSnap.audio_frames_sent} · 投递失败:${subscriberSnap.send_failures}`,
      highlight: subscriberSnap.send_failures > 0 || qb >= 64 ? 'err' : qb >= 16 ? 'warn' : 'ok',
    });
  }

  switch (report.meta.kind) {
    case 'webrtc_session': {
      const w = report.snapshot as WebRtcSessionSnapshot;
      channelItems.push(
        {
          label: 'WebRTC 角色 / 归属流',
          value: `${w.role} · ${w.stream_id}`,
        },
        {
          label: `ICE 状态 (${w.ice.mode === 'full' ? 'Full ICE' : 'ICE-Lite'})`,
          value: `mode=${w.ice.mode ?? 'lite'} · role=${w.ice.role ?? 'controlled'} · state=${w.ice.state ?? '-'} · transport=${w.ice.selected_transport ?? 'udp'}${w.ice.selected_pair_types ? ` (${w.ice.selected_pair_types}${w.ice.nominated ? ' ★' : ''})` : ''}`,
          highlight:
            w.ice.state === 'failed' || w.ice.state === 'disconnected'
              ? 'err'
              : w.ice.peer_addr
                ? 'ok'
                : 'warn',
        },
        {
          label: 'ICE 绑定、保活与重启统计',
          value: `对端 ${w.ice.peer_addr ?? '未绑定'} · 绑定 ${w.ice.bind_latency_ms !== undefined ? `${w.ice.bind_latency_ms.toFixed(1)}ms` : '-'} · 保活 ${w.ice.consent_age_ms !== undefined ? `${(w.ice.consent_age_ms / 1000).toFixed(1)}s` : '-'} · 重启 ${w.ice.restart_count ?? 0} 次 · TCP丢包 ${w.ice.tcp_tx_dropped ?? 0}`,
          fullWidth: true,
        },
        {
          label: '服务端候选地址 (Candidate IPs)',
          value: w.signaling.candidate_ips.join(', ') || '-',
        },
        {
          label: 'RTP 头部扩展映射 (extmap)',
          value: `TWCC=${w.signaling.transport_cc ? `开启 (#${w.signaling.extmap?.transport_wide_cc ?? '-'})` : '关闭'} · mid=#${w.signaling.extmap?.mid ?? '-'} · abs-send-time=#${w.signaling.extmap?.abs_send_time ?? '-'}`,
        },
        {
          label: 'DTLS 握手与 SRTP 套件',
          value:
            w.dtls.stage === 'connected'
              ? `setup:${w.signaling.dtls_setup ?? '-'} · ${w.dtls.profile} · 耗时 ${w.dtls.handshake_ms.toFixed(1)}ms · 指纹校验 ${w.dtls.fingerprint_verified ? '✓' : '✗'}`
              : `setup:${w.signaling.dtls_setup ?? '-'} · stage=${w.dtls.stage}`,
        },
      );
      if (w.media.mode === 'whep_play') {
        const hist = w.media.tracks.map((t) => `SSRC 0x${t.ssrc.toString(16)}: ${t.history_buffered_pkts} pkts`).join(' · ');
        channelItems.push({
          label: 'RTP NACK 重传环形缓冲',
          value: hist || '0 pkts',
        });
      }
      break;
    }
    case 'rtmp_session': {
      const r = report.snapshot as RtmpSessionSnapshot;
      channelItems.push(
        { label: '对端 TCP 地址', value: r.peer_addr ?? '-' },
        {
          label: 'C0/C1/C2 握手状态',
          value: r.handshake.completed
            ? `已完成 (${(r.handshake.handshake_ms ?? 0).toFixed(1)} ms)`
            : '未完成',
        },
        {
          label: 'Chunk Size / 流控窗口',
          value: `入站 ${r.chunk.in_chunk_size} B · 出站 ${r.chunk.out_chunk_size} B · WinAck ${r.chunk.window_ack_size ?? '-'} · PeerBW ${r.chunk.peer_bandwidth ?? '-'}`,
        },
        {
          label: 'AMF Connect 客户端环境',
          value: r.connect
            ? `app="${r.connect.app}" · ${r.connect.object_encoding}`
            : '尚未接收 connect',
        },
        {
          label: 'Enhanced-RTMP FourCC 列表',
          value: r.connect?.four_cc_list?.length ? r.connect.four_cc_list.join(', ') : '经典 RTMP (未声明 FourCC)',
        },
      );
      break;
    }
    case 'rtsp_session': {
      const r = report.snapshot as RtspSessionSnapshot;
      channelItems.push(
        {
          label: 'RTSP 会话与对端',
          value: `Session=${r.rtsp_session_id ?? '-'} · Peer=${r.peer_addr} · State=${r.state.toUpperCase()}`,
        },
        {
          label: 'RTSP 方法统计',
          value: `OPTIONS:${r.methods.options} DESCRIBE:${r.methods.describe} ANNOUNCE:${r.methods.announce} SETUP:${r.methods.setup} PLAY:${r.methods.play} RECORD:${r.methods.record} TEARDOWN:${r.methods.teardown} ERR:${r.methods.errors}`,
          fullWidth: true,
        },
        ...r.tracks.map((tr, i) => ({
          label: `Track #${i} 传输信道 (${tr.media_type})`,
          value:
            tr.transport.transport === 'tcp_interleaved'
              ? `TCP Interleaved · RTP=$${tr.transport.rtp_channel} / RTCP=$${tr.transport.rtcp_channel}`
              : `UDP · 客户端端口 ${tr.transport.client_rtp_port ?? '-'}/${tr.transport.client_rtcp_port ?? '-'} ↔ 服务端端口 ${tr.transport.server_rtp_port ?? '-'}/${tr.transport.server_rtcp_port ?? '-'}`,
          fullWidth: true,
        })),
      );
      break;
    }
    case 'cmaf_ingest_session':
    case 'httpfmp4_session': {
      const source = report.snapshot as CmafIngestSessionSnapshot | HttpFmp4SessionSnapshot;
      channelItems.push(
        { label: '流 / 发布 ID', value: `${source.stream_id} · ${source.publication_id ?? '尚未绑定'}` },
        { label: '会话编码', value: `视频 ${source.video_codec ?? '–'} · 音频 ${source.audio_codec ?? '–'}` },
      );
      if ('chunks_sent' in source) {
        channelItems.push(
          { label: '订阅 ID', value: source.subscribe_id ?? '尚未绑定' },
          { label: '初始化段 / 输出', value: `${source.init_sent ? '已输出' : '尚未输出'} · ${source.chunks_sent} 块 · ${formatBytes(source.tx_bytes_total)}` },
        );
      } else {
        channelItems.push({ label: 'CMAF 接收数据', value: formatBytes(source.rx_bytes_total) });
      }
      break;
    }
    case 'cmaf_packager_session': {
      const w = report.snapshot as CmafPackagerSnapshot;
      const { label, outputs } = packagerProfile(w);
      const transport = w.segment_format === 'mpegts';
      channelItems.push(
        { label: `${label} 窗口 ID`, value: w.instance_id },
        { label: '发布 ID', value: w.publication_id },
        { label: '订阅 ID', value: w.subscribe_id ?? '尚未绑定' },
        { label: '请求轨道 / 请求层 / 选中层', value: `${w.tracks} · ${w.layer ?? '自动'} · ${w.selected_layer ?? '–'}` },
        { label: transport ? 'PAT / PMT 和窗口范围 (MSN)' : '初始化段 / 窗口范围 (MSN)', value: `${w.init_ready ? '就绪' : '未就绪'} · ${w.first_msn ?? '–'}…${w.latest_msn ?? '–'}` },
        { label: `${outputs.map(o => o.label).join(' / ')} 正文输出`, value: outputs.map(o => formatBytes(o.data.body_bytes)).join(' / ') },
      );
      break;
    }
    case 'httpflv_session': {
      const f = report.snapshot as HttpFlvSessionSnapshot;
      channelItems.push(
        {
          label: 'HTTP-FLV 流与订阅句柄',
          value: `stream=${f.stream_id} · subscribe_id=${f.subscribe_id ?? '-'}`,
        },
        {
          label: 'Chunk 刷新阈值与累计流量',
          value: `Chunk=${f.chunk_size} B · 累计发送 ${formatBytes(f.tx_bytes_total)} · 通道关闭错误 ${f.channel_closed_errors}`,
        },
        {
          label: '轨道使能与序列头',
          value: `hasVideo=${String(f.has_video)} (SH=${String(f.video_sh_sent)}) · ${flvAudioHeader(f).label}`,
        },
      );
      break;
    }
    case 'turn_allocation': {
      const t = report.snapshot as TurnAllocationSnapshot;
      channelItems.push(
        { label: '五元组 → Relay 地址', value: `${t.five_tuple} → ${t.relayed_addr}`, fullWidth: true },
        { label: '剩余租期', value: `剩余 ${Math.round(t.lifetime_remaining_s)} s` },
      );
      break;
    }
    case 'turn_client': {
      const tc = report.snapshot as TurnClientSnapshot;
      channelItems.push(
        {
          label: 'TURN Server → Relay 地址',
          value: `${tc.server_addr} → Relay ${tc.relayed_addr ?? '分配中'}${tc.mapped_addr ? ` (Mapped ${tc.mapped_addr})` : ''}`,
          fullWidth: true,
        },
        {
          label: '状态 / 用户 / 剩余租期',
          value: `state=${tc.state} · TTL=${Math.round(tc.lifetime_remaining_s)}s · 已绑定通道=${tc.bound_channels.length}`,
        },
      );
      break;
    }
    case 'stun_server': {
      const st = report.snapshot as StunServerSnapshot;
      channelItems.push(
        {
          label: 'STUN 监听地址与传输协议',
          value: `${st.transport.toUpperCase()}://${st.listen_addr}`,
        },
        {
          label: 'Binding 成功与错误统计',
          value: `OK=${st.binding_ok} · 400=${st.err_400} · 401=${st.err_401} · 403=${st.err_403 ?? 0} · 420=${st.err_420} · 438=${st.err_438}`,
          fullWidth: true,
        },
      );
      break;
    }
  }

  const copyPayload = () => {
    const payload = {
      node: report.meta,
      lifecycle: report.lifecycle,
      uptime_ms: report.uptime_ms,
      session_snapshot: report.snapshot,
      subscriber_queue: subscriberSnap ?? undefined,
      stream_video_config: vc ?? undefined,
      stream_audio_config: ac ?? undefined,
      stream_metadata: md ?? undefined,
      stream_gop_and_queues: gs ?? undefined,
    };
    void navigator.clipboard.writeText(JSON.stringify(payload, null, 2));
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1500);
  };

  return (
    <div
      onClick={onClose}
      className="fixed inset-0 z-50 bg-black/75 backdrop-blur-xs flex items-center justify-center p-4"
    >
      <div
        role="dialog" aria-modal="true" aria-label="音频、视频、信道与队列详细配置"
        onClick={(e) => e.stopPropagation()}
        className="w-full max-w-4xl max-h-[88vh] rounded-xl bg-[#111115] border border-zinc-700/90 shadow-2xl flex flex-col overflow-hidden"
      >
        {/* Modal Header */}
        <div className="px-4 py-3 border-b border-zinc-800 bg-zinc-950 flex flex-wrap items-center justify-between gap-2 shrink-0">
          <div className="flex items-center gap-2 min-w-0">
            <span
              className={cn(
                'px-2 py-0.5 rounded border text-[11px] font-semibold mono-num',
                protocolBadgeStyle(report.meta.kind),
              )}
            >
              {report.meta.kind}
            </span>
            <span className="text-sm font-semibold text-zinc-100">
              音频 · 视频 · 信道与队列详细配置
            </span>
            <span className="text-xs text-zinc-400 mono-num truncate">{report.meta.key}</span>
          </div>

          <div className="flex items-center gap-2">
            <Button size="xs" variant="outline" onClick={copyPayload}>
              {copied ? (
                <Check className="w-3.5 h-3.5 text-emerald-400" />
              ) : (
                <Copy className="w-3.5 h-3.5" />
              )}
              <span>{copied ? '已复制完整配置' : '复制配置 JSON'}</span>
            </Button>
            <Button size="xs" variant="ghost" onClick={onClose}>
              <X className="w-4 h-4" />
            </Button>
          </div>
        </div>

        {/* Modal Body */}
        <div className="flex-1 overflow-y-auto p-4 space-y-4">
          {/* Section 1: Video */}
          <section className="space-y-2">
            <div className="flex items-center gap-1.5 text-xs font-semibold text-sky-300">
              <Film className="w-3.5 h-3.5" />
              <span>视频详细配置 (Video Track & Codec Specification)</span>
            </div>
            {videoItems.length > 0 ? (
              <KvGrid items={videoItems} />
            ) : (
              <div className="p-3 rounded bg-zinc-950 border border-zinc-800 text-xs text-zinc-500">
                当前节点无视频轨道或尚未收到视频编码配置帧
              </div>
            )}
          </section>

          {/* Section 2: Audio */}
          <section className="space-y-2">
            <div className="flex items-center gap-1.5 text-xs font-semibold text-emerald-300">
              <Volume2 className="w-3.5 h-3.5" />
              <span>音频详细配置 (Audio Track & Codec Specification)</span>
            </div>
            {audioItems.length > 0 ? (
              <KvGrid items={audioItems} />
            ) : (
              <div className="p-3 rounded bg-zinc-950 border border-zinc-800 text-xs text-zinc-500">
                当前节点无音频轨道，或尚未从配置头或音频帧中解析出编码参数
              </div>
            )}
          </section>

          {/* Section 3: Channel, Transport & Queues */}
          <section className="space-y-2">
            <div className="flex items-center gap-1.5 text-xs font-semibold text-amber-300">
              <Radio className="w-3.5 h-3.5" />
              <span>信道、协议传输参数与全链路队列配置 (Channel, Transport & Queues)</span>
            </div>
            <KvGrid items={channelItems} />
          </section>
        </div>
      </div>
    </div>
  );
}
