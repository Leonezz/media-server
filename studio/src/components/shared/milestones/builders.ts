import { shortId } from '../../../lib/utils.ts';
import { frameAudioCodec } from '../../../core/media/audio-codec.ts';
import { audioFormat } from '../../../domains/telemetry.ts';
import { isPackager, subscriptionCounts } from '../../../domains/association.ts';
import { buildFragmentedMilestones } from './fragmented.ts';
import type {
  EventRecord,
  NodeReport,
  StreamSnapshot,
  StunServerSnapshot,
  SubscriberEndpointSnapshot,
  TurnAllocationSnapshot,
  TurnClientSnapshot,
} from '@/types/observability';
import {
  buildHttpFlvMilestones,
  buildRtmpMilestones,
  buildRtspMilestones,
  buildTransportMilestones,
  buildWebRtcMilestones,
} from './protocol-builders.ts';

export interface MilestoneStep {
  id: string;
  title: string;
  detail: string;
  status: 'done' | 'active' | 'pending' | 'error';
  atUnixMs?: number;
  relMs?: number;
  costLabel?: string;
}

export interface FirstFrameTiming {
  done: boolean;
  relMs?: number;
  atUnixMs?: number;
}

function eventOrder(a: EventRecord, b: EventRecord) {
  return a.timestamp_unix_ms - b.timestamp_unix_ms ||
    (a.runtime_id === b.runtime_id ? a.seq.length - b.seq.length || a.seq.localeCompare(b.seq) : 0);
}

export function findFirstEvent(
  events: EventRecord[],
  predicate: (e: EventRecord) => boolean,
): EventRecord | undefined {
  let best: EventRecord | undefined;
  for (const ev of events) {
    if (!predicate(ev)) continue;
    if (!best || eventOrder(ev, best) < 0) {
      best = ev;
    }
  }
  return best;
}

export function formatRelMs(ms: number | undefined): string | null {
  if (ms === undefined || !Number.isFinite(ms)) return null;
  const clamped = Math.max(0, ms);
  if (clamped < 1000) return `+${clamped.toFixed(clamped < 10 ? 1 : 0)} ms`;
  return `+${(clamped / 1000).toFixed(2)} s`;
}

export function mergeEntityEvents(
  report: NodeReport,
  globalEvents: EventRecord[],
  parentStream?: NodeReport<StreamSnapshot> | null,
): EventRecord[] {
  const bySeq = new Map<string, EventRecord>();
  const instance = report.meta.instance_id;
  for (const ev of [...report.recent_events, ...globalEvents, ...(parentStream?.recent_events ?? [])]) {
    if (!instance.startsWith(ev.runtime_id + '.')) continue;
    const direct = ev.instance_id === instance;
    const linked = ev.fields.session_id === report.meta.key &&
      ev.instance_id !== undefined && ev.instance_id === parentStream?.meta.instance_id;
    // HTTP signaling can precede registration. Its session key is a business UUID.
    const signaling = !ev.instance_id && ev.kind.startsWith('signaling.') && ev.node === report.meta.key;
    if (direct || linked || signaling) bySeq.set(ev.runtime_id + '.' + ev.seq, ev);
  }
  return Array.from(bySeq.values()).sort(eventOrder);
}

export function buildMilestoneSteps(params: {
  report: NodeReport;
  mergedEvents: EventRecord[];
  parentStream?: NodeReport<StreamSnapshot> | null;
  subscriberSnap?: SubscriberEndpointSnapshot | null;
}): MilestoneStep[] {
  const { report, mergedEvents, parentStream, subscriberSnap } = params;
  const t0 = report.meta.created_unix_ms;
  const isClosed = report.lifecycle.state === 'closed';
  const closedAt = report.lifecycle.state === 'closed' ? report.lifecycle.closed_unix_ms : undefined;
  const streamSnap = parentStream?.snapshot;

  const datagram = report.meta.kind === 'srt_session' || report.meta.kind === 'rist_session';
  const datagramViewer = datagram && (report.snapshot as { role?: string } | null)?.role === 'play';
  const firstVideoEv = findFirstEvent(
    mergedEvents,
    (e) => e.kind === 'session.first_video_frame' || (!datagramViewer && e.kind === 'stream.first_video_frame'),
  );
  const firstAudioEv = findFirstEvent(
    mergedEvents,
    (e) => e.kind === 'session.first_audio_frame' || (!datagramViewer && e.kind === 'stream.first_audio_frame'),
  );

  const resolveFirstVideoMs = (
    hasVideoFrames: boolean,
    isPublisher: boolean,
  ): FirstFrameTiming => {
    if (firstVideoEv) {
      const rel =
        typeof firstVideoEv.fields.elapsed_ms === 'number'
          ? firstVideoEv.fields.elapsed_ms
          : firstVideoEv.timestamp_unix_ms - t0;
      return { done: true, relMs: rel, atUnixMs: firstVideoEv.timestamp_unix_ms };
    }
    if (!isPublisher && typeof subscriberSnap?.first_video_ms === 'number') {
      return {
        done: true,
        relMs: subscriberSnap.first_video_ms,
        atUnixMs: datagram ? undefined : t0 + subscriberSnap.first_video_ms,
      };
    }
    if (isPublisher && streamSnap?.first_video_frame_ms !== undefined) {
      const base = parentStream?.meta.created_unix_ms ?? t0;
      return {
        done: true,
        relMs: Math.max(0, base + streamSnap.first_video_frame_ms - t0),
        atUnixMs: base + streamSnap.first_video_frame_ms,
      };
    }
    return { done: hasVideoFrames };
  };

  const resolveFirstAudioMs = (
    hasAudioFrames: boolean,
    isPublisher: boolean,
  ): FirstFrameTiming => {
    if (firstAudioEv) {
      const rel =
        typeof firstAudioEv.fields.elapsed_ms === 'number'
          ? firstAudioEv.fields.elapsed_ms
          : firstAudioEv.timestamp_unix_ms - t0;
      return { done: true, relMs: rel, atUnixMs: firstAudioEv.timestamp_unix_ms };
    }
    if (!isPublisher && typeof subscriberSnap?.first_audio_ms === 'number') {
      return {
        done: true,
        relMs: subscriberSnap.first_audio_ms,
        atUnixMs: datagram ? undefined : t0 + subscriberSnap.first_audio_ms,
      };
    }
    if (isPublisher && streamSnap?.first_audio_frame_ms !== undefined) {
      const base = parentStream?.meta.created_unix_ms ?? t0;
      return {
        done: true,
        relMs: Math.max(0, base + streamSnap.first_audio_frame_ms - t0),
        atUnixMs: base + streamSnap.first_audio_frame_ms,
      };
    }
    return { done: hasAudioFrames };
  };

  const ctx = {
    report,
    mergedEvents,
    t0,
    isClosed,
    closedAt,
    streamSnap,
    subscriberSnap,
    resolveFirstVideoMs,
    resolveFirstAudioMs,
  };

  switch (report.meta.kind) {
    case 'webrtc_session':
      return buildWebRtcMilestones(ctx);
    case 'rtmp_session':
      return buildRtmpMilestones(ctx);
    case 'srt_session':
    case 'rist_session':
    case 'gb28181_session':
      return buildTransportMilestones(ctx);
    case 'rtsp_session':
      return buildRtspMilestones(ctx);
    case 'httpflv_session':
      return buildHttpFlvMilestones(ctx);
    case 'httpfmp4_session':
    case 'cmaf_ingest_session':
    case 'cmaf_packager_session':
      return buildFragmentedMilestones(ctx);
    case 'stream': {
      const s = report.snapshot as StreamSnapshot;
      const { players, windows } = subscriptionCounts(s.topology.subscribers);
      const pubEv = findFirstEvent(mergedEvents, (e) => e.kind === 'stream.published');
      const vCfgEv = findFirstEvent(mergedEvents, (e) => e.kind === 'stream.video_config_updated');
      const aCfgEv = findFirstEvent(mergedEvents, (e) => e.kind === 'stream.audio_config_updated');
      const audio = s.audio_config;
      const audioCodec = frameAudioCodec(audio?.codec) ?? audio?.codec;
      const subEv = findFirstEvent(mergedEvents, (e) => e.kind === 'stream.subscriber_joined');

      return [
        {
          id: 'pub',
          title: `流中枢注册开播 (${s.topology.publisher.protocol.toUpperCase()} 推流)`,
          detail: `${s.app}/${s.stream_name} · 推流端 ${s.topology.publisher.peer_addr ?? '-'} (#${shortId(s.topology.publisher.session_id)})`,
          status: 'done',
          atUnixMs: pubEv?.timestamp_unix_ms ?? t0,
          relMs: 0,
        },
        {
          id: 'v-cfg',
          title: '视频编码头解析 (SPS / PPS)',
          detail: s.video_config
            ? `${s.video_config.codec} ${s.video_config.profile_name} L${(s.video_config.level_idc / 10).toFixed(1)} · ${s.video_config.width}×${s.video_config.height} · ${s.video_config.bit_depth_luma}-bit`
            : '等待视频序列头',
          status: s.video_config ? 'done' : 'active',
          atUnixMs: vCfgEv?.timestamp_unix_ms,
          relMs: vCfgEv ? vCfgEv.timestamp_unix_ms - t0 : undefined,
        },
        {
          id: 'a-cfg',
          title: '音频编码配置解析',
          detail: audio && audioCodec
            ? [audio.profile.startsWith(audioCodec) ? audio.profile : `${audioCodec} · ${audio.profile}`, audioFormat(audio)].join(' · ')
            : '无音频轨或等待音频配置',
          status: s.audio_config ? 'done' : 'pending',
          atUnixMs: aCfgEv?.timestamp_unix_ms,
          relMs: aCfgEv ? aCfgEv.timestamp_unix_ms - t0 : undefined,
        },
        {
          id: 'first-v',
          title: '视频首帧 & 首关键帧入库 GOP 缓存',
          detail:
            s.first_video_frame_ms !== undefined || s.video_frames_total > 0
              ? `累计入站 ${s.video_frames_total.toLocaleString()} 帧${s.first_keyframe_ms !== undefined ? ` · 首 IDR +${s.first_keyframe_ms.toFixed(0)}ms` : ''}`
              : '等待视频首帧',
          status:
            s.first_video_frame_ms !== undefined || s.video_frames_total > 0 ? 'done' : 'active',
          atUnixMs:
            s.first_video_frame_ms !== undefined
              ? t0 + s.first_video_frame_ms
              : firstVideoEv?.timestamp_unix_ms,
          relMs: s.first_video_frame_ms,
        },
        {
          id: 'first-a',
          title: '音频首帧入库与音画同步混排',
          detail:
            s.first_audio_frame_ms !== undefined || s.audio_frames_total > 0
              ? `累计入站 ${s.audio_frames_total.toLocaleString()} 帧 · 混排队列当前 ${s.gop_and_sync.mix_queue_len} 帧`
              : '单视频轨或等待音频首帧',
          status:
            s.first_audio_frame_ms !== undefined || s.audio_frames_total > 0 ? 'done' : 'pending',
          atUnixMs:
            s.first_audio_frame_ms !== undefined
              ? t0 + s.first_audio_frame_ms
              : firstAudioEv?.timestamp_unix_ms,
          relMs: s.first_audio_frame_ms,
        },
        {
          id: 'subs',
          title: `下游订阅 · 拉流 ${players} · CMAF 窗口 ${windows}`,
          detail:
            s.topology.subscribers.length > 0
              ? s.topology.subscribers
                  .map(
                    (sub) =>
                      `${isPackager(sub) ? 'CMAF 打包' : sub.protocol.toUpperCase()}(队列${sub.queue_backlog ?? 0}/${sub.queue_capacity ?? 256})`,
                  )
                  .join(' · ')
              : '等待下游订阅',
          status: s.topology.subscribers.length > 0 ? 'done' : 'pending',
          atUnixMs: subEv?.timestamp_unix_ms,
          relMs: subEv ? subEv.timestamp_unix_ms - t0 : undefined,
        },
      ];
    }
    case 'turn_allocation': {
      const s = report.snapshot as TurnAllocationSnapshot;
      return [
        {
          id: 'alloc',
          title: 'TURN Allocate 分配中继地址',
          detail: `${s.five_tuple} ──▶ Relay ${s.relayed_addr}`,
          status: 'done',
          atUnixMs: t0,
          relMs: 0,
        },
        {
          id: 'perm',
          title: `CreatePermission 对端白名单授权 (${s.sub_tables.permitted_peer_ips.length})`,
          detail: s.sub_tables.permitted_peer_ips.join(', ') || '等待授权 IP',
          status: s.sub_tables.permitted_peer_ips.length > 0 ? 'done' : 'active',
        },
        {
          id: 'chan',
          title: `ChannelBind 快速通道绑定 (${s.sub_tables.channel_bindings.length})`,
          detail:
            s.sub_tables.channel_bindings
              .map((c) => `0x${c.channel_number.toString(16)}→${c.peer_addr}`)
              .join(' · ') || '使用 Send/Data Indication 或待绑定',
          status: s.sub_tables.channel_bindings.length > 0 ? 'done' : 'pending',
        },
      ];
    }
    case 'turn_client': {
      const s = report.snapshot as TurnClientSnapshot;
      const allocEv = findFirstEvent(mergedEvents, (e) => e.kind === 'turn.client_allocated');
      return [
        {
          id: 'alloc-req',
          title: '发起 TURN Allocate 请求与长期凭据鉴权',
          detail: `Server ${s.server_addr} · 当前状态 ${s.state}`,
          status: s.state === 'failed' ? 'error' : 'done',
          atUnixMs: t0,
          relMs: 0,
        },
        {
          id: 'alloc-done',
          title: '中继地址分配就绪 (XOR-RELAYED-ADDRESS)',
          detail: s.relayed_addr
            ? `Relay ${s.relayed_addr}${s.mapped_addr ? ` · Mapped ${s.mapped_addr}` : ''} · 剩余租期 ${Math.round(s.lifetime_remaining_s)}s`
            : '等待 TURN Server 分配响应',
          status: s.relayed_addr ? 'done' : s.state === 'failed' ? 'error' : 'active',
          atUnixMs: allocEv?.timestamp_unix_ms,
          relMs: allocEv ? allocEv.timestamp_unix_ms - t0 : undefined,
          costLabel:
            s.stun_rtt.count > 0 ? `RTT ${s.stun_rtt.avg_ms.toFixed(1)}ms` : undefined,
        },
        {
          id: 'chan-bind',
          title: `ChannelBind 中继快速通道 (${s.bound_channels.length})`,
          detail:
            s.bound_channels
              .map((c) => `0x${c.channel_number.toString(16)}→${c.peer_addr}`)
              .join(' · ') || '按需绑定对端通道',
          status: s.bound_channels.length > 0 ? 'done' : 'pending',
        },
      ];
    }
    case 'stun_server': {
      const s = report.snapshot as StunServerSnapshot;
      return [
        {
          id: 'listen',
          title: `STUN ${s.transport.toUpperCase()} 服务监听启动`,
          detail: `监听地址 ${s.listen_addr}`,
          status: 'done',
          atUnixMs: t0,
          relMs: 0,
        },
        {
          id: 'serve',
          title: 'RFC 8489 Binding 请求处理',
          detail: `成功 ${s.binding_ok.toLocaleString()} 次 · 错误响应 ${s.err_400 + s.err_401 + (s.err_403 ?? 0) + s.err_420 + s.err_438} 次`,
          status: s.binding_ok > 0 ? 'done' : 'active',
        },
      ];
    }
    default:
      return [];
  }
}
