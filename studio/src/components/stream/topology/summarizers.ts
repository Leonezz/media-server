import { formatKbps } from '@/lib/utils';
import type {
  HttpFlvSessionSnapshot,
  MoqSessionSnapshot,
  NodeReport,
  RtmpSessionSnapshot,
  RtspSessionSnapshot,
  StreamSnapshot,
  SubscriberEndpointSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';
import type { MetricCell } from './types';

export function formatStallShort(stall: {
  current_freeze_ms: number;
  stall_ratio_60s: number;
  stall_count: number;
}): { text: string; tone: MetricCell['tone'] } {
  if (stall.current_freeze_ms > 0) {
    return { text: `冻结 ${stall.current_freeze_ms}ms (${stall.stall_count}次)`, tone: 'err' };
  }
  const pct = stall.stall_ratio_60s * 100;
  if (pct >= 2) {
    return { text: `${pct.toFixed(1)}% · ${stall.stall_count}次`, tone: 'warn' };
  }
  return { text: `0.0% (${stall.stall_count}次)`, tone: 'ok' };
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

  if (pubSess?.meta.kind === 'webrtc_session') {
    const w = pubSess.snapshot as WebRtcSessionSnapshot;
    const vTrack = w.media.mode === 'whip_publish' ? w.media.tracks[0] : undefined;
    const lossPct = (vTrack?.fraction_lost ?? 0) * 100;
    const jitter = vTrack?.jitter_ms ?? 0;
    const trTag =
      w.ice.selected_transport && w.ice.selected_transport !== 'udp'
        ? ` · ${w.ice.selected_transport === 'turn_relay' ? 'TURN' : w.ice.selected_transport.toUpperCase()}`
        : w.ice.mode === 'full'
          ? ' · Full-ICE'
          : '';
    subtitle = `${w.ice.peer_addr ?? 'ICE'}${trTag} · ${w.signaling.transport_cc ? 'TWCC' : 'REMB'}`;
    protoExtra = `丢包 ${lossPct.toFixed(1)}% · 抖动 ${jitter.toFixed(1)}ms`;
    protoExtraTone = lossPct >= 2 ? 'warn' : 'ok';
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
      label: pubSess?.meta.kind === 'webrtc_session' ? 'RTP 丢包 / 抖动' : '入站通道队列',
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
    footerRight: pubSess?.meta.kind === 'webrtc_session' ? `入站队列 ${qLen}/${qCap}` : undefined,
    status: (streamClosed
      ? 'closed'
      : streamSnap.ingest_stall.current_freeze_ms > 0
        ? 'err'
        : 'ok') as 'ok' | 'warn' | 'err' | 'closed',
  };
}

export function summarizePlaySession(
  sub: SubscriberEndpointSnapshot,
  node: NodeReport | undefined,
  fallbackProto: string,
  streamFps: number,
) {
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

  if (!node) {
    return {
      badge: fallbackProto,
      subtitle: sub.peer_addr ?? '订阅连接中',
      cells: [
        { label: '已发媒体帧', value: `V:${sub.video_frames_sent} · A:${sub.audio_frames_sent}` },
        { label: '估算帧率', value: `${streamFps.toFixed(1)} fps`, tone: 'ok' as const },
        { label: '下行队列堆积', value: qStr, tone: qTone },
        { label: '状态', value: '活跃分发', tone: 'ok' as const },
      ],
      footerLeft: firstStr,
      footerRight: undefined,
      status: 'ok' as const,
      freeze: false,
      peerAddr: sub.peer_addr,
    };
  }

  if (node.lifecycle.state === 'closed') {
    return {
      badge: fallbackProto,
      subtitle: `已关闭 (${node.lifecycle.reason})`,
      cells: [
        { label: '下行码率', value: '0 kbps' },
        { label: '状态', value: '已断开', tone: 'warn' as const },
      ],
      footerLeft: firstStr,
      footerRight: undefined,
      status: 'closed' as const,
      freeze: true,
      peerAddr: undefined,
    };
  }

  switch (node.meta.kind) {
    case 'webrtc_session': {
      const w = node.snapshot as WebRtcSessionSnapshot;
      const playMedia = w.media.mode === 'whep_play' ? w.media : null;
      const fz = playMedia ? playMedia.delivery_stall.current_freeze_ms : 0;
      const stallInfo = playMedia
        ? formatStallShort(playMedia.delivery_stall)
        : { text: '-', tone: 'default' as const };
      const loss = playMedia
        ? Math.max(0, ...playMedia.tracks.map((t) => (t.peer_reported_fraction_lost ?? 0) * 100))
        : 0;
      const rtt =
        (playMedia ? playMedia.tracks[0]?.rtt_ms : undefined) ??
        (w.ice.stun_rtt && w.ice.stun_rtt.count > 0 ? w.ice.stun_rtt.avg_ms : undefined);
      const avgLat = playMedia ? playMedia.pipeline_latency.avg_ms : 0;
      const p95Lat = playMedia ? playMedia.pipeline_latency.p95_ms : 0;
      const trTag =
        w.ice.selected_transport && w.ice.selected_transport !== 'udp'
          ? ` (${w.ice.selected_transport === 'turn_relay' ? 'TURN' : w.ice.selected_transport.toUpperCase()})`
          : '';

      return {
        badge: 'WHEP 拉流',
        subtitle: `${w.ice.peer_addr ?? 'ICE 协商中'}${trTag}${rtt !== undefined ? ` · RTT ${rtt.toFixed(1)}ms` : ''}`,
        cells: [
          {
            label: '下行码率 / 帧率',
            value: `${playMedia ? formatKbps(playMedia.tx_bitrate_kbps) : '0 kbps'} · ${streamFps.toFixed(1)}fps`,
            tone: 'accent' as const,
          },
          {
            label: '转发延迟 (均 / P95)',
            value: `${avgLat.toFixed(1)} / ${p95Lat.toFixed(1)} ms`,
            tone: p95Lat > 250 ? ('warn' as const) : ('ok' as const),
          },
          {
            label: '拉流卡顿 / 丢包',
            value: `${stallInfo.text} · 丢${loss.toFixed(1)}%`,
            tone: fz > 0 || loss >= 5 ? ('err' as const) : loss >= 1 ? ('warn' as const) : stallInfo.tone,
          },
          {
            label: '下行队列堆积',
            value: qStr,
            tone: qTone,
          },
        ],
        footerLeft: firstStr,
        footerRight: `V:${sub.video_frames_sent} A:${sub.audio_frames_sent}`,
        status: (fz > 0 || loss >= 5 ? 'err' : loss >= 1 ? 'warn' : 'ok') as 'ok' | 'warn' | 'err',
        freeze: fz > 0,
        peerAddr: w.ice.peer_addr,
      };
    }
    case 'httpflv_session': {
      const f = node.snapshot as HttpFlvSessionSnapshot;
      const fz = f.delivery_stall.current_freeze_ms;
      const stallInfo = formatStallShort(f.delivery_stall);
      return {
        badge: 'HTTP-FLV',
        subtitle: `序列头 V${f.video_sh_sent ? '✓' : '✗'} A${f.audio_sh_sent ? '✓' : '✗'} · Chunk ${f.chunk_size}B`,
        cells: [
          {
            label: '下行码率 / 帧率',
            value: `${formatKbps(f.tx_bitrate_kbps)} · ${streamFps.toFixed(1)}fps`,
            tone: 'accent' as const,
          },
          {
            label: '转发延迟 (均 / P95)',
            value: `${f.pipeline_latency.avg_ms.toFixed(1)} / ${f.pipeline_latency.p95_ms.toFixed(1)} ms`,
            tone: f.pipeline_latency.p95_ms > 500 ? ('warn' as const) : ('ok' as const),
          },
          {
            label: '拉流卡顿 (60s)',
            value: stallInfo.text,
            tone: stallInfo.tone,
          },
          {
            label: '下行队列堆积',
            value: qStr,
            tone: qTone,
          },
        ],
        footerLeft: firstStr,
        footerRight: `Tag V:${f.video_tags} A:${f.audio_tags}`,
        status: (fz > 0 ? 'err' : 'ok') as 'ok' | 'err',
        freeze: fz > 0,
        peerAddr: undefined,
      };
    }
    case 'rtsp_session': {
      const r = node.snapshot as RtspSessionSnapshot;
      const tr = r.tracks[0];
      const modeStr =
        tr?.transport.transport === 'tcp_interleaved'
          ? `TCP $${tr.transport.rtp_channel}/$${tr.transport.rtcp_channel}`
          : 'UDP';
      const avgLat = tr?.media.direction === 'play' ? tr.media.pipeline_latency.avg_ms : 0;
      const p95 = tr?.media.direction === 'play' ? tr.media.pipeline_latency.p95_ms : 0;
      const fz = tr?.media.direction === 'play' ? tr.media.delivery_stall.current_freeze_ms : 0;
      const stallInfo =
        tr?.media.direction === 'play'
          ? formatStallShort(tr.media.delivery_stall)
          : { text: '0.0%', tone: 'ok' as const };
      const totalKbps = r.tracks.reduce(
        (acc, t) => acc + (t.media.direction === 'play' ? (t.media.rtp?.bitrate_kbps ?? 0) : 0),
        0,
      );
      return {
        badge: 'RTSP 拉流',
        subtitle: `${r.peer_addr} · ${r.state.toUpperCase()} (${modeStr})`,
        cells: [
          {
            label: '下行码率 / 帧率',
            value: `${formatKbps(totalKbps)} · ${streamFps.toFixed(1)}fps`,
            tone: 'accent' as const,
          },
          {
            label: '转发延迟 (均 / P95)',
            value: `${avgLat.toFixed(1)} / ${p95.toFixed(1)} ms`,
            tone: p95 > 500 ? ('warn' as const) : ('ok' as const),
          },
          {
            label: '拉流卡顿 (60s)',
            value: stallInfo.text,
            tone: stallInfo.tone,
          },
          {
            label: '下行队列堆积',
            value: qStr,
            tone: qTone,
          },
        ],
        footerLeft: firstStr,
        footerRight: `轨道:${r.tracks.length}`,
        status: (fz > 0 ? 'err' : 'ok') as 'ok' | 'err',
        freeze: fz > 0,
        peerAddr: r.peer_addr,
      };
    }
    case 'rtmp_session': {
      const m = node.snapshot as RtmpSessionSnapshot;
      const playMode = m.mode.mode === 'play' ? m.mode : null;
      const fz = playMode ? playMode.delivery_stall.current_freeze_ms : 0;
      const stallInfo = playMode
        ? formatStallShort(playMode.delivery_stall)
        : { text: '0.0%', tone: 'ok' as const };
      const avgLat = playMode ? playMode.pipeline_latency.avg_ms : 0;
      const p95 = playMode ? playMode.pipeline_latency.p95_ms : 0;
      const fps = playMode ? playMode.video_fps_tx : streamFps;
      return {
        badge: 'RTMP 拉流',
        subtitle: `${m.peer_addr ?? 'RTMP TCP'} · Chunk ${m.chunk.out_chunk_size}B`,
        cells: [
          {
            label: '下行码率 / 帧率',
            value: `${formatKbps(m.io_tx_kbps)} · ${fps.toFixed(1)}fps`,
            tone: 'accent' as const,
          },
          {
            label: '转发延迟 (均 / P95)',
            value: `${avgLat.toFixed(1)} / ${p95.toFixed(1)} ms`,
            tone: p95 > 500 ? ('warn' as const) : ('ok' as const),
          },
          {
            label: '拉流卡顿 (60s)',
            value: stallInfo.text,
            tone: stallInfo.tone,
          },
          {
            label: '下行队列堆积',
            value: qStr,
            tone: qTone,
          },
        ],
        footerLeft: firstStr,
        footerRight: `V:${sub.video_frames_sent} A:${sub.audio_frames_sent}`,
        status: (fz > 0 ? 'err' : 'ok') as 'ok' | 'err',
        freeze: fz > 0,
        peerAddr: m.peer_addr,
      };
    }
    case 'moq_session': {
      const m = node.snapshot as MoqSessionSnapshot;
      const fz = m.delivery_stall.current_freeze_ms;
      const stallInfo = formatStallShort(m.delivery_stall);
      const underlayLabel = m.transport.underlay === 'webtransport' ? 'WT/H3' : 'QUIC';
      return {
        badge: 'MoQ 拉流',
        subtitle: `${m.transport.peer_addr} · ${underlayLabel} · RTT ${m.transport.rtt_ms.toFixed(1)}ms`,
        cells: [
          {
            label: '下行码率 / 帧率',
            value: `${formatKbps(m.bitrate_kbps)} · ${streamFps.toFixed(1)}fps`,
            tone: 'accent' as const,
          },
          {
            label: '转发延迟 (均 / P95)',
            value: `${m.pipeline_latency.avg_ms.toFixed(1)} / ${m.pipeline_latency.p95_ms.toFixed(1)} ms`,
            tone: m.pipeline_latency.p95_ms > 250 ? ('warn' as const) : ('ok' as const),
          },
          {
            label: '拉流卡顿 · RESET_STREAM',
            value: `${stallInfo.text} · 弃组${m.control.groups_reset_dropped}`,
            tone: m.control.groups_reset_dropped > 0 ? ('warn' as const) : stallInfo.tone,
          },
          {
            label: '下行队列堆积',
            value: qStr,
            tone: qTone,
          },
        ],
        footerLeft: firstStr,
        footerRight: `轨道:${m.tracks.length} · V:${sub.video_frames_sent}`,
        status: (fz > 0 ? 'err' : 'ok') as 'ok' | 'err',
        freeze: fz > 0,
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
        status: 'ok' as const,
        freeze: false,
        peerAddr: undefined,
      };
  }
}
