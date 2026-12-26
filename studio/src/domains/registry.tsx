import type { ComponentType } from 'react';
import type { NodeReport } from '@/types/observability';
import { domainFor, type Snapshots } from './telemetry';
import { CmafIngestSessionInspector, CmafPackagerInspector, HttpFmp4SessionInspector } from './cmaf-inspector';
import { StreamCenterInspector } from './streamcenter';
import {
  HttpFlvSessionInspector,
  MoqSessionInspector,
  RtmpSessionInspector,
  RtspSessionInspector,
  TransportSessionInspector,
  StunServerInspector,
  TurnAllocationInspector,
  TurnClientInspector,
  WebRtcSessionInspector,
} from './protocols';

// Every domain must supply a renderer with the corresponding wire type.
// Keep React out of the polling and aggregation path.
const inspectors: { [K in keyof Snapshots]: ComponentType<{ report: NodeReport<Snapshots[K]> }> } = {
  stream: StreamCenterInspector,
  webrtc_session: WebRtcSessionInspector,
  moq_session: MoqSessionInspector,
  rtsp_session: RtspSessionInspector,
  srt_session: TransportSessionInspector,
  rist_session: TransportSessionInspector,
  gb28181_session: TransportSessionInspector,
  rtmp_session: RtmpSessionInspector,
  httpflv_session: HttpFlvSessionInspector,
  httpfmp4_session: HttpFmp4SessionInspector,
  cmaf_ingest_session: CmafIngestSessionInspector,
  cmaf_packager_session: CmafPackagerInspector,
  turn_allocation: TurnAllocationInspector,
  turn_client: TurnClientInspector,
  stun_server: StunServerInspector,
};

export function getDomainDescriptor(kind: string) {
  const domain = domainFor(kind);
  if (!domain) return undefined;
  const Inspector = inspectors[kind as keyof Snapshots] as ComponentType<{ report: NodeReport }>;
  return { kind, ...domain, renderInspector: (report: NodeReport) => <Inspector report={report} /> };
}
