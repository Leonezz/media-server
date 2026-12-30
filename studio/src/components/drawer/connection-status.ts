import { belongsToPublication } from '../../domains/association.ts';
import { SEGMENT_PLAYBACK } from '../../core/media/media-request.ts';
import { deliveryFailures, domainFor, projectNode } from '../../domains/telemetry.ts';
import { formatBytes } from '../../lib/utils.ts';
import type {
  CmafIngestSessionSnapshot, CmafPackagerSnapshot, HttpFmp4SessionSnapshot,
  NodeReport, RtspSessionSnapshot, StreamSnapshot,
} from '@/types/observability';

// CLI commands are copied, not launched by Studio. The server has no ID for
// this invocation, so report only aggregate facts about the current publication.
export function protocolActivity(
  hint: string,
  stream: NodeReport<StreamSnapshot>,
  sessions: readonly NodeReport[],
): string | null {
  if (stream.lifecycle.state !== 'active') return null;
  const matching = (kind: string) => sessions.filter((node) =>
    node.meta.kind === kind && node.lifecycle.state === 'active' &&
    belongsToPublication(node, stream));

  const player = Object.entries(SEGMENT_PLAYBACK).find(([id]) => hint === `${id}_play`)?.[1];
  if (player) {
    const windows = matching('cmaf_packager_session').filter(node =>
      ((node.snapshot as CmafPackagerSnapshot).segment_format ?? 'cmaf') === player.format);
    if (!windows.length) return null;
    let requests = 0, bytes = 0, errors = 0, failures = 0, completed = 0;
    for (const node of windows) {
      const d = (node.snapshot as CmafPackagerSnapshot).delivery[player.delivery];
      requests += d.requests;
      bytes += d.body_bytes;
      errors += d.request_errors;
      failures += deliveryFailures(d);
      completed += d.completed;
    }
    return `${player.label} · ${windows.length} 个活跃窗口累计 ${requests} 次请求 · 正文完成 ${completed} · ${formatBytes(bytes)} · 状态错误 ${errors} · 失败及超时 ${failures}`;
  }
  if (hint === 'httpfmp4_play') {
    const pulls = matching('httpfmp4_session').map(n => n.snapshot as HttpFmp4SessionSnapshot);
    if (!pulls.length) return null;
    const chunks = pulls.reduce((sum, p) => sum + p.chunks_sent, 0);
    return `HTTP-fMP4 · ${pulls.length} 个拉流会话 · 已输出初始化段 ${pulls.filter(p => p.init_sent).length} 个 · 累计输出 ${chunks} 块`;
  }
  if (hint === 'cmaf_pub') {
    const ingest = matching('cmaf_ingest_session')[0]?.snapshot as CmafIngestSessionSnapshot | undefined;
    return ingest ? `CMAF 推流 · 累计接收视频 ${ingest.video_frames} 帧 · 音频 ${ingest.audio_frames} 帧` : null;
  }

  const protocol = hint === 'obs' ? 'rtmp' : hint.split('_')[0];
  const kind = `${protocol}_session`;
  const descriptor = domainFor(kind);
  if (descriptor?.category !== 'session') return null;
  const role = hint.endsWith('_play') ? 'play' : 'publish';
  const count = matching(kind).filter((node) => {
    const actual = projectNode(node).role;
    if (actual !== role && actual !== 'bidirectional') return false;
    if (protocol !== 'rtsp') return true;
    const transport = hint === 'rtsp_udp' ? 'udp' : 'tcp_interleaved';
    return (node.snapshot as RtspSessionSnapshot).tracks.some(t => t.transport.transport === transport &&
      (t.media.direction === 'play') === (role === 'play'));
  }).length;
  return count ? `${descriptor.label} · ${count} 个${role === 'play' ? '拉流' : '推流'}会话` : null;
}
