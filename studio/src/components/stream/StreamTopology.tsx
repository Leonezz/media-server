import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Background,
  ReactFlow,
  type Dimensions,
  type Edge,
  type Node,
  type NodeChange,
  type ReactFlowInstance,
} from '@xyflow/react';
import { useStudioStore } from '@/core/store';
import { downstreamNodes, nodeKey, subscriptionCounts } from '@/domains/association';
import { domainFor, projectNode } from '@/domains/telemetry';
import { formatKbps, shortId } from '@/lib/utils';
import type {
  NodeReport,
  StreamSnapshot,
  TurnAllocationSnapshot,
} from '@/types/observability';
import {
  formatStallShort,
  summarizePlaySession,
  summarizePublisher,
  summarizeWindow,
} from './topology/summarizers';
import { topologyNodeTypes } from './topology/TopologyCards';
import {
  getRatchetDims,
  streamRatchetStore,
  type CardNodeData,
  type MetricCell,
  type TopologyLayout,
  updateTopologyLayout,
} from './topology/types';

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
  const [pliFlash, setPliFlash] = useState<{ throttled: boolean } | null>(null);
  const [rfInstance, setRfInstance] = useState<ReactFlowInstance<Node<CardNodeData>, Edge> | null>(
    null,
  );
  const flowHostRef = useRef<HTMLDivElement | null>(null);

  const streamKey = `${app}/${stream}`;
  const [{ dims, measured }, setLayout] = useState<TopologyLayout>(() => ({
    dims: getRatchetDims(streamKey),
    measured: new Map(),
  }));
  useEffect(() => {
    streamRatchetStore.set(streamKey, dims);
  }, [streamKey, dims]);

  const latestPli = events.find((event) =>
    event.kind === 'stream.keyframe_requested' && event.instance_id &&
    event.instance_id === streamReport?.meta.instance_id);
  useEffect(() => {
    if (!latestPli || Date.now() - latestPli.last_seen_unix_ms >= 2500) {
      setPliFlash(null);
      return;
    }
    setPliFlash({ throttled: Boolean(latestPli.fields.throttled) });
    const timer = window.setTimeout(() => setPliFlash(null), 1200);
    return () => window.clearTimeout(timer);
  }, [latestPli]);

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
    const { linked, detachedWindows, archived } = downstreamNodes(streamReport, streamSessions);
    const { players, windows } = subscriptionCounts(subs);
    const closedSubs = showClosed
      ? archived.filter((node) => projectNode(node).role !== 'publish').slice(0, 4)
      : [];
    const rows = subs.map((sub) => {
      const node = linked.get(sub.subscribe_id);
      return {
        id: sub.subscribe_id,
        title: shortId(sub.session_id ?? sub.subscribe_id),
        node,
        summary: summarizePlaySession(sub, node, sub.protocol),
      };
    });
    for (const node of detachedWindows) {
      rows.push({
        id: node.meta.instance_id, title: shortId(node.meta.key), node, summary: summarizeWindow(node),
      });
    }

    const colGapX = 112;
    const rowGapY = 26;
    const topY = 24;
    const pubX = 24;
    const hubX = pubX + dims.pubW + colGapX;
    const subX = hubX + dims.hubW + colGapX;
    const rowSpacing = dims.subH + rowGapY;

    const totalRightCount = Math.max(1, rows.length + closedSubs.length);
    const rightTotalHeight =
      totalRightCount * dims.subH + Math.max(0, totalRightCount - 1) * rowGapY;
    const midY = topY + rightTotalHeight / 2;
    const pubY = Math.max(topY, Math.round(midY - dims.pubH / 2));
    const hubY = Math.max(topY, Math.round(midY - dims.hubH / 2));
    const streamClosed = streamReport.lifecycle.state === 'closed';

    const pubSum = summarizePublisher(s, pubSess, streamClosed);
    const inFreeze = (s.ingest_stall?.current_freeze_ms ?? 0) > 0;
    ns.push({
      id: 'pub-node',
      type: 'endpointCard',
      position: { x: pubX, y: pubY },
      data: {
        nodeKey: pubNodeKey,
        columnRole: 'pub',
        minWidthPx: dims.pubW,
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
      : '等待视频编码配置帧';

    ns.push({
      id: 'hub-node',
      type: 'hubCard',
      position: { x: hubX, y: hubY },
      data: {
        nodeKey: hubKey,
        columnRole: 'hub',
        minWidthPx: dims.hubW,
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
        footerRight: `拉流 ${players} · CMAF 窗口 ${windows + detachedWindows.length}`,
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

    rows.forEach(({ id, title, node, summary: sum }, idx) => {
      const nKey = node ? nodeKey(node) : hubKey;
      const y = topY + idx * rowSpacing;
      const nodeId = `sub-${id}`;

      ns.push({
        id: nodeId,
        type: 'endpointCard',
        position: { x: subX, y },
        data: {
          nodeKey: nKey,
          columnRole: 'sub',
          minWidthPx: dims.subW,
          selected: selectedNodeKey === nKey && nKey !== hubKey,
          badge: sum.badge,
          title: `#${title}`,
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
          stroke: sum.status === 'closed' ? '#71717a' : sum.freeze ? '#f43f5e'
            : pliFlash || sum.status === 'warn' ? '#fbbf24' : '#10b981',
          strokeWidth: 2.2,
        },
      });
    });

    closedSubs.forEach((cNode, cIdx) => {
      const idx = rows.length + cIdx;
      const y = topY + idx * rowSpacing;
      const nKey = `${cNode.meta.kind}:${cNode.meta.key}`;
      const nodeId = `closed-${cNode.meta.instance_id}`;
      const reason = cNode.lifecycle.state === 'closed' ? cNode.lifecycle.reason : 'closed';

      ns.push({
        id: nodeId,
        type: 'endpointCard',
        position: { x: subX, y },
        data: {
          nodeKey: nKey,
          columnRole: 'sub',
          minWidthPx: dims.subW,
          selected: selectedNodeKey === nKey,
          badge: domainFor(cNode.meta.kind)?.label ?? cNode.meta.kind,
          title: `#${shortId(cNode.meta.key)}`,
          subtitle: `已关闭 · ${reason}`,
          cells: [
            { label: '状态', value: '节点已归档', tone: 'warn' },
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

    for (const node of ns) node.measured = measured.get(node.id);
    return { nodes: ns, edges: es };
  }, [
    dims,
    measured,
    pliFlash,
    selectedNodeKey,
    showClosed,
    streamKey,
    streamReport,
    streamSessions,
    turnRelayAddrs,
  ]);

  // A dimension event comes from React Flow's ResizeObserver. Do not
  // resize cards or their siblings inside the same observer delivery.
  const pending = useRef(new Map<string, Dimensions>());
  const frame = useRef<number | null>(null);
  const onNodesChange = useCallback((changes: NodeChange[]) => {
    for (const change of changes) {
      if (change.type === 'dimensions' && change.dimensions) {
        pending.current.set(change.id, change.dimensions);
      }
    }
    if (!pending.current.size) return;
    if (frame.current !== null) window.cancelAnimationFrame(frame.current);
    frame.current = window.requestAnimationFrame(() => {
      frame.current = null;
      const batch = pending.current;
      pending.current = new Map();
      setLayout(previous => updateTopologyLayout(previous, nodes, batch));
    });
  }, [nodes]);

  useEffect(() => () => {
    if (frame.current !== null) window.cancelAnimationFrame(frame.current);
    frame.current = null;
    pending.current.clear();
  }, []);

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
    <div className="flex-1 min-h-[250px] rounded-lg bg-[#0d0d11] border border-zinc-800/90 flex flex-col overflow-hidden">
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
              nodeTypes={topologyNodeTypes}
              onNodesChange={onNodesChange}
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
