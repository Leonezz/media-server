import { deliveryFailures, packagerProfile } from '../../../domains/telemetry.ts';
import { frameAudioCodec } from '../../../core/media/audio-codec.ts';
import { formatBytes, shortId } from '../../../lib/utils.ts';
import type {
  CmafIngestSessionSnapshot, CmafPackagerSnapshot, HttpFmp4SessionSnapshot,
} from '@/types/observability';
import type { MilestoneStep } from './builders';
import type { ProtocolMilestoneContext } from './protocol-builders';

export function buildFragmentedMilestones(ctx: ProtocolMilestoneContext): MilestoneStep[] {
  const { report, t0, mergedEvents, isClosed } = ctx;
  const steps: MilestoneStep[] = [];
  const waiting = isClosed ? 'pending' : 'active';

  // Counters prove progress, but only instance-bound events supply a timestamp.
  function step(id: string, title: string, detail: string, status: MilestoneStep['status'], kind?: string) {
    const atUnixMs = kind ? mergedEvents.find((ev) => ev.kind === kind)?.timestamp_unix_ms : undefined;
    steps.push({ id, title, detail, status, atUnixMs, relMs: atUnixMs === undefined ? undefined : atUnixMs - t0 });
  }

  if (report.meta.kind === 'cmaf_packager_session') {
    const w = report.snapshot as CmafPackagerSnapshot;
    const { label, part, outputs } = packagerProfile(w);
    const connected = w.has_video !== undefined || w.has_audio !== undefined;
    step('window', `${label} 打包窗口`, `#${shortId(w.instance_id)} · ${w.tracks} · 层 ${w.selected_layer ?? w.layer ?? '自动'}`,
      connected ? 'done' : waiting, 'cmaf_packager.connected');
    step('init', w.segment_format === 'mpegts' ? '段内 PAT / PMT' : '初始化段', w.init_ready ? '可供读取' : '尚未生成',
      w.init_ready ? 'done' : waiting, 'cmaf_packager.init_ready');
    const fragments = part ? ` · ${w.parts_produced} 个${part}` : '';
    step('segments', '分片生产', `${w.segments_produced} 段${fragments} · ${formatBytes(w.bytes_produced)}`,
      w.segments_produced || w.parts_produced ? 'done' : waiting, 'cmaf_packager.segment_produced');
    const latest = part && w.latest_part ? ` · 最新${part} ${w.latest_part.msn}.${w.latest_part.part_index}` : '';
    step('range', '窗口序号', `起点 ${w.first_msn ?? '–'} · 最新完整段 ${w.latest_msn ?? '–'} · 当前 ${w.current_msn}${latest}`,
      w.first_msn !== undefined ? 'done' : waiting);
    for (const { protocol, label, data: d } of outputs) {
      const errors = deliveryFailures(d);
      step(protocol, `${label} 资源交付`,
        `${d.requests} 次请求 · 状态错误 ${d.request_errors} · 正文完成 ${d.completed} · 失败及超时 ${errors} · ${formatBytes(d.body_bytes)}`,
        d.request_errors || errors ? 'error' : d.completed ? 'done' : d.active_bodies ? 'active' : 'pending');
    }
    if (w.failed) {
      step('failed', '打包失败', w.failure_reason ?? '原因未记录', 'error', 'cmaf_packager.failed');
    } else if (w.ended) {
      step('ended', '分片生产结束', '窗口不再生成新分片', 'done', 'cmaf_packager.ended');
    }
  } else if (report.meta.kind === 'cmaf_ingest_session') {
    const s = report.snapshot as CmafIngestSessionSnapshot;
    step('publish', 'CMAF 发布', s.publication_id ? `${s.stream_id} · #${shortId(s.publication_id)}` : '尚未取得发布',
      s.publication_id ? 'done' : waiting, 'cmaf.connected');
    const audio = frameAudioCodec(s.audio_codec) ?? s.audio_codec;
    step('samples', '媒体样本入站', `视频 ${s.video_frames} · 音频 ${s.audio_frames}${audio ? ` (${audio})` : ''} · 接收 ${formatBytes(s.rx_bytes_total)}`,
      s.video_frames || s.audio_frames ? 'done' : waiting);
  } else {
    const s = report.snapshot as HttpFmp4SessionSnapshot;
    step('subscribe', 'HTTP-fMP4 订阅', `${s.stream_id} · #${shortId(s.subscribe_id)}`,
      s.subscribe_id ? 'done' : waiting, 'httpfmp4.connected');
    const codecs = [s.video_codec, frameAudioCodec(s.audio_codec) ?? s.audio_codec].filter(Boolean).join(' / ');
    step('init', '初始化段', s.init_sent ? `已输出${codecs ? ' · ' + codecs : ''}` : '尚未输出', s.init_sent ? 'done' : waiting);
    step('chunks', '封装输出', `${s.chunks_sent} 块 · ${formatBytes(s.tx_bytes_total)} · 通道关闭错误 ${s.channel_closed_errors}`,
      s.channel_closed_errors ? 'error' : s.chunks_sent ? 'done' : waiting);
  }
  if (report.lifecycle.state === 'closed') {
    const atUnixMs = report.lifecycle.closed_unix_ms;
    steps.push({
      id: 'closed', title: '节点关闭', detail: report.lifecycle.reason,
      status: 'done', atUnixMs, relMs: atUnixMs - t0,
    });
  }
  return steps;
}
