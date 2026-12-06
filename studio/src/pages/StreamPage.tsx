import { useEffect, useMemo } from 'react';
import { useParams } from 'react-router-dom';
import { Panel, PanelGroup, PanelResizeHandle } from 'react-resizable-panels';
import { StreamLaunchPanel } from '@/components/drawer/StreamDrawer';
import { StreamPlayer } from '@/components/player/StreamPlayer';
import { HealthBar } from '@/components/stream/HealthBar';
import { NodeInspector } from '@/components/stream/NodeInspector';
import { StreamTimeline } from '@/components/stream/StreamTimeline';
import { StreamTopology } from '@/components/stream/StreamTopology';
import { useStudioStore } from '@/core/store';
import type { NodeReport, RtmpSessionSnapshot } from '@/types/observability';

function belongsToStream(node: NodeReport, streamKey: string, linkedIds: Set<string>): boolean {
  if (linkedIds.has(node.meta.key)) return true;
  if (node.meta.labels?.stream === streamKey) return true;
  const snap = node.snapshot as Record<string, unknown> | null;
  if (!snap) return false;
  if (snap.stream_id === streamKey) return true;
  if (node.meta.kind === 'rtmp_session') {
    const m = (node.snapshot as RtmpSessionSnapshot).mode;
    if ((m.mode === 'publish' || m.mode === 'play') && m.stream_id === streamKey) {
      return true;
    }
  }
  return false;
}

export function StreamPage() {
  const params = useParams();
  const app = params.app || 'live';
  const stream = params.stream || 'camera_01';
  const streamKey = `${app}/${stream}`;

  const streams = useStudioStore((s) => s.streams);
  const sessions = useStudioStore((s) => s.sessions);
  const selectedNodeKey = useStudioStore((s) => s.selectedNodeKey);
  const setSelectedNodeKey = useStudioStore((s) => s.setSelectedNodeKey);
  const setFocusedStreamKey = useStudioStore((s) => s.setFocusedStreamKey);

  useEffect(() => {
    setFocusedStreamKey(streamKey);
    return () => setFocusedStreamKey(null);
  }, [setFocusedStreamKey, streamKey]);

  const streamReport = useMemo(
    () =>
      streams.find((s) => s.meta.key === streamKey && s.lifecycle.state === 'active') ??
      streams.find((s) => s.meta.key === streamKey) ??
      null,
    [streamKey, streams],
  );

  const streamSessions = useMemo(() => {
    const linkedIds = new Set<string>();
    if (streamReport) {
      if (streamReport.snapshot.topology.publisher.session_id) {
        linkedIds.add(streamReport.snapshot.topology.publisher.session_id);
      }
      for (const sub of streamReport.snapshot.topology.subscribers) {
        if (sub.session_id) linkedIds.add(sub.session_id);
      }
    }
    return sessions.filter((n) => belongsToStream(n, streamKey, linkedIds));
  }, [sessions, streamKey, streamReport]);

  // Keep selectedNodeKey valid when switching streams
  useEffect(() => {
    const hubKey = `stream:${streamKey}`;
    if (!selectedNodeKey) {
      setSelectedNodeKey(hubKey);
      return;
    }
    if (selectedNodeKey === hubKey) return;
    const [, keyPart] = selectedNodeKey.split(':');
    const inCurrentStream = streamSessions.some((n) => n.meta.key === keyPart);
    if (!inCurrentStream) {
      setSelectedNodeKey(hubKey);
    }
  }, [selectedNodeKey, setSelectedNodeKey, streamKey, streamSessions]);

  const inspectedReport: NodeReport | null = useMemo(() => {
    if (!selectedNodeKey || selectedNodeKey === `stream:${streamKey}`) {
      return streamReport;
    }
    const [kind, key] = selectedNodeKey.split(':');
    return (
      streamSessions.find((n) => n.meta.kind === kind && n.meta.key === key) ??
      sessions.find((n) => n.meta.kind === kind && n.meta.key === key) ??
      streamReport
    );
  }, [selectedNodeKey, sessions, streamKey, streamReport, streamSessions]);

  const isLive = streamReport?.lifecycle.state === 'active';

  return (
    <div className="h-full flex flex-col p-3 gap-2.5 overflow-hidden">
      <HealthBar
        app={app}
        stream={stream}
        streamReport={streamReport}
        streamSessions={streamSessions}
      />

      <div className="flex-1 min-h-0">
        <PanelGroup direction="vertical" className="h-full">
          {/* Upper Workspace: Left (Player + Topology) | Right (NodeInspector or Inline Launchpad) */}
          <Panel defaultSize={64} minSize={38}>
            <PanelGroup direction="horizontal" className="h-full">
              <Panel defaultSize={54} minSize={32}>
                <div className="h-full flex flex-col gap-2 pr-1.5 overflow-hidden">
                  <StreamPlayer app={app} stream={stream} streamActive={Boolean(isLive)} />
                  <StreamTopology
                    app={app}
                    stream={stream}
                    streamReport={streamReport}
                    streamSessions={streamSessions}
                  />
                </div>
              </Panel>

              <PanelResizeHandle className="w-1.5 rounded bg-transparent hover:bg-sky-500/40 transition cursor-col-resize" />

              <Panel defaultSize={46} minSize={28}>
                <div className="h-full pl-1.5 overflow-hidden">
                  {streamReport ? (
                    <NodeInspector report={inspectedReport} />
                  ) : (
                    <div className="h-full rounded-xl bg-[#111114] border border-zinc-800/90 overflow-y-auto">
                      <div className="px-4 py-2.5 border-b border-zinc-800 bg-zinc-950/70 text-xs font-semibold text-zinc-200">
                        快速推流接入 ({streamKey})
                      </div>
                      <StreamLaunchPanel initialApp={app} initialStream={stream} initialMode="whip" />
                    </div>
                  )}
                </div>
              </Panel>
            </PanelGroup>
          </Panel>

          <PanelResizeHandle className="h-1.5 my-1 rounded bg-transparent hover:bg-sky-500/40 transition cursor-row-resize" />

          {/* Lower Workspace: Synchronized Multi-Track Timeline */}
          <Panel defaultSize={36} minSize={20}>
            <StreamTimeline
              streamKey={streamKey}
              selectedNodeKey={selectedNodeKey}
              streamSessions={streamSessions}
            />
          </Panel>
        </PanelGroup>
      </div>
    </div>
  );
}
