import type { ActiveBrowserPublishState } from '@/components/drawer/browser-publish-store';
import type { StudioState } from '@/core/store';
import { belongsToPublication, currentStream } from '../../domains/association.ts';
import { domainFor } from '../../domains/telemetry.ts';
import type { NodeReport, WebRtcSessionSnapshot } from '@/types/observability';

export function archiveHref(node: NodeReport) {
  if (node.lifecycle.state !== 'closed') return null;
  return '/history?' + new URLSearchParams({ tab: 'closed', instance: node.meta.instance_id });
}

export function selectArchive(nodes: readonly NodeReport[], instance: string | null) {
  return nodes.find(n => n.lifecycle.state === 'closed' &&
    (instance === null || n.meta.instance_id === instance)) ?? null;
}

export function diagnosticsSnapshot(
  { generation, overview, streams, sessions }: Pick<StudioState, 'generation' | 'overview' | 'streams' | 'sessions'>,
  publisher: Pick<ActiveBrowserPublishState,
    'active' | 'ownerGeneration' | 'sessionId' | 'app' | 'stream' | 'localStats'>,
) {
  const activeStreams = streams.filter(n => n.lifecycle.state === 'active');
  const active = sessions.filter(n => n.lifecycle.state === 'active');
  const activeSessions = active.filter(n => domainFor(n.meta.kind)?.category === 'session');
  const source = currentStream(activeStreams, `${publisher.app}/${publisher.stream}`);
  const local = publisher.active && publisher.ownerGeneration === generation && publisher.sessionId &&
    source && source.snapshot.topology.publisher.session_id === publisher.sessionId &&
    activeSessions.some(n => n.meta.kind === 'webrtc_session' && n.meta.key === publisher.sessionId &&
      (n.snapshot as WebRtcSessionSnapshot).role === 'whip_publish' && belongsToPublication(n, source));
  return {
    overview,
    activeStreams,
    activeSessions,
    activePackagers: active.filter(n => domainFor(n.meta.kind)?.category === 'packager'),
    otherActiveNodes: active.filter(n => {
      const category = domainFor(n.meta.kind)?.category;
      return category !== 'session' && category !== 'packager';
    }),
    archivedNodes: [...streams, ...sessions].filter(n => n.lifecycle.state === 'closed'),
    localWhipPublisher: local ? publisher.localStats : null,
  };
}
