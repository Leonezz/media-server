import { useEffect, useMemo } from 'react';
import type { NodeReport } from '@/types/observability';
import { projectNode, summarizeSessions } from '@/domains/telemetry';
import { AccessError, YamsApiClient } from './api-client';
import { requestErrorText } from './request-error';
import { ringSeriesStore } from './ring-series';
import { useStudioStore } from './store';

function recordNodeMetricsToRing(tsSec: number, node: NodeReport) {
  if (node.lifecycle.state !== 'active' || !node.snapshot) return;
  const entityKey = `${node.meta.kind}:${node.meta.key}`;

  const { metrics } = projectNode(node);
  if (!Object.keys(metrics).length) return;
  ringSeriesStore.bindInstance(entityKey, node.meta.instance_id);
  ringSeriesStore.record(entityKey, tsSec, metrics);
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
      const batch = new AbortController();
      const budget = AbortSignal.any([signal, batch.signal, AbortSignal.timeout(5000)]);
      try {
        const [overview, streams, sessions] = await Promise.all([
          client.fetchOverview(budget),
          client.fetchStreams(true, budget),
          client.fetchSessions(true, undefined, budget),
        ]);
        if (!current()) return;
        const tsSec = Date.now() / 1000;
        let totalInKbps = 0;
        let activeStreamsCount = 0;
        for (const s of streams) {
          recordNodeMetricsToRing(tsSec, s);
          if (s.lifecycle.state === 'active' && s.snapshot) {
            activeStreamsCount += 1;
            const snap = s.snapshot;
            totalInKbps += (snap.video_bitrate_kbps ?? 0) + (snap.audio_bitrate_kbps ?? 0);
          }
        }
        for (const session of sessions) recordNodeMetricsToRing(tsSec, session);
        ringSeriesStore.retainNodes([...streams, ...sessions]);
        const summary = summarizeSessions(overview, sessions);
        const http = overview?.http_delivery;
        ringSeriesStore.record('overview:global', tsSec, {
          in_kbps: totalInKbps,
          out_kbps: summary.outKbps,
          hls_kbps: http?.hls.body_kbps,
          dash_kbps: http?.dash.body_kbps,
          httpfmp4_kbps: http?.httpfmp4.body_kbps,
          active_windows: summary.windows,
          active_streams: activeStreamsCount,
          active_sessions: summary.sessionCount,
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
          useStudioStore.getState().setSnapshotError(requestErrorText('snapshot', err));
        }
      } finally {
        batch.abort();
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
