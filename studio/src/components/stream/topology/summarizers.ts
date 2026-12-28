import { formatBytes, formatKbps } from '../../../lib/utils.ts';
import { isPackager } from '../../../domains/association.ts';
import { deliveryFailures, flvAudioHeader, packagerProfile, projectNode, transportSummary } from '../../../domains/telemetry.ts';
import type {
  CmafIngestSessionSnapshot,
  CmafPackagerSnapshot,
  HttpFlvSessionSnapshot,
  HttpFmp4SessionSnapshot,
  MoqSessionSnapshot,
  NodeReport,
  RtmpSessionSnapshot,
  RtspSessionSnapshot,
  StreamSnapshot,
  SubscriberEndpointSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';
import type { CardNodeData, MetricCell } from './types';

type DownstreamSummary = Pick<CardNodeData,
  'badge' | 'subtitle' | 'cells' | 'footerLeft' | 'footerRight' | 'status'
> & { freeze: boolean; peerAddr?: string };

export function formatStallShort(stall: undefined | {
  current_freeze_ms: number;
  stall_ratio_60s: number;
  stall_count: number;
}): { text: string; tone: MetricCell['tone'] } {
  if (!stall) return { text: '暂无样本', tone: 'default' };
  if (stall.current_freeze_ms > 0) {
    return { text: `冻结 ${stall.current_freeze_ms}ms (${stall.stall_count}次)`, tone: 'err' };
  }
  const pct = stall.stall_ratio_60s * 100;
  if (pct >= 2) {
    return { text: `${pct.toFixed(1)}% · ${stall.stall_count}次`, tone: 'warn' };
  }
  return { text: `${pct.toFixed(1)}% (${stall.stall_count}次)`, tone: 'ok' };
}

export function summarizePublisher(
  streamSnap: StreamSnapshot,
  pubSess: NodeReport | undefined,
  streamClosed: boolean,
) {
  const pubInfo = streamSnap.topology.publisher;
  const totalKbps = streamSnap.video_bitrate_kbps + streamSnap.audio_bitrate_kbps;
  const stallInfo = formatStallShort(streamSnap.ingest_stall);
  const gs = streamSnap.gop_and_sync;
  const qLen = gs.ingest_queue_len ?? 0;
  const qCap = gs.ingest_queue_capacity ?? 128;

  let subtitle = pubInfo.peer_addr ?? '本地推流会话';
  let protoExtra = `入站队列 ${qLen}/${qCap}`;
  let protoExtraTone: MetricCell['tone'] = qLen > 16 ? 'warn' : 'default';

  const transport = pubSess && transportSummary(pubSess);
  if (transport) {
    subtitle = [transport.label, transport.peer, transport.detail].join(' · ');
    protoExtra = transport.activity + ' · ' + transport.quality;
    protoExtraTone = transport.warning ? 'warn' : 'default';
  } else if (pubSess?.meta.kind === 'webrtc_session') {
    const w = pubSess.snapshot as WebRtcSessionSnapshot;
    const { lossPct, metrics } = projectNode(pubSess);
    const jitter = metrics.jitter_ms;
    const trTag =
      w.ice.selected_transport && w.ice.selected_transport !== 'udp'
        ? ` · ${w.ice.selected_transport === 'turn_relay' ? 'TURN' : w.ice.selected_transport.toUpperCase()}`
        : w.ice.mode === 'full'
          ? ' · Full-ICE'
          : '';
    subtitle = `${w.ice.peer_addr ?? 'ICE'}${trTag} · ${w.signaling.transport_cc ? 'TWCC' : 'REMB'}`;
    protoExtra = [
      lossPct !== undefined && `丢包 ${lossPct.toFixed(1)}%`,
      jitter != null && `抖动 ${jitter.toFixed(1)}ms`,
    ].filter(Boolean).join(' · ') || '暂无样本';
    protoExtraTone = lossPct === undefined ? 'default' : lossPct >= 2 ? 'warn' : 'ok';
  } else if (pubSess?.meta.kind === 'cmaf_ingest_session') {
    const source = pubSess.snapshot as CmafIngestSessionSnapshot;
    subtitle = `CMAF · HTTP 接收 ${formatKbps(source.rx_bitrate_kbps)} · ${formatBytes(source.rx_bytes_total)}`;
  } else if (pubSess?.meta.kind === 'rtmp_session') {
    const r = pubSess.snapshot as RtmpSessionSnapshot;
    subtitle = `${r.peer_addr ?? 'RTMP'} · Chunk ${r.chunk.in_chunk_size}B`;
  } else if (pubSess?.meta.kind === 'rtsp_session') {
    const rt = pubSess.snapshot as RtspSessionSnapshot;
    const tr = rt.tracks[0];
    const mode =
      tr?.transport.transport === 'tcp_interleaved'
        ? `TCP $${tr.transport.rtp_channel}/$${tr.transport.rtcp_channel}`
        : 'UDP';
    subtitle = `${rt.peer_addr} · ${mode}`;
  } else if (pubSess?.meta.kind === 'moq_session') {
    const m = pubSess.snapshot as MoqSessionSnapshot;
    const underlayLabel = m.transport.underlay === 'webtransport' ? 'WT/H3' : 'QUIC';
    subtitle = `${m.transport.peer_addr} · ${underlayLabel} · RTT ${m.transport.rtt_ms.toFixed(1)}ms`;
    protoExtra = `轨道 ${m.tracks.length} · 丢包 ${m.transport.lost_packets}`;
    protoExtraTone = m.transport.lost_packets > 0 ? 'warn' : 'ok';
  }

  const cells: MetricCell[] = [
    {
      label: '入站总码率 (V+A)',
      value: `${formatKbps(totalKbps)}`,
      tone: 'default',
    },
    {
      label: '实时帧率 (V / A)',
      value: `${streamSnap.video_fps.toFixed(1)} fps · ${streamSnap.audio_fps.toFixed(0)}/s`,
      tone: 'ok',
    },
    {
      label: '推流卡顿 (60s)',
      value: stallInfo.text,
      tone: stallInfo.tone,
    },
    {
      label: transport ? transport.label + ' 传输' : pubSess?.meta.kind === 'webrtc_session' ? 'RTP 丢包 / 抖动' : '入站通道队列',
      value: protoExtra,
      tone: protoExtraTone,
    },
  ];

  const firstParts: string[] = [];
  if (streamSnap.first_video_frame_ms !== undefined) {
    firstParts.push(`V首帧 ${streamSnap.first_video_frame_ms.toFixed(0)}ms`);
  }
  if (streamSnap.first_audio_frame_ms !== undefined) {
    firstParts.push(`A首帧 ${streamSnap.first_audio_frame_ms.toFixed(0)}ms`);
  }

  return {
    subtitle,
    cells,
    footerLeft:
      firstParts.length > 0 ? firstParts.join(' · ') : `累计 V:${streamSnap.video_frames_total}`,
    footerRight: transport || pubSess?.meta.kind === 'webrtc_session' ? `入站队列 ${qLen}/${qCap}` : undefined,
    status: (streamClosed
      ? 'closed'
      : (streamSnap.ingest_stall?.current_freeze_ms ?? 0) > 0
        ? 'err'
        : 'ok') as 'ok' | 'warn' | 'err' | 'closed',
  };
}

export function summarizeWindow(node: NodeReport, sub?: SubscriberEndpointSnapshot): DownstreamSummary {
  const w = node.snapshot as CmafPackagerSnapshot;
  const { label, part, outputs } = packagerProfile(w);
  const failed = w.failed || (sub?.send_failures ?? 0) > 0;
  const hasErrors = outputs.some(({ data }) => data.request_errors > 0 || deliveryFailures(data) > 0);
  const state = w.failed ? `失败 · ${w.failure_reason ?? '打包错误'}`
    : w.closed ? '已关闭' : w.ended ? '已结束' : w.init_ready ? '初始化完成' : '等待初始化';
  const cells: MetricCell[] = [
    {
      label: '窗口范围 (MSN) / 当前序号',
      value: `${w.first_msn ?? '–'}…${w.latest_msn ?? '–'} / ${w.current_msn}`,
    },
    part ? { label: `已生成分片 / ${part}`, value: `${w.segments_produced} / ${w.parts_produced}` }
      : { label: '已生成分片', value: String(w.segments_produced) },
  ];
  for (const { label, data: delivery } of outputs) {
    const errors = deliveryFailures(delivery);
    cells.push({
      label: `${label} 请求 / 正文速率`,
      value: `${delivery.requests} · ${formatKbps(delivery.body_kbps)}`,
      tone: errors || delivery.request_errors ? 'warn' : 'default',
    });
  }
  return {
    badge: `${label} 打包窗口`,
    subtitle: `${state} · 轨道 ${w.tracks} · 层 ${w.selected_layer ?? w.layer ?? '自动'}`,
    cells,
    footerLeft: `产量 ${formatBytes(w.bytes_produced)} · 正文失败 ${outputs.map(o => `${o.label} ${deliveryFailures(o.data)}`).join(' / ')}`,
    footerRight: sub ? `队列 ${sub.queue_backlog ?? '–'}/${sub.queue_capacity ?? '–'}` : '未绑定订阅',
    status: failed ? 'err' : w.closed || w.ended ? 'closed'
      : !w.init_ready || hasErrors ? 'warn' : 'ok',
    freeze: failed || w.closed || w.ended,
    peerAddr: undefined,
  };
}

export function summarizePlaySession(
  sub: SubscriberEndpointSnapshot,
  node: NodeReport | undefined,
  fallbackProto: string,
): DownstreamSummary {
  const qBacklog = sub.queue_backlog ?? 0;
  const qCap = sub.queue_capacity ?? 256;
  const qStr = `${qBacklog}/${qCap} 帧${sub.send_failures > 0 ? ` · 失败${sub.send_failures}` : ''}`;
  const qTone: MetricCell['tone'] =
    sub.send_failures > 0 || qBacklog >= 64 ? 'err' : qBacklog >= 16 ? 'warn' : 'ok';

  const firstParts: string[] = [];
  if (sub.first_video_ms !== undefined) firstParts.push(`V首帧 ${sub.first_video_ms.toFixed(0)}ms`);
  if (sub.first_audio_ms !== undefined) firstParts.push(`A首帧 ${sub.first_audio_ms.toFixed(0)}ms`);
  const firstStr =
    firstParts.length > 0
      ? firstParts.join(' · ')
      : `已发 V:${sub.video_frames_sent} A:${sub.audio_frames_sent}`;

  if (isPackager(sub)) {
    if (node) return summarizeWindow(node, sub);
    return {
      badge: '分片打包窗口',
      subtitle: '未取得窗口快照',
      cells: [{ label: '打包输入队列', value: qStr, tone: qTone }],
      footerLeft: firstStr,
      footerRight: undefined,
      status: 'warn',
      freeze: false,
      peerAddr: undefined,
    };
  }

  if (!node) {
    return {
      badge: fallbackProto,
      subtitle: sub.peer_addr ?? '未取得会话快照',
      cells: [
        { label: '已发媒体帧', value: `V:${sub.video_frames_sent} · A:${sub.audio_frames_sent}` },
        { label: '下行队列堆积', value: qStr, tone: qTone },
      ],
      footerLeft: firstStr,
      footerRight: undefined,
      status: 'warn',
      freeze: false,
      peerAddr: sub.peer_addr,
    };
  }

  if (node.lifecycle.state === 'closed') {
    return {
      badge: fallbackProto,
      subtitle: `已关闭 (${node.lifecycle.reason})`,
      cells: [
        { label: '状态', value: '已断开', tone: 'warn' as const },
      ],
      footerLeft: firstStr,
      footerRight: undefined,
      status: 'closed',
      freeze: true,
      peerAddr: undefined,
    };
  }

  const { stall, latency, lossPct, outKbps, sendFailures, metrics } = projectNode(node);
  const freezeMs = stall?.current_freeze_ms;
  const stalled = (freezeMs ?? 0) > 0;
  const failed = (sendFailures ?? 0) > 0 || sub.send_failures > 0;
  const stallInfo = formatStallShort(stall);
  const status = failed || stalled || (lossPct ?? 0) >= 5 ? 'err'
    : (lossPct ?? 0) >= 1 ? 'warn' : 'ok';
  const playback = { footerLeft: firstStr, status, freeze: stalled || failed } as const;
  const rate = outKbps === undefined ? '暂无样本' : formatKbps(outKbps);
  const { fps, avg_latency_ms: avg, latency_ms: p95 } = metrics;
  const rtsp = node.meta.kind === 'rtsp_session';
  const warnMs = node.meta.kind === 'webrtc_session' || node.meta.kind === 'moq_session' ? 250 : 500;
  const cells = (quality: MetricCell): MetricCell[] => [
    {
      label: fps == null ? '下行码率' : '下行码率 / 帧率',
      value: fps == null ? rate : `${rate} · ${fps.toFixed(1)}fps`,
      tone: 'accent',
    },
    {
      label: rtsp ? '各轨最高延迟 (均 / P95)' : '转发延迟 (均 / P95)',
      value: avg == null || p95 == null ? '暂无样本' : `${avg.toFixed(1)} / ${p95.toFixed(1)} ms`,
      tone: p95 == null ? 'default' : p95 > warnMs ? 'warn' : 'ok',
    },
    quality,
    { label: '下行队列堆积', value: qStr, tone: qTone },
  ];
  const progress: MetricCell = { label: '视频停顿 (60s)', value: stallInfo.text, tone: stallInfo.tone };

  const transport = transportSummary(node);
  if (transport) {
    return {
      ...playback,
      badge: transport.label + ' 拉流',
      subtitle: transport.peer + ' · ' + transport.detail,
      cells: [
        { label: '已发媒体帧', value: '视频 ' + sub.video_frames_sent + ' · 音频 ' + sub.audio_frames_sent },
        { label: '累计数据包', value: transport.activity },
        { label: '传输恢复', value: transport.quality, tone: transport.warning ? 'warn' : 'default' },
        { label: '下行队列堆积', value: qStr, tone: qTone },
      ],
      peerAddr: transport.peer,
    };
  }
  switch (node.meta.kind) {
    case 'webrtc_session': {
      const w = node.snapshot as WebRtcSessionSnapshot;
      const rtt = metrics.rtt_ms;
      const trTag =
        w.ice.selected_transport && w.ice.selected_transport !== 'udp'
          ? ` (${w.ice.selected_transport === 'turn_relay' ? 'TURN' : w.ice.selected_transport.toUpperCase()})`
          : '';

      return {
        ...playback,
        badge: 'WHEP 拉流',
        subtitle: `${w.ice.peer_addr ?? 'ICE 协商中'}${trTag}${rtt != null ? ` · RTT ${rtt.toFixed(1)}ms` : ''}`,
        cells: cells({
          label: '视频停顿 / 丢包',
          value: lossPct === undefined ? stallInfo.text : `${stallInfo.text} · 丢包 ${lossPct.toFixed(1)}%`,
          tone: status === 'ok' ? stallInfo.tone : status,
        }),
        footerRight: `V:${sub.video_frames_sent} A:${sub.audio_frames_sent}`,
        peerAddr: w.ice.peer_addr,
      };
    }
    case 'httpfmp4_session': {
      const f = node.snapshot as HttpFmp4SessionSnapshot;
      const output: MetricCell[] = [
        { label: '输出速率 / 块数', value: `${rate} · ${f.chunks_sent}` },
        {
          label: '入站到输出 P95',
          value: latency ? `${latency.p95_ms.toFixed(1)} ms` : '暂无样本',
        },
        {
          label: '视频输出停顿',
          value: freezeMs !== undefined ? `${freezeMs} ms` : f.has_video ? '暂无样本' : '无视频轨',
          tone: stalled ? 'err' : 'default',
        },
        { label: '输入队列', value: qStr, tone: qTone },
      ];
      return {
        ...playback,
        badge: 'HTTP-fMP4',
        subtitle: `${f.init_sent ? '初始化段已输出' : '等待初始化段'} · ${[f.video_codec, f.audio_codec].filter(Boolean).join(' / ') || '等待编码配置'}`,
        cells: output,
        footerRight: `通道关闭错误 ${f.channel_closed_errors}`,
        status: status === 'ok' && !f.init_sent ? 'warn' : status,
        peerAddr: sub.peer_addr,
      };
    }
    case 'httpflv_session': {
      const f = node.snapshot as HttpFlvSessionSnapshot;
      return {
        ...playback,
        badge: 'HTTP-FLV',
        subtitle: `${f.has_video ? `视频头${f.video_sh_sent ? '✓' : '✗'}` : '无视频轨'} · ${flvAudioHeader(f).label} · Chunk ${f.chunk_size}B`,
        cells: cells(f.has_video ? progress : { ...progress, value: '无视频轨' }),
        footerRight: `Tag V:${f.video_tags} A:${f.audio_tags}`,
        peerAddr: sub.peer_addr,
      };
    }
    case 'rtsp_session': {
      const r = node.snapshot as RtspSessionSnapshot;
      const play = r.tracks.filter(t => t.media.direction === 'play');
      const modes = new Set(play.map(({ transport }) => transport.transport === 'tcp_interleaved'
        ? `TCP $${transport.rtp_channel}/$${transport.rtcp_channel}` : 'UDP'));
      const hasVideo = play.some(t => t.media_type.toLowerCase() === 'video');
      return {
        ...playback,
        badge: 'RTSP 拉流',
        subtitle: `${r.peer_addr} · ${r.state.toUpperCase()} (${[...modes].join(' · ') || '等待轨道'})`,
        cells: cells(!play.length || hasVideo ? progress : { ...progress, value: '无视频轨' }),
        footerRight: `轨道:${play.length}`,
        peerAddr: r.peer_addr,
      };
    }
    case 'rtmp_session': {
      const m = node.snapshot as RtmpSessionSnapshot;
      return {
        ...playback,
        badge: 'RTMP 拉流',
        subtitle: `${m.peer_addr ?? 'RTMP TCP'} · Chunk ${m.chunk.out_chunk_size}B`,
        cells: cells(progress),
        footerRight: `V:${sub.video_frames_sent} A:${sub.audio_frames_sent}`,
        peerAddr: m.peer_addr,
      };
    }
    case 'moq_session': {
      const m = node.snapshot as MoqSessionSnapshot;
      const underlayLabel = m.transport.underlay === 'webtransport' ? 'WT/H3' : 'QUIC';
      return {
        ...playback,
        badge: 'MoQ 拉流',
        subtitle: `${m.transport.peer_addr} · ${underlayLabel} · RTT ${m.transport.rtt_ms.toFixed(1)}ms`,
        cells: cells({
          label: '视频停顿 · RESET_STREAM',
          value: `${stallInfo.text} · 弃组${m.control.groups_reset_dropped}`,
          tone: !stalled && m.control.groups_reset_dropped > 0 ? 'warn' : stallInfo.tone,
        }),
        footerRight: `轨道:${m.tracks.length} · V:${sub.video_frames_sent}`,
        peerAddr: m.transport.peer_addr,
      };
    }
    default:
      return {
        badge: fallbackProto,
        subtitle: node.meta.key,
        cells: [
          { label: '已发帧', value: `V:${sub.video_frames_sent}` },
          { label: '队列', value: qStr, tone: qTone },
        ],
        footerLeft: firstStr,
        footerRight: undefined,
        status: 'warn',
        freeze: false,
        peerAddr: undefined,
      };
  }
}
