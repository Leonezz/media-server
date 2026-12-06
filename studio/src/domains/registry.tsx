import type React from 'react';
import type {
  HttpFlvSessionSnapshot,
  MoqSessionSnapshot,
  NodeReport,
  RtmpSessionSnapshot,
  RtspSessionSnapshot,
  StreamSnapshot,
  StunServerSnapshot,
  TurnAllocationSnapshot,
  TurnClientSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';
import { StreamCenterInspector } from './streamcenter';
import {
  HttpFlvSessionInspector,
  MoqSessionInspector,
  RtmpSessionInspector,
  RtspSessionInspector,
  StunServerInspector,
  TurnAllocationInspector,
  TurnClientInspector,
  WebRtcSessionInspector,
} from './protocols';

export interface DomainModuleDescriptor {
  kind: string;
  label: string;
  renderInspector: (report: NodeReport<any>) => React.ReactNode;
}

const REGISTRY: Record<string, DomainModuleDescriptor> = {
  stream: {
    kind: 'stream',
    label: 'StreamCenter',
    renderInspector: (rep: NodeReport<StreamSnapshot>) => <StreamCenterInspector report={rep} />,
  },
  webrtc_session: {
    kind: 'webrtc_session',
    label: 'WebRTC',
    renderInspector: (rep: NodeReport<WebRtcSessionSnapshot>) => (
      <WebRtcSessionInspector report={rep} />
    ),
  },
  moq_session: {
    kind: 'moq_session',
    label: 'MoQ',
    renderInspector: (rep: NodeReport<MoqSessionSnapshot>) => <MoqSessionInspector report={rep} />,
  },
  rtsp_session: {
    kind: 'rtsp_session',
    label: 'RTSP',
    renderInspector: (rep: NodeReport<RtspSessionSnapshot>) => <RtspSessionInspector report={rep} />,
  },
  rtmp_session: {
    kind: 'rtmp_session',
    label: 'RTMP',
    renderInspector: (rep: NodeReport<RtmpSessionSnapshot>) => <RtmpSessionInspector report={rep} />,
  },
  httpflv_session: {
    kind: 'httpflv_session',
    label: 'HTTP-FLV',
    renderInspector: (rep: NodeReport<HttpFlvSessionSnapshot>) => (
      <HttpFlvSessionInspector report={rep} />
    ),
  },
  turn_allocation: {
    kind: 'turn_allocation',
    label: 'TURN',
    renderInspector: (rep: NodeReport<TurnAllocationSnapshot>) => (
      <TurnAllocationInspector report={rep} />
    ),
  },
  turn_client: {
    kind: 'turn_client',
    label: 'TURN Client',
    renderInspector: (rep: NodeReport<TurnClientSnapshot>) => (
      <TurnClientInspector report={rep} />
    ),
  },
  stun_server: {
    kind: 'stun_server',
    label: 'STUN',
    renderInspector: (rep: NodeReport<StunServerSnapshot>) => (
      <StunServerInspector report={rep} />
    ),
  },
};

export function getDomainDescriptor(kind: string): DomainModuleDescriptor | undefined {
  return REGISTRY[kind];
}
