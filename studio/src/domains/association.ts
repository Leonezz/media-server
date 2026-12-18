import type {
  EventRecord,
  NodeReport,
  RtmpSessionSnapshot,
  StreamSnapshot,
  SubscriberEndpointSnapshot,
} from '@/types/observability';

type StreamReport = NodeReport<StreamSnapshot>;

export const nodeKey = (node: NodeReport) => `${node.meta.kind}:${node.meta.key}`;

export function isPackager(sub: SubscriberEndpointSnapshot) {
  return sub.protocol === 'cmaf_packager';
}

export function subscriptionCounts(subs: readonly SubscriberEndpointSnapshot[]) {
  const windows = subs.filter(isPackager).length;
  return { players: subs.length - windows, windows };
}

export function currentStream(streams: readonly StreamReport[], streamKey: string) {
  let latest: StreamReport | null = null;
  for (const stream of streams) {
    if (stream.meta.key !== streamKey) continue;
    if (stream.lifecycle.state === 'active') return stream;
    if (!latest || latest.meta.created_unix_ms < stream.meta.created_unix_ms) latest = stream;
  }
  return latest;
}

interface SessionIdentity {
  stream_id?: string;
  publication_id?: string;
  subscribe_id?: string;
}

function identity(node: NodeReport): SessionIdentity {
  if (node.meta.kind === 'rtmp_session') {
    const mode = (node.snapshot as RtmpSessionSnapshot).mode;
    return mode.mode === 'idle' ? {} : mode;
  }
  return (node.snapshot as SessionIdentity | null) ?? {};
}

export function sessionStreamKey(node: NodeReport) {
  return identity(node).stream_id ?? node.meta.labels?.stream;
}

// Node instances are "<runtime>.<node id>". A CMAF window's snapshot.instance_id
// is a media resource key and never a substitute for meta.instance_id.
function runtime(node: NodeReport) {
  const id = node.meta.instance_id;
  return id.slice(0, id.lastIndexOf('.'));
}

function consistent(node: NodeReport, stream: StreamReport) {
  const { stream_id, publication_id } = identity(node);
  return node.meta.kind !== 'stream' && runtime(node) === runtime(stream) &&
    (!stream_id || stream_id === stream.meta.key) &&
    (!node.meta.labels?.stream || node.meta.labels.stream === stream.meta.key) &&
    (!publication_id || publication_id === stream.snapshot.publication_id);
}

function endpointMatches(node: NodeReport, sessionId: unknown, subscriptionId: unknown) {
  const sub = identity(node).subscribe_id;
  if (sessionId && sessionId !== node.meta.key) return false;
  if (sub && subscriptionId && sub !== subscriptionId) return false;
  return sessionId === node.meta.key || (!!sub && sub === subscriptionId);
}

export function subscriberFor(node: NodeReport, stream: StreamReport) {
  if (!consistent(node, stream)) return null;
  return stream.snapshot.topology.subscribers.find((sub) =>
    isPackager(sub) === (node.meta.kind === 'cmaf_packager_session') &&
    endpointMatches(node, sub.session_id, sub.subscribe_id)) ?? null;
}

export function belongsToPublication(node: NodeReport, stream: StreamReport): boolean {
  if (!consistent(node, stream)) return false;
  if (identity(node).publication_id) return true;
  if (stream.snapshot.topology.publisher.session_id === node.meta.key || subscriberFor(node, stream)) {
    return true;
  }
  // A legacy subscription disappears from the topology on close. Only an
  // instance-bound join can still prove its parent after it has detached.
  return stream.recent_events.some((ev) =>
    ev.instance_id === stream.meta.instance_id && ev.kind === 'stream.subscriber_joined' &&
    endpointMatches(node, ev.fields.session_id, ev.fields.subscribe_id));
}

// A window can remain readable after the center has detached its subscription.
export function downstreamNodes(stream: StreamReport, sessions: readonly NodeReport[]) {
  const linked = new Map<string, NodeReport>();
  const detachedWindows: NodeReport[] = [];
  const archived: NodeReport[] = [];
  for (const node of sessions) {
    if (node.meta.key === stream.snapshot.topology.publisher.session_id) continue;
    const sub = subscriberFor(node, stream);
    if (sub) linked.set(sub.subscribe_id, node);
    else if (node.lifecycle.state === 'closed') archived.push(node);
    else if (node.meta.kind === 'cmaf_packager_session') detachedWindows.push(node);
  }
  return { linked, detachedWindows, archived };
}

export function parentStreamFor(node: NodeReport, streams: readonly StreamReport[]) {
  if (node.meta.kind === 'stream') return node as StreamReport;
  return streams.find((stream) => belongsToPublication(node, stream)) ?? null;
}

/** Resolve timeline events only among the reports for this publication. */
export function eventOwner(stream: StreamReport | null, sessions: readonly NodeReport[]) {
  const reports = stream ? [stream, ...sessions] : sessions;
  const instances = new Map(reports.map((node) => [node.meta.instance_id, node]));
  const keys = new Map(sessions.map((node) => [node.meta.key, node]));
  return (ev: EventRecord): NodeReport | undefined => {
    // Signaling can precede registration and uses the session UUID.
    const owner = ev.instance_id ? instances.get(ev.instance_id)
      : ev.kind.startsWith('signaling.') && ev.node ? keys.get(ev.node) : undefined;
    if (!owner || runtime(owner) !== ev.runtime_id) return undefined;
    if (stream && ev.stream && ev.stream !== stream.meta.key) return undefined;
    return owner;
  };
}
