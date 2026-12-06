import { useMemo } from 'react';
import { ArrowRight } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { useStudioStore } from '@/core/store';
import { cn } from '@/lib/utils';

export function ConnectionSteps({
  app,
  stream,
  protocolHint,
  sinceMs,
  onOpenStream,
}: {
  app: string;
  stream: string;
  protocolHint: string;
  sinceMs: number;
  onOpenStream: () => void;
}) {
  const events = useStudioStore((s) => s.events);
  const streams = useStudioStore((s) => s.streams);

  const streamKey = `${app}/${stream}`;
  const activeStream = useMemo(
    () => streams.find((st) => st.meta.key === streamKey && st.lifecycle.state === 'active'),
    [streamKey, streams],
  );

  const status = useMemo(() => {
    const recent = events.filter((e) => e.last_seen_unix_ms >= sinceMs - 5000);
    const forStream = recent.filter((e) => e.stream === streamKey);

    const errEvt = recent.find(
      (e) =>
        (e.stream === streamKey || !e.stream) &&
        (e.kind === 'rtsp.error' || e.kind === 'signaling.rejected'),
    );

    const handshakeEvt = recent.find(
      (e) =>
        e.kind === 'rtmp.handshake_done' ||
        e.kind === 'rtmp.connected' ||
        e.kind === 'rtsp.method' ||
        e.kind === 'signaling.offer_accepted',
    );

    const publishOrPlayEvt = forStream.find(
      (e) =>
        e.kind === 'rtmp.publish_started' ||
        e.kind === 'rtmp.play_started' ||
        e.kind === 'stream.published' ||
        e.kind === 'stream.subscriber_joined',
    );

    const firstCodecEvt = forStream.find(
      (e) =>
        e.kind === 'stream.video_config_updated' ||
        e.kind === 'stream.audio_config_updated' ||
        e.kind === 'rtsp.inband_config_updated',
    );

    const streamLive = Boolean(activeStream);
    const hasCodec =
      Boolean(firstCodecEvt) ||
      Boolean(activeStream?.snapshot.video_config || activeStream?.snapshot.audio_config);

    const step1Done = Boolean(handshakeEvt || publishOrPlayEvt || streamLive);
    const step2Done = Boolean(handshakeEvt || publishOrPlayEvt || streamLive);
    const step3Done = Boolean(publishOrPlayEvt || streamLive);
    const step4Done = hasCodec || (protocolHint.includes('play') && step3Done);

    return {
      errEvt,
      step1Done,
      step2Done,
      step3Done,
      step4Done,
      handshakeDetail:
        handshakeEvt?.fields?.handshake_ms !== undefined
          ? `${Number(handshakeEvt.fields.handshake_ms).toFixed(1)} ms`
          : handshakeEvt?.fields?.method
            ? String(handshakeEvt.fields.method)
            : step2Done
              ? '已完成'
              : '等待握手',
      codecDetail: activeStream?.snapshot.video_config
        ? `${activeStream.snapshot.video_config.codec} ${activeStream.snapshot.video_config.width}×${activeStream.snapshot.video_config.height}`
        : step4Done
          ? '已就绪'
          : '等待编码头',
    };
  }, [activeStream, events, protocolHint, sinceMs, streamKey]);

  const steps = [
    {
      num: '1. 连接',
      done: status.step1Done,
      error: false,
      detail: status.step1Done ? '已建立连接' : '等待接入',
    },
    {
      num: '2. 握手',
      done: status.step2Done && !status.errEvt,
      error: Boolean(status.errEvt),
      detail: status.errEvt
        ? `拒绝 (${status.errEvt.fields.status ?? status.errEvt.kind})`
        : status.handshakeDetail,
    },
    {
      num: '3. 流绑定',
      done: status.step3Done,
      error: false,
      detail: status.step3Done ? streamKey : '等待发布/订阅',
    },
    {
      num: '4. 首帧',
      done: status.step4Done,
      error: false,
      detail: status.codecDetail,
    },
  ];

  return (
    <div className="p-3 rounded-lg bg-zinc-950 border border-zinc-800 space-y-2.5 text-xs">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <span
            className={cn(
              'w-2 h-2 rounded-full',
              status.errEvt
                ? 'bg-rose-500'
                : status.step4Done
                  ? 'bg-emerald-400'
                  : 'bg-amber-400 animate-pulse',
            )}
          />
          <span className="font-semibold text-zinc-200">接入状态</span>
        </div>
        <span
          className={cn(
            'text-[11px] mono-num',
            status.errEvt
              ? 'text-rose-400'
              : status.step4Done
                ? 'text-emerald-400'
                : 'text-amber-300',
          )}
        >
          {status.errEvt ? '接入异常' : status.step4Done ? '流已就绪' : `监听 ${streamKey}`}
        </span>
      </div>

      <div className="grid grid-cols-2 sm:grid-cols-4 gap-2">
        {steps.map((st) => (
          <div
            key={st.num}
            className={cn(
              'p-2 rounded border mono-num',
              st.error
                ? 'bg-rose-500/10 border-rose-500/50 text-rose-200'
                : st.done
                  ? 'bg-emerald-500/10 border-emerald-500/40 text-zinc-100'
                  : 'bg-zinc-900/60 border-zinc-800 text-zinc-400',
            )}
          >
            <div
              className={cn(
                'text-[10px]',
                st.error ? 'text-rose-400' : st.done ? 'text-emerald-400' : 'text-zinc-500',
              )}
            >
              {st.done ? `✓ ${st.num}` : st.error ? `✕ ${st.num}` : st.num}
            </div>
            <div className="text-[11px] font-medium truncate mt-0.5">{st.detail}</div>
          </div>
        ))}
      </div>

      {status.step3Done && (
        <div className="pt-2 border-t border-zinc-800/80 flex items-center justify-between gap-2">
          <span className="text-emerald-400 font-medium mono-num">{streamKey} 已在线</span>
          <Button size="xs" variant="primary" onClick={onOpenStream}>
            <span>查看流详情</span>
            <ArrowRight className="w-3 h-3" />
          </Button>
        </div>
      )}
    </div>
  );
}
