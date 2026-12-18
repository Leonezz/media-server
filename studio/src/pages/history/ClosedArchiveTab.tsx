import { useEffect, useState } from 'react';
import { NodeInspector } from '@/components/stream/NodeInspector';
import { AccessError, type YamsApiClient } from '@/core/api-client';
import { useStudioStore } from '@/core/store';
import { cn, formatDurationMs, formatTimeClock, protocolBadgeStyle } from '@/lib/utils';
import type { NodeReport } from '@/types/observability';
import { selectArchive } from './diagnostics';

export function ClosedArchiveTab({ closedNodes, client, instance, onSelect }: {
  closedNodes: NodeReport[];
  client: YamsApiClient | null;
  instance: string | null;
  onSelect: (instance: string) => void;
}) {
  const local = selectArchive(closedNodes, instance);
  const missing = local ? null : instance;
  const [lookup, setLookup] = useState<{
    instance: string;
    report: NodeReport | null;
    error?: string;
  } | null>(null);

  useEffect(() => {
    setLookup(null);
    if (!client || missing === null) return;
    const controller = new AbortController();
    const { generation } = useStudioStore.getState();
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(5000)]);
    void client.fetchArchivedInstance(missing, signal)
      .then(report => {
        if (!controller.signal.aborted) setLookup({ instance: missing, report });
      })
      .catch(error => {
        if (controller.signal.aborted) return;
        if (error instanceof AccessError && error.status === 401) {
          useStudioStore.getState().revokeAccess(generation, 401);
          return;
        }
        setLookup({ instance: missing, report: null,
          error: error instanceof AccessError ? '无权查看该归档实例' : '归档实例加载失败，请重试' });
      });
    return () => controller.abort();
  }, [client, missing]);

  const result = lookup?.instance === missing ? lookup : null;
  const selectedNode = local ?? result?.report ?? null;
  const rows = result?.report ? [result.report, ...closedNodes] : closedNodes;
  const hint = !client ? '无权查看归档' : missing === null ? '选择左侧已关闭记录复盘断开前状态'
    : !result ? '正在查询归档实例…' : result.error ?? '该归档实例不存在或已过期';

  return (
    <div className="flex-1 grid grid-cols-1 lg:grid-cols-12 gap-3.5 min-h-0">
      <div className="lg:col-span-4 rounded-xl bg-[#111114] border border-zinc-800/90 overflow-y-auto p-2.5 space-y-2">
        {rows.length === 0 ? (
          <div className="p-8 text-center text-xs text-zinc-500">当前暂无已关闭归档节点</div>
        ) : (
          rows.map((node) => {
            const uid = node.meta.instance_id;
            const isSel = selectedNode?.meta.instance_id === uid;
            const closedLife = node.lifecycle.state === 'closed' ? node.lifecycle : null;

            return (
              <div
                key={uid}
                onClick={() => onSelect(uid)}
                className={cn(
                  'p-3 rounded-lg border cursor-pointer space-y-1 text-xs mono-num',
                  isSel
                    ? 'bg-zinc-900 border-amber-500/50'
                    : 'bg-zinc-950/70 border-zinc-800 hover:border-zinc-700',
                )}
              >
                <div className="flex items-center justify-between gap-2">
                  <span
                    className={cn(
                      'px-1.5 py-0.5 rounded border text-[10px] uppercase',
                      protocolBadgeStyle(node.meta.kind),
                    )}
                  >
                    {node.meta.kind.replace('_session', '')}
                  </span>
                  <span className="text-[11px] text-zinc-500">
                    {closedLife ? formatTimeClock(closedLife.closed_unix_ms) : ''}
                  </span>
                </div>
                <div className="text-zinc-100 font-semibold break-all">{node.meta.key}</div>
                <div className="flex items-center justify-between text-[11px] text-zinc-400">
                  <span className="text-amber-300">原因: {closedLife?.reason ?? '-'}</span>
                  <span>存活 {formatDurationMs(node.uptime_ms)}</span>
                </div>
              </div>
            );
          })
        )}
      </div>

      <div className="lg:col-span-8 min-h-0">
        <NodeInspector key={selectedNode?.meta.instance_id} report={selectedNode} emptyHint={hint} />
      </div>
    </div>
  );
}
