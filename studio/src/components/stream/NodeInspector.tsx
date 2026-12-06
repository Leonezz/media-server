import { useMemo, useState } from 'react';
import { Check, Copy, SlidersHorizontal } from 'lucide-react';
import type {
  NodeReport,
  RtmpSessionSnapshot,
  StreamSnapshot,
  SubscriberEndpointSnapshot,
} from '@/types/observability';
import { getDomainDescriptor } from '@/domains/registry';
import { MediaChannelConfigModal } from '@/components/shared/MediaChannelConfigModal';
import { SessionMilestoneTimeline } from '@/components/shared/SessionMilestoneTimeline';
import { Tabs, TabsContent, TabsList, TabsTrigger, Button } from '@/components/ui/primitives';
import { useStudioStore } from '@/core/store';
import {
  cn,
  formatDurationMs,
  formatTimeClock,
  protocolBadgeStyle,
} from '@/lib/utils';

export function NodeInspector({
  report,
  emptyHint = '在左侧选择流或会话节点查看实时指标',
}: {
  report: NodeReport | null | undefined;
  emptyHint?: string;
}) {
  const [copied, setCopied] = useState(false);
  const [onlyWarnErr, setOnlyWarnErr] = useState(false);
  const [configModalOpen, setConfigModalOpen] = useState(false);
  const streams = useStudioStore((s) => s.streams);

  const parentStream: NodeReport<StreamSnapshot> | null = useMemo(() => {
    if (!report) return null;
    if (report.meta.kind === 'stream') {
      return report as NodeReport<StreamSnapshot>;
    }
    const snap = report.snapshot as Record<string, unknown> | null;
    let streamKey =
      report.meta.labels?.stream ||
      (typeof snap?.stream_id === 'string' ? snap.stream_id : undefined);
    if (!streamKey && report.meta.kind === 'rtmp_session') {
      const m = (report.snapshot as RtmpSessionSnapshot).mode;
      if (m.mode === 'publish' || m.mode === 'play') {
        streamKey = m.stream_id;
      }
    }
    if (streamKey) {
      const byKey =
        streams.find((st) => st.meta.key === streamKey && st.lifecycle.state === 'active') ??
        streams.find((st) => st.meta.key === streamKey);
      if (byKey) return byKey;
    }
    return (
      streams.find(
        (st) =>
          st.snapshot.topology.publisher.session_id === report.meta.key ||
          st.snapshot.topology.subscribers.some((sub) => sub.session_id === report.meta.key),
      ) ?? null
    );
  }, [report, streams]);

  const subscriberSnap: SubscriberEndpointSnapshot | null = useMemo(() => {
    if (!report || !parentStream || report.meta.kind === 'stream') return null;
    const snap = report.snapshot as Record<string, unknown> | null;
    const subId = typeof snap?.subscribe_id === 'string' ? snap.subscribe_id : undefined;
    return (
      parentStream.snapshot.topology.subscribers.find(
        (sub) => sub.session_id === report.meta.key || (subId && sub.subscribe_id === subId),
      ) ?? null
    );
  }, [parentStream, report]);

  if (!report) {
    return (
      <div className="h-full rounded-lg bg-[#111114] border border-zinc-800/90 flex items-center justify-center p-6 text-xs text-zinc-500">
        {emptyHint}
      </div>
    );
  }

  const descriptor = getDomainDescriptor(report.meta.kind);
  const isClosed = report.lifecycle.state === 'closed';
  const filteredEvents = onlyWarnErr
    ? report.recent_events.filter((e) => e.level !== 'info')
    : report.recent_events;

  const copyJson = () => {
    void navigator.clipboard.writeText(JSON.stringify(report, null, 2));
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1500);
  };

  return (
    <>
      <Tabs
        defaultValue="metrics"
        className="h-full flex flex-col rounded-lg bg-[#111114] border border-zinc-800/90 overflow-hidden"
      >
        {/* Header */}
        <div className="px-3.5 py-2 border-b border-zinc-800 bg-zinc-950/70 flex flex-wrap items-center justify-between gap-2 shrink-0">
          <div className="flex items-center gap-2 min-w-0">
            <span
              className={cn(
                'px-2 py-0.5 rounded border text-[11px] font-semibold mono-num shrink-0',
                protocolBadgeStyle(descriptor?.label ?? report.meta.kind),
              )}
            >
              {descriptor?.label ?? report.meta.kind}
            </span>
            <span
              className="text-xs font-semibold text-zinc-100 mono-num truncate"
              title={report.meta.key}
            >
              {report.meta.key}
            </span>
          </div>

          <div className="flex flex-wrap items-center gap-2 shrink-0">
            {isClosed ? (
              <span className="text-[11px] px-2 py-0.5 rounded bg-amber-500/15 border border-amber-500/35 text-amber-300 mono-num">
                已关闭 · {report.lifecycle.state === 'closed' ? report.lifecycle.reason : ''} (
                {formatDurationMs(report.uptime_ms)})
              </span>
            ) : (
              <span className="text-[11px] text-emerald-400 mono-num">
                ● 运行中 · {formatDurationMs(report.uptime_ms)}
              </span>
            )}

            <Button
              size="xs"
              variant="outline"
              onClick={() => setConfigModalOpen(true)}
              title="查看音频、视频、传输信道与队列的完整详细配置"
            >
              <SlidersHorizontal className="w-3 h-3 text-sky-400" />
              <span>详细配置</span>
            </Button>

            <TabsList>
              <TabsTrigger value="metrics">实时指标</TabsTrigger>
              <TabsTrigger value="events">事件 ({report.recent_events.length})</TabsTrigger>
              <TabsTrigger value="json">JSON</TabsTrigger>
            </TabsList>
          </div>
        </div>

        {/* Tab 1: Milestone Timeline + Subscriber Queue Strip + Structured Domain Panel */}
        <TabsContent
          value="metrics"
          className="flex-1 overflow-y-auto p-3.5 space-y-3.5 focus:outline-none"
        >
          <SessionMilestoneTimeline
            report={report}
            parentStream={parentStream}
            subscriberSnap={subscriberSnap}
            onOpenConfig={() => setConfigModalOpen(true)}
          />

          {subscriberSnap && (
            <div className="px-3 py-2 rounded-lg bg-zinc-950/90 border border-zinc-800/90 flex flex-wrap items-center justify-between gap-2 text-xs mono-num">
              <div className="flex items-center gap-2">
                <span className="font-sans font-semibold text-zinc-200">下行发送队列状态</span>
                <span
                  className={cn(
                    'px-1.5 py-0.5 rounded text-[11px]',
                    (subscriberSnap.queue_backlog ?? 0) >= 64 || subscriberSnap.send_failures > 0
                      ? 'bg-rose-500/20 text-rose-300 font-semibold'
                      : (subscriberSnap.queue_backlog ?? 0) >= 16
                        ? 'bg-amber-500/20 text-amber-300'
                        : 'bg-emerald-500/15 text-emerald-400',
                  )}
                >
                  堆积 {subscriberSnap.queue_backlog ?? 0} / 容量 {subscriberSnap.queue_capacity ?? 256} 帧
                </span>
              </div>
              <div className="flex flex-wrap items-center gap-3 text-[11px] text-zinc-400">
                <span>
                  已发 V:{subscriberSnap.video_frames_sent.toLocaleString()} · A:
                  {subscriberSnap.audio_frames_sent.toLocaleString()}
                </span>
                <span
                  className={
                    subscriberSnap.send_failures > 0 ? 'text-rose-400 font-semibold' : 'text-zinc-500'
                  }
                >
                  投递失败: {subscriberSnap.send_failures}
                </span>
              </div>
            </div>
          )}

          {descriptor ? (
            descriptor.renderInspector(report)
          ) : (
            <pre className="text-xs mono-num text-zinc-300 whitespace-pre-wrap">
              {JSON.stringify(report.snapshot, null, 2)}
            </pre>
          )}
        </TabsContent>

        {/* Tab 2: Node Recent Events */}
        <TabsContent
          value="events"
          className="flex-1 overflow-y-auto p-3.5 space-y-2.5 focus:outline-none"
        >
          <div className="flex items-center justify-between text-xs">
            <span className="text-zinc-400">节点最近关键事件 (最多 64 条)</span>
            <label className="flex items-center gap-1.5 text-zinc-300 cursor-pointer">
              <input
                type="checkbox"
                checked={onlyWarnErr}
                onChange={(e) => setOnlyWarnErr(e.target.checked)}
              />
              <span>仅看告警/错误</span>
            </label>
          </div>

          {filteredEvents.length === 0 ? (
            <div className="p-6 text-center text-xs text-zinc-500">暂无匹配事件</div>
          ) : (
            <div className="space-y-1.5 mono-num text-xs">
              {filteredEvents.map((ev) => (
                <div
                  key={ev.seq}
                  className="p-2.5 rounded-md bg-zinc-950/90 border border-zinc-800/80 space-y-1"
                >
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-2 min-w-0">
                      <span
                        className={cn(
                          'text-[10px] px-1.5 py-0.5 rounded uppercase font-semibold',
                          ev.level === 'error'
                            ? 'bg-rose-500/20 text-rose-300'
                            : ev.level === 'warn'
                              ? 'bg-amber-500/20 text-amber-300'
                              : 'bg-sky-500/15 text-sky-300',
                        )}
                      >
                        {ev.level}
                      </span>
                      <span className="text-zinc-100 font-medium truncate">{ev.kind}</span>
                      {ev.occurrences > 1 && (
                        <span className="px-1.5 py-0.5 rounded bg-amber-500/20 text-amber-300 text-[10px]">
                          ×{ev.occurrences}
                        </span>
                      )}
                    </div>
                    <span className="text-[11px] text-zinc-500 shrink-0">
                      {formatTimeClock(ev.last_seen_unix_ms)}
                    </span>
                  </div>
                  {Object.keys(ev.fields).length > 0 && (
                    <div className="text-[11px] text-zinc-400 break-all">
                      {Object.entries(ev.fields)
                        .map(([k, v]) => `${k}=${typeof v === 'string' ? v : JSON.stringify(v)}`)
                        .join(' · ')}
                    </div>
                  )}
                </div>
              ))}
            </div>
          )}
        </TabsContent>

        {/* Tab 3: Raw JSON */}
        <TabsContent
          value="json"
          className="flex-1 overflow-y-auto p-3.5 space-y-2 focus:outline-none"
        >
          <div className="flex justify-end">
            <Button size="xs" variant="outline" onClick={copyJson}>
              {copied ? (
                <Check className="w-3.5 h-3.5 text-emerald-400" />
              ) : (
                <Copy className="w-3.5 h-3.5" />
              )}
              {copied ? '已复制' : '复制 JSON'}
            </Button>
          </div>
          <pre className="p-3 rounded-lg bg-zinc-950 border border-zinc-800 text-[11px] mono-num text-zinc-300 overflow-x-auto leading-relaxed">
            {JSON.stringify(report, null, 2)}
          </pre>
        </TabsContent>
      </Tabs>

      <MediaChannelConfigModal
        open={configModalOpen}
        onClose={() => setConfigModalOpen(false)}
        report={report}
        parentStream={parentStream}
        subscriberSnap={subscriberSnap}
      />
    </>
  );
}
