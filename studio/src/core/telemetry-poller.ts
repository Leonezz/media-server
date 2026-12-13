import { useEffect, useMemo } from 'react';
import type {
  HttpFlvSessionSnapshot,
  MoqSessionSnapshot,
  NodeReport,
  RtmpSessionSnapshot,
  RtspSessionSnapshot,
  StreamSnapshot,
  StunServerSnapshot,
  TurnAllocationSnapshot,
  TurnClientSnapshot,
  WebRtcSessionSnapshot,
} from '@/types/observability';
import { AccessError, YamsApiClient } from './api-client';
import { ringSeriesStore } from './ring-series';
import { useStudioStore } from './store';

function recordNodeMetricsToRing(tsSec: number, node: NodeReport) {
  if (node.lifecycle.state !== 'active' || !node.snapshot) return;
  const entityKey = `${node.meta.kind}:${node.meta.key}`;

  ringSeriesStore.bindInstance(entityKey, node.meta.instance_id);
  switch (node.meta.kind) {
    case 'stream': {
      const s = node.snapshot as StreamSnapshot;
      ringSeriesStore.record(entityKey, tsSec, {
        video_bitrate_kbps: s.video_bitrate_kbps,
        video_fps: s.video_fps,
        audio_bitrate_kbps: s.audio_bitrate_kbps,
        audio_fps: s.audio_fps,
        av_skew_ms: s.gop_and_sync?.av_skew_ms ?? 0,
        mix_queue_len: s.gop_and_sync?.mix_queue_len ?? 0,
        ingest_queue_len: s.gop_and_sync?.ingest_queue_len ?? 0,
        sub_queue_max: s.gop_and_sync?.subscriber_queue_max_backlog ?? 0,
        gop_ms: s.gop_and_sync?.current_gop_duration_ms ?? 0,
        freeze_ms: s.ingest_stall?.current_freeze_ms ?? 0,
      });
      break;
    }
    case 'webrtc_session': {
      const w = node.snapshot as WebRtcSessionSnapshot;
      const stunRttMs =
        w.ice.stun_rtt && w.ice.stun_rtt.count > 0 ? w.ice.stun_rtt.avg_ms : 0;
      if (w.media.mode === 'whip_publish') {
        const vTrack = w.media.tracks[0];
        const aTrack = w.media.tracks[1];
        ringSeriesStore.record(entityKey, tsSec, {
          bitrate_kbps: w.media.rx_bitrate_kbps,
          video_kbps: vTrack?.bitrate_kbps ?? 0,
          audio_kbps: aTrack?.bitrate_kbps ?? 0,
          loss_pct: (vTrack?.fraction_lost ?? 0) * 100,
          jitter_ms: vTrack?.jitter_ms ?? 0,
          rtt_ms: stunRttMs,
          latency_ms: w.ice.bind_latency_ms ?? 0,
          avg_latency_ms: w.ice.bind_latency_ms ?? 0,
          consent_age_ms: w.ice.consent_age_ms ?? 0,
          freeze_ms: 0,
        });
      } else {
        const vTrack = w.media.tracks[0];
        ringSeriesStore.record(entityKey, tsSec, {
          bitrate_kbps: w.media.tx_bitrate_kbps,
          loss_pct: (vTrack?.peer_reported_fraction_lost ?? 0) * 100,
          jitter_ms: 0,
          rtt_ms: vTrack?.rtt_ms ?? stunRttMs,
          latency_ms: w.media.pipeline_latency.p95_ms,
          avg_latency_ms: w.media.pipeline_latency.avg_ms,
          consent_age_ms: w.ice.consent_age_ms ?? 0,
          freeze_ms: w.media.delivery_stall.current_freeze_ms,
        });
      }
      break;
    }
    case 'rtsp_session': {
      const r = node.snapshot as RtspSessionSnapshot;
      let totalKbps = 0;
      let latencyMs = 0;
      let lossPct = 0;
      let freezeMs = 0;
      for (const t of r.tracks) {
        if (t.media.direction === 'record') {
          totalKbps += t.media.rtp?.bitrate_kbps ?? 0;
          lossPct = Math.max(lossPct, (t.media.rtp?.fraction_lost ?? 0) * 100);
        } else {
          totalKbps += t.media.rtp?.bitrate_kbps ?? 0;
          latencyMs = Math.max(latencyMs, t.media.pipeline_latency.p95_ms);
          lossPct = Math.max(lossPct, (t.media.rtp?.peer_reported_fraction_lost ?? 0) * 100);
          freezeMs = Math.max(freezeMs, t.media.delivery_stall.current_freeze_ms);
        }
      }
      ringSeriesStore.record(entityKey, tsSec, {
        bitrate_kbps: totalKbps,
        loss_pct: lossPct,
        latency_ms: latencyMs,
        freeze_ms: freezeMs,
      });
      break;
    }
    case 'rtmp_session': {
      const m = node.snapshot as RtmpSessionSnapshot;
      const isPlay = m.mode.mode === 'play';
      ringSeriesStore.record(entityKey, tsSec, {
        bitrate_kbps: isPlay ? m.io_tx_kbps : m.io_rx_kbps,
        fps:
          m.mode.mode === 'publish'
            ? m.mode.video_fps_rx
            : m.mode.mode === 'play'
              ? m.mode.video_fps_tx
              : 0,
        latency_ms: m.mode.mode === 'play' ? m.mode.pipeline_latency.p95_ms : 0,
        freeze_ms: m.mode.mode === 'play' ? m.mode.delivery_stall.current_freeze_ms : 0,
      });
      break;
    }
    case 'httpflv_session': {
      const f = node.snapshot as HttpFlvSessionSnapshot;
      ringSeriesStore.record(entityKey, tsSec, {
        bitrate_kbps: f.tx_bitrate_kbps,
        latency_ms: f.pipeline_latency.p95_ms,
        freeze_ms: f.delivery_stall.current_freeze_ms,
      });
      break;
    }
    case 'turn_allocation': {
      const t = node.snapshot as TurnAllocationSnapshot;
      ringSeriesStore.record(entityKey, tsSec, {
        bitrate_kbps:
          t.client_to_peer_channel_kbps + t.client_to_peer_send_kbps + t.peer_to_client_kbps,
        dropped_unauthorized: t.dropped_unauthorized_peer,
      });
      break;
    }
    case 'turn_client': {
      const tc = node.snapshot as TurnClientSnapshot;
      ringSeriesStore.record(entityKey, tsSec, {
        bitrate_kbps: tc.tx_kbps + tc.rx_kbps,
        rtt_ms: tc.stun_rtt.avg_ms,
      });
      break;
    }
    case 'stun_server': {
      const st = node.snapshot as StunServerSnapshot;
      ringSeriesStore.record(entityKey, tsSec, {
        bitrate_kbps: st.rx_kbps + st.tx_kbps,
        binding_ok: st.binding_ok,
      });
      break;
    }
  }
}

export function useActiveApiClient(): YamsApiClient {
  const targets = useStudioStore((s) => s.targets);
  const activeTargetId = useStudioStore((s) => s.activeTargetId);
  const activeTarget = useMemo(
    () => targets.find((t) => t.id === activeTargetId) ?? targets[0],
    [targets, activeTargetId],
  );
  const token = useStudioStore((s) => s.managementToken);
  return useMemo(() => new YamsApiClient(activeTarget.httpBaseUrl, token), [activeTarget.httpBaseUrl, token]);
}

export function useTelemetryCoordinator(): void {
  const client = useActiveApiClient();
  const focusedStreamKey = useStudioStore((s) => s.focusedStreamKey);
  const setServerInfo = useStudioStore((s) => s.setServerInfo);
  const setSseStatus = useStudioStore((s) => s.setSseStatus);
  const ingestSnapshotBatch = useStudioStore((s) => s.ingestSnapshotBatch);
  const accessDenied = useStudioStore((s) => s.accessDenied);
  const generation = useStudioStore((s) => s.generation);
  const applyEventPage = useStudioStore((s) => s.applyEventPage);

  const discoveryRevision = useStudioStore((s) => s.discoveryRevision);

  // Discovery may be unavailable during startup or restricted by the policy.
  // Refresh rotating endpoints independently of snapshot and event delivery.
  useEffect(() => {
    if (accessDenied) return;
    const controller = new AbortController();
    let timer: number | undefined;
    const current = () => !controller.signal.aborted &&
      generation === useStudioStore.getState().generation &&
      discoveryRevision === useStudioStore.getState().discoveryRevision;
    const refresh = async () => {
      let delay = 15000;
      try {
        const info = await client.fetchServerInfo(AbortSignal.any([controller.signal, AbortSignal.timeout(5000)]));
        if (current()) setServerInfo(info);
      } catch (error) {
        if (!current()) return;
        if (error instanceof AccessError && error.status === 401) {
          useStudioStore.getState().revokeAccess(generation, 401);
          return;
        }
        // An authorization change invalidates discovery. A transport failure
        // leaves the last snapshot in place until the next successful refresh.
        if (error instanceof AccessError) setServerInfo(null);
        else delay = 2000;
      }
      if (current()) timer = window.setTimeout(refresh, delay);
    };
    void refresh();
    return () => { controller.abort(); window.clearTimeout(timer); };
  }, [client, generation, discoveryRevision, accessDenied, setServerInfo]);

  // Adaptive snapshot polling (600ms when focused on a stream, 1000ms otherwise)
  useEffect(() => {
    if (accessDenied) return;
    const controller = new AbortController();
    const { signal } = controller;
    const current = () => !signal.aborted && generation === useStudioStore.getState().generation &&
      discoveryRevision === useStudioStore.getState().discoveryRevision;
    const intervalMs = focusedStreamKey ? 600 : 1000;
    let polling = false;
    const pollOnce = async () => {
      if (polling || !current()) return;
      polling = true;
      try {
        const [overview, streams, sessions] = await Promise.all([
          client.fetchOverview(signal),
          client.fetchStreams(true, signal),
          client.fetchSessions(true, undefined, signal),
        ]);
        if (!current()) return;
        const tsSec = Date.now() / 1000;
        let totalInKbps = 0;
        let activeStreamsCount = 0;
        for (const s of streams) {
          recordNodeMetricsToRing(tsSec, s);
          if (s.lifecycle.state === 'active') {
            activeStreamsCount += 1;
            const snap = s.snapshot as StreamSnapshot;
            totalInKbps += (snap.video_bitrate_kbps ?? 0) + (snap.audio_bitrate_kbps ?? 0);
          }
        }
        let totalOutKbps = 0;
        let activeSessionsCount = 0;
        for (const sess of sessions) {
          recordNodeMetricsToRing(tsSec, sess);
          if (sess.lifecycle.state === 'active') {
            if (sess.meta.kind !== 'stun_server') {
              activeSessionsCount += 1;
            }
            if (sess.meta.kind === 'webrtc_session') {
              const w = sess.snapshot as WebRtcSessionSnapshot;
              if (w.media.mode === 'whep_play') totalOutKbps += w.media.tx_bitrate_kbps;
            } else if (sess.meta.kind === 'moq_session') {
              totalOutKbps += (sess.snapshot as MoqSessionSnapshot).tx_bitrate_kbps ?? 0;
            } else if (sess.meta.kind === 'httpflv_session') {
              totalOutKbps += (sess.snapshot as HttpFlvSessionSnapshot).tx_bitrate_kbps;
            } else if (sess.meta.kind === 'rtmp_session') {
              const m = sess.snapshot as RtmpSessionSnapshot;
              if (m.mode.mode === 'play') totalOutKbps += m.io_tx_kbps;
            } else if (sess.meta.kind === 'rtsp_session') {
              const r = sess.snapshot as RtspSessionSnapshot;
              for (const t of r.tracks) {
                if (t.media.direction === 'play') totalOutKbps += t.media.rtp?.bitrate_kbps ?? 0;
              }
            }
          }
        }
        ringSeriesStore.record('overview:global', tsSec, {
          in_kbps: totalInKbps,
          out_kbps: totalOutKbps,
          active_streams: activeStreamsCount,
          active_sessions: activeSessionsCount,
          cpu_total_pct: overview?.cpu?.total_cpu_pct ?? null,
          cpu_user_pct: overview?.cpu?.user_cpu_pct ?? null,
          cpu_sys_pct: overview?.cpu?.system_cpu_pct ?? null,
          cpu_norm_pct: overview?.cpu?.normalized_cpu_pct ?? null,
          rss_mb: overview?.cpu ? overview.cpu.rss_bytes / (1024 * 1024) : null,
        });
        ringSeriesStore.notifyTick();
        ingestSnapshotBatch({ overview, streams: streams.filter((s) => s.snapshot), sessions: sessions.filter((s) => s.snapshot) });
      } catch (err) {
        if (!current()) return;
        if (err instanceof AccessError) {
          useStudioStore.getState().revokeAccess(generation, err.status);
          controller.abort();
        } else {
          useStudioStore.getState().setSnapshotError(String(err));
        }
      } finally {
        polling = false;
      }
    };

    void pollOnce();
    const timer = window.setInterval(() => void pollOnce(), intervalMs);
    return () => { controller.abort(); window.clearInterval(timer); };
  }, [client, generation, discoveryRevision, accessDenied, focusedStreamKey, ingestSnapshotBatch]);

  // One stream owns bootstrap and resume. Commit the cursor only with a complete batch.
  useEffect(() => {
    if (accessDenied) return;
    const controller = new AbortController();
    const { signal } = controller;
    const current = () => !signal.aborted && generation === useStudioStore.getState().generation;
    let retry: number | undefined;

    const connect = async () => {
      if (!current()) return;
      setSseStatus('connecting');
      let cursor = useStudioStore.getState().eventCursor;
      try {
        await client.subscribeEvents(cursor, signal, (page) => {
          if (!current()) return;
          if (page.status === 'reset') ringSeriesStore.clear();
          applyEventPage(generation, cursor, page);
          cursor = page.cursor;
          setSseStatus('connected');
        });
      } catch (err) {
        if (!current()) return;
        if (err instanceof AccessError) {
          useStudioStore.getState().revokeAccess(generation, err.status);
          return;
        }
      }
      if (!current()) return;
      setSseStatus('disconnected');
      retry = window.setTimeout(connect, 2000);
    };

    void connect();
    return () => { controller.abort(); if (retry !== undefined) window.clearTimeout(retry); };
  }, [client, generation, accessDenied, applyEventPage, setSseStatus]);
}
