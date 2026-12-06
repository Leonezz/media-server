import { useState } from 'react';
import { ChevronDown, ChevronUp } from 'lucide-react';
import type { LocalWhipStatsSnapshot } from '@/types/observability';
import { cn, formatKbps } from '@/lib/utils';

export function LocalWhipPublisherPanel({
  stats,
  compact = false,
}: {
  stats: LocalWhipStatsSnapshot;
  compact?: boolean;
}) {
  const [showSdp, setShowSdp] = useState(false);

  const reason = stats.qualityLimitationReason || 'none';
  const reasonBadge =
    reason === 'none'
      ? {
          text: '无编码受限 (none)',
          cls: 'bg-emerald-500/15 text-emerald-300 border-emerald-500/30',
        }
      : reason === 'bandwidth'
        ? {
            text: '带宽受限 (bandwidth)',
            cls: 'bg-amber-500/20 text-amber-200 border-amber-500/40',
          }
        : reason === 'cpu'
          ? {
              text: 'CPU 受限 (cpu)',
              cls: 'bg-rose-500/20 text-rose-200 border-rose-500/40',
            }
          : {
              text: `受限 (${reason})`,
              cls: 'bg-amber-500/15 text-amber-300 border-amber-500/30',
            };

  const captureLow =
    typeof stats.captureFps === 'number' && stats.captureFps > 0 && stats.captureFps < 15;
  const downscaled =
    stats.captureWidth &&
    stats.encodedWidth &&
    (stats.encodedWidth < stats.captureWidth ||
      (stats.captureHeight && stats.encodedHeight && stats.encodedHeight < stats.captureHeight));

  const bwDur = stats.qualityLimitationDurations?.bandwidth ?? 0;
  const cpuDur = stats.qualityLimitationDurations?.cpu ?? 0;

  return (
    <div className="p-3 rounded-lg bg-sky-950/20 border border-sky-500/30 space-y-2.5 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <span className="font-semibold text-sky-300">本地推流端指标 (WebRTC getStats)</span>
          <span
            className={cn(
              'px-1.5 py-0.5 rounded text-[10px] border mono-num',
              stats.negotiatedTwcc
                ? 'bg-emerald-500/15 text-emerald-300 border-emerald-500/30'
                : 'bg-amber-500/15 text-amber-300 border-amber-500/30',
            )}
          >
            {stats.negotiatedTwcc ? 'TWCC 已启用' : 'TWCC 未协商'}
          </span>
        </div>
        <span className={cn('px-2 py-0.5 rounded border text-[11px] font-medium mono-num', reasonBadge.cls)}>
          {reasonBadge.text}
        </span>
      </div>

      {/* 4-Stage Client Pipeline */}
      <div className={cn('grid gap-2 mono-num', compact ? 'grid-cols-2' : 'grid-cols-2 sm:grid-cols-4')}>
        {/* 1. Capture Source */}
        <div className="p-2 rounded bg-zinc-950/90 border border-zinc-800/90 space-y-0.5">
          <div className="text-[10px] font-sans text-zinc-400">1. 采集源 (media-source)</div>
          <div className="text-zinc-100 font-semibold">
            {stats.captureWidth && stats.captureHeight
              ? `${stats.captureWidth}×${stats.captureHeight}`
              : '-'}
          </div>
          <div className={cn('text-[11px]', captureLow ? 'text-amber-300 font-semibold' : 'text-zinc-400')}>
            采集帧率: {stats.captureFps !== undefined ? `${stats.captureFps.toFixed(1)} fps` : '-'}
          </div>
        </div>

        {/* 2. GCC / BWE */}
        <div className="p-2 rounded bg-zinc-950/90 border border-zinc-800/90 space-y-0.5">
          <div className="text-[10px] font-sans text-zinc-400">2. GCC 带宽估计</div>
          <div className="text-emerald-300 font-semibold">
            {stats.availableOutgoingBitrateKbps !== undefined
              ? formatKbps(stats.availableOutgoingBitrateKbps)
              : '探测中…'}
          </div>
          <div className="text-[11px] text-zinc-400">
            上限 {formatKbps(stats.maxBitrateKbps)} · RTT{' '}
            {stats.rttMs !== undefined ? `${stats.rttMs.toFixed(1)}ms` : '-'}
          </div>
        </div>

        {/* 3. Encoder Target */}
        <div className="p-2 rounded bg-zinc-950/90 border border-zinc-800/90 space-y-0.5">
          <div className="text-[10px] font-sans text-zinc-400">3. 编码目标与耗时</div>
          <div className="text-sky-300 font-semibold">
            目标:{' '}
            {stats.targetBitrateKbps !== undefined ? formatKbps(stats.targetBitrateKbps) : '-'}
          </div>
          <div className="text-[11px] text-zinc-400 truncate" title={stats.encoderImplementation}>
            {stats.encoderImplementation ?? 'H264'} ·{' '}
            {stats.avgEncodeMs !== undefined ? `${stats.avgEncodeMs.toFixed(1)}ms/f` : '-'}
          </div>
        </div>

        {/* 4. Actual Output */}
        <div className="p-2 rounded bg-zinc-950/90 border border-zinc-800/90 space-y-0.5">
          <div className="text-[10px] font-sans text-zinc-400">4. 实际编码发出</div>
          <div className="text-zinc-100 font-semibold">
            V {formatKbps(stats.videoBitrateKbps)} · {stats.encodeFps.toFixed(1)} fps
          </div>
          <div className={cn('text-[11px]', downscaled ? 'text-amber-300' : 'text-zinc-400')}>
            {stats.encodedWidth && stats.encodedHeight
              ? `${stats.encodedWidth}×${stats.encodedHeight}`
              : '-'}
            {downscaled ? ' (已降分辨率)' : ''} · A {formatKbps(stats.audioBitrateKbps)}
          </div>
        </div>
      </div>

      {/* Diagnostic Hints + Counters */}
      <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] text-zinc-400 mono-num pt-0.5">
        <div>
          已编码 {stats.framesEncoded.toLocaleString()} 帧 (IDR: {stats.keyFramesEncoded}) · 收 PLI:{' '}
          {stats.pliCount} · 收 NACK: {stats.nackCount} (重传: {stats.retransmittedPacketsSent}) ·
          受限累计 BW {bwDur.toFixed(1)}s / CPU {cpuDur.toFixed(1)}s
        </div>
        {(stats.offerSdp || stats.answerSdp) && (
          <button
            type="button"
            onClick={() => setShowSdp((v) => !v)}
            className="text-sky-400 hover:text-sky-300 flex items-center gap-0.5 cursor-pointer font-sans"
          >
            <span>{showSdp ? '收起 SDP 信令原文' : '查看 SDP 信令原文'}</span>
            {showSdp ? <ChevronUp className="w-3.5 h-3.5" /> : <ChevronDown className="w-3.5 h-3.5" />}
          </button>
        )}
      </div>

      {captureLow && (
        <div className="px-2.5 py-1.5 rounded bg-amber-500/10 border border-amber-500/30 text-[11px] text-amber-200">
          诊断提示：本地采集源帧率仅 {stats.captureFps?.toFixed(1)} fps（低于常规 30 fps），通常由静态屏幕共享自动省流或后台标签页限频引起，编码输出码率会随之下降。
        </div>
      )}

      {showSdp && (
        <div className="grid grid-cols-1 md:grid-cols-2 gap-2 pt-1">
          <div className="space-y-1">
            <div className="text-[10px] text-zinc-400 font-semibold">Local Offer SDP</div>
            <pre className="p-2 rounded bg-zinc-950 border border-zinc-800 text-[10px] text-zinc-300 max-h-44 overflow-auto whitespace-pre-wrap break-all mono-num">
              {stats.offerSdp ?? '-'}
            </pre>
          </div>
          <div className="space-y-1">
            <div className="text-[10px] text-zinc-400 font-semibold">Remote Answer SDP</div>
            <pre className="p-2 rounded bg-zinc-950 border border-zinc-800 text-[10px] text-zinc-300 max-h-44 overflow-auto whitespace-pre-wrap break-all mono-num">
              {stats.answerSdp ?? '-'}
            </pre>
          </div>
        </div>
      )}
    </div>
  );
}
