import { useMemo } from 'react';
import { Plus } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { useStudioStore } from '@/core/store';
import { cn } from '@/lib/utils';
import type { NodeReport, StreamSnapshot } from '@/types/observability';
import { downstreamHealth, projectNode, videoSize } from '@/domains/telemetry';
import { subscriptionCounts } from '@/domains/association';

type HealthLevel = 'ok' | 'warn' | 'err' | 'idle';

function pillClass(level: HealthLevel): string {
  switch (level) {
    case 'ok':
      return 'bg-emerald-500/10 border-emerald-500/35 text-emerald-300';
    case 'warn':
      return 'bg-amber-500/10 border-amber-500/40 text-amber-200';
    case 'err':
      return 'bg-rose-500/15 border-rose-500/50 text-rose-200';
    case 'idle':
      return 'bg-zinc-900 border-zinc-800 text-zinc-500';
  }
}

export function HealthBar({
  app,
  stream,
  streamReport,
  streamSessions,
}: {
  app: string;
  stream: string;
  streamReport: NodeReport<StreamSnapshot> | null;
  streamSessions: NodeReport[];
}) {
  const openDrawer = useStudioStore((s) => s.openDrawer);
  const setSelectedNodeKey = useStudioStore((s) => s.setSelectedNodeKey);

  const diagnosis = useMemo(() => {
    if (!streamReport || streamReport.lifecycle.state !== 'active') {
      const visible = streamSessions.some((node) => node.lifecycle.state === 'active');
      return {
        s1: { level: 'idle' as HealthLevel, text: visible ? '推流 未知' : '推流 待命', targetKey: null as string | null },
        s2: { level: 'idle' as HealthLevel, text: visible ? '中枢 不可见' : '中枢 待命', targetKey: null as string | null },
        s3: { level: 'idle' as HealthLevel, text: '转发 -', targetKey: null as string | null },
        s4: { level: 'idle' as HealthLevel, text: '拉流 -', targetKey: null as string | null },
        verdict: visible ? '仅会话可见，无法确认当前发布状态' : '暂无活动流信息，可从「推流 / 拉流」发起接入',
        verdictLevel: 'idle' as HealthLevel,
      };
    }

    const s = streamReport.snapshot;
    const pubSessId = s.topology.publisher.session_id;
    const pubNode = pubSessId ? streamSessions.find((n) => n.meta.key === pubSessId) : undefined;

    // 1. Ingest Beat
    const ingressLoss = pubNode ? projectNode(pubNode).lossPct : undefined;
    const freezeIn = s.ingest_stall?.current_freeze_ms;
    const stallRatio = s.ingest_stall?.stall_ratio_60s;
    const s1Level: HealthLevel =
      freezeIn || (ingressLoss ?? 0) > 3 ? 'err'
        : (stallRatio ?? 0) >= 0.01 || (ingressLoss ?? 0) >= 1 ? 'warn'
        : freezeIn === undefined && ingressLoss === undefined ? 'idle' : 'ok';
    const s1Text = freezeIn ? `推流 冻结 ${freezeIn}ms`
      : freezeIn !== undefined ? `推流 ${s.video_fps.toFixed(1)}fps`
      : ingressLoss !== undefined ? `推流丢包 ${ingressLoss.toFixed(1)}%`
      : s.audio_config && !s.video_config ? '推流 仅音频' : '推流 暂无样本';

    // 2. Hub Sync & GOP
    const skew = s.gop_and_sync.av_skew_ms ?? 0;
    const absSkew = Math.abs(skew);
    const s2Level: HealthLevel =
      absSkew >= 80 ? 'err' : absSkew >= 40 ? 'warn' : 'ok';
    const s2Text =
      s.gop_and_sync.av_skew_ms !== undefined
        ? `中枢 ${skew >= 0 ? '+' : ''}${skew.toFixed(1)}ms`
        : `中枢 GOP:${s.gop_and_sync.cached_gops}`;

    const { players, windows } = subscriptionCounts(s.topology.subscribers);
    const { latencyMs, latencyKey, lossPct, freezeMs, sendFailures, troubleKey } = downstreamHealth(streamSessions);
    const failures = s.topology.subscribers.reduce((sum, sub) => sum + sub.send_failures, sendFailures);
    // Pipeline latency includes deliberate batching and mux hold time. A
    // single fixed threshold cannot prove a blocked subscriber.
    const s3Level: HealthLevel = failures > 0 ? 'err' : latencyMs === undefined ? 'idle' : 'ok';
    const s3Text = failures > 0 ? `投递失败 ${failures} 次`
      : latencyMs === undefined ? '管线 暂无时延数据' : `管线 ${latencyMs.toFixed(1)}ms`;

    const s4Level: HealthLevel = (freezeMs ?? 0) > 0 || (lossPct ?? 0) >= 5 ? 'err'
      : (lossPct ?? 0) >= 1 ? 'warn' : freezeMs === undefined && lossPct === undefined ? 'idle' : 'ok';
    const s4Text = freezeMs ? `视频停顿 ${freezeMs}ms`
      : lossPct !== undefined ? `拉流 ${lossPct.toFixed(1)}% 丢包`
      : freezeMs !== undefined ? '视频推进正常'
      : players ? '拉流 暂无质量数据' : '无直连拉流';
    const destinations = `${players} 路直连拉流 · ${windows} 个打包器`;
    let verdict = `1 路 ${s.topology.publisher.protocol.toUpperCase()} 推流 → ${destinations}`;
    let verdictLevel: HealthLevel = [s1Level, s3Level, s4Level].includes('idle') ? 'idle' : s3Level;
    if (s1Level === 'err') {
      verdict = `异常：上游推流冻结或高丢包，下游有 ${destinations}`;
      verdictLevel = 'err';
    } else if (s2Level === 'err') {
      verdict = `异常：中枢音画偏移过大 (${skew.toFixed(0)}ms)`;
      verdictLevel = 'err';
    } else if (s3Level === 'err') {
      verdict = `下游有已记录的投递失败`;
      verdictLevel = 'err';
    } else if (s4Level === 'err' || s4Level === 'warn') {
      verdict = `下游观测到丢包或视频停顿`;
      verdictLevel = s4Level;
    }

    return {
      s1: {
        level: s1Level,
        text: s1Text,
        targetKey: pubNode ? `${pubNode.meta.kind}:${pubNode.meta.key}` : `stream:${s.app}/${s.stream_name}`,
      },
      s2: {
        level: s2Level,
        text: s2Text,
        targetKey: `stream:${s.app}/${s.stream_name}`,
      },
      s3: {
        level: s3Level,
        text: s3Text,
        targetKey: latencyKey ?? `stream:${s.app}/${s.stream_name}`,
      },
      s4: {
        level: s4Level,
        text: s4Text,
        targetKey: troubleKey,
      },
      verdict,
      verdictLevel,
    };
  }, [streamReport, streamSessions]);

  const vc = streamReport?.snapshot.video_config;
  const ac = streamReport?.snapshot.audio_config;

  return (
    <div className="px-3.5 py-2 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-wrap items-center justify-between gap-2.5 shrink-0">
      <div className="flex items-center gap-2 min-w-0">
        <span className="px-2 py-0.5 rounded bg-zinc-900 border border-zinc-700 text-xs font-semibold text-zinc-100 mono-num">
          {app}/{stream}
        </span>
        {vc && (
          <span className="text-xs text-zinc-400 mono-num hidden xl:inline">
            {vc.codec} {videoSize(vc)}
            {ac ? ` · ${ac.codec}` : ''}
          </span>
        )}
      </div>

      {/* 4-Stage Pipeline */}
      <div className="flex flex-wrap items-center gap-1.5 text-xs mono-num">
        {[diagnosis.s1, diagnosis.s2, diagnosis.s3, diagnosis.s4].map((st, idx) => (
          <div key={idx} className="flex items-center gap-1.5">
            {idx > 0 && <span className="text-zinc-600">→</span>}
            <button
              onClick={() => st.targetKey && setSelectedNodeKey(st.targetKey)}
              className={cn(
                'px-2.5 py-1 rounded border flex items-center gap-1.5 transition cursor-pointer',
                pillClass(st.level),
              )}
            >
              <span>●</span>
              <span>{st.text}</span>
            </button>
          </div>
        ))}
      </div>

      <div className="flex items-center gap-2.5">
        <span
          className={cn(
            'text-xs font-medium hidden md:inline',
            diagnosis.verdictLevel === 'err'
              ? 'text-rose-400'
              : diagnosis.verdictLevel === 'warn'
                ? 'text-amber-300'
                : diagnosis.verdictLevel === 'ok'
                  ? 'text-emerald-400'
                  : 'text-zinc-400',
          )}
        >
          {diagnosis.verdict}
        </span>
        <Button
          size="xs"
          variant="outline"
          onClick={() =>
            openDrawer({
              app,
              stream,
              initialMode: streamReport?.lifecycle.state === 'active' ? 'play' : 'whip',
            })
          }
        >
          <Plus className="w-3 h-3" />
          <span>{streamReport?.lifecycle.state === 'active' ? '新增拉流' : '发起推流'}</span>
        </Button>
      </div>
    </div>
  );
}
