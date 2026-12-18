import { useMemo } from 'react';
import { ArrowRight } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { useStudioStore } from '@/core/store';
import { currentStream } from '@/domains/association';
import { protocolActivity } from './connection-status';

export function ConnectionSteps({
  app,
  stream,
  protocolHint,
  onOpenStream,
}: {
  app: string;
  stream: string;
  protocolHint: string;
  onOpenStream: () => void;
}) {
  const streams = useStudioStore((s) => s.streams);
  const sessions = useStudioStore((s) => s.sessions);
  const streamKey = `${app}/${stream}`;
  const source = useMemo(() => currentStream(streams, streamKey), [streams, streamKey]);
  const active = source?.lifecycle.state === 'active';
  const activity = useMemo(() => source && protocolActivity(protocolHint, source, sessions),
    [source, protocolHint, sessions]);

  return (
    <div className="p-3 rounded-lg bg-zinc-950 border border-zinc-800 space-y-2 text-xs">
      <div className="flex items-center justify-between gap-2">
        <span className="font-semibold text-zinc-200 truncate">当前流观测 · {streamKey}</span>
        {active && (
          <Button size="xs" variant="primary" onClick={onOpenStream}>
            <span>查看流详情</span>
            <ArrowRight className="w-3 h-3" />
          </Button>
        )}
      </div>
      <div className="mono-num text-zinc-300">
        {active ? (
          <>
            <span className="text-emerald-400">最近采样显示发布在线</span>
            <span> · {activity ?? '未观测到所选协议的活动'}</span>
          </>
        ) : '未观测到活跃发布'}
      </div>
      <p className="text-[11px] text-zinc-400">
        统计覆盖当前发布下的所有客户端，无法确认这条命令是否执行或播放端是否已解码。
      </p>
    </div>
  );
}
