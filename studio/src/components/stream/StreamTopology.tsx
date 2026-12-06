import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  Background,
  Handle,
  Position,
  ReactFlow,
  type Edge,
  type Node,
  type NodeProps,
  type ReactFlowInstance,
} from '@xyflow/react';
import { useStudioStore } from '@/core/store';
import { cn, formatKbps, protocolBadgeStyle, shortId } from '@/lib/utils';
import type {
  HttpFlvSessionSnapshot,
  NodeReport,
  RtmpSessionSnapshot,
  RtspSessionSnapshot,
  StreamSnapshot,
  SubscriberEndpointSnapshot,
  TurnAllocationSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';

interface MetricCell {
  label: string;
  value: string;
  tone?: 'default' | 'ok' | 'warn' | 'err' | 'accent';
}

type ColumnRole = 'pub' | 'hub' | 'sub';

interface TopologyRatchetDims {
  pubW: number;
  pubH: number;
  hubW: number;
  hubH: number;
  subW: number;
  subH: number;
}

const DEFAULT_RATCHET_DIMS: TopologyRatchetDims = {
  pubW: 296,
  pubH: 168,
  hubW: 388,
  hubH: 180,
  subW: 340,
  subH: 168,
};

// Persist grow-only card dimensions per stream so switching routes/tabs never causes re-shrink/jitter
const streamRatchetStore = new Map<string, TopologyRatchetDims>();

function getRatchetDims(streamKey: string): TopologyRatchetDims {
  const existing = streamRatchetStore.get(streamKey);
  if (existing) return existing;
  const init = { ...DEFAULT_RATCHET_DIMS };
  streamRatchetStore.set(streamKey, init);
  return init;
}

interface CardNodeData extends Record<string, unknown> {
  nodeKey: string;
  columnRole: ColumnRole;
  minWidthPx: number;
  onMeasure?: (role: ColumnRole, widthPx: number, heightPx: number) => void;
  selected: boolean;
  badge: string;
  title: string;
  subtitle: string;
  cells: MetricCell[];
  footerLeft?: string;
  footerRight?: string;
  status: 'ok' | 'warn' | 'err' | 'closed';
  turnRelayed?: boolean;
  pliThrottleFlash?: boolean;
}

function useCardSizeObserver(
  ref: React.RefObject<HTMLDivElement | null>,
  role: ColumnRole,
  onMeasure?: (role: ColumnRole, widthPx: number, heightPx: number) => void,
) {
  const cbRef = useRef(onMeasure);
  cbRef.current = onMeasure;

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const report = () => {
      // Use unscaled offsetWidth/offsetHeight so ReactFlow zoom never distorts world-space coordinates
      const w = Math.ceil(el.offsetWidth);
      const h = Math.ceil(el.offsetHeight);
      if (w > 0 && h > 0) {
        cbRef.current?.(role, w, h);
      }
    };
    report();
    const ro = new ResizeObserver(report);
    ro.observe(el);
    return () => ro.disconnect();
  }, [ref, role]);
}

function cellToneClass(tone: MetricCell['tone']): string {
  switch (tone) {
    case 'ok':
      return 'text-emerald-400';
    case 'warn':
      return 'text-amber-300 font-semibold';
    case 'err':
      return 'text-rose-400 font-semibold';
    case 'accent':
      return 'text-sky-300';
    default:
      return 'text-zinc-100';
  }
}

function EndpointNodeCard({ data }: NodeProps<Node<CardNodeData>>) {
  const cardRef = useRef<HTMLDivElement | null>(null);
  useCardSizeObserver(cardRef, data.columnRole, data.onMeasure);

  const borderCol =
    data.status === 'err'
      ? 'border-rose-500'
      : data.status === 'closed'
        ? 'border-amber-500/60 border-dashed opacity-75'
        : data.selected
          ? 'border-sky-400 ring-2 ring-sky-500/30'
          : 'border-zinc-700/90 hover:border-zinc-500';

  return (
    <div
      ref={cardRef}
      style={{ minWidth: data.minWidthPx }}
      className={cn(
        'w-max rounded-lg bg-[#141418] border p-2.5 text-xs mono-num shadow-md relative',
        borderCol,
      )}
    >
      <Handle type="target" position={Position.Left} className="!bg-zinc-500 !w-2 !h-2" />
      <Handle type="source" position={Position.Right} className="!bg-zinc-500 !w-2 !h-2" />

      <div className="flex items-center justify-between gap-3 whitespace-nowrap">
        <span
          className={cn(
            'px-1.5 py-0.5 rounded border text-[10px] font-semibold uppercase',
            protocolBadgeStyle(data.badge),
          )}
        >
          {data.badge}
        </span>
        <div className="flex items-center gap-1.5">
          {data.turnRelayed && (
            <span className="px-1 py-0.5 rounded bg-fuchsia-500/20 text-fuchsia-300 text-[9px]">
              TURN
            </span>
          )}
          <span className="text-[11px] text-zinc-400">{data.title}</span>
          <span
            className={cn(
              'w-2 h-2 rounded-full shrink-0',
              data.status === 'err'
                ? 'bg-rose-500'
                : data.status === 'warn' || data.status === 'closed'
                  ? 'bg-amber-400'
                  : 'bg-emerald-400',
            )}
          />
        </div>
      </div>

      <div className="text-[11px] text-zinc-400 whitespace-nowrap mt-1">{data.subtitle}</div>

      <div className="grid grid-cols-2 gap-1.5 mt-2">
        {data.cells.map((cell) => (
          <div
            key={cell.label}
            className="px-2 py-1 rounded bg-zinc-900/90 border border-zinc-800/90 whitespace-nowrap"
          >
            <div className="text-[9px] text-zinc-500 leading-tight">{cell.label}</div>
            <div className={cn('text-[11px] leading-snug mt-0.5', cellToneClass(cell.tone))}>
              {cell.value}
            </div>
          </div>
        ))}
      </div>

      {(data.footerLeft || data.footerRight) && (
        <div className="flex items-center justify-between gap-3 text-[10px] text-zinc-400 whitespace-nowrap mt-1.5 pt-1 border-t border-zinc-800/70">
          <span>{data.footerLeft}</span>
          <span className="text-zinc-500">{data.footerRight}</span>
        </div>
      )}
    </div>
  );
}

function HubNodeCard({ data }: NodeProps<Node<CardNodeData>>) {
  const cardRef = useRef<HTMLDivElement | null>(null);
  useCardSizeObserver(cardRef, data.columnRole, data.onMeasure);

  return (
    <div
      ref={cardRef}
      style={{ minWidth: data.minWidthPx }}
      className={cn(
        'w-max rounded-xl bg-[#16161d] border-2 p-3 text-xs mono-num shadow-lg relative',
        data.pliThrottleFlash
          ? 'border-amber-400 ring-4 ring-amber-400/25'
          : data.selected
            ? 'border-sky-400 ring-2 ring-sky-500/30'
            : 'border-sky-500/50 hover:border-sky-400',
      )}
    >
      <Handle type="target" position={Position.Left} className="!bg-sky-400 !w-2.5 !h-2.5" />
      <Handle type="source" position={Position.Right} className="!bg-sky-400 !w-2.5 !h-2.5" />

      <div className="flex items-center justify-between gap-3 whitespace-nowrap">
        <span className="text-[11px] font-bold text-sky-400">StreamCenter 中枢</span>
        <span className="text-[11px] text-zinc-200 font-semibold">{data.title}</span>
      </div>

      <div className="text-[11px] text-zinc-300 whitespace-nowrap mt-1">{data.subtitle}</div>

      <div className="grid grid-cols-2 gap-1.5 mt-2">
        {data.cells.map((cell) => (
          <div
            key={cell.label}
            className="px-2 py-1 rounded bg-zinc-950 border border-zinc-800 whitespace-nowrap"
          >
            <div className="text-[9px] text-zinc-500 leading-tight">{cell.label}</div>
            <div className={cn('text-[11px] leading-snug mt-0.5', cellToneClass(cell.tone))}>
              {cell.value}
            </div>
          </div>
        ))}
      </div>

      {(data.footerLeft || data.footerRight) && (
        <div className="flex items-center justify-between gap-3 text-[10px] whitespace-nowrap mt-2 pt-1.5 border-t border-zinc-800/80">
          <span className="text-zinc-300">{data.footerLeft}</span>
          <span className="text-sky-300">{data.footerRight}</span>
        </div>
      )}
    </div>
  );
}

const nodeTypes = {
  endpointCard: EndpointNodeCard,
  hubCard: HubNodeCard,
};

function formatStallShort(stall: {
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

function summarizePublisher(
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
    subtitle = `${w.ice.peer_addr ?? 'ICE'} · ${w.signaling.transport_cc ? 'TWCC' : 'REMB'}`;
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
    footerLeft: firstParts.length > 0 ? firstParts.join(' · ') : `累计 V:${streamSnap.video_frames_total}`,
    footerRight: pubSess?.meta.kind === 'webrtc_session' ? `入站队列 ${qLen}/${qCap}` : undefined,
    status: (streamClosed
      ? 'closed'
      : streamSnap.ingest_stall.current_freeze_ms > 0
        ? 'err'
        : 'ok') as 'ok' | 'warn' | 'err' | 'closed',
  };
}

function summarizePlaySession(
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
      const rtt = playMedia ? playMedia.tracks[0]?.rtt_ms : undefined;
      const avgLat = playMedia ? playMedia.pipeline_latency.avg_ms : 0;
      const p95Lat = playMedia ? playMedia.pipeline_latency.p95_ms : 0;

      return {
        badge: 'WHEP 拉流',
        subtitle: `${w.ice.peer_addr ?? 'ICE 协商中'}${rtt !== undefined ? ` · RTT ${rtt.toFixed(1)}ms` : ''}`,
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

export function StreamTopology({
  app,
  stream,
  streamReport,
  streamSessions,
}: {
  app: string;
  stream: string;
  streamReport: NodeReport<StreamSnapshot> | null;
  streamSessions: NodeReport[];
}) {
  const selectedNodeKey = useStudioStore((s) => s.selectedNodeKey);
  const setSelectedNodeKey = useStudioStore((s) => s.setSelectedNodeKey);
  const sessions = useStudioStore((s) => s.sessions);
  const events = useStudioStore((s) => s.events);

  const [showClosed, setShowClosed] = useState(false);
  const [pliFlash, setPliFlash] = useState<{ throttled: boolean; seq: number } | null>(null);
  const [rfInstance, setRfInstance] = useState<ReactFlowInstance<Node<CardNodeData>, Edge> | null>(
    null,
  );
  const flowHostRef = useRef<HTMLDivElement | null>(null);

  const streamKey = `${app}/${stream}`;
  const [dims, setDims] = useState<TopologyRatchetDims>(() => getRatchetDims(streamKey));

  useEffect(() => {
    setDims(getRatchetDims(streamKey));
  }, [streamKey]);

  // Grow-only ratchet: once a column's card expands for longer metric strings, keep its minWidth/spacing
  // locked so cards never shrink back & jitter, and downstream column X/Y offsets never overlap!
  const handleCardMeasure = useCallback(
    (role: ColumnRole, widthPx: number, heightPx: number) => {
      setDims((prev) => {
        const wKey = role === 'pub' ? 'pubW' : role === 'hub' ? 'hubW' : 'subW';
        const hKey = role === 'pub' ? 'pubH' : role === 'hub' ? 'hubH' : 'subH';
        const nextW = Math.max(prev[wKey], widthPx);
        const nextH = Math.max(prev[hKey], heightPx);
        if (nextW <= prev[wKey] + 1 && nextH <= prev[hKey] + 1) {
          return prev;
        }
        const updated: TopologyRatchetDims = {
          ...prev,
          [wKey]: nextW,
          [hKey]: nextH,
        };
        streamRatchetStore.set(streamKey, updated);
        return updated;
      });
    },
    [streamKey],
  );

  // Detect fresh `stream.keyframe_requested` events for reverse PLI animation
  useEffect(() => {
    const latestPli = events.find(
      (e) =>
        e.stream === streamKey &&
        e.kind === 'stream.keyframe_requested' &&
        Date.now() - e.last_seen_unix_ms < 2500,
    );
    if (latestPli && latestPli.seq !== pliFlash?.seq) {
      setPliFlash({ throttled: Boolean(latestPli.fields.throttled), seq: latestPli.seq });
      const timer = window.setTimeout(() => setPliFlash(null), 1200);
      return () => window.clearTimeout(timer);
    }
  }, [events, pliFlash?.seq, streamKey]);

  const turnRelayAddrs = useMemo(() => {
    const set = new Set<string>();
    for (const s of sessions) {
      if (s.meta.kind === 'turn_allocation' && s.lifecycle.state === 'active') {
        set.add((s.snapshot as TurnAllocationSnapshot).relayed_addr);
      }
    }
    return set;
  }, [sessions]);

  const { nodes, edges } = useMemo(() => {
    const ns: Node<CardNodeData>[] = [];
    const es: Edge[] = [];

    if (!streamReport) {
      return { nodes: ns, edges: es };
    }

    const s = streamReport.snapshot;
    const gs = s.gop_and_sync;
    const hubKey = `stream:${streamKey}`;
    const pubInfo = s.topology.publisher;
    const pubSess = pubInfo.session_id
      ? streamSessions.find((n) => n.meta.key === pubInfo.session_id)
      : undefined;
    const pubNodeKey = pubSess ? `${pubSess.meta.kind}:${pubSess.meta.key}` : hubKey;

    const subs = s.topology.subscribers;
    const closedSubs = showClosed
      ? streamSessions.filter(
          (n) => n.lifecycle.state === 'closed' && n.meta.key !== pubInfo.session_id,
        )
      : [];

    const colGapX = 112;
    const rowGapY = 26;
    const topY = 24;
    const pubX = 24;
    const hubX = pubX + dims.pubW + colGapX;
    const subX = hubX + dims.hubW + colGapX;
    const rowSpacing = dims.subH + rowGapY;

    const totalRightCount = Math.max(1, subs.length + closedSubs.length);
    const rightTotalHeight =
      totalRightCount * dims.subH + Math.max(0, totalRightCount - 1) * rowGapY;
    const midY = topY + rightTotalHeight / 2;
    const pubY = Math.max(topY, Math.round(midY - dims.pubH / 2));
    const hubY = Math.max(topY, Math.round(midY - dims.hubH / 2));
    const streamClosed = streamReport.lifecycle.state === 'closed';

    // 1. Publisher Node
    const pubSum = summarizePublisher(s, pubSess, streamClosed);
    const inFreeze = s.ingest_stall.current_freeze_ms > 0;
    ns.push({
      id: 'pub-node',
      type: 'endpointCard',
      position: { x: pubX, y: pubY },
      data: {
        nodeKey: pubNodeKey,
        columnRole: 'pub',
        minWidthPx: dims.pubW,
        onMeasure: handleCardMeasure,
        selected: selectedNodeKey === pubNodeKey && pubNodeKey !== hubKey,
        badge: `${pubInfo.protocol.toUpperCase()} 推流`,
        title: `#${shortId(pubInfo.session_id)}`,
        subtitle: pubSum.subtitle,
        cells: pubSum.cells,
        footerLeft: pubSum.footerLeft,
        footerRight: pubSum.footerRight,
        status: pubSum.status,
        turnRelayed: pubInfo.peer_addr ? turnRelayAddrs.has(pubInfo.peer_addr) : false,
      },
    });

    // 2. StreamCenter Hub Node
    const vc = s.video_config;
    const ac = s.audio_config;
    const skew = gs.av_skew_ms;
    const skewTone: MetricCell['tone'] =
      skew === undefined
        ? 'default'
        : Math.abs(skew) >= 80
          ? 'err'
          : Math.abs(skew) >= 40
            ? 'warn'
            : 'ok';
    const ingestStall = formatStallShort(s.ingest_stall);
    const inQ = gs.ingest_queue_len ?? 0;
    const mixQ = gs.mix_queue_len ?? 0;
    const subMaxQ = gs.subscriber_queue_max_backlog ?? 0;
    const qWarn = inQ >= 16 || mixQ >= 24 || subMaxQ >= 16;

    const codecLine = vc
      ? `${vc.codec} ${vc.profile_name} ${vc.width}×${vc.height}${
          ac ? ` · ${ac.codec} ${ac.sample_rate / 1000}kHz ${ac.channels}ch` : ' · 单视频轨'
        }`
      : '等待编码配置帧 (SPS/PPS)';

    ns.push({
      id: 'hub-node',
      type: 'hubCard',
      position: { x: hubX, y: hubY },
      data: {
        nodeKey: hubKey,
        columnRole: 'hub',
        minWidthPx: dims.hubW,
        onMeasure: handleCardMeasure,
        selected: !selectedNodeKey || selectedNodeKey === hubKey,
        badge: 'StreamCenter',
        title: streamKey,
        subtitle: codecLine,
        cells: [
          {
            label: '帧率 / 中枢码率',
            value: `${s.video_fps.toFixed(1)} fps · ${formatKbps(s.video_bitrate_kbps + s.audio_bitrate_kbps)}`,
            tone: 'ok',
          },
          {
            label: 'AV Sync 音画同步',
            value:
              skew !== undefined
                ? `${skew >= 0 ? '+' : ''}${skew.toFixed(1)} ms (修 ${gs.av_sync_adjustments_video + gs.av_sync_adjustments_audio})`
                : '单轨免同步',
            tone: skewTone,
          },
          {
            label: '入站卡顿 · GOP 缓存',
            value: `${ingestStall.text} · GOP ${gs.cached_gops} (${Math.round(gs.current_gop_duration_ms)}ms)`,
            tone: ingestStall.tone,
          },
          {
            label: '队列堆积 (入站/混排/下游)',
            value: `入${inQ} · 混${mixQ} · 下游峰${subMaxQ}`,
            tone: qWarn ? 'warn' : 'ok',
          },
        ],
        footerLeft: `PLI 转发/限流: ${gs.keyframe_requests_forwarded}/${gs.keyframe_requests_throttled}`,
        footerRight: `1 推流 ──▶ ${subs.length} 拉流`,
        status: streamClosed ? 'closed' : 'ok',
        pliThrottleFlash: Boolean(pliFlash?.throttled),
      },
    });

    es.push({
      id: 'e-pub-hub',
      source: 'pub-node',
      target: 'hub-node',
      className: inFreeze || streamClosed ? 'yams-edge-frozen' : 'yams-edge-flowing',
      style: {
        stroke: inFreeze ? '#f43f5e' : pliFlash && !pliFlash.throttled ? '#38bdf8' : '#10b981',
        strokeWidth: pliFlash && !pliFlash.throttled ? 3.5 : 2.5,
      },
    });

    // 3. Active Subscriber Nodes
    subs.forEach((sub, idx) => {
      const sessNode = sub.session_id
        ? streamSessions.find((n) => n.meta.key === sub.session_id)
        : undefined;
      const nKey = sessNode ? `${sessNode.meta.kind}:${sessNode.meta.key}` : hubKey;
      const sum = summarizePlaySession(sub, sessNode, sub.protocol, s.video_fps);
      const y = topY + idx * rowSpacing;
      const nodeId = `sub-${sub.subscribe_id}`;

      ns.push({
        id: nodeId,
        type: 'endpointCard',
        position: { x: subX, y },
        data: {
          nodeKey: nKey,
          columnRole: 'sub',
          minWidthPx: dims.subW,
          onMeasure: handleCardMeasure,
          selected: selectedNodeKey === nKey && nKey !== hubKey,
          badge: sum.badge,
          title: `#${shortId(sub.session_id ?? sub.subscribe_id)}`,
          subtitle: sum.subtitle,
          cells: sum.cells,
          footerLeft: sum.footerLeft,
          footerRight: sum.footerRight,
          status: sum.status,
          turnRelayed: sum.peerAddr ? turnRelayAddrs.has(sum.peerAddr) : false,
        },
      });

      es.push({
        id: `e-hub-${nodeId}`,
        source: 'hub-node',
        target: nodeId,
        className: sum.freeze ? 'yams-edge-frozen' : 'yams-edge-flowing',
        style: {
          stroke: sum.freeze ? '#f43f5e' : pliFlash ? '#fbbf24' : '#10b981',
          strokeWidth: 2.2,
        },
      });
    });

    // 4. Optional Closed Session Nodes
    closedSubs.slice(0, 4).forEach((cNode, cIdx) => {
      const idx = subs.length + cIdx;
      const y = topY + idx * rowSpacing;
      const nKey = `${cNode.meta.kind}:${cNode.meta.key}`;
      const nodeId = `closed-${cNode.meta.id}`;
      const reason = cNode.lifecycle.state === 'closed' ? cNode.lifecycle.reason : 'closed';

      ns.push({
        id: nodeId,
        type: 'endpointCard',
        position: { x: subX, y },
        data: {
          nodeKey: nKey,
          columnRole: 'sub',
          minWidthPx: dims.subW,
          onMeasure: handleCardMeasure,
          selected: selectedNodeKey === nKey,
          badge: cNode.meta.kind.replace('_session', ''),
          title: `#${shortId(cNode.meta.key)}`,
          subtitle: `已关闭 · ${reason}`,
          cells: [
            { label: '状态', value: '连接已归档', tone: 'warn' },
            { label: '复盘', value: '点击查看快照', tone: 'accent' },
          ],
          status: 'closed',
        },
      });

      es.push({
        id: `e-hub-${nodeId}`,
        source: 'hub-node',
        target: nodeId,
        className: 'yams-edge-frozen',
        style: { stroke: '#71717a', strokeWidth: 1.4 },
      });
    });

    return { nodes: ns, edges: es };
  }, [
    dims,
    handleCardMeasure,
    pliFlash,
    selectedNodeKey,
    showClosed,
    streamKey,
    streamReport,
    streamSessions,
    turnRelayAddrs,
  ]);

  // Fit topology cleanly after auto-sized DOM cards measure or ratchet up their dimensions
  useEffect(() => {
    if (!rfInstance || nodes.length === 0) return;
    const t1 = window.setTimeout(() => {
      void rfInstance.fitView({ padding: 0.11, duration: 150 });
    }, 50);
    return () => window.clearTimeout(t1);
  }, [rfInstance, nodes.length, dims]);

  useEffect(() => {
    const host = flowHostRef.current;
    if (!host || !rfInstance) return;
    const ro = new ResizeObserver(() => {
      if (nodes.length > 0 && host.clientHeight > 40) {
        window.requestAnimationFrame(() => {
          void rfInstance.fitView({ padding: 0.12 });
        });
      }
    });
    ro.observe(host);
    return () => ro.disconnect();
  }, [rfInstance, nodes.length]);

  return (
    <div className="flex-1 min-h-[170px] rounded-lg bg-[#0d0d11] border border-zinc-800/90 flex flex-col overflow-hidden">
      <div className="px-3 py-1.5 border-b border-zinc-800/80 bg-zinc-950/70 flex items-center justify-between gap-2 text-xs shrink-0">
        <div className="flex items-center gap-2">
          <span className="font-semibold text-zinc-200">流拓扑</span>
          <span className="text-[11px] text-zinc-500 hidden sm:inline">
            滚轮缩放 / 拖拽平移 / 点击节点检视详情
          </span>
          {pliFlash && (
            <span className="px-2 py-0.5 rounded bg-amber-500/20 border border-amber-500/40 text-amber-300 text-[11px] mono-num">
              {pliFlash.throttled ? 'PLI 请求被中枢冷却限流' : 'PLI 请求已转发至推流端'}
            </span>
          )}
        </div>

        <div className="flex items-center gap-2.5">
          {rfInstance && nodes.length > 0 && (
            <button
              onClick={() => void rfInstance.fitView({ padding: 0.12, duration: 160 })}
              className="text-[11px] text-zinc-400 hover:text-sky-300 cursor-pointer"
            >
              居中适配
            </button>
          )}
          <label className="flex items-center gap-1.5 text-zinc-400 hover:text-zinc-200 cursor-pointer">
            <input
              type="checkbox"
              checked={showClosed}
              onChange={(e) => setShowClosed(e.target.checked)}
            />
            <span>显示已关闭</span>
          </label>
        </div>
      </div>

      <div ref={flowHostRef} className="flex-1 min-h-0 relative">
        {!streamReport ? (
          <div className="absolute inset-0 flex items-center justify-center text-xs text-zinc-500">
            推流上线后将在此自动绘制实时拓扑路由图
          </div>
        ) : (
          <div className="absolute inset-0">
            <ReactFlow
              nodes={nodes}
              edges={edges}
              nodeTypes={nodeTypes}
              onInit={setRfInstance}
              fitView
              fitViewOptions={{ padding: 0.12 }}
              minZoom={0.25}
              maxZoom={1.6}
              nodesDraggable={false}
              nodesConnectable={false}
              proOptions={{ hideAttribution: true }}
              onNodeClick={(_, node) => {
                if (node.data?.nodeKey) {
                  setSelectedNodeKey(String(node.data.nodeKey));
                }
              }}
            >
              <Background color="#27272a" gap={20} size={1} />
            </ReactFlow>
          </div>
        )}
      </div>
    </div>
  );
}
