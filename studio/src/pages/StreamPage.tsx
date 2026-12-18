import { useEffect, useMemo, useState } from 'react';
import { useLocation } from 'react-router-dom';
import { currentStreamRoute } from '@/core/media/media-request';
import { Panel, PanelGroup, PanelResizeHandle } from 'react-resizable-panels';
import { StreamLaunchPanel } from '@/components/drawer/StreamDrawer';
import { StreamPlayer } from '@/components/player/StreamPlayer';
import { HealthBar } from '@/components/stream/HealthBar';
import { NodeInspector } from '@/components/stream/NodeInspector';
import { StreamTimeline } from '@/components/stream/StreamTimeline';
import { StreamTopology } from '@/components/stream/StreamTopology';
import { useStudioStore } from '@/core/store';
import {
  belongsToPublication,
  currentStream,
  nodeKey,
  sessionStreamKey,
} from '@/domains/association';

export function StreamPage() {
  const route = currentStreamRoute(useLocation().pathname);
  if (!route) return <p className="p-4 text-amber-300">应用名或流名无效</p>;
  return <StreamWorkspace {...route} key={route.app + '/' + route.stream} />;
}

function StreamWorkspace({ app, stream }: { app: string; stream: string }) {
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

  const streamReport = useMemo(() => currentStream(streams, streamKey), [streamKey, streams]);
  const streamSessions = useMemo(() => {
    if (streamReport) return sessions.filter((n) => belongsToPublication(n, streamReport));
    // Instance-scoped access may reveal a session but not its parent stream.
    // Keep this selection isolated instead of constructing a topology by name.
    return sessions.filter((n) => nodeKey(n) === selectedNodeKey && sessionStreamKey(n) === streamKey);
  }, [sessions, selectedNodeKey, streamKey, streamReport]);

  const selectedSession = streamSessions.find((node) => nodeKey(node) === selectedNodeKey);
  const inspectedReport = selectedSession ?? streamReport;
  const selection = selectedSession ? nodeKey(selectedSession) : `stream:${streamKey}`;
  useEffect(() => {
    if (selection !== selectedNodeKey) setSelectedNodeKey(selection);
  }, [selectedNodeKey, selection, setSelectedNodeKey]);

  // The first uploaded frames can become visible before the PUT/POST has
  // completed. Only the user can leave the uploader while it owns a request.
  const [keepUploader, setKeepUploader] = useState(false);
  const canPreview = streamReport?.lifecycle.state === 'active' ||
    streamSessions.some(n => n.lifecycle.state === 'active');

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
                <div className="h-full flex flex-col gap-2 pr-1.5 overflow-y-auto">
                  <StreamPlayer app={app} stream={stream} streamActive={canPreview} />
                  <StreamTopology
                    key={streamReport?.meta.instance_id ?? streamKey}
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
                  {inspectedReport && !keepUploader ? (
                    <NodeInspector key={inspectedReport.meta.instance_id} report={inspectedReport} />
                  ) : (
                    <div className="h-full rounded-xl bg-[#111114] border border-zinc-800/90 overflow-y-auto">
                      <div className="px-4 py-2.5 border-b border-zinc-800 bg-zinc-950/70 text-xs font-semibold text-zinc-200">
                        快速推流接入 ({streamKey})
                      </div>
                      <StreamLaunchPanel
                        initialApp={app}
                        initialStream={stream}
                        onModeChange={mode => setKeepUploader(mode === 'cmaf')}
                        onDoneNavigate={() => setKeepUploader(false)}
                      />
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
              key={streamReport?.meta.instance_id ?? selectedSession?.meta.instance_id ?? streamKey}
              streamKey={streamKey}
              streamReport={streamReport}
              selectedNodeKey={selection}
              streamSessions={streamSessions}
            />
          </Panel>
        </PanelGroup>
      </div>
    </div>
  );
}
