import { useMemo } from 'react';
import { AlertCircle, CheckCircle2, Circle, Clock, SlidersHorizontal } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { useStudioStore } from '@/core/store';
import { cn, formatTimeClock } from '@/lib/utils';
import type {
  NodeReport,
  StreamSnapshot,
  SubscriberEndpointSnapshot,
} from '@/types/observability';
import {
  buildMilestoneSteps,
  formatRelMs,
  mergeEntityEvents,
  type MilestoneStep,
} from './milestones/builders';

export type { MilestoneStep };

export function SessionMilestoneTimeline({
  report,
  parentStream,
  subscriberSnap,
  onOpenConfig,
}: {
  report: NodeReport;
  parentStream?: NodeReport<StreamSnapshot> | null;
  subscriberSnap?: SubscriberEndpointSnapshot | null;
  onOpenConfig: () => void;
}) {
  const globalEvents = useStudioStore((s) => s.events);

  const mergedEvents = useMemo(
    () => mergeEntityEvents(report, globalEvents, parentStream),
    [globalEvents, parentStream, report],
  );

  const steps = useMemo<MilestoneStep[]>(
    () =>
      buildMilestoneSteps({
        report,
        mergedEvents,
        parentStream,
        subscriberSnap,
      }),
    [mergedEvents, parentStream, report, subscriberSnap],
  );

  if (steps.length === 0) return null;

  return (
    <div className="p-3 rounded-lg bg-zinc-950/95 border border-zinc-800/90 space-y-2.5 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Clock className="w-3.5 h-3.5 text-sky-400 shrink-0" />
          <span className="font-semibold text-zinc-100">协议建联、握手与首帧时间轴</span>
          <span className="text-[11px] text-zinc-500 mono-num">
            起点 {formatTimeClock(report.meta.created_unix_ms)}
          </span>
        </div>

        <Button size="xs" variant="secondary" onClick={onOpenConfig}>
          <SlidersHorizontal className="w-3 h-3 text-sky-300" />
          <span>音视频与信道详细配置</span>
        </Button>
      </div>

      <div className="relative pl-4 space-y-2 before:content-[''] before:absolute before:left-[7px] before:top-2 before:bottom-2 before:w-px before:bg-zinc-800">
        {steps.map((st) => {
          const relBadge = formatRelMs(st.relMs);
          return (
            <div key={st.id} className="relative flex items-start justify-between gap-3">
              <span className="absolute -left-4 top-0.5 bg-zinc-950">
                {st.status === 'done' ? (
                  <CheckCircle2 className="w-3.5 h-3.5 text-emerald-400" />
                ) : st.status === 'error' ? (
                  <AlertCircle className="w-3.5 h-3.5 text-rose-400" />
                ) : st.status === 'active' ? (
                  <Circle className="w-3.5 h-3.5 text-amber-400 animate-pulse" />
                ) : (
                  <Circle className="w-3.5 h-3.5 text-zinc-600" />
                )}
              </span>

              <div className="min-w-0 flex-1">
                <div className="flex flex-wrap items-center gap-1.5">
                  <span
                    className={cn(
                      'font-medium',
                      st.status === 'done'
                        ? 'text-zinc-100'
                        : st.status === 'error'
                          ? 'text-rose-300'
                          : st.status === 'active'
                            ? 'text-amber-300'
                            : 'text-zinc-500',
                    )}
                  >
                    {st.title}
                  </span>
                  {st.costLabel && (
                    <span className="px-1.5 py-0.5 rounded bg-sky-500/15 border border-sky-500/30 text-[10px] text-sky-300 mono-num">
                      {st.costLabel}
                    </span>
                  )}
                </div>
                <div className="text-[11px] text-zinc-400 mono-num break-words leading-snug mt-0.5">
                  {st.detail}
                </div>
              </div>

              <div className="text-right mono-num shrink-0">
                {relBadge && (
                  <div
                    className={cn(
                      'text-[11px] font-semibold',
                      st.status === 'done' ? 'text-emerald-400' : 'text-zinc-400',
                    )}
                  >
                    {relBadge}
                  </div>
                )}
                {st.atUnixMs !== undefined && (
                  <div className="text-[10px] text-zinc-500">{formatTimeClock(st.atUnixMs)}</div>
                )}
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}
