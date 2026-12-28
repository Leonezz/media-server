import type { NodeReport } from '@/types/observability';
import { transportSummary } from './telemetry';

export { WebRtcSessionInspector } from './webrtc-inspector';
export { MoqSessionInspector } from './moq-inspector';
export { RtspSessionInspector } from './rtsp-inspector';
export { RtmpSessionInspector } from './rtmp-inspector';
export { HttpFlvSessionInspector } from './httpflv-inspector';
export { TurnAllocationInspector, TurnClientInspector } from './turn-inspector';
export { StunServerInspector } from './stun-inspector';

export function TransportSessionInspector({ report }: { report: NodeReport }) {
  const info = transportSummary(report);
  if (!info) return null;
  const rows = [
    ['媒体流', info.stream ?? '未绑定'],
    ['对端', info.peer],
    ['传输', info.detail],
    ['会话状态', info.activity],
    ['诊断', info.quality],
  ];
  return (
    <section className="space-y-3 rounded-lg border border-zinc-800 bg-zinc-950 p-3">
      <h3 className="font-semibold text-zinc-100">{info.label} {info.role === 'publish' ? '推流' : '拉流'}</h3>
      <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-xs">
        {rows.map(([label, value]) => (
          <div className="contents" key={label}>
            <dt className="text-zinc-500">{label}</dt>
            <dd className="mono-num break-all text-zinc-200">{value}</dd>
          </div>
        ))}
      </dl>
    </section>
  );
}
