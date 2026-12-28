// Protocol facts stay independent of React. Polling, topology and page-level
// aggregates all consume the same classification and measured values.
import { frameAudioCodec } from '../core/media/audio-codec.ts';
import { SEGMENT_PLAYBACK } from '../core/media/media-request.ts';
import type {
  AudioConfigSnapshot, CmafIngestSessionSnapshot, CmafPackagerSnapshot, DeliverySnapshot,
  HttpFlvSessionSnapshot, HttpFmp4SessionSnapshot, LatencyStats, MoqSessionSnapshot,
  NodeReport, OverviewReport, RtmpSessionSnapshot, RtspSessionSnapshot, StallStats, StreamSnapshot,
  SrtSessionSnapshot, RistSessionSnapshot, Gb28181SessionSnapshot,
  StunServerSnapshot, TurnAllocationSnapshot, TurnClientSnapshot, VideoConfigSnapshot, WebRtcSessionSnapshot,
} from '../types/observability';

export interface Snapshots {
  stream: StreamSnapshot;
  webrtc_session: WebRtcSessionSnapshot;
  moq_session: MoqSessionSnapshot;
  rtsp_session: RtspSessionSnapshot;
  srt_session: SrtSessionSnapshot;
  rist_session: RistSessionSnapshot;
  gb28181_session: Gb28181SessionSnapshot;
  rtmp_session: RtmpSessionSnapshot;
  httpflv_session: HttpFlvSessionSnapshot;
  httpfmp4_session: HttpFmp4SessionSnapshot;
  cmaf_ingest_session: CmafIngestSessionSnapshot;
  cmaf_packager_session: CmafPackagerSnapshot;
  turn_allocation: TurnAllocationSnapshot;
  turn_client: TurnClientSnapshot;
  stun_server: StunServerSnapshot;
}

export type NodeRole = 'publish' | 'play' | 'bidirectional' | 'package' | 'other';
export interface Projection {
  role: NodeRole;
  metrics: Record<string, number | null | undefined>;
  outKbps?: number;
  lossPct?: number;
  stall?: StallStats;
  latency?: LatencyStats;
  sendFailures?: number;
}

interface Domain<T> {
  label: string;
  category: 'stream' | 'session' | 'packager' | 'service';
  color: string;
  // A listener with HTTP totals already includes this protocol's bytes.
  httpOutput?: boolean;
  timeline?: readonly { key: string; label: string; unit: string; color: string }[];
  project: (snapshot: T) => Projection;
}

function measured(stats?: LatencyStats) {
  return stats && stats.count > 0 ? stats : undefined;
}

function maxValue(values: (number | undefined)[]) {
  const samples = values.filter((v): v is number => v !== undefined && Number.isFinite(v));
  return samples.length ? Math.max(...samples) : undefined;
}

function downstream(
  kbps: number, latency: LatencyStats | undefined, stall?: StallStats, lossPct?: number,
): Projection {
  const timing = measured(latency);
  return {
    role: 'play', outKbps: kbps, latency: timing, stall, lossPct,
    metrics: {
      bitrate_kbps: kbps, latency_ms: timing?.p95_ms, avg_latency_ms: timing?.avg_ms,
      freeze_ms: stall?.current_freeze_ms, loss_pct: lossPct,
    },
  };
}

function httpPull(s: HttpFlvSessionSnapshot | HttpFmp4SessionSnapshot) {
  const p = downstream(s.tx_bitrate_kbps, s.pipeline_latency, s.has_video ? s.delivery_stall : undefined);
  p.sendFailures = s.channel_closed_errors;
  return p;
}

export function videoSize({ width = 0, height = 0 }: { width?: number; height?: number }) {
  return width > 0 && height > 0 ? `${width}×${height}` : '分辨率待定';
}

function videoParameters(config: VideoConfigSnapshot) {
  const pps = config.pps_present ? 'PPS ✓' : 'PPS ✗';
  switch (config.codec) {
    case 'H264': return pps;
    case 'HEVC': return `${config.vps_present ? 'VPS ✓' : 'VPS ✗'} · ${pps}`;
    // The active VVC config binds SPS and PPS, but can omit VPS.
    case 'VVC': return `${config.vps_present ? 'VPS ✓ · ' : ''}SPS ✓ · ${pps}`;
    case 'AV1': return 'av1C ✓';
    case 'AV2': return '序列头 ✓';
    case 'VP8':
    case 'VP9': return 'vpcC ✓';
    default: return '已收到配置';
  }
}

export function videoFormat(config: VideoConfigSnapshot) {
  const { codec, level_idc, level_label, tier } = config;
  // AV1/AV2 carry an index (including zero). Only H.264 uses decimal tenths.
  const field = codec === 'AV2' ? 'seq_level_idx' : codec === 'AV1' ? 'seq_level_idx_0' : 'level_idc';
  const raw = level_idc > 0 || codec === 'AV2' || codec === 'AV1' ? `${field}=${level_idc}` : '';
  const label = level_label || (codec === 'H264' && level_idc > 0 ? (level_idc / 10).toFixed(1) : '');
  const level = [label ? `L${label}` : raw, tier].filter(Boolean).join(' ');
  const name = [codec, config.profile_name].filter(Boolean).join(' ');
  const dimensions = videoSize(config);
  return {
    name, dimensions, level,
    levelDetail: label && raw ? `${level} (${raw})` : level || '未声明',
    summary: `${name} · ${dimensions}`,
    parameters: videoParameters(config),
    depth: config.bit_depth_luma > 0 ? `${config.bit_depth_luma}-bit` : '位深待定',
  };
}

export function audioFormat(config: AudioConfigSnapshot) {
  const { sample_rate, channels, channel_layout, samples_per_frame } = config;
  const parts = [`${sample_rate} Hz`, `${channels}ch`];
  if (channel_layout) parts.push(channel_layout);
  if (samples_per_frame && samples_per_frame > 0) {
    const duration = sample_rate > 0 ? ` (${(1000 * samples_per_frame / sample_rate).toFixed(2)} ms)` : '';
    parts.push(`${samples_per_frame} 采样点/帧${duration}`);
  }
  return parts.join(' · ');
}

export function flvAudioHeader(s: HttpFlvSessionSnapshot) {
  if (!s.has_audio) return { ready: true, label: '无音频轨' };
  const codec = frameAudioCodec(s.audio_codec);
  // The sent flag is cumulative and may belong to an earlier AAC track.
  if (codec === 'MP3' || codec === 'AC-3' || codec === 'E-AC-3') return { ready: true, label: `${codec} 帧内配置，无需独立序列头` };
  if (s.audio_sh_sent) {
    return { ready: true, label: '音频序列头已发' + (s.audio_codec ? ` (${codec ?? s.audio_codec})` : '') };
  }
  return { ready: false, label: '音频序列头待发' };
}

const segmentPlayers = Object.values(SEGMENT_PLAYBACK);
const windowFormats = {
  cmaf: { label: 'CMAF', part: '部分分片' },
  mpegts: { label: 'MPEG-TS', part: undefined },
  'dash-isoff': { label: 'DASH ISO BMFF', part: '媒体片段' },
} as const;

// Older snapshots predate segment_format and are always shared CMAF.
export function packagerProfile(snapshot: CmafPackagerSnapshot) {
  const format = snapshot.segment_format ?? 'cmaf';
  const outputs = segmentPlayers.filter(player => player.format === format)
    .map(({ label, delivery }) => ({ label, protocol: delivery, data: snapshot.delivery[delivery] }));
  return { ...windowFormats[format], outputs };
}

export function deliveryFailures(d: DeliverySnapshot) {
  return d.failed + d.timed_out;
}

const packetTimeline = [
  { key: 'packets_rx', label: '累计接收', unit: '包', color: '#22d3ee' },
  { key: 'packets_tx', label: '累计发送', unit: '包', color: '#a78bfa' },
];

// Counter values have no sampling interval. They cannot establish a bitrate,
// packet loss percentage, or receipt of the first decodable frame.
export function transportSummary(node: NodeReport) {
  if (!node.snapshot) return undefined;
  switch (node.meta.kind) {
    case 'srt_session': {
      const s = node.snapshot as SrtSessionSnapshot;
      return {
        label: 'SRT', peer: s.peer_addr, stream: s.stream_id, role: s.role,
        detail: [s.encrypted ? '已加密' : '未加密', '协商延迟 ' + s.latency_ms + ' ms'].join(' · '),
        activity: '接收 ' + s.packets_rx + ' · 发送 ' + s.packets_tx,
        quality: '超时丢弃 ' + s.dropped_too_late, warning: s.dropped_too_late > 0,
      };
    }
    case 'rist_session': {
      const s = node.snapshot as RistSessionSnapshot;
      return {
        label: 'RIST', peer: s.peer_addr, stream: s.stream_id, role: s.role,
        detail: s.profile.toUpperCase(),
        activity: '接收 ' + s.packets_rx + ' · 发送 ' + s.packets_tx,
        quality: '重传 ' + s.packets_rexmit + ' · 修复 ' + s.packets_repaired, warning: false,
      };
    }
    case 'gb28181_session': {
      const s = node.snapshot as Gb28181SessionSnapshot;
      return {
        label: 'GB28181', peer: s.peer_addr, stream: s.stream_id, role: s.role,
        detail: 'PS/RTP · ' + s.transport.toUpperCase(),
        activity: s.established ? '媒体已协商' : '等待媒体协商',
        quality: s.ssrc == null ? 'SSRC 未指定' : 'SSRC ' + s.ssrc, warning: false,
      };
    }
  }
}

const domains: { [K in keyof Snapshots]: Domain<Snapshots[K]> } = {
  stream: {
    category: 'stream', label: 'StreamCenter', color: '#94a3b8',
    project: (s) => ({
      role: 'other',
      metrics: {
        video_bitrate_kbps: s.video_bitrate_kbps, video_fps: s.video_fps,
        audio_bitrate_kbps: s.audio_bitrate_kbps, audio_fps: s.audio_fps,
        av_skew_ms: s.gop_and_sync.av_skew_ms, mix_queue_len: s.gop_and_sync.mix_queue_len,
        ingest_queue_len: s.gop_and_sync.ingest_queue_len,
        sub_queue_max: s.gop_and_sync.subscriber_queue_max_backlog,
        gop_ms: s.gop_and_sync.current_gop_duration_ms, freeze_ms: s.ingest_stall?.current_freeze_ms,
      },
    }),
  },
  webrtc_session: {
    category: 'session', label: 'WebRTC', color: '#38bdf8',
    project: ({ media, ice }) => {
      const rtt = measured(ice.stun_rtt)?.avg_ms;
      const consent = ice.consent_age_ms;
      if (media.mode === 'whip_publish') {
        // Inbound tracks may be audio-only or contain several simulcast SSRCs.
        // ICE binding is a setup duration, reported separately in the inspector.
        const lossPct = maxValue(media.tracks.map(t => t.fraction_lost * 100));
        return {
          role: 'publish', lossPct,
          metrics: {
            bitrate_kbps: media.rx_bitrate_kbps, loss_pct: lossPct,
            jitter_ms: maxValue(media.tracks.map(t => t.jitter_ms)), rtt_ms: rtt,
            consent_age_ms: consent,
          },
        };
      }
      const loss = maxValue(media.tracks.map(t => t.peer_reported_fraction_lost));
      const p = downstream(media.tx_bitrate_kbps, media.pipeline_latency,
        media.delivery_stall, loss === undefined ? undefined : loss * 100);
      p.metrics.rtt_ms = maxValue(media.tracks.map(t => t.rtt_ms)) ?? rtt;
      p.metrics.consent_age_ms = consent;
      return p;
    },
  },
  moq_session: {
    category: 'session', label: 'MoQ', color: '#a3e635',
    project: (s) => {
      const p: Projection = s.role === 'play' || s.role === 'bidirectional'
        ? downstream(s.tx_bitrate_kbps, s.pipeline_latency, s.delivery_stall)
        : { role: 'other', metrics: { bitrate_kbps: s.rx_bitrate_kbps } };
      p.role = s.role === 'connecting' ? 'other' : s.role;
      p.metrics.rtt_ms = s.transport.rtt_ms;
      return p;
    },
  },
  srt_session: {
    category: 'session', label: 'SRT', color: '#22d3ee',
    timeline: [
      ...packetTimeline,
      { key: 'dropped_too_late', label: '超时丢弃', unit: '包', color: '#fb7185' },
    ],
    project: s => ({ role: s.role, metrics: {
      packets_rx: s.packets_rx, packets_tx: s.packets_tx, dropped_too_late: s.dropped_too_late,
    } }),
  },
  rist_session: {
    category: 'session', label: 'RIST', color: '#2dd4bf',
    timeline: [
      ...packetTimeline,
      { key: 'packets_rexmit', label: '重传', unit: '包', color: '#fbbf24' },
      { key: 'packets_repaired', label: '修复', unit: '包', color: '#34d399' },
    ],
    project: s => ({ role: s.role, metrics: {
      packets_rx: s.packets_rx, packets_tx: s.packets_tx,
      packets_rexmit: s.packets_rexmit, packets_repaired: s.packets_repaired,
    } }),
  },
  gb28181_session: {
    category: 'session', label: 'GB28181', color: '#f59e0b',
    project: s => ({ role: s.role, metrics: { established: Number(s.established) } }),
  },
  rtsp_session: {
    category: 'session', label: 'RTSP', color: '#a78bfa',
    project: (s) => {
      const tracks = s.tracks.map(t => t.media);
      const play = tracks.filter(t => t.direction === 'play');
      const kbps = (list: typeof tracks) => list.reduce((v,t) => v + (t.rtp?.bitrate_kbps ?? 0), 0);
      const loss = play.length ? maxValue(play.map(t => t.rtp?.peer_reported_fraction_lost))
        : maxValue(tracks.map(t => t.direction === 'record' ? t.rtp?.fraction_lost : undefined));
      const lossPct = loss === undefined ? undefined : loss * 100;
      if (!play.length) return {
        role: tracks.length ? 'publish' : 'other', lossPct,
        metrics: { bitrate_kbps: kbps(tracks), loss_pct: lossPct },
      };
      let stall: StallStats | undefined;
      for (const { media_type, media } of s.tracks) {
        if (media.direction !== 'play' || media_type.toLowerCase() !== 'video') continue;
        const sample = media.delivery_stall;
        if (sample && (!stall || sample.current_freeze_ms > stall.current_freeze_ms ||
          (sample.current_freeze_ms === stall.current_freeze_ms && sample.stall_ratio_60s > stall.stall_ratio_60s))) {
          stall = sample;
        }
      }
      const timed = play.map(t => t.pipeline_latency).filter(t => t.count > 0);
      const worst = timed.sort((a,b) => b.last_ms - a.last_ms)[0];
      const p = downstream(kbps(play), worst, stall, lossPct);
      if (play.length < tracks.length) p.role = 'bidirectional';
      p.metrics.latency_ms = maxValue(timed.map(t => t.p95_ms));
      p.metrics.avg_latency_ms = maxValue(timed.map(t => t.avg_ms));
      return p;
    },
  },
  rtmp_session: {
    category: 'session', label: 'RTMP', color: '#fb923c',
    project: (s) => {
      if (s.mode.mode !== 'play') return s.mode.mode === 'publish'
        ? { role: 'publish', metrics: { bitrate_kbps: s.io_rx_kbps, fps: s.mode.video_fps_rx } }
        : { role: 'other', metrics: {} };
      const p = downstream(s.io_tx_kbps, s.mode.pipeline_latency, s.mode.delivery_stall);
      p.metrics.fps = s.mode.video_fps_tx;
      return p;
    },
  },
  httpflv_session: {
    category: 'session', label: 'HTTP-FLV', color: '#2dd4bf', httpOutput: true, project: httpPull,
  },
  httpfmp4_session: {
    category: 'session', label: 'HTTP-fMP4', color: '#fbbf24', httpOutput: true,
    timeline: [
      { key: 'chunks', label: '输出块', unit: '块', color: '#fbbf24' },
      { key: 'video_frames', label: '视频帧', unit: '帧', color: '#38bdf8' },
    ],
    project: (s) => {
      const p = httpPull(s);
      p.metrics.chunks = s.chunks_sent;
      p.metrics.video_frames = s.video_frames;
      p.metrics.audio_frames = s.audio_frames;
      return p;
    },
  },
  cmaf_ingest_session: {
    category: 'session', label: 'CMAF 推流', color: '#f472b6',
    timeline: [
      { key: 'video_frames', label: '输入视频帧', unit: '帧', color: '#38bdf8' },
      { key: 'audio_frames', label: '输入音频帧', unit: '帧', color: '#a78bfa' },
    ],
    project: (s) => ({
      role: 'publish', metrics: { bitrate_kbps: s.rx_bitrate_kbps,
        video_frames: s.video_frames, audio_frames: s.audio_frames },
    }),
  },
  cmaf_packager_session: {
    category: 'packager', label: '分片打包器', color: '#eab308', httpOutput: true,
    timeline: [
      { key: 'segments', label: '已生成分片', unit: '段', color: '#4ade80' },
      { key: 'parts', label: '部分分片 / 媒体片段', unit: '段', color: '#a78bfa' },
      { key: 'window_msn', label: '窗口起点', unit: 'MSN', color: '#94a3b8' },
      { key: 'hls_kbps', label: 'HLS 正文', unit: 'kbps', color: '#2dd4bf' },
      { key: 'dash_kbps', label: 'DASH 正文', unit: 'kbps', color: '#38bdf8' },
      { key: 'delivery_errors', label: '交付失败', unit: '次', color: '#fb7185' },
    ],
    project: (s) => {
      const { outputs, part } = packagerProfile(s);
      const kbps = outputs.reduce((n, o) => n + o.data.body_kbps, 0);
      return {
        role: 'package', outKbps: kbps, metrics: {
          bitrate_kbps: kbps,
          hls_kbps: outputs.find(o => o.protocol === 'hls')?.data.body_kbps,
          dash_kbps: outputs.find(o => o.protocol === 'dash')?.data.body_kbps,
          segments: s.segments_produced, parts: part ? s.parts_produced : undefined, window_msn: s.first_msn,
          delivery_errors: outputs.reduce((n, o) => n + deliveryFailures(o.data), 0),
          active_bodies: outputs.reduce((n, o) => n + o.data.active_bodies, 0),
        },
      };
    },
  },
  turn_allocation: {
    category: 'service', label: 'TURN', color: '#e879f9',
    project: (s) => ({ role: 'other', metrics: {
      bitrate_kbps: s.client_to_peer_channel_kbps + s.client_to_peer_send_kbps + s.peer_to_client_kbps,
      dropped_unauthorized: s.dropped_unauthorized_peer,
    } }),
  },
  turn_client: {
    category: 'service', label: 'TURN Client', color: '#e879f9',
    project: (s) => ({ role: 'other', metrics: {
      bitrate_kbps: s.tx_kbps + s.rx_kbps, rtt_ms: measured(s.stun_rtt)?.avg_ms,
    } }),
  },
  stun_server: {
    category: 'service', label: 'STUN', color: '#e879f9',
    project: (s) => ({ role: 'other', metrics: {
      bitrate_kbps: s.rx_kbps + s.tx_kbps, binding_ok: s.binding_ok,
    } }),
  },
};

export function domainFor(kind: string) {
  return Object.hasOwn(domains, kind) ? domains[kind as keyof Snapshots] : undefined;
}

export function projectNode(node: NodeReport): Projection {
  const descriptor = domainFor(node.meta.kind);
  if (!descriptor || !node.snapshot) return { role: 'other', metrics: {} };
  // NodeReport carries a runtime wire discriminator. Narrow only at this boundary.
  return (descriptor.project as (s: unknown) => Projection)(node.snapshot);
}

export function summarizeSessions(overview: OverviewReport | null, sessions: readonly NodeReport[]) {
  const counts = new Map<string, number>();
  const http = overview?.http_delivery;
  let outKbps = http ? Object.values(http).reduce((n, stats) => n + stats.body_kbps, 0) : 0;
  for (const node of sessions) {
    if (node.lifecycle.state !== 'active') continue;
    const kind = node.meta.kind;
    counts.set(kind, (counts.get(kind) ?? 0) + 1);
    if (!http || !domainFor(kind)?.httpOutput) outKbps += projectNode(node).outKbps ?? 0;
  }
  const byKind = overview?.active_nodes_by_kind ?? Object.fromEntries(counts);
  let windows = 0;
  const distribution = [];
  for (const [kind, count] of Object.entries(byKind)) {
    const descriptor = domainFor(kind);
    if (descriptor?.category === 'packager') windows += count;
    if (descriptor?.category !== 'session' || !count) continue;
    distribution.push({ kind, count, label: descriptor.label, color: descriptor.color });
  }
  const sessionCount = distribution.reduce((n, p) => n + p.count, 0);
  return { outKbps, sessionCount, distribution, windows };
}

export function downstreamHealth(sessions: readonly NodeReport[]) {
  let latencyMs: number | undefined;
  let freezeMs: number | undefined;
  let lossPct: number | undefined;
  let sendFailures = 0;
  let latencyKey: string | null = null;
  let troubleKey: string | null = null;
  for (const node of sessions) {
    if (node.lifecycle.state !== 'active') continue;
    const p = projectNode(node);
    if (p.role !== 'play' && p.role !== 'bidirectional') continue;
    const key = node.meta.kind + ':' + node.meta.key;
    if (p.latency && (latencyMs === undefined || p.latency.last_ms > latencyMs)) {
      latencyMs = p.latency.last_ms;
      latencyKey = key;
    }
    const freeze = p.stall?.current_freeze_ms;
    if ((freeze ?? 0) > (freezeMs ?? 0) ||
        (!freezeMs && (p.lossPct ?? 0) > (lossPct ?? 0))) troubleKey = key;
    freezeMs = maxValue([freezeMs, freeze]);
    lossPct = maxValue([lossPct, p.lossPct]);
    sendFailures += p.sendFailures ?? 0;
  }
  return { latencyMs, latencyKey, freezeMs, lossPct, sendFailures, troubleKey };
}
