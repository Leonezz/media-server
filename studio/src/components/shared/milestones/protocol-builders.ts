import { shortId } from '../../../lib/utils.ts';
import { audioFormat, flvAudioHeader, transportSummary } from '../../../domains/telemetry.ts';
import { frameAudioCodec } from '../../../core/media/audio-codec.ts';
import type {
  EventRecord,
  Gb28181SessionSnapshot,
  HttpFlvSessionSnapshot,
  NodeReport,
  RtmpSessionSnapshot,
  RtspSessionSnapshot,
  StreamSnapshot,
  SubscriberEndpointSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';
import { findFirstEvent, type FirstFrameTiming, type MilestoneStep } from './builders.ts';

export interface ProtocolMilestoneContext {
  report: NodeReport;
  mergedEvents: EventRecord[];
  t0: number;
  isClosed: boolean;
  closedAt?: number;
  streamSnap?: StreamSnapshot;
  subscriberSnap?: SubscriberEndpointSnapshot | null;
  resolveFirstVideoMs: (hasVideoFrames: boolean, isPublisher: boolean) => FirstFrameTiming;
  resolveFirstAudioMs: (hasAudioFrames: boolean, isPublisher: boolean) => FirstFrameTiming;
}

export function buildWebRtcMilestones(ctx: ProtocolMilestoneContext): MilestoneStep[] {
  const { report, mergedEvents, t0, isClosed, closedAt, streamSnap } = ctx;
  const s = report.snapshot as WebRtcSessionSnapshot;
  const isPub = s.role === 'whip_publish';
  const iceEv = findFirstEvent(mergedEvents, (e) => e.kind === 'ice.peer_bound');
  const patchEv = findFirstEvent(mergedEvents, (e) => e.kind === 'signaling.patched');
  const restartEv = findFirstEvent(mergedEvents, (e) => e.kind === 'ice.restarted');
  const migratedEv = findFirstEvent(mergedEvents, (e) => e.kind === 'ice.peer_migrated');
  const roleFlipEv = findFirstEvent(mergedEvents, (e) => e.kind === 'ice.role_conflict_flipped');
  const consentExpEv = findFirstEvent(mergedEvents, (e) => e.kind === 'ice.consent_expired');
  const dtlsEv = findFirstEvent(mergedEvents, (e) => e.kind === 'dtls.connected');
  const pliEv = findFirstEvent(
    mergedEvents,
    (e) => e.kind === 'rtcp.pli_received' || e.kind === 'rtcp.pli_sent',
  );

  const iceDone = Boolean(s.ice.peer_addr);
  const iceRelMs = s.ice.bind_latency_ms ?? (iceEv ? iceEv.timestamp_unix_ms - t0 : undefined);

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

  const fv = ctx.resolveFirstVideoMs(vTrackPkts > 0, isPub);
  const fa = ctx.resolveFirstAudioMs(aTrackPkts > 0, isPub);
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
      detail: `201 Created · DTLS setup:${s.signaling.dtls_setup ?? 'passive'} · V(${s.signaling.video_codec ? `${s.signaling.video_codec} ` : ''}PT=${s.signaling.video_pt ?? '-'}) A(${s.signaling.audio_codec ? `${s.signaling.audio_codec} ` : ''}PT=${s.signaling.audio_pt ?? '-'})${s.signaling.transport_cc ? ` · TWCC ext=#${s.signaling.extmap?.transport_wide_cc ?? '-'}` : ''}`,
      status: 'done',
      atUnixMs: t0,
      relMs: 0,
    },
    {
      id: 'ice',
      title:
        s.ice.mode === 'full'
          ? 'Full ICE 候选连通性探测与路径提名'
          : 'ICE-Lite STUN 连通性校验与地址绑定',
      detail: iceDone
        ? `对端 ${s.ice.peer_addr} (${(s.ice.selected_transport ?? 'udp').toUpperCase()}${s.ice.selected_pair_types ? ` · ${s.ice.selected_pair_types}` : ''}${s.ice.nominated ? ' ★' : ''}) · STUN 收/发 ${s.ice.stun_rx}/${s.ice.stun_tx}`
        : s.ice.mode === 'full'
          ? `状态 ${s.ice.state ?? 'checking'} · 等待候选对连通提名`
          : '等待客户端 STUN Binding Request',
      status:
        s.ice.state === 'failed' || (s.ice.auth_fail > 0 && !iceDone)
          ? 'error'
          : iceDone
            ? 'done'
            : 'active',
      atUnixMs: iceEv?.timestamp_unix_ms ?? (iceRelMs !== undefined ? t0 + iceRelMs : undefined),
      relMs: iceRelMs,
      costLabel:
        s.ice.bind_latency_ms !== undefined
          ? `绑定耗时 ${s.ice.bind_latency_ms.toFixed(1)}ms`
          : undefined,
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
      title: isPub
        ? '视频首帧入站 (SRTP 解密 → StreamCenter)'
        : '视频首帧下发 (GOP/实时 → SRTP 发送)',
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
      title: isPub
        ? '音频首帧入站 (SRTP 解密 → 混排队列)'
        : '音频首帧下发 (混排队列 → SRTP 发送)',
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

  if (patchEv) {
    list.push({
      id: 'sig-patch',
      title: 'HTTP PATCH Trickle ICE / SDP 增量更新',
      detail: `事件 ${patchEv.kind} (×${patchEv.occurrences})`,
      status: 'done',
      atUnixMs: patchEv.timestamp_unix_ms,
      relMs: patchEv.timestamp_unix_ms - t0,
    });
  }
  if (roleFlipEv) {
    list.push({
      id: 'ice-role-flip',
      title: 'ICE 487 Role Conflict 角色自动翻转',
      detail: `当前角色切换为 ${s.ice.role ?? String(roleFlipEv.fields.new_role ?? '-')}`,
      status: 'done',
      atUnixMs: roleFlipEv.timestamp_unix_ms,
      relMs: roleFlipEv.timestamp_unix_ms - t0,
    });
  }
  if (restartEv || (s.ice.restart_count ?? 0) > 0) {
    list.push({
      id: 'ice-restart',
      title: `零中断 ICE Restart 凭据平滑轮换 (×${s.ice.restart_count ?? restartEv?.occurrences ?? 1})`,
      detail: `ICE 凭据已更新`,
      status: 'done',
      atUnixMs: restartEv?.timestamp_unix_ms,
      relMs: restartEv ? restartEv.timestamp_unix_ms - t0 : undefined,
    });
  }
  if (migratedEv) {
    list.push({
      id: 'ice-migrated',
      title: 'ICE 传输路径无缝迁移 (Peer Migration)',
      detail: `当前选定对端 ${s.ice.peer_addr ?? '-'} (${s.ice.selected_pair_types ?? '-'})`,
      status: 'done',
      atUnixMs: migratedEv.timestamp_unix_ms,
      relMs: migratedEv.timestamp_unix_ms - t0,
    });
  }
  if (consentExpEv) {
    list.push({
      id: 'ice-consent-exp',
      title: 'RFC 7675 ICE Consent 保活超时断开',
      detail: '连续 30s 未收到有效 STUN 连通性响应/请求，终止媒体发送',
      status: 'error',
      atUnixMs: consentExpEv.timestamp_unix_ms,
      relMs: consentExpEv.timestamp_unix_ms - t0,
    });
  }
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

export function buildRtmpMilestones(ctx: ProtocolMilestoneContext): MilestoneStep[] {
  const { report, mergedEvents, t0, isClosed, closedAt, streamSnap, subscriberSnap } = ctx;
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
    ? s.mode.mode === 'publish' &&
      (s.mode.video_fps_rx > 0 || (streamSnap?.video_frames_total ?? 0) > 0)
    : isPlay &&
      ((subscriberSnap?.video_frames_sent ?? 0) > 0 ||
        (s.mode.mode === 'play' && s.mode.video_fps_tx > 0));
  const hasA = isPub
    ? s.mode.mode === 'publish' &&
      (s.mode.audio_fps_rx > 0 || (streamSnap?.audio_frames_total ?? 0) > 0)
    : isPlay &&
      ((subscriberSnap?.audio_frames_sent ?? 0) > 0 ||
        (s.mode.mode === 'play' && s.mode.audio_fps_tx > 0));

  const fv = ctx.resolveFirstVideoMs(hasV, isPub);
  const fa = ctx.resolveFirstAudioMs(hasA, isPub);
  const audio = streamSnap?.audio_config;
  const audioCodec = audio?.codec ?? (s.mode.mode === 'idle' ? undefined : s.mode.audio_codec);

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
      title: isPub
        ? 'createStream + publish 推流就绪'
        : isPlay
          ? 'createStream + play 订阅绑定'
          : '等待 publish / play 信令',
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
      title: isPub ? '音频首帧入站' : '音频首帧下发',
      detail: fa.done
        ? `${frameAudioCodec(audioCodec) ?? audioCodec ?? 'FLV Audio Tag'}${audio ? ' · ' + audioFormat(audio) : ''} · 正常流转`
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

export function buildRtspMilestones(ctx: ProtocolMilestoneContext): MilestoneStep[] {
  const { report, mergedEvents, t0, isClosed, closedAt } = ctx;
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

  const vTrack = s.tracks.find((t) => t.media_type.toLowerCase().includes('video'));
  const aTrack = s.tracks.find((t) => t.media_type.toLowerCase().includes('audio'));
  const vPkts =
    vTrack?.media.direction === 'record'
      ? (vTrack.media.rtp?.packets_rx ?? 0)
      : (vTrack?.media.rtp?.packets_tx ?? 0);
  const aPkts =
    aTrack?.media.direction === 'record'
      ? (aTrack.media.rtp?.packets_rx ?? 0)
      : (aTrack?.media.rtp?.packets_tx ?? 0);

  const fv = ctx.resolveFirstVideoMs(vPkts > 0, isPub);
  const fa = ctx.resolveFirstAudioMs(aPkts > 0, isPub);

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
      detail:
        s.methods.options > 0 ? `200 OK (调用 ${s.methods.options} 次)` : '客户端跳过或待发送',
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
      status:
        s.methods.play + s.methods.record > 0
          ? 'done'
          : s.methods.setup > 0
            ? 'active'
            : 'pending',
      atUnixMs: startEv?.timestamp_unix_ms,
      relMs: startEv ? startEv.timestamp_unix_ms - t0 : undefined,
    },
    {
      id: 'first-v',
      title: isPub ? '视频首帧 RTP 入站' : '视频首帧 RTP 下发',
      detail: fv.done
        ? `${vTrack?.codec ?? 'Video'} PT=${vTrack?.payload_type ?? '-'} · 累计 ${vPkts.toLocaleString()} pkts`
        : vTrack ? '等待视频首帧' : '无视频轨',
      status: fv.done
        ? 'done'
        : vTrack && (s.state === 'playing' || s.state === 'recording')
          ? 'active'
          : 'pending',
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

export function buildHttpFlvMilestones(ctx: ProtocolMilestoneContext): MilestoneStep[] {
  const { report, mergedEvents, t0, isClosed, closedAt } = ctx;
  const s = report.snapshot as HttpFlvSessionSnapshot;
  const connEv = findFirstEvent(mergedEvents, (e) => e.kind === 'httpflv.connected');
  const fv = ctx.resolveFirstVideoMs(s.video_tags > 0, false);
  const fa = ctx.resolveFirstAudioMs(s.audio_tags > 0, false);
  const audio = flvAudioHeader(s);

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
      title: `${s.enhanced_flv ? 'Enhanced FLV (ExHeader FourCC)' : 'FLV'} 轨道配置`,
      detail: `${s.has_video ? s.video_sh_sent ? `视频头已发${s.video_codec ? ` (${s.video_codec})` : ''}` : '视频头待发' : '无视频轨'} · ${audio.label} · ScriptTag:${s.script_tags}`,
      status: (s.has_audio || s.has_video) && (!s.has_video || s.video_sh_sent) && audio.ready ? 'done' : 'active',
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

export function buildTransportMilestones(ctx: ProtocolMilestoneContext): MilestoneStep[] {
  const { report, streamSnap, isClosed, closedAt, t0 } = ctx;
  const info = transportSummary(report);
  if (!info) return [];
  const publishing = info.role === 'publish';
  const steps: MilestoneStep[] = [{
    id: 'created', title: info.label + ' 会话创建',
    detail: info.peer + ' · ' + info.detail, status: 'done', atUnixMs: t0, relMs: 0,
  }];
  if (report.meta.kind === 'gb28181_session') {
    const s = report.snapshot as Gb28181SessionSnapshot;
    steps.push({
      id: 'media-negotiation', title: '媒体协商', detail: info.activity + ' · ' + info.quality,
      status: s.established ? 'done' : 'pending',
    });
  }
  // Queue counters include configuration records. Only the first-media
  // event or timestamp proves delivery of an audio/video access unit.
  const video = ctx.resolveFirstVideoMs(publishing && (streamSnap?.video_frames_total ?? 0) > 0, publishing);
  const audio = ctx.resolveFirstAudioMs(publishing && (streamSnap?.audio_frames_total ?? 0) > 0, publishing);
  for (const [id, title, timing] of [['first-video', '视频首帧', video], ['first-audio', '音频首帧', audio]] as const) {
    steps.push({
      id, title, detail: timing.done ? (publishing ? '流中枢已接收' : '流中枢已交付订阅队列') : '尚无首帧记录',
      status: timing.done ? 'done' : 'pending', atUnixMs: timing.atUnixMs, relMs: timing.relMs,
      costLabel: timing.sinceSubscriptionMs === undefined ? undefined : `订阅后 ${timing.sinceSubscriptionMs} ms`,
    });
  }
  if (isClosed) steps.push({
    id: 'closed', title: '会话关闭', status: 'done', atUnixMs: closedAt,
    relMs: closedAt === undefined ? report.uptime_ms : closedAt - t0,
    detail: report.lifecycle.state === 'closed' ? report.lifecycle.reason ?? '已结束' : '已结束',
  });
  return steps;
}
