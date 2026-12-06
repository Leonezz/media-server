import { useMemo } from 'react';
import { Plus } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { useStudioStore } from '@/core/store';
import { cn } from '@/lib/utils';
import type {
  HttpFlvSessionSnapshot,
  NodeReport,
  RtmpSessionSnapshot,
  RtspSessionSnapshot,
  StreamSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';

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
      return {
        s1: { level: 'idle' as HealthLevel, text: '推流 待命', targetKey: null as string | null },
        s2: { level: 'idle' as HealthLevel, text: '中枢 待命', targetKey: null as string | null },
        s3: { level: 'idle' as HealthLevel, text: '转发 -', targetKey: null as string | null },
        s4: { level: 'idle' as HealthLevel, text: '拉流 0 路', targetKey: null as string | null },
        verdict: '待命：当前流尚未发布，点击右侧「推流 / 拉流」即可开播',
        verdictLevel: 'idle' as HealthLevel,
      };
    }

    const s = streamReport.snapshot;
    const pubSessId = s.topology.publisher.session_id;
    const pubNode = pubSessId ? streamSessions.find((n) => n.meta.key === pubSessId) : undefined;

    // 1. Ingest Beat
    let ingressLoss = 0;
    if (pubNode?.meta.kind === 'webrtc_session') {
      const ws = pubNode.snapshot as WebRtcSessionSnapshot;
      if (ws.media.mode === 'whip_publish') {
        ingressLoss = Math.max(0, ...ws.media.tracks.map((t) => t.fraction_lost * 100));
      }
    }
    const freezeIn = s.ingest_stall.current_freeze_ms;
    const stallRatio = s.ingest_stall.stall_ratio_60s;
    const s1Level: HealthLevel =
      freezeIn > 0 || ingressLoss > 3
        ? 'err'
        : stallRatio >= 0.01 || ingressLoss >= 1
          ? 'warn'
          : 'ok';
    const s1Text =
      freezeIn > 0 ? `推流 冻结 ${freezeIn}ms` : `推流 ${s.video_fps.toFixed(1)}fps`;

    // 2. Hub Sync & GOP
    const skew = s.gop_and_sync.av_skew_ms ?? 0;
    const absSkew = Math.abs(skew);
    const s2Level: HealthLevel =
      absSkew >= 80 ? 'err' : absSkew >= 40 ? 'warn' : 'ok';
    const s2Text =
      s.gop_and_sync.av_skew_ms !== undefined
        ? `中枢 ${skew >= 0 ? '+' : ''}${skew.toFixed(1)}ms`
        : `中枢 GOP:${s.gop_and_sync.cached_gops}`;

    // 3. Fan-out Pipeline & 4. Egress Recovery
    let maxLast = 0;
    let maxP95 = 0;
    let totalSendFail = s.topology.subscribers.reduce((acc, sub) => acc + sub.send_failures, 0);
    let worstPlayFreeze = 0;
    let worstPlayLoss = 0;
    let troubledPlayNodeKey: string | null = null;

    for (const n of streamSessions) {
      if (n.lifecycle.state !== 'active' || n.meta.key === pubSessId) continue;
      const nKey = `${n.meta.kind}:${n.meta.key}`;
      if (n.meta.kind === 'webrtc_session') {
        const ws = n.snapshot as WebRtcSessionSnapshot;
        if (ws.media.mode === 'whep_play') {
          maxLast = Math.max(maxLast, ws.media.pipeline_latency.last_ms);
          maxP95 = Math.max(maxP95, ws.media.pipeline_latency.p95_ms);
          const fz = ws.media.delivery_stall.current_freeze_ms;
          const ls = Math.max(
            0,
            ...ws.media.tracks.map((t) => (t.peer_reported_fraction_lost ?? 0) * 100),
          );
          if (fz > worstPlayFreeze || ls > worstPlayLoss) {
            worstPlayFreeze = Math.max(worstPlayFreeze, fz);
            worstPlayLoss = Math.max(worstPlayLoss, ls);
            if (fz > 0 || ls >= 1) troubledPlayNodeKey = nKey;
          }
        }
      } else if (n.meta.kind === 'httpflv_session') {
        const fs = n.snapshot as HttpFlvSessionSnapshot;
        maxLast = Math.max(maxLast, fs.pipeline_latency.last_ms);
        maxP95 = Math.max(maxP95, fs.pipeline_latency.p95_ms);
        totalSendFail += fs.channel_closed_errors;
        if (fs.delivery_stall.current_freeze_ms > worstPlayFreeze) {
          worstPlayFreeze = fs.delivery_stall.current_freeze_ms;
          troubledPlayNodeKey = nKey;
        }
      } else if (n.meta.kind === 'rtmp_session') {
        const ms = n.snapshot as RtmpSessionSnapshot;
        if (ms.mode.mode === 'play') {
          maxLast = Math.max(maxLast, ms.mode.pipeline_latency.last_ms);
          maxP95 = Math.max(maxP95, ms.mode.pipeline_latency.p95_ms);
          if (ms.mode.delivery_stall.current_freeze_ms > worstPlayFreeze) {
            worstPlayFreeze = ms.mode.delivery_stall.current_freeze_ms;
            troubledPlayNodeKey = nKey;
          }
        }
      } else if (n.meta.kind === 'rtsp_session') {
        const rs = n.snapshot as RtspSessionSnapshot;
        for (const tr of rs.tracks) {
          if (tr.media.direction === 'play') {
            if (tr.media_type.toLowerCase() === 'video') {
              maxLast = Math.max(maxLast, tr.media.pipeline_latency.last_ms);
              maxP95 = Math.max(maxP95, tr.media.pipeline_latency.p95_ms);
            }
            const ls = (tr.media.rtp?.peer_reported_fraction_lost ?? 0) * 100;
            if (tr.media.delivery_stall.current_freeze_ms > worstPlayFreeze || ls > worstPlayLoss) {
              worstPlayFreeze = Math.max(worstPlayFreeze, tr.media.delivery_stall.current_freeze_ms);
              worstPlayLoss = Math.max(worstPlayLoss, ls);
              if (worstPlayFreeze > 0 || ls >= 1) troubledPlayNodeKey = nKey;
            }
          }
        }
      }
    }

    const subCount = s.topology.subscribers.length;
    const s3Level: HealthLevel =
      subCount === 0
        ? 'idle'
        : maxLast >= 80 || totalSendFail > 0
          ? 'err'
          : maxLast >= 25
            ? 'warn'
            : 'ok';
    const s3Text =
      subCount === 0 ? '转发 无订阅' : `转发 ${maxLast.toFixed(1)}ms`;

    const s4Level: HealthLevel =
      subCount === 0
        ? 'idle'
        : worstPlayFreeze > 0 || worstPlayLoss >= 5
          ? 'err'
          : worstPlayLoss >= 1
            ? 'warn'
            : 'ok';
    const s4Text =
      subCount === 0
        ? '拉流 0 路'
        : worstPlayFreeze > 0
          ? `拉流 冻结 ${worstPlayFreeze}ms`
          : `拉流 ${worstPlayLoss.toFixed(1)}% 丢包`;

    let verdict = `正常：1 路 ${s.topology.publisher.protocol.toUpperCase()} 推流 → ${subCount} 路拉流`;
    let verdictLevel: HealthLevel = 'ok';
    if (s1Level === 'err') {
      verdict = `异常：上游推流冻结或高丢包，影响全部 ${subCount} 路下游订阅`;
      verdictLevel = 'err';
    } else if (s2Level === 'err') {
      verdict = `异常：中枢音画偏移过大 (${skew.toFixed(0)}ms)`;
      verdictLevel = 'err';
    } else if (s3Level === 'err') {
      verdict = `异常：服务端转发延迟升高或发送通道阻塞`;
      verdictLevel = 'err';
    } else if (s4Level === 'err' || s4Level === 'warn') {
      verdict = `局部波动：推流源正常，单路拉流发生丢包/卡顿`;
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
        targetKey: troubledPlayNodeKey ?? `stream:${s.app}/${s.stream_name}`,
      },
      s4: {
        level: s4Level,
        text: s4Text,
        targetKey: troubledPlayNodeKey,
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
            {vc.codec} {vc.width}×{vc.height}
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
