import { ringSeriesStore } from '../../../core/ring-series.ts';
import { nodeKey } from '../../../domains/association.ts';
import { domainFor, projectNode } from '../../../domains/telemetry.ts';
import type { EventRecord, NodeReport, StreamSnapshot } from '@/types/observability';

export type TimelineLens = 'overview' | 'throughput' | 'transport' | 'queues' | 'protocol';

export interface SeriesSpec {
  key: string;
  label: string;
  unit: string;
  scale: string;
  stroke: string;
  fill?: string;
  dash?: number[];
  width?: number;
  values: (number | null)[];
}

export interface TimelineBundle {
  ts: number[];
  inFreeze: (number | null)[];
  specs: SeriesSpec[];
}

export interface TaggedStreamEvent {
  ev: EventRecord;
  sec: number;
  tag: { text: string; color: string } | null;
  pct: number;
}

export function alignToTimestamps(
  baseTs: number[],
  srcTs: number[],
  srcVals: (number | null)[] | undefined,
): (number | null)[] {
  if (!srcVals || srcTs.length === 0 || baseTs.length === 0) {
    return baseTs.map(() => null);
  }
  let j = 0;
  return baseTs.map((t) => {
    while (j + 1 < srcTs.length && Math.abs(srcTs[j + 1] - t) <= Math.abs(srcTs[j] - t)) {
      j += 1;
    }
    return Math.abs(srcTs[j] - t) < 1.8 ? (srcVals[j] ?? null) : null;
  });
}

export function summarizeEventTag(ev: EventRecord): { text: string; color: string } | null {
  switch (ev.kind) {
    case 'cmaf.connected':
      return { text: 'CMAF 推流', color: '#f472b6' };
    case 'httpfmp4.connected':
      return { text: 'fMP4 订阅', color: '#fbbf24' };
    case 'cmaf_packager.connected':
      return { text: '窗口建立', color: '#a78bfa' };
    case 'cmaf_packager.init_ready':
      return { text: '初始化段就绪', color: '#38bdf8' };
    case 'cmaf_packager.segment_produced':
      return { text: `分片 ${ev.fields.latest_msn ?? '已生成'}`, color: '#4ade80' };
    case 'cmaf_packager.ended':
      return { text: '窗口完结', color: '#94a3b8' };
    case 'cmaf_packager.failed':
      return { text: '打包失败', color: '#fb7185' };
    case 'cmaf_packager.disconnected':
      return { text: '窗口关闭', color: '#94a3b8' };
    case 'httpfmp4.disconnected':
      return { text: 'fMP4 结束', color: '#94a3b8' };
    case 'cmaf.disconnected':
      return { text: 'CMAF 停推', color: '#94a3b8' };
    case 'stream.video_config_updated': {
      const w = ev.fields.width;
      const h = ev.fields.height;
      const codec = ev.fields.codec ? String(ev.fields.codec) : '配置';
      return { text: w && h ? `${codec} ${w}×${h}` : `${codec}更新`, color: '#38bdf8' };
    }
    case 'stream.first_video_frame':
      return { text: 'V首帧', color: '#22d3ee' };
    case 'stream.first_audio_frame':
      return { text: 'A首帧', color: '#a78bfa' };
    case 'dtls.connected':
      return { text: 'DTLS✓', color: '#38bdf8' };
    case 'srt.closed':
      return { text: 'SRT 关闭', color: '#94a3b8' };
    case 'rist.closed':
      return { text: 'RIST 关闭', color: '#94a3b8' };
    case 'gb28181.device_registered':
      return { text: '国标设备注册', color: '#34d399' };
    case 'gb28181.dialog_established':
      return { text: '国标媒体协商', color: '#38bdf8' };
    case 'gb28181.device_expired':
      return { text: '国标注册过期', color: '#f59e0b' };
    case 'gb28181.device_unregistered':
      return { text: '国标设备注销', color: '#94a3b8' };
    case 'gb28181.dialog_closed':
    case 'gb28181.closed':
      return { text: '国标会话关闭', color: '#94a3b8' };
    case 'rtmp.handshake_done':
      return { text: 'RTMP握手', color: '#fb923c' };
    case 'stream.published':
      return { text: '开播', color: '#10b981' };
    case 'stream.unpublished':
      return { text: '停播', color: '#f43f5e' };
    case 'stream.subscriber_joined':
      return { text: `+${String(ev.fields.protocol ?? 'sub').toUpperCase()}`, color: '#34d399' };
    case 'stream.subscriber_left':
      return { text: '订阅结束', color: '#a1a1aa' };
    case 'rtcp.pli_sent':
      return { text: 'PLI→推流', color: '#f59e0b' };
    case 'dtls.fingerprint_mismatch':
    case 'srtp.auth_failed':
    case 'ice.auth_failed':
      return { text: ev.kind, color: '#f43f5e' };
    default:
      if (ev.level === 'error') return { text: ev.kind, color: '#f43f5e' };
      return null;
  }
}

export function computeStats(vals: (number | null)[]) {
  let count = 0;
  let sum = 0;
  let max = -Infinity;
  let last: number | null = null;
  for (const v of vals) {
    if (typeof v === 'number' && Number.isFinite(v)) {
      count += 1;
      sum += v;
      if (v > max) max = v;
      last = v;
    }
  }
  return {
    last,
    avg: count > 0 ? sum / count : null,
    max: count > 0 ? max : null,
  };
}

export function computeXBounds(
  ts: number[],
  zoomRange: [number, number] | null,
): [number, number] {
  if (zoomRange !== null) {
    return [zoomRange[0], Math.max(zoomRange[0] + 0.5, zoomRange[1])];
  }
  if (ts.length === 0) {
    const now = Date.now() / 1000;
    return [now - 10, now];
  }
  if (ts.length === 1) {
    return [ts[0] - 4, ts[0] + 1];
  }
  const minT = ts[0];
  const maxT = ts[ts.length - 1];
  if (maxT - minT < 4) {
    return [maxT - 4, maxT + 0.2];
  }
  return [minT, maxT];
}

export function measureChartHost(host: HTMLElement): { width: number; height: number } {
  return {
    width: Math.max(320, Math.floor(host.clientWidth - 12)),
    height: Math.max(116, Math.floor(host.clientHeight - 6)),
  };
}

export function timelineSessions(
  sessions: readonly NodeReport[],
  selectedNodeKey: string | null,
  publisherId?: string,
) {
  const active = sessions.filter((n) => n.lifecycle.state === 'active');
  const selected = sessions.find((n) => nodeKey(n) === selectedNodeKey);
  const publisher = active.find((n) => n.meta.key === publisherId);
  // A packager can have traffic without any individual playback session.
  const session = selected ?? active.find((n) => {
    const role = projectNode(n).role;
    return role === 'play' || role === 'bidirectional';
  }) ?? active.find((n) => domainFor(n.meta.kind)?.category === 'packager') ?? publisher;
  return { session, whip: publisher?.meta.kind === 'webrtc_session' ? publisher : undefined };
}

function seriesFor(report: NodeReport | null | undefined, windowSec: number) {
  if (!report) return undefined;
  return ringSeriesStore.get(nodeKey(report), report.meta.instance_id)?.exportSeries(windowSec);
}

export function buildTimelineBundle(opts: {
  stream: NodeReport<StreamSnapshot> | null;
  windowSec: number;
  lens: TimelineLens;
  session?: NodeReport;
  whip?: NodeReport;
}): TimelineBundle {
  const { stream, windowSec, lens, session, whip } = opts;
  const base = seriesFor(stream, windowSec);
  const sessionSeries = seriesFor(session, windowSec);
  const ts = (lens === 'protocol' ? sessionSeries : base ?? sessionSeries)?.timestamps ?? [];
  const none = ts.map(() => null);
  const metrics = base?.metrics;
  const inFreeze = metrics?.freeze_ms ?? none;
  if (lens === 'protocol') {
    const series = session && domainFor(session.meta.kind)?.timeline;
    return {
      ts,
      inFreeze: none,
      specs: (series ?? []).map(({ key, label, unit, color }) => ({
        key, label, unit, stroke: color, scale: unit === 'kbps' ? 'kbps' : 'count',
        values: sessionSeries?.metrics[key] ?? none,
      })),
    };
  }
  const inVideoKbps = metrics?.video_bitrate_kbps ?? none;
  const inAudioKbps = metrics?.audio_bitrate_kbps ?? none;
  const inFps = metrics?.video_fps ?? none;
  const avSkew = metrics?.av_skew_ms ?? none;
  const inQueueLen = metrics?.ingest_queue_len ?? none;
  const mixQueueLen = metrics?.mix_queue_len ?? none;
  const subQueueMax = metrics?.sub_queue_max ?? none;

  const sExp = sessionSeries ?? { timestamps: [], metrics: {} };
  const sessBitrate = alignToTimestamps(ts, sExp.timestamps, sExp.metrics.bitrate_kbps);
  const sessP95 = alignToTimestamps(ts, sExp.timestamps, sExp.metrics.latency_ms);
  const sessAvgLat = alignToTimestamps(ts, sExp.timestamps, sExp.metrics.avg_latency_ms);
  const sessRtt = alignToTimestamps(ts, sExp.timestamps, sExp.metrics.rtt_ms);
  const sessLoss = alignToTimestamps(ts, sExp.timestamps, sExp.metrics.loss_pct);

  const wExp = seriesFor(whip, windowSec) ?? { timestamps: [], metrics: {} };
  const pubJitter = alignToTimestamps(ts, wExp.timestamps, wExp.metrics.jitter_ms);

  const lRing = whip && stream
    ? ringSeriesStore.get(`local_whip:${stream.meta.key}`, whip.meta.key)
    : undefined;
  const lExp = lRing ? lRing.exportSeries(windowSec) : { timestamps: [], metrics: {} };
  const localTargetKbps = alignToTimestamps(ts, lExp.timestamps, lExp.metrics.target_kbps);
  const localBweKbps = alignToTimestamps(ts, lExp.timestamps, lExp.metrics.bwe_kbps);
  const localEncFps = alignToTimestamps(ts, lExp.timestamps, lExp.metrics.encode_fps);

  let specs: SeriesSpec[];
  if (lens === 'throughput') {
    specs = [
      {
        key: 'in_v_kbps',
        label: '入站视频',
        unit: 'kbps',
        scale: 'kbps',
        stroke: '#10b981',
        fill: 'rgba(16, 185, 129, 0.12)',
        width: 1.9,
        values: inVideoKbps,
      },
      {
        key: 'in_a_kbps',
        label: '入站音频',
        unit: 'kbps',
        scale: 'kbps',
        stroke: '#a78bfa',
        width: 1.4,
        values: inAudioKbps,
      },
      {
        key: 'local_bwe',
        label: 'GCC带宽估计',
        unit: 'kbps',
        scale: 'kbps',
        stroke: '#34d399',
        dash: [5, 3],
        width: 1.5,
        values: localBweKbps,
      },
      {
        key: 'local_target',
        label: '编码目标',
        unit: 'kbps',
        scale: 'kbps',
        stroke: '#22d3ee',
        dash: [2, 2],
        width: 1.5,
        values: localTargetKbps,
      },
      {
        key: 'in_fps',
        label: '入站帧率',
        unit: 'fps',
        scale: 'right',
        stroke: '#f59e0b',
        width: 1.7,
        values: inFps,
      },
      {
        key: 'enc_fps',
        label: '本地编码FPS',
        unit: 'fps',
        scale: 'right',
        stroke: '#fb7185',
        dash: [3, 3],
        width: 1.4,
        values: localEncFps,
      },
    ];
  } else if (lens === 'queues') {
    specs = [
      {
        key: 'in_queue',
        label: '入站通道队列',
        unit: '帧',
        scale: 'frames',
        stroke: '#38bdf8',
        fill: 'rgba(56, 189, 248, 0.12)',
        width: 1.8,
        values: inQueueLen,
      },
      {
        key: 'mix_queue',
        label: '音画混排队列',
        unit: '帧',
        scale: 'frames',
        stroke: '#10b981',
        width: 1.7,
        values: mixQueueLen,
      },
      {
        key: 'sub_queue_max',
        label: '下游订阅最大堆积',
        unit: '帧',
        scale: 'frames',
        stroke: '#f59e0b',
        fill: 'rgba(245, 158, 11, 0.10)',
        width: 1.8,
        values: subQueueMax,
      },
      {
        key: 'av_skew_q',
        label: '音画偏移',
        unit: 'ms',
        scale: 'ms',
        stroke: '#c084fc',
        dash: [4, 3],
        width: 1.4,
        values: avSkew,
      },
    ];
  } else if (lens === 'transport') {
    specs = [
      {
        key: 'sess_p95',
        label: '转发延迟P95',
        unit: 'ms',
        scale: 'ms',
        stroke: '#c084fc',
        fill: 'rgba(192, 132, 252, 0.10)',
        width: 1.8,
        values: sessP95,
      },
      {
        key: 'sess_avg',
        label: '转发均值',
        unit: 'ms',
        scale: 'ms',
        stroke: '#818cf8',
        dash: [3, 2],
        width: 1.4,
        values: sessAvgLat,
      },
      {
        key: 'pub_jitter',
        label: '入站RTP抖动',
        unit: 'ms',
        scale: 'ms',
        stroke: '#f59e0b',
        width: 1.6,
        values: pubJitter,
      },
      {
        key: 'sess_rtt',
        label: '会话RTT',
        unit: 'ms',
        scale: 'ms',
        stroke: '#22d3ee',
        width: 1.5,
        values: sessRtt,
      },
      {
        key: 'av_skew',
        label: '音画偏移',
        unit: 'ms',
        scale: 'ms',
        stroke: '#38bdf8',
        dash: [4, 3],
        width: 1.5,
        values: avSkew,
      },
      {
        key: 'loss_pct',
        label: '丢包率',
        unit: '%',
        scale: 'pct',
        stroke: '#f43f5e',
        width: 1.8,
        values: sessLoss,
      },
    ];
  } else {
    specs = [
      {
        key: 'in_v_kbps',
        label: '推流视频',
        unit: 'kbps',
        scale: 'kbps',
        stroke: '#10b981',
        fill: 'rgba(16, 185, 129, 0.10)',
        width: 1.9,
        values: inVideoKbps,
      },
      {
        key: 'sess_kbps',
        label: '会话码率',
        unit: 'kbps',
        scale: 'kbps',
        stroke: '#f59e0b',
        width: 1.7,
        values: sessBitrate,
      },
      {
        key: 'local_target',
        label: '本地目标',
        unit: 'kbps',
        scale: 'kbps',
        stroke: '#22d3ee',
        dash: [2, 2],
        width: 1.4,
        values: localTargetKbps,
      },
      {
        key: 'av_skew',
        label: '音画偏移',
        unit: 'ms',
        scale: 'ms',
        stroke: '#38bdf8',
        dash: [4, 3],
        width: 1.5,
        values: avSkew,
      },
      {
        key: 'sess_p95',
        label: '转发P95',
        unit: 'ms',
        scale: 'ms',
        stroke: '#c084fc',
        width: 1.5,
        values: sessP95,
      },
    ];
  }

  return { ts, inFreeze, specs };
}
