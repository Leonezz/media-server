import { useMemo } from 'react';
import { CheckCircle2, Circle, Clock, AlertCircle, SlidersHorizontal } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { useStudioStore } from '@/core/store';
import { cn, formatTimeClock, shortId } from '@/lib/utils';
import type {
  EventRecord,
  HttpFlvSessionSnapshot,
  NodeReport,
  RtmpSessionSnapshot,
  RtspSessionSnapshot,
  StreamSnapshot,
  SubscriberEndpointSnapshot,
  TurnAllocationSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';

export interface MilestoneStep {
  id: string;
  title: string;
  detail: string;
  status: 'done' | 'active' | 'pending' | 'error';
  atUnixMs?: number;
  relMs?: number;
  costLabel?: string;
}

function findFirstEvent(
  events: EventRecord[],
  predicate: (e: EventRecord) => boolean,
): EventRecord | undefined {
  let best: EventRecord | undefined;
  for (const ev of events) {
    if (!predicate(ev)) continue;
    if (!best || ev.timestamp_unix_ms < best.timestamp_unix_ms) {
      best = ev;
    }
  }
  return best;
}

function formatRelMs(ms: number | undefined): string | null {
  if (ms === undefined || !Number.isFinite(ms)) return null;
  const clamped = Math.max(0, ms);
  if (clamped < 1000) return `+${clamped.toFixed(clamped < 10 ? 1 : 0)} ms`;
  return `+${(clamped / 1000).toFixed(2)} s`;
}

export function SessionMilestoneTimeline({
  report,
  parentStream,
  subscriberSnap,
  onOpenConfig,
}: {
  report: NodeReport;
  parentStream?: NodeReport<StreamSnapshot> | null;
  subscriberSnap?: SubscriberEndpointSnapshot | null;
  onOpenConfig: () => void;
}) {
  const globalEvents = useStudioStore((s) => s.events);

  const mergedEvents = useMemo(() => {
    const bySeq = new Map<number, EventRecord>();
    for (const ev of report.recent_events) {
      bySeq.set(ev.seq, ev);
    }
    for (const ev of globalEvents) {
      if (
        ev.node === report.meta.key ||
        (report.meta.kind === 'stream' && ev.stream === report.meta.key)
      ) {
        bySeq.set(ev.seq, ev);
      }
    }
    if (parentStream) {
      for (const ev of parentStream.recent_events) {
        if (
          ev.kind.startsWith('stream.') &&
          (report.meta.kind === 'stream' ||
            String(ev.fields.session_id ?? '').includes(report.meta.key))
        ) {
          bySeq.set(ev.seq, ev);
        }
      }
    }
    return Array.from(bySeq.values()).sort((a, b) => a.timestamp_unix_ms - b.timestamp_unix_ms);
  }, [globalEvents, parentStream, report.meta.key, report.meta.kind, report.recent_events]);

  const steps = useMemo<MilestoneStep[]>(() => {
    const t0 = report.meta.created_unix_ms;
    const isClosed = report.lifecycle.state === 'closed';
    const closedAt = report.lifecycle.state === 'closed' ? report.lifecycle.closed_unix_ms : undefined;
    const streamSnap = parentStream?.snapshot;

    const firstVideoEv = findFirstEvent(
      mergedEvents,
      (e) => e.kind === 'session.first_video_frame' || e.kind === 'stream.first_video_frame',
    );
    const firstAudioEv = findFirstEvent(
      mergedEvents,
      (e) => e.kind === 'session.first_audio_frame' || e.kind === 'stream.first_audio_frame',
    );

    const resolveFirstVideoMs = (hasVideoFrames: boolean, isPublisher: boolean): {
      done: boolean;
      relMs?: number;
      atUnixMs?: number;
    } => {
      if (firstVideoEv) {
        const rel =
          typeof firstVideoEv.fields.elapsed_ms === 'number'
            ? firstVideoEv.fields.elapsed_ms
            : firstVideoEv.timestamp_unix_ms - t0;
        return { done: true, relMs: rel, atUnixMs: firstVideoEv.timestamp_unix_ms };
      }
      if (!isPublisher && subscriberSnap?.first_video_ms !== undefined) {
        return {
          done: true,
          relMs: subscriberSnap.first_video_ms,
          atUnixMs: t0 + subscriberSnap.first_video_ms,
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

    const resolveFirstAudioMs = (hasAudioFrames: boolean, isPublisher: boolean): {
      done: boolean;
      relMs?: number;
      atUnixMs?: number;
    } => {
      if (firstAudioEv) {
        const rel =
          typeof firstAudioEv.fields.elapsed_ms === 'number'
            ? firstAudioEv.fields.elapsed_ms
            : firstAudioEv.timestamp_unix_ms - t0;
        return { done: true, relMs: rel, atUnixMs: firstAudioEv.timestamp_unix_ms };
      }
      if (!isPublisher && subscriberSnap?.first_audio_ms !== undefined) {
        return {
          done: true,
          relMs: subscriberSnap.first_audio_ms,
          atUnixMs: t0 + subscriberSnap.first_audio_ms,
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

    switch (report.meta.kind) {
      case 'webrtc_session': {
        const s = report.snapshot as WebRtcSessionSnapshot;
        const isPub = s.role === 'whip_publish';
        const iceEv = findFirstEvent(mergedEvents, (e) => e.kind === 'ice.peer_bound');
        const dtlsEv = findFirstEvent(mergedEvents, (e) => e.kind === 'dtls.connected');
        const pliEv = findFirstEvent(
          mergedEvents,
          (e) => e.kind === 'rtcp.pli_received' || e.kind === 'rtcp.pli_sent',
        );

        const iceDone = Boolean(s.ice.peer_addr);
        const iceRelMs =
          s.ice.bind_latency_ms ?? (iceEv ? iceEv.timestamp_unix_ms - t0 : undefined);

        const dtlsDone = s.dtls.stage === 'connected';
        const dtlsCostMs = s.dtls.stage === 'connected' ? s.dtls.handshake_ms : undefined;
        const dtlsRelMs = dtlsEv
          ? dtlsEv.timestamp_unix_ms - t0
          : iceRelMs !== undefined && dtlsCostMs !== undefined
            ? iceRelMs + dtlsCostMs
            : dtlsCostMs;

        const vTrackPkts =
          s.media.mode === 'whip_publish'
            ? (s.media.tracks.find((t) => t.clock_rate === 90000)?.packets_rx ?? 0)
            : (s.media.tracks.find((t) => t.clock_rate === 90000)?.packets_tx ?? 0);
        const aTrackPkts =
          s.media.mode === 'whip_publish'
            ? (s.media.tracks.find((t) => t.clock_rate !== 90000)?.packets_rx ?? 0)
            : (s.media.tracks.find((t) => t.clock_rate !== 90000)?.packets_tx ?? 0);

        const fv = resolveFirstVideoMs(vTrackPkts > 0, isPub);
        const fa = resolveFirstAudioMs(aTrackPkts > 0, isPub);
        const whepPrefetchedV =
          !isPub && fv.relMs !== undefined && dtlsRelMs !== undefined && fv.relMs < dtlsRelMs;
        const whepPrefetchedA =
          !isPub && fa.relMs !== undefined && dtlsRelMs !== undefined && fa.relMs < dtlsRelMs;
        const effectiveVRel = whepPrefetchedV ? dtlsRelMs : fv.relMs;
        const effectiveARel = whepPrefetchedA ? dtlsRelMs : fa.relMs;

        const list: MilestoneStep[] = [
          {
            id: 'sdp',
            title: `HTTP ${isPub ? 'WHIP' : 'WHEP'} SDP Offer/Answer 协商`,
            detail: `201 Created · ETag "${s.signaling.etag}" · DTLS setup:${s.signaling.dtls_setup ?? 'passive'} · V(PT=${s.signaling.video_pt ?? '-'}) A(PT=${s.signaling.audio_pt ?? '-'})${s.signaling.transport_cc ? ` · TWCC ext=#${s.signaling.extmap?.transport_wide_cc ?? '-'}` : ''}`,
            status: 'done',
            atUnixMs: t0,
            relMs: 0,
          },
          {
            id: 'ice',
            title: 'ICE-Lite STUN 连通性校验与地址绑定',
            detail: iceDone
              ? `对端 ${s.ice.peer_addr} · ufrag ${s.ice.remote_ufrag}→${s.ice.local_ufrag} · STUN 收/发 ${s.ice.stun_rx}/${s.ice.stun_tx}`
              : '等待客户端 STUN Binding Request',
            status: s.ice.auth_fail > 0 && !iceDone ? 'error' : iceDone ? 'done' : 'active',
            atUnixMs: iceEv?.timestamp_unix_ms ?? (iceRelMs !== undefined ? t0 + iceRelMs : undefined),
            relMs: iceRelMs,
            costLabel: s.ice.bind_latency_ms !== undefined ? `绑定耗时 ${s.ice.bind_latency_ms.toFixed(1)}ms` : undefined,
          },
          {
            id: 'dtls',
            title: 'DTLS-SRTP 握手、证书指纹校验与密钥导出',
            detail:
              s.dtls.stage === 'connected'
                ? `${s.dtls.profile} · 指纹校验 ${s.dtls.fingerprint_verified ? '通过 ✓' : '未匹配'}`
                : `当前阶段: ${s.dtls.stage}`,
            status: dtlsDone ? 'done' : s.dtls.stage === 'handshaking' ? 'active' : 'pending',
            atUnixMs: dtlsEv?.timestamp_unix_ms ?? (dtlsRelMs !== undefined ? t0 + dtlsRelMs : undefined),
            relMs: dtlsRelMs,
            costLabel: dtlsCostMs !== undefined ? `握手 ${dtlsCostMs.toFixed(1)}ms` : undefined,
          },
          {
            id: 'first-v',
            title: isPub ? '视频首帧入站 (SRTP 解密 → StreamCenter)' : '视频首帧下发 (GOP/实时 → SRTP 发送)',
            detail: fv.done
              ? `${streamSnap?.video_config ? `${streamSnap.video_config.codec} ${streamSnap.video_config.width}×${streamSnap.video_config.height}` : 'RTP Video'} · SSRC 0x${(s.signaling.video_ssrc ?? 0).toString(16)} · 已处理 ${vTrackPkts.toLocaleString()} pkts`
              : s.signaling.video_pt !== undefined
                ? '等待首个视频关键帧 / RTP 包'
                : '未协商视频轨',
            status: fv.done ? 'done' : dtlsDone && s.signaling.video_pt !== undefined ? 'active' : 'pending',
            atUnixMs: effectiveVRel !== undefined ? t0 + effectiveVRel : fv.atUnixMs,
            relMs: effectiveVRel,
            costLabel:
              whepPrefetchedV && fv.relMs !== undefined
                ? `GOP预取 +${fv.relMs.toFixed(0)}ms`
                : undefined,
          },
          {
            id: 'first-a',
            title: isPub ? '音频首帧入站 (SRTP 解密 → 混排队列)' : '音频首帧下发 (混排队列 → SRTP 发送)',
            detail: fa.done
              ? `${streamSnap?.audio_config ? `${streamSnap.audio_config.codec} ${streamSnap.audio_config.sample_rate}Hz ${streamSnap.audio_config.channels}ch` : 'RTP Audio'} · SSRC 0x${(s.signaling.audio_ssrc ?? 0).toString(16)} · 已处理 ${aTrackPkts.toLocaleString()} pkts`
              : s.signaling.audio_pt !== undefined
                ? '等待音频包或推流侧静音/无音轨'
                : '未协商音频轨',
            status: fa.done ? 'done' : 'pending',
            atUnixMs: effectiveARel !== undefined ? t0 + effectiveARel : fa.atUnixMs,
            relMs: effectiveARel,
            costLabel:
              whepPrefetchedA && fa.relMs !== undefined
                ? `队列预取 +${fa.relMs.toFixed(0)}ms`
                : undefined,
          },
        ];

        if (pliEv) {
          list.push({
            id: 'pli',
            title: isPub ? 'RTCP PLI 关键帧请求下发编码器' : 'RTCP PLI 请求与关键帧恢复',
            detail:
              s.media.mode === 'whep_play' && s.media.pli_freeze_recovery.count > 0
                ? `恢复耗时均值 ${s.media.pli_freeze_recovery.avg_ms.toFixed(1)}ms · P95 ${s.media.pli_freeze_recovery.p95_ms.toFixed(1)}ms`
                : `事件 ${pliEv.kind} (×${pliEv.occurrences})`,
            status: 'done',
            atUnixMs: pliEv.timestamp_unix_ms,
            relMs: pliEv.timestamp_unix_ms - t0,
          });
        }
        if (isClosed) {
          list.push({
            id: 'closed',
            title: 'WebRTC 会话关闭归档',
            detail: `原因: ${report.lifecycle.state === 'closed' ? report.lifecycle.reason : 'closed'}`,
            status: 'done',
            atUnixMs: closedAt,
            relMs: closedAt ? closedAt - t0 : report.uptime_ms,
          });
        }
        return list;
      }

      case 'rtmp_session': {
        const s = report.snapshot as RtmpSessionSnapshot;
        const isPub = s.mode.mode === 'publish';
        const isPlay = s.mode.mode === 'play';
        const hsEv = findFirstEvent(mergedEvents, (e) => e.kind === 'rtmp.handshake_done');
        const connEv = findFirstEvent(mergedEvents, (e) => e.kind === 'rtmp.connected');
        const modeEv = findFirstEvent(
          mergedEvents,
          (e) => e.kind === 'rtmp.publish_started' || e.kind === 'rtmp.play_started',
        );

        const hsRel = hsEv ? hsEv.timestamp_unix_ms - t0 : s.handshake.handshake_ms;
        const hasV = isPub
          ? s.mode.mode === 'publish' && (s.mode.video_fps_rx > 0 || (streamSnap?.video_frames_total ?? 0) > 0)
          : isPlay && ((subscriberSnap?.video_frames_sent ?? 0) > 0 || (s.mode.mode === 'play' && s.mode.video_fps_tx > 0));
        const hasA = isPub
          ? s.mode.mode === 'publish' && (s.mode.audio_fps_rx > 0 || (streamSnap?.audio_frames_total ?? 0) > 0)
          : isPlay && ((subscriberSnap?.audio_frames_sent ?? 0) > 0 || (s.mode.mode === 'play' && s.mode.audio_fps_tx > 0));

        const fv = resolveFirstVideoMs(hasV, isPub);
        const fa = resolveFirstAudioMs(hasA, isPub);

        const list: MilestoneStep[] = [
          {
            id: 'tcp',
            title: 'RTMP TCP 建联',
            detail: `对端 ${s.peer_addr ?? '-'} · 初始 Chunk 128B`,
            status: 'done',
            atUnixMs: t0,
            relMs: 0,
          },
          {
            id: 'hs',
            title: 'C0 / C1 / C2 握手协商',
            detail: s.handshake.completed ? '1536B 随机回显校验完成' : '正在交换 C0/C1/C2',
            status: s.handshake.completed ? 'done' : 'active',
            atUnixMs: hsEv?.timestamp_unix_ms ?? (hsRel !== undefined ? t0 + hsRel : undefined),
            relMs: hsRel,
            costLabel:
              s.handshake.handshake_ms !== undefined
                ? `握手 ${s.handshake.handshake_ms.toFixed(1)}ms`
                : undefined,
          },
          {
            id: 'connect',
            title: 'AMF connect 命令与窗口/Chunk 协商',
            detail: s.connect
              ? `app="${s.connect.app}" · ${s.connect.object_encoding} · Chunk 入${s.chunk.in_chunk_size}B/出${s.chunk.out_chunk_size}B${s.connect.four_cc_list?.length ? ` · E-RTMP [${s.connect.four_cc_list.join(',')}]` : ''}`
              : '等待 AMF0 connect 命令',
            status: s.connect ? 'done' : s.handshake.completed ? 'active' : 'pending',
            atUnixMs: connEv?.timestamp_unix_ms,
            relMs: connEv ? connEv.timestamp_unix_ms - t0 : undefined,
          },
          {
            id: 'stream-cmd',
            title: isPub ? 'createStream + publish 推流就绪' : isPlay ? 'createStream + play 订阅绑定' : '等待 publish / play 信令',
            detail:
              s.mode.mode === 'publish'
                ? `绑定流 ${s.mode.stream_id} · Metadata:${s.mode.metadata_rx} · 序列头 V:${s.mode.video_sh_rx} A:${s.mode.audio_sh_rx}`
                : s.mode.mode === 'play'
                  ? `订阅流 ${s.mode.stream_id} (#${shortId(s.mode.subscribe_id)})`
                  : '尚未发起流级指令',
            status: isPub || isPlay ? 'done' : s.connect ? 'active' : 'pending',
            atUnixMs: modeEv?.timestamp_unix_ms,
            relMs: modeEv ? modeEv.timestamp_unix_ms - t0 : undefined,
          },
          {
            id: 'first-v',
            title: isPub ? '视频序列头与视频首帧入站' : '视频序列头与视频首帧下发',
            detail: fv.done
              ? `${streamSnap?.video_config ? `${streamSnap.video_config.codec} ${streamSnap.video_config.profile_name} ${streamSnap.video_config.width}×${streamSnap.video_config.height}` : 'FLV Video Tag'} · 正常流转`
              : '等待首个视频帧',
            status: fv.done ? 'done' : isPub || isPlay ? 'active' : 'pending',
            atUnixMs: fv.atUnixMs,
            relMs: fv.relMs,
          },
          {
            id: 'first-a',
            title: isPub ? '音频序列头与音频首帧入站' : '音频序列头与音频首帧下发',
            detail: fa.done
              ? `${streamSnap?.audio_config ? `${streamSnap.audio_config.codec} ${streamSnap.audio_config.sample_rate}Hz ${streamSnap.audio_config.channels}ch` : 'FLV Audio Tag'} · 正常流转`
              : '等待首个音频帧或单视频流',
            status: fa.done ? 'done' : 'pending',
            atUnixMs: fa.atUnixMs,
            relMs: fa.relMs,
          },
        ];
        if (isClosed) {
          list.push({
            id: 'closed',
            title: 'RTMP 会话断开归档',
            detail: `原因: ${report.lifecycle.state === 'closed' ? report.lifecycle.reason : 'closed'}`,
            status: 'done',
            atUnixMs: closedAt,
            relMs: closedAt ? closedAt - t0 : report.uptime_ms,
          });
        }
        return list;
      }

      case 'rtsp_session': {
        const s = report.snapshot as RtspSessionSnapshot;
        const isPub = s.state === 'recording' || s.methods.announce > 0 || s.methods.record > 0;
        const optEv = findFirstEvent(
          mergedEvents,
          (e) => e.kind === 'rtsp.method' && String(e.fields.method).toUpperCase() === 'OPTIONS',
        );
        const sdpEv = findFirstEvent(
          mergedEvents,
          (e) =>
            e.kind === 'rtsp.method' &&
            ['DESCRIBE', 'ANNOUNCE'].includes(String(e.fields.method).toUpperCase()),
        );
        const setupEv = findFirstEvent(
          mergedEvents,
          (e) => e.kind === 'rtsp.method' && String(e.fields.method).toUpperCase() === 'SETUP',
        );
        const startEv = findFirstEvent(
          mergedEvents,
          (e) =>
            e.kind === 'rtsp.method' &&
            ['PLAY', 'RECORD'].includes(String(e.fields.method).toUpperCase()),
        );

        const vTrack = s.tracks.find((t) => t.media_type.toLowerCase().includes('video')) ?? s.tracks[0];
        const aTrack = s.tracks.find((t) => t.media_type.toLowerCase().includes('audio'));
        const vPkts =
          vTrack?.media.direction === 'record'
            ? (vTrack.media.rtp?.packets_rx ?? 0)
            : (vTrack?.media.rtp?.packets_tx ?? 0);
        const aPkts =
          aTrack?.media.direction === 'record'
            ? (aTrack.media.rtp?.packets_rx ?? 0)
            : (aTrack?.media.rtp?.packets_tx ?? 0);

        const fv = resolveFirstVideoMs(vPkts > 0, isPub);
        const fa = resolveFirstAudioMs(aPkts > 0, isPub);

        const transportSummary = s.tracks
          .map((tr) =>
            tr.transport.transport === 'tcp_interleaved'
              ? `${tr.codec}(TCP $${tr.transport.rtp_channel}/$${tr.transport.rtcp_channel})`
              : `${tr.codec}(UDP ${tr.transport.client_rtp_port ?? '-'}↔${tr.transport.server_rtp_port ?? '-'})`,
          )
          .join(' · ');

        const list: MilestoneStep[] = [
          {
            id: 'tcp',
            title: 'RTSP TCP 控制连接建立',
            detail: `对端 ${s.peer_addr} · Session ${s.rtsp_session_id ?? '待分配'}`,
            status: 'done',
            atUnixMs: t0,
            relMs: 0,
          },
          {
            id: 'options',
            title: 'OPTIONS 方法能力探测',
            detail: s.methods.options > 0 ? `200 OK (调用 ${s.methods.options} 次)` : '客户端跳过或待发送',
            status: s.methods.options > 0 ? 'done' : 'pending',
            atUnixMs: optEv?.timestamp_unix_ms,
            relMs: optEv ? optEv.timestamp_unix_ms - t0 : undefined,
          },
          {
            id: 'sdp',
            title: isPub ? 'ANNOUNCE 上报推流 SDP 描述' : 'DESCRIBE 获取流媒体 SDP 描述',
            detail:
              s.methods.describe + s.methods.announce > 0
                ? `流 ${s.stream_id ?? '-'} · SDP 媒体轨描述已同步`
                : '等待 DESCRIBE / ANNOUNCE',
            status: s.methods.describe + s.methods.announce > 0 ? 'done' : 'active',
            atUnixMs: sdpEv?.timestamp_unix_ms,
            relMs: sdpEv ? sdpEv.timestamp_unix_ms - t0 : undefined,
          },
          {
            id: 'setup',
            title: `SETUP 建立轨道传输通道 (${s.tracks.length} 轨)`,
            detail: transportSummary || '等待 SETUP Transport 头协商',
            status: s.methods.setup > 0 ? 'done' : 'pending',
            atUnixMs: setupEv?.timestamp_unix_ms,
            relMs: setupEv ? setupEv.timestamp_unix_ms - t0 : undefined,
          },
          {
            id: 'play-rec',
            title: isPub ? 'RECORD 启动 RTP 入站推流' : 'PLAY 启动 RTP 下行拉流',
            detail: `状态机: ${s.state.toUpperCase()}`,
            status: s.methods.play + s.methods.record > 0 ? 'done' : s.methods.setup > 0 ? 'active' : 'pending',
            atUnixMs: startEv?.timestamp_unix_ms,
            relMs: startEv ? startEv.timestamp_unix_ms - t0 : undefined,
          },
          {
            id: 'first-v',
            title: isPub ? '视频首帧 RTP 入站' : '视频首帧 RTP 下发',
            detail: fv.done
              ? `${vTrack?.codec ?? 'Video'} PT=${vTrack?.payload_type ?? '-'} · 累计 ${vPkts.toLocaleString()} pkts`
              : '等待视频首帧',
            status: fv.done ? 'done' : s.state === 'playing' || s.state === 'recording' ? 'active' : 'pending',
            atUnixMs: fv.atUnixMs,
            relMs: fv.relMs,
          },
          {
            id: 'first-a',
            title: isPub ? '音频首帧 RTP 入站' : '音频首帧 RTP 下发',
            detail: fa.done
              ? `${aTrack?.codec ?? 'Audio'} PT=${aTrack?.payload_type ?? '-'} · 累计 ${aPkts.toLocaleString()} pkts`
              : aTrack
                ? '等待音频首帧'
                : '无音频轨',
            status: fa.done ? 'done' : 'pending',
            atUnixMs: fa.atUnixMs,
            relMs: fa.relMs,
          },
        ];
        if (isClosed) {
          list.push({
            id: 'closed',
            title: 'RTSP TEARDOWN / 会话关闭',
            detail: `原因: ${report.lifecycle.state === 'closed' ? report.lifecycle.reason : 'closed'}`,
            status: 'done',
            atUnixMs: closedAt,
            relMs: closedAt ? closedAt - t0 : report.uptime_ms,
          });
        }
        return list;
      }

      case 'httpflv_session': {
        const s = report.snapshot as HttpFlvSessionSnapshot;
        const connEv = findFirstEvent(mergedEvents, (e) => e.kind === 'httpflv.connected');
        const fv = resolveFirstVideoMs(s.video_tags > 0, false);
        const fa = resolveFirstAudioMs(s.audio_tags > 0, false);

        const list: MilestoneStep[] = [
          {
            id: 'http-req',
            title: 'HTTP GET .flv 长连接建立',
            detail: `目标流 ${s.stream_id} · Chunk 刷新粒度 ${s.chunk_size} B`,
            status: 'done',
            atUnixMs: t0,
            relMs: 0,
          },
          {
            id: 'sub-bind',
            title: 'StreamCenter 订阅挂载 & 9B FLV Header 下发',
            detail: `subscribe_id=#${shortId(s.subscribe_id)} · 轨道声明 V:${s.has_video ? '✓' : '✗'} A:${s.has_audio ? '✓' : '✗'}`,
            status: s.subscribe_id ? 'done' : 'active',
            atUnixMs: connEv?.timestamp_unix_ms ?? t0,
            relMs: connEv ? connEv.timestamp_unix_ms - t0 : 0,
          },
          {
            id: 'seq-hdr',
            title: 'AVC / AAC Sequence Header 序列头注入',
            detail: `视频头 ${s.video_sh_sent ? '已发 ✓' : '待发'} · 音频头 ${s.audio_sh_sent ? '已发 ✓' : s.has_audio ? '待发' : '无音轨'} · ScriptTag:${s.script_tags}`,
            status: s.video_sh_sent || s.audio_sh_sent ? 'done' : 'active',
          },
          {
            id: 'first-v',
            title: '视频首帧 FLV Tag 下发 (GOP 关键帧回溯)',
            detail: fv.done
              ? `已连续发送 ${s.video_tags.toLocaleString()} 个 Video Tag`
              : '等待视频首帧 Tag',
            status: fv.done ? 'done' : s.has_video ? 'active' : 'pending',
            atUnixMs: fv.atUnixMs,
            relMs: fv.relMs,
          },
          {
            id: 'first-a',
            title: '音频首帧 FLV Tag 下发',
            detail: fa.done
              ? `已连续发送 ${s.audio_tags.toLocaleString()} 个 Audio Tag`
              : s.has_audio
                ? '等待音频首帧 Tag'
                : '视频单轨模式 (无音频)',
            status: fa.done ? 'done' : 'pending',
            atUnixMs: fa.atUnixMs,
            relMs: fa.relMs,
          },
        ];
        if (isClosed) {
          list.push({
            id: 'closed',
            title: 'HTTP-FLV 连接断开',
            detail: `原因: ${report.lifecycle.state === 'closed' ? report.lifecycle.reason : 'closed'}`,
            status: 'done',
            atUnixMs: closedAt,
            relMs: closedAt ? closedAt - t0 : report.uptime_ms,
          });
        }
        return list;
      }

      case 'stream': {
        const s = report.snapshot as StreamSnapshot;
        const pubEv = findFirstEvent(mergedEvents, (e) => e.kind === 'stream.published');
        const vCfgEv = findFirstEvent(mergedEvents, (e) => e.kind === 'stream.video_config_updated');
        const aCfgEv = findFirstEvent(mergedEvents, (e) => e.kind === 'stream.audio_config_updated');
        const subEv = findFirstEvent(mergedEvents, (e) => e.kind === 'stream.subscriber_joined');

        const list: MilestoneStep[] = [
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
            title: '音频编码头解析 (AudioSpecificConfig / Opus)',
            detail: s.audio_config
              ? `${s.audio_config.codec} (${s.audio_config.profile}) · ${s.audio_config.sample_rate}Hz · ${s.audio_config.channels}ch`
              : '无音频轨或等待音频头',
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
            status: s.first_video_frame_ms !== undefined || s.video_frames_total > 0 ? 'done' : 'active',
            atUnixMs:
              s.first_video_frame_ms !== undefined ? t0 + s.first_video_frame_ms : firstVideoEv?.timestamp_unix_ms,
            relMs: s.first_video_frame_ms,
          },
          {
            id: 'first-a',
            title: '音频首帧入库与音画同步混排',
            detail:
              s.first_audio_frame_ms !== undefined || s.audio_frames_total > 0
                ? `累计入站 ${s.audio_frames_total.toLocaleString()} 帧 · 混排队列当前 ${s.gop_and_sync.mix_queue_len} 帧`
                : '单视频轨或等待音频首帧',
            status: s.first_audio_frame_ms !== undefined || s.audio_frames_total > 0 ? 'done' : 'pending',
            atUnixMs:
              s.first_audio_frame_ms !== undefined ? t0 + s.first_audio_frame_ms : firstAudioEv?.timestamp_unix_ms,
            relMs: s.first_audio_frame_ms,
          },
          {
            id: 'subs',
            title: `下游拉流订阅分发 (${s.topology.subscribers.length} 路在线)`,
            detail:
              s.topology.subscribers.length > 0
                ? s.topology.subscribers
                    .map((sub) => `${sub.protocol.toUpperCase()}(队列${sub.queue_backlog ?? 0}/${sub.queue_capacity ?? 256})`)
                    .join(' · ')
                : '等待拉流消费者接入',
            status: s.topology.subscribers.length > 0 ? 'done' : 'pending',
            atUnixMs: subEv?.timestamp_unix_ms,
            relMs: subEv ? subEv.timestamp_unix_ms - t0 : undefined,
          },
        ];
        return list;
      }

      case 'turn_allocation': {
        const s = report.snapshot as TurnAllocationSnapshot;
        return [
          {
            id: 'alloc',
            title: 'TURN Allocate 分配中继地址',
            detail: `${s.five_tuple} ──▶ Relay ${s.relayed_addr} (用户 ${s.username || '-'})`,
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

      default:
        return [];
    }
  }, [mergedEvents, parentStream, report, subscriberSnap]);

  if (steps.length === 0) return null;

  return (
    <div className="p-3 rounded-lg bg-zinc-950/95 border border-zinc-800/90 space-y-2.5 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Clock className="w-3.5 h-3.5 text-sky-400 shrink-0" />
          <span className="font-semibold text-zinc-100">协议建联、握手与首帧时间轴</span>
          <span className="text-[11px] text-zinc-500 mono-num">
            起点 {formatTimeClock(report.meta.created_unix_ms)}
          </span>
        </div>

        <Button size="xs" variant="secondary" onClick={onOpenConfig}>
          <SlidersHorizontal className="w-3 h-3 text-sky-300" />
          <span>音视频与信道详细配置</span>
        </Button>
      </div>

      <div className="relative pl-4 space-y-2 before:content-[''] before:absolute before:left-[7px] before:top-2 before:bottom-2 before:w-px before:bg-zinc-800">
        {steps.map((st) => {
          const relBadge = formatRelMs(st.relMs);
          return (
            <div key={st.id} className="relative flex items-start justify-between gap-3">
              <span className="absolute -left-4 top-0.5 bg-zinc-950">
                {st.status === 'done' ? (
                  <CheckCircle2 className="w-3.5 h-3.5 text-emerald-400" />
                ) : st.status === 'error' ? (
                  <AlertCircle className="w-3.5 h-3.5 text-rose-400" />
                ) : st.status === 'active' ? (
                  <Circle className="w-3.5 h-3.5 text-amber-400 animate-pulse" />
                ) : (
                  <Circle className="w-3.5 h-3.5 text-zinc-600" />
                )}
              </span>

              <div className="min-w-0 flex-1">
                <div className="flex flex-wrap items-center gap-1.5">
                  <span
                    className={cn(
                      'font-medium',
                      st.status === 'done'
                        ? 'text-zinc-100'
                        : st.status === 'error'
                          ? 'text-rose-300'
                          : st.status === 'active'
                            ? 'text-amber-300'
                            : 'text-zinc-500',
                    )}
                  >
                    {st.title}
                  </span>
                  {st.costLabel && (
                    <span className="px-1.5 py-0.5 rounded bg-sky-500/15 border border-sky-500/30 text-[10px] text-sky-300 mono-num">
                      {st.costLabel}
                    </span>
                  )}
                </div>
                <div className="text-[11px] text-zinc-400 mono-num break-words leading-snug mt-0.5">
                  {st.detail}
                </div>
              </div>

              <div className="text-right mono-num shrink-0">
                {relBadge && (
                  <div
                    className={cn(
                      'text-[11px] font-semibold',
                      st.status === 'done' ? 'text-emerald-400' : 'text-zinc-400',
                    )}
                  >
                    {relBadge}
                  </div>
                )}
                {st.atUnixMs !== undefined && (
                  <div className="text-[10px] text-zinc-500">{formatTimeClock(st.atUnixMs)}</div>
                )}
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}
