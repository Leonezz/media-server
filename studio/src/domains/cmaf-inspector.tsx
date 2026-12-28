import type {
  CmafIngestSessionSnapshot, CmafPackagerSnapshot, DeliverySnapshot, HttpFmp4SessionSnapshot,
  HttpOutputs, NodeReport,
} from '@/types/observability';
import { HTTP_PLAYBACK } from '@/core/media/media-request';
import { LatencyCard, StallBar } from '@/components/shared/TelemetryWidgets';
import { cn, formatBytes, formatKbps } from '@/lib/utils';
import { deliveryFailures, packagerProfile } from './telemetry';

// HTTP delivery counters aggregate all packaging profiles of each protocol.
const outputKeys = ['httpflv', 'httpfmp4', 'hls', 'dash'] as const satisfies readonly (keyof HttpOutputs)[];

function Facts({ rows }: { rows: [string, string | number | undefined][] }) {
  return (
    <dl className="grid grid-cols-2 sm:grid-cols-3 gap-2 text-xs">
      {rows.map(([label, value]) => (
        <div key={label} className="min-w-0 rounded-lg border border-zinc-800 bg-zinc-950/70 p-2.5">
          <dt className="mb-1 text-[11px] text-zinc-400">{label}</dt>
          <dd className="mono-num break-all leading-relaxed text-zinc-100">
            {typeof value === 'number' ? value.toLocaleString() : value ?? '暂无数据'}
          </dd>
        </div>
      ))}
    </dl>
  );
}

function DeliveryRow({ label, data: d }: { label: string; data: DeliverySnapshot }) {
  const failures = deliveryFailures(d);
  return (
    <tr className="border-t border-zinc-800/80 text-right mono-num text-zinc-200">
      <th scope="row" className="p-2 text-left font-medium">{label}</th>
      <td>{d.requests.toLocaleString()}</td>
      <td>{d.cancelled_before_headers}</td>
      <td>{d.active_bodies}</td>
      <td className="text-sky-300">{formatKbps(d.body_kbps)}</td>
      <td>{formatBytes(d.body_bytes)}</td>
      <td>{d.first_byte.count ? d.first_byte.p95_ms.toFixed(1) + ' ms' : '—'}</td>
      <td>{d.completed}</td>
      <td className={cn(d.request_errors > 0 && 'text-amber-300')}>{d.request_errors}</td>
      <td className={cn(failures > 0 && 'text-rose-300')}>{d.failed} / {d.timed_out}</td>
      <td>{d.dropped}</td>
      <td className="pr-2">{d.grant_expired} / {d.shutdown}</td>
    </tr>
  );
}

export function DeliveryTable({ outputs, windowOnly = false }: {
  outputs: Partial<HttpOutputs>;
  windowOnly?: boolean;
}) {
  return (
    <div className="min-w-0 text-[11px] text-zinc-400">
      <div className="overflow-x-auto">
        <table className="w-full whitespace-nowrap text-right [&_td]:pl-3 [&_th]:py-2 [&_th]:pl-3">
          <caption className="sr-only">{windowOnly ? '当前窗口的资源响应' : '全服 HTTP 媒体响应'}</caption>
          <thead><tr>
            <th className="text-left">协议</th>
            <th>请求数</th><th>响应前取消</th><th>传输中</th><th>正文速率</th><th>累计正文</th><th>首块 P95</th>
            <th>已完成</th><th>非 2xx</th><th>失败 / 超时</th><th>提前释放</th>
            <th className="pr-2">过期 / 关停</th>
          </tr></thead>
          <tbody>
            {outputKeys.map(key => {
              const data = outputs[key];
              return data && <DeliveryRow key={key} label={HTTP_PLAYBACK[key].label} data={data} />;
            })}
          </tbody>
        </table>
      </div>
      <p className="mt-1.5 leading-relaxed">
        {windowOnly ? '仅统计绑定此窗口的请求，顶层清单计入全服。' : '包含清单、初始化段和媒体分片。'}
        响应前取消的请求没有状态码。传输中按响应正文计数。字节在 HTTP 层取出时计入，播放器是否已解码需看本地统计。
      </p>
    </div>
  );
}

function Tracks({ s }: { s: CmafIngestSessionSnapshot | HttpFmp4SessionSnapshot }) {
  return (
    <Facts rows={[
      ['视频编码', s.video_codec ?? ('has_video' in s && !s.has_video ? '无视频轨' : undefined)],
      ['音频编码', s.audio_codec ?? ('has_audio' in s && !s.has_audio ? '无音频轨' : undefined)],
      ['视频帧 / 音频帧', s.video_frames.toLocaleString() + ' / ' + s.audio_frames.toLocaleString()],
    ]} />
  );
}

export function CmafIngestSessionInspector({ report }: { report: NodeReport<CmafIngestSessionSnapshot> }) {
  const s = report.snapshot;
  return (
    <div className="space-y-3">
      <Facts rows={[
        ['输入速率', formatKbps(s.rx_bitrate_kbps)], ['已接收', formatBytes(s.rx_bytes_total)],
        ['发布代次', s.publication_id],
      ]} />
      <Tracks s={s} />
    </div>
  );
}

export function HttpFmp4SessionInspector({ report }: { report: NodeReport<HttpFmp4SessionSnapshot> }) {
  const s = report.snapshot;
  return (
    <div className="space-y-3 text-xs">
      <Facts rows={[
        ['初始化段', s.init_sent ? '已输出' : '尚未输出'], ['输出块', s.chunks_sent],
        ['出站速率', formatKbps(s.tx_bitrate_kbps)], ['输出正文', formatBytes(s.tx_bytes_total)],
        ['发布代次', s.publication_id], ['订阅 ID', s.subscribe_id],
      ]} />
      <Tracks s={s} />
      <LatencyCard title="媒体进入中心至输出块的延迟" stats={s.pipeline_latency} />
      {s.delivery_stall
        ? <StallBar label="服务端视频推进停顿" stall={s.delivery_stall} />
        : <p className="text-zinc-400">{s.has_video ? '视频节奏暂无样本' : '纯音频无需判断视频停顿'}</p>}
    </div>
  );
}

export function CmafPackagerInspector({ report }: { report: NodeReport<CmafPackagerSnapshot> }) {
  const s = report.snapshot;
  const { label, part, outputs } = packagerProfile(s);
  const transport = s.segment_format === 'mpegts';
  const state = s.failed ? '失败' : s.closed ? '已回收' : s.ended ? '源已结束，保留窗口'
    : s.init_ready ? '封装中' : '等待初始化';
  const range = s.first_msn !== undefined && s.latest_msn !== undefined
    ? s.first_msn + ' – ' + s.latest_msn : '暂无完整分片';
  return (
    <div className="min-w-0 space-y-3 text-xs">
      <div className="flex flex-wrap items-center justify-between gap-1">
        <h3 className="font-medium text-zinc-100">{label} 分片窗口</h3>
        <span className={s.failed ? 'text-rose-300' : 'text-zinc-300'}>{state} {s.failure_reason}</span>
      </div>
      <Facts rows={[
        ['可用分片序号', range], ['当前分片', s.current_msn],
        [`最新${part ?? '部分分片'}`, !part ? '不适用' : s.latest_part ? s.latest_part.msn + ' / ' + s.latest_part.part_index : undefined],
        ['生成分片', s.segments_produced], [`生成${part ?? '部分分片'}`, part ? s.parts_produced : '不适用'],
        ['封装产量', formatBytes(s.bytes_produced)], [transport ? '段内 PAT / PMT' : '初始化段', s.init_ready ? '就绪' : '未就绪'],
        ['选层', s.selected_layer ?? s.layer ?? '自动'], ['选轨', s.tracks],
        ['窗口实例', s.instance_id], ['发布代次', s.publication_id], ['内部订阅', s.subscribe_id],
      ]} />
      <h3 className="font-medium text-zinc-100">窗口资源交付</h3>
      <DeliveryTable outputs={Object.fromEntries(outputs.map(o => [o.protocol, o.data]))} windowOnly />
    </div>
  );
}
