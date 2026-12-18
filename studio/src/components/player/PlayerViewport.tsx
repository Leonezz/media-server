import { useEffect, useMemo, useRef, useState } from 'react';
import { Play, Square } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { cn } from '@/lib/utils';
import { PLAYBACK, type PlaybackOptions, type PlayProto } from '@/core/media/media-request';
import { useStudioStore } from '@/core/store';
import type { WebRtcSessionSnapshot } from '@/types/observability';
import {
  getOrCreateSession,
  mountPreview,
  selectPersistentWhepLayer,
  startPersistentSession,
  stopPersistentSession,
  type ViewportSnapshot,
} from './player-registry';

export interface PlayerViewportProps {
  httpBaseUrl: string;
  app: string;
  stream: string;
  protocol: PlayProto;
  playback?: PlaybackOptions;
  preferredVideoCodec?: string;
  unsupportedHint?: string;
  showHud: boolean;
  muted: boolean;
  autoStartNonce: number;
  onStateChange?: (protocol: PlayProto, snap: ViewportSnapshot) => void;
}

export function PlayerViewport({
  httpBaseUrl,
  app,
  stream,
  protocol,
  playback,
  preferredVideoCodec,
  unsupportedHint,
  showHud,
  muted,
  autoStartNonce,
  onStateChange,
}: PlayerViewportProps) {
  const slotRef = useRef<HTMLDivElement | null>(null);
  const generation = useStudioStore((s) => s.generation);
  const revision = useStudioStore((s) => s.discoveryRevision);
  const sess = useMemo(
    () => getOrCreateSession(httpBaseUrl, protocol, app, stream),
    [httpBaseUrl, app, protocol, stream, generation, revision],
  );
  const [snap, setSnap] = useState<ViewportSnapshot>(() => sess.state);

  // Read the existing selection from telemetry. A DELETE used as a query
  // would reset an explicitly requested RID to automatic selection.
  const media = useStudioStore((state) => {
    const handle = sess.handle?.whep;
    if (!handle?.hasSimulcast) return undefined;
    const node = state.sessions.find((node) => node.meta.key === handle.sessionId);
    const snapshot = node?.snapshot as WebRtcSessionSnapshot | undefined;
    return snapshot?.media?.mode === 'whep_play' ? snapshot.media : undefined;
  });
  const layers = media?.available_layers ?? snap.simulcastLayers;
  const activeLayer = media?.active_layer ?? snap.activeLayer;

  // Subscribe to persistent session updates & mount/park its <video> element without stopping playback
  useEffect(() => {
    const slot = slotRef.current;
    if (slot) return mountPreview(sess, slot, () => setSnap(sess.state));
  }, [sess]);

  useEffect(() => {
    sess.videoEl.muted = muted;
  }, [muted, sess]);

  useEffect(() => {
    onStateChange?.(protocol, snap);
  }, [onStateChange, protocol, snap]);

  useEffect(() => {
    if (!unsupportedHint && useStudioStore.getState().takePlayRequest(autoStartNonce)) {
      void startPersistentSession(sess, { playback, preferredVideoCodec });
    }
  }, [
    autoStartNonce,
    playback,
    httpBaseUrl,
    preferredVideoCodec,
    sess,
    unsupportedHint,
  ]);

  const vuPctL = Math.max(0, Math.min(100, ((snap.vu[0] + 60) / 60) * 100));
  const vuPctR = Math.max(0, Math.min(100, ((snap.vu[1] + 60) / 60) * 100));
  const protoTitle = PLAYBACK[protocol].label;

  return (
    <div className="space-y-1.5 min-w-0">
      <div className="relative rounded-md overflow-hidden border border-zinc-800 bg-black w-full h-[clamp(110px,13vh,146px)] flex items-center justify-center">
        <div
          ref={slotRef}
          className={cn(
            'w-full h-full flex items-center justify-center',
            !snap.playing && 'opacity-0 pointer-events-none absolute inset-0',
          )}
        />

        <div className="absolute top-1.5 left-1.5 z-10 flex items-center gap-1">
          <div className="px-1.5 py-0.5 rounded bg-zinc-950/85 border border-zinc-800 text-[10px] mono-num font-semibold flex items-center gap-1.5 pointer-events-none">
            <span
              className={cn(
                'w-1.5 h-1.5 rounded-full',
                snap.playing
                  ? 'bg-emerald-400'
                  : snap.connecting
                    ? 'bg-amber-400 animate-pulse'
                    : 'bg-zinc-600',
              )}
            />
            <span
              className={
                protocol === 'whep'
                  ? 'text-sky-300'
                  : protocol === 'moq'
                    ? 'text-violet-300'
                    : 'text-teal-300'
              }
            >
              {protoTitle}
            </span>
          </div>

          {snap.playing && protocol === 'whep' && layers.length > 0 && (
            <div className="flex items-center gap-0.5 p-0.5 rounded bg-zinc-950/90 border border-zinc-800 text-[9px] mono-num">
              <button
                type="button"
                onClick={() => void selectPersistentWhepLayer(sess, null)}
                title="自动选最高活跃层 (DELETE /layer)"
                className={cn(
                  'px-1.5 py-0.2 rounded cursor-pointer transition-colors',
                  snap.selectedLayer === null
                    ? 'bg-sky-500/25 text-sky-200 font-semibold'
                    : 'text-zinc-400 hover:text-zinc-200',
                )}
              >
                {snap.selectedLayer === null && activeLayer
                  ? `Auto(${activeLayer})`
                  : 'Auto'}
              </button>
              {layers.map((rid) => (
                <button
                  key={rid}
                  type="button"
                  onClick={() => void selectPersistentWhepLayer(sess, rid)}
                  title={`切换至 ${rid} 层 (关键帧边界无缝切换)`}
                  className={cn(
                    'px-1.5 py-0.2 rounded cursor-pointer transition-colors',
                    snap.selectedLayer === rid
                      ? 'bg-sky-500/25 text-sky-200 font-semibold'
                      : 'text-zinc-400 hover:text-zinc-200',
                  )}
                >
                  {rid}
                </button>
              ))}
            </div>
          )}
        </div>

        {!snap.playing && (
          <div className="text-center px-3 py-2 space-y-2">
            {unsupportedHint ? (
              <div
                className="text-[11px] text-amber-300/90 max-w-xs leading-snug"
                title={unsupportedHint}
              >
                {unsupportedHint}
              </div>
            ) : snap.error ? (
              <div
                className="text-[11px] text-rose-400 mono-num max-w-xs line-clamp-2"
                title={snap.error}
              >
                {snap.error}
              </div>
            ) : (
              <div className="text-xs text-zinc-400">
                点击播放以 {protoTitle} 拉取实时画面
              </div>
            )}
            <Button
              size="sm"
              variant="primary"
              disabled={snap.connecting || Boolean(unsupportedHint)}
              onClick={() =>
                void startPersistentSession(sess, {
                  playback,
                  preferredVideoCodec,
                })
              }
            >
              <Play className="w-3.5 h-3.5" />
              <span>{snap.connecting ? `连接 ${protoTitle}…` : `播放 ${protoTitle}`}</span>
            </Button>
          </div>
        )}

        {(snap.playing || snap.connecting) && (
          <button
            onClick={() => void stopPersistentSession(sess)}
            title="停止该路播放"
            className="absolute bottom-1.5 right-1.5 px-2 py-0.5 rounded bg-zinc-950/85 border border-zinc-700 text-[11px] text-zinc-200 hover:bg-rose-500/20 hover:border-rose-500/50 flex items-center gap-1 cursor-pointer"
          >
            <Square className="w-3 h-3 text-rose-400" />
            <span>停止</span>
          </button>
        )}

        {snap.playing && showHud && (
          <div className="absolute bottom-1.5 left-1.5 px-1.5 py-1 rounded bg-black/75 backdrop-blur-xs border border-zinc-700/80 text-[10px] mono-num space-y-0.5 leading-tight text-zinc-200 pointer-events-none">
            <div>
              {snap.resLabel} {snap.renderFps != null && `@ ${snap.renderFps.toFixed(1)} fps`}
            </div>
            <div>
              {snap.startLabel}{' '}
              <span className="text-emerald-400">
                {snap.ttffMs !== null ? `${snap.ttffMs} ms` : '…'}
              </span>
            </div>
            <div>
              缓冲 {snap.bufferMs != null ? `${snap.bufferMs}ms` : '—'} · 丢 {snap.dropped ?? '—'}
            </div>
          </div>
        )}

        {snap.playing && protocol === 'whep' && !showHud && (
          <div className="absolute bottom-1.5 left-1.5 px-1.5 py-0.5 rounded bg-black/70 border border-zinc-800/80 flex items-center gap-1.5 text-[9px] mono-num text-zinc-400 pointer-events-none">
            <span>L</span>
            <div className="w-10 h-1 rounded bg-zinc-800 overflow-hidden">
              <div style={{ width: `${vuPctL}%` }} className="h-full bg-emerald-400 transition-all" />
            </div>
            <span>R</span>
            <div className="w-10 h-1 rounded bg-zinc-800 overflow-hidden">
              <div style={{ width: `${vuPctR}%` }} className="h-full bg-emerald-400 transition-all" />
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
