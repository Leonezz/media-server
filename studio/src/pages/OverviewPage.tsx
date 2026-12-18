import { useEffect, useMemo, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { ArrowRight, LayoutGrid, List, Play, Plus, Search } from 'lucide-react';
import { Button } from '@/components/ui/primitives';
import { InteractiveSeriesChart, Sparkline } from '@/components/shared/TelemetryWidgets';
import { ringSeriesStore } from '@/core/ring-series';
import { parseStreamKey, streamHref } from '@/core/media/media-request';
import { useStudioStore } from '@/core/store';
import { summarizeSessions } from '@/domains/telemetry';
import { subscriptionCounts } from '@/domains/association';
import { DeliveryTable } from '@/domains/cmaf-inspector';
import {
  cn,
  formatDurationMs,
  formatKbps,
  formatTimeClock,
  protocolBadgeStyle,
} from '@/lib/utils';

export function OverviewPage() {
  const navigate = useNavigate();
  const overview = useStudioStore((s) => s.overview);
  const streams = useStudioStore((s) => s.streams);
  const sessions = useStudioStore((s) => s.sessions);
  const events = useStudioStore((s) => s.events);
  const openDrawer = useStudioStore((s) => s.openDrawer);
  const requestStreamPlay = useStudioStore((s) => s.requestStreamPlay);
  const setFocusedStreamKey = useStudioStore((s) => s.setFocusedStreamKey);

  const [selectedApp, setSelectedApp] = useState<string>('all');
  const [onlyStall, setOnlyStall] = useState(false);
  const [search, setSearch] = useState('');
  const [viewMode, setViewMode] = useState<'grid' | 'table'>('grid');
  const [, setRingTick] = useState(0);

  useEffect(() => {
    setFocusedStreamKey(null);
    return ringSeriesStore.subscribe(() => setRingTick((v) => v + 1));
  }, [setFocusedStreamKey]);

  const activeStreams = useMemo(
    () => streams.filter((s) => s.lifecycle.state === 'active'),
    [streams],
  );

  const appNamespaces = useMemo(() => {
    const set = new Set<string>();
    for (const s of activeStreams) set.add(s.snapshot.app);
    return Array.from(set).sort();
  }, [activeStreams]);

  const filteredStreams = useMemo(() => {
    const q = search.trim().toLowerCase();
    return activeStreams.filter((st) => {
      if (selectedApp !== 'all' && st.snapshot.app !== selectedApp) return false;
      if (
        onlyStall &&
        (!st.snapshot.ingest_stall || (st.snapshot.ingest_stall.current_freeze_ms === 0 &&
        st.snapshot.ingest_stall.stall_ratio_60s < 0.01))
      ) {
        return false;
      }
      if (q && !st.meta.key.toLowerCase().includes(q)) return false;
      return true;
    });
  }, [activeStreams, onlyStall, search, selectedApp]);

  const totalIngestKbps = useMemo(
    () =>
      activeStreams.reduce(
        (acc, s) => acc + s.snapshot.video_bitrate_kbps + s.snapshot.audio_bitrate_kbps,
        0,
      ),
    [activeStreams],
  );

  const { sessionCount, distribution, windows, outKbps } = useMemo(
    () => summarizeSessions(overview, sessions), [overview, sessions],
  );
  const sampled = !overview || activeStreams.length < (overview.active_nodes_by_kind.stream ?? 0)
    || sessions.filter(n => n.lifecycle.state === 'active').length <
      Object.entries(overview.active_nodes_by_kind).reduce((n, [k,v]) => n + (k === 'stream' ? 0 : v), 0);
  const scope = !overview ? '当前可见范围' : sampled ? '部分采样' : '全服';
  const delivery = overview?.http_delivery;
  const activeBodies = delivery && Object.values(delivery).reduce((sum, d) => sum + d.active_bodies, 0);

  return (
    <div className="h-full flex flex-col p-4 gap-3.5 overflow-y-auto">
      {/* ==================== 1. KPI Strip ==================== */}
      <div className="grid grid-cols-2 sm:grid-cols-3 lg:grid-cols-6 gap-2.5 shrink-0">
        <KpiCard
          label="服务运行时长"
          value={overview ? formatDurationMs(overview.uptime_ms) : '-'}
          sub={overview ? "yam_server 在线" : "全服概览不可用"}
        />
        <KpiCard
          label="活跃流"
          value={String(overview?.active_nodes_by_kind.stream ?? activeStreams.length)}
          sub={`命名空间: ${appNamespaces.length || 0}`}
          valueClass="text-sky-400"
        />
        <KpiCard
          label={overview ? '活跃协议会话' : '当前可见会话'}
          value={String(sessionCount)}
          sub={`另有 ${windows} 个共享打包器`}
        />
        <KpiCard
          label={scope + "入站码率"}
          value={formatKbps(totalIngestKbps)}
          sub="音视频聚合吞吐"
          valueClass="text-emerald-400"
        />
        <KpiCard
          label="近期告警 / 错误"
          value={overview ? `${overview.recent_warn_events} / ${overview.recent_error_events}` : "—"}
          sub={overview ? `累计 ${overview.total_events_emitted} 条事件` : "无全局事件统计"}
          valueClass={
            (overview?.recent_error_events ?? 0) > 0
              ? 'text-rose-400'
              : (overview?.recent_warn_events ?? 0) > 0
                ? 'text-amber-300'
                : 'text-zinc-100'
          }
        />
        <KpiCard
          label="进程 CPU / 内存"
          value={
            overview?.cpu
              ? `${overview.cpu.total_cpu_pct.toFixed(1)}%`
              : "—"
          }
          sub={
            overview?.cpu
              ? `U ${overview.cpu.user_cpu_pct.toFixed(1)}% · S ${overview.cpu.system_cpu_pct.toFixed(1)}% · RSS ${(overview.cpu.rss_bytes / 1048576).toFixed(0)}M`
              : "暂无进程采样"
          }
          valueClass={overview?.cpu ? 'text-amber-300' : 'text-zinc-100'}
          onClick={() => navigate('/history?tab=cpu')}
        />
      </div>

      {/* ==================== 1.5 Global Throughput & Protocol Distribution Charts ==================== */}
      {(() => {
        const gRing = ringSeriesStore.get('overview:global');
        const gExp = gRing ? gRing.exportSeries(300) : { timestamps: [], metrics: {} };
        return (
          <div className="grid grid-cols-1 lg:grid-cols-12 gap-3 shrink-0">
            <div className="lg:col-span-8">
              <InteractiveSeriesChart
                title={scope + "实时吞吐 · 出站 " + formatKbps(outKbps)}
                timestamps={gExp.timestamps}
                height={92}
                series={[
                  {
                    key: 'in_kbps',
                    label: '总入站推流',
                    color: '#10b981',
                    unit: 'kbps',
                    values: gExp.metrics.in_kbps ?? [],
                    area: true,
                  },
                  {
                    key: 'out_kbps',
                    label: '总出站分发',
                    color: '#38bdf8',
                    unit: 'kbps',
                    values: gExp.metrics.out_kbps ?? [],
                    area: true,
                  },
                ]}
              />
            </div>

            <div className="lg:col-span-4 p-3 rounded-lg bg-[#111114] border border-zinc-800/90 flex flex-col justify-between text-xs">
              <div className="flex items-center justify-between">
                <span className="font-semibold text-zinc-200">活跃协议会话分布</span>
                <span className="text-[11px] text-zinc-500 mono-num">共 {sessionCount} 路</span>
              </div>

              {/* Stacked Distribution Bar */}
              <div className="h-3 rounded-full bg-zinc-900 border border-zinc-800 overflow-hidden flex my-2">
                {sessionCount === 0 ? (
                  <div className="w-full bg-zinc-800/40" />
                ) : (
                  distribution.map((p) =>
                    p.count > 0 ? (
                      <div
                        key={p.kind}
                        style={{
                          width: `${(p.count / sessionCount) * 100}%`,
                          backgroundColor: p.color,
                        }}
                        title={`${p.label}: ${p.count}`}
                        className="h-full transition-all"
                      />
                    ) : null,
                  )
                )}
              </div>

              <div className="grid grid-cols-2 gap-y-1.5 gap-x-3 mono-num text-[11px]">
                {sessionCount === 0 && <span className="text-zinc-500">暂无活跃媒体会话</span>}
                {distribution.map((p) => (
                  <div key={p.kind} className="flex items-center justify-between gap-1">
                    <span className="flex items-center gap-1 text-zinc-400 truncate">
                      <span
                        className="w-2 h-2 rounded-full shrink-0"
                        style={{ backgroundColor: p.color }}
                      />
                      {p.label}
                    </span>
                    <span className="text-zinc-100 font-semibold">{p.count}</span>
                  </div>
                ))}
              </div>
            </div>
          </div>
        );
      })()}

      {delivery && (
        <details className="shrink-0 rounded-lg border border-zinc-800 bg-[#111114] px-3 py-2 text-xs">
          <summary className="cursor-pointer text-zinc-300">
            <span className="font-medium">HTTP 媒体交付</span>
            <span className="ml-3 text-zinc-400 mono-num">
              {activeBodies} 个响应传输中 · HTTP-fMP4 {formatKbps(delivery.httpfmp4.body_kbps)}
              {' · '}HLS {formatKbps(delivery.hls.body_kbps)} · DASH {formatKbps(delivery.dash.body_kbps)}
            </span>
          </summary>
          <DeliveryTable outputs={delivery} />
        </details>
      )}

      {/* ==================== 2. Filter & Action Bar ==================== */}
      <div className="flex flex-wrap items-center justify-between gap-2.5 shrink-0">
        <div className="flex flex-wrap items-center gap-1.5 text-xs">
          <button
            onClick={() => setSelectedApp('all')}
            className={cn(
              'px-2.5 py-1 rounded-md border mono-num cursor-pointer',
              selectedApp === 'all'
                ? 'bg-zinc-800 border-zinc-700 text-zinc-100 font-medium'
                : 'bg-zinc-950 border-zinc-800 text-zinc-400 hover:text-zinc-200',
            )}
          >
            全部 ({activeStreams.length})
          </button>
          {appNamespaces.map((app) => (
            <button
              key={app}
              onClick={() => setSelectedApp(app)}
              className={cn(
                'px-2.5 py-1 rounded-md border mono-num cursor-pointer',
                selectedApp === app
                  ? 'bg-zinc-800 border-zinc-700 text-zinc-100 font-medium'
                  : 'bg-zinc-950 border-zinc-800 text-zinc-400 hover:text-zinc-200',
              )}
            >
              {app}
            </button>
          ))}

          <label className="ml-2 flex items-center gap-1.5 text-zinc-300 cursor-pointer">
            <input
              type="checkbox"
              checked={onlyStall}
              onChange={(e) => setOnlyStall(e.target.checked)}
            />
            <span>仅看卡顿流</span>
          </label>
        </div>

        <div className="flex items-center gap-2">
          <div className="relative">
            <Search className="w-3.5 h-3.5 text-zinc-500 absolute left-2.5 top-1/2 -translate-y-1/2" />
            <input
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              placeholder="过滤流名称…"
              className="h-8 pl-8 pr-2.5 w-44 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num focus:outline-none focus:border-sky-500"
            />
          </div>

          <div className="flex p-0.5 rounded-md bg-zinc-950 border border-zinc-800">
            <button
              onClick={() => setViewMode('grid')}
              className={cn(
                'p-1.5 rounded cursor-pointer',
                viewMode === 'grid' ? 'bg-zinc-800 text-zinc-100' : 'text-zinc-500',
              )}
            >
              <LayoutGrid className="w-3.5 h-3.5" />
            </button>
            <button
              onClick={() => setViewMode('table')}
              className={cn(
                'p-1.5 rounded cursor-pointer',
                viewMode === 'table' ? 'bg-zinc-800 text-zinc-100' : 'text-zinc-500',
              )}
            >
              <List className="w-3.5 h-3.5" />
            </button>
          </div>
        </div>
      </div>

      {/* ==================== 3. Main Split: Stream Wall (74%) + Live Events (26%) ==================== */}
      <div className="flex-1 grid grid-cols-1 lg:grid-cols-12 gap-3.5 min-h-0">
        {/* Left: Stream Wall */}
        <div className="lg:col-span-9 overflow-y-auto pr-1">
          {filteredStreams.length === 0 ? (
            <div className="h-full min-h-[280px] rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-col items-center justify-center p-8 text-center">
              <div className="text-sm font-semibold text-zinc-200">当前暂无活跃媒体流</div>
              <p className="text-xs text-zinc-400 mt-1.5 max-w-md leading-relaxed">
                点击下方按钮可直接用浏览器内置彩条测试源发起 WHIP 推流，或获取 FFmpeg / OBS 推流命令。
              </p>
              <div className="flex gap-2.5 mt-4">
                <Button
                  variant="primary"
                  onClick={() => openDrawer({ app: 'live', stream: 'camera_01', initialMode: 'whip' })}
                >
                  <Plus className="w-3.5 h-3.5" />
                  <span>启动推流 / 拉流</span>
                </Button>
                <Button variant="outline" onClick={() => navigate('/streams/live/camera_01')}>
                  <span>进入待命流详情页</span>
                </Button>
              </div>
            </div>
          ) : viewMode === 'grid' ? (
            <div className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-3 gap-3">
              {filteredStreams.map((st) => {
                const s = st.snapshot;
                const { players, windows: packages } = subscriptionCounts(s.topology.subscribers);
                const vc = s.video_config;
                const ac = s.audio_config;
                const freezeMs = s.ingest_stall?.current_freeze_ms ?? 0;
                const spark =
                  ringSeriesStore.get(`stream:${st.meta.key}`, st.meta.instance_id)?.latestValues('video_bitrate_kbps', 36) ??
                  [];
                const href = streamHref(s.app, s.stream_name);

                return (
                  <div
                    key={st.meta.key}
                    onClick={() => navigate(href)}
                    className={cn(
                      'p-3.5 rounded-xl bg-[#111114] border transition cursor-pointer flex flex-col justify-between gap-3 hover:border-zinc-600',
                      freezeMs > 0 ? 'border-rose-500/60' : 'border-zinc-800/90',
                    )}
                  >
                    <div className="space-y-2">
                      <div className="flex items-center justify-between gap-2">
                        <div className="flex items-center gap-2 min-w-0">
                          <span className="text-sm font-semibold text-zinc-100 mono-num truncate">
                            {st.meta.key}
                          </span>
                          <span
                            className={cn(
                              'px-1.5 py-0.5 rounded border text-[10px] uppercase mono-num shrink-0',
                              protocolBadgeStyle(s.topology.publisher.protocol),
                            )}
                          >
                            {s.topology.publisher.protocol}
                          </span>
                        </div>

                        {!s.ingest_stall ? (
                          <span className="text-[11px] text-zinc-400">暂无视频样本</span>
                        ) : freezeMs > 0 ? (
                          <span className="px-2 py-0.5 rounded bg-rose-500/20 border border-rose-500/40 text-rose-300 text-[11px] mono-num">
                            冻结 {freezeMs}ms
                          </span>
                        ) : (
                          <span className="text-[11px] text-emerald-400 mono-num">
                            ● {(s.ingest_stall.stall_ratio_60s * 100).toFixed(1)}% 卡顿
                          </span>
                        )}
                      </div>

                      <div className="text-[11px] text-zinc-400 mono-num truncate">
                        {vc ? `${vc.codec} ${vc.profile_name} · ${vc.width}×${vc.height}` : '等待视频头'}
                        {' ｜ '}
                        {ac ? `${ac.codec} ${ac.sample_rate / 1000}kHz` : '无音频'}
                      </div>
                    </div>

                    <div className="flex items-end justify-between gap-2 pt-1">
                      <div className="flex gap-4 mono-num">
                        <div>
                          <div className="text-[10px] text-zinc-500">帧率</div>
                          <div className="text-sm font-semibold text-zinc-100">
                            {s.video_fps.toFixed(1)} <span className="text-[11px] text-zinc-400">fps</span>
                          </div>
                        </div>
                        <div>
                          <div className="text-[10px] text-zinc-500">视频码率</div>
                          <div className="text-sm font-semibold text-sky-300">
                            {formatKbps(s.video_bitrate_kbps)}
                          </div>
                        </div>
                      </div>
                      <Sparkline values={spark} color={freezeMs > 0 ? '#f43f5e' : '#38bdf8'} />
                    </div>

                    <div className="pt-2.5 border-t border-zinc-800/80 flex items-center justify-between text-xs mono-num">
                      <span className="text-zinc-400">
                        <b className="text-zinc-200">{players}</b> 直连拉流 · {packages} 打包器
                      </span>
                      <div className="flex items-center gap-2">
                        <button
                          onClick={(e) => {
                            e.stopPropagation();
                            requestStreamPlay({
                              app: s.app,
                              stream: s.stream_name,
                              protocol: 'whep',
                              options: {},
                            });
                            navigate(href);
                          }}
                          className="px-2 py-0.5 rounded bg-zinc-800 hover:bg-zinc-700 text-zinc-200 text-[11px] flex items-center gap-1 cursor-pointer"
                        >
                          <Play className="w-3 h-3 text-emerald-400" />
                          <span>预览</span>
                        </button>
                        <ArrowRight className="w-3.5 h-3.5 text-zinc-500" />
                      </div>
                    </div>
                  </div>
                );
              })}
            </div>
          ) : (
            <div className="rounded-xl bg-[#111114] border border-zinc-800/90 overflow-hidden">
              <table className="w-full text-xs mono-num text-left">
                <thead className="bg-zinc-950/80 border-b border-zinc-800 text-zinc-400">
                  <tr>
                    <th className="px-3.5 py-2.5">流 (app/stream)</th>
                    <th className="px-3.5 py-2.5">推流协议</th>
                    <th className="px-3.5 py-2.5">编码规格</th>
                    <th className="px-3.5 py-2.5">帧率</th>
                    <th className="px-3.5 py-2.5">码率</th>
                    <th className="px-3.5 py-2.5">直连拉流 / 打包器</th>
                    <th className="px-3.5 py-2.5">状态</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-zinc-900">
                  {filteredStreams.map((st) => {
                    const s = st.snapshot;
                    const counts = subscriptionCounts(s.topology.subscribers);
                    return (
                      <tr
                        key={st.meta.key}
                        onClick={() => navigate(streamHref(s.app, s.stream_name))}
                        className="hover:bg-zinc-900/60 cursor-pointer"
                      >
                        <td className="px-3.5 py-2.5 font-semibold text-zinc-100">{st.meta.key}</td>
                        <td className="px-3.5 py-2.5 uppercase text-zinc-300">
                          {s.topology.publisher.protocol}
                        </td>
                        <td className="px-3.5 py-2.5 text-zinc-400">
                          {s.video_config
                            ? `${s.video_config.codec} ${s.video_config.width}×${s.video_config.height}`
                            : '-'}
                        </td>
                        <td className="px-3.5 py-2.5">{s.video_fps.toFixed(1)} fps</td>
                        <td className="px-3.5 py-2.5 text-sky-300">
                          {formatKbps(s.video_bitrate_kbps)}
                        </td>
                        <td className="px-3.5 py-2.5">{counts.players} / {counts.windows}</td>
                        <td className="px-3.5 py-2.5">
                          {!s.ingest_stall ? (
                            <span className="text-zinc-400">暂无视频样本</span>
                          ) : s.ingest_stall.current_freeze_ms > 0 ? (
                            <span className="text-rose-400">
                              冻结 {s.ingest_stall.current_freeze_ms}ms
                            </span>
                          ) : (
                            <span className="text-emerald-400">正常</span>
                          )}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </div>

        {/* Right: Global Live Event Feed */}
        <div className="lg:col-span-3 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-col min-h-0 overflow-hidden">
          <div className="px-3.5 py-2.5 border-b border-zinc-800 bg-zinc-950/70 flex items-center justify-between shrink-0">
            <span className="text-xs font-semibold text-zinc-200">实时事件流</span>
            <span className="text-[11px] text-zinc-500 mono-num">{events.length} 条</span>
          </div>

          <div className="flex-1 overflow-y-auto p-2.5 space-y-1.5 text-xs mono-num">
            {events.length === 0 ? (
              <div className="p-6 text-center text-zinc-500 font-sans">等待关键事件上报…</div>
            ) : (
              events.slice(0, 80).map((ev) => (
                <div
                  key={ev.seq}
                  onClick={() => {
                    const route = ev.stream && parseStreamKey(ev.stream);
                    if (route) navigate(streamHref(route.app, route.stream));
                  }}
                  className={cn(
                    'p-2 rounded-md bg-zinc-950/80 border border-zinc-800/80 space-y-0.5',
                    ev.stream && 'hover:border-zinc-700 cursor-pointer',
                  )}
                >
                  <div className="flex items-center justify-between gap-1.5">
                    <span
                      className={cn(
                        'text-[10px] font-semibold uppercase',
                        ev.level === 'error'
                          ? 'text-rose-400'
                          : ev.level === 'warn'
                            ? 'text-amber-300'
                            : 'text-sky-400',
                      )}
                    >
                      {ev.kind}
                      {ev.occurrences > 1 ? ` ×${ev.occurrences}` : ''}
                    </span>
                    <span className="text-[10px] text-zinc-500">
                      {formatTimeClock(ev.last_seen_unix_ms)}
                    </span>
                  </div>
                  {(ev.stream || ev.node) && (
                    <div className="text-[11px] text-zinc-400 truncate">
                      {ev.stream ?? ev.node}
                    </div>
                  )}
                </div>
              ))
            )}
          </div>
        </div>
      </div>
    </div>
  );
}

function KpiCard({
  label,
  value,
  sub,
  valueClass = 'text-zinc-100',
  onClick,
}: {
  label: string;
  value: string;
  sub: string;
  valueClass?: string;
  onClick?: () => void;
}) {
  return (
    <div
      onClick={onClick}
      className={cn(
        'px-3.5 py-2.5 rounded-xl bg-[#111114] border border-zinc-800/90 flex flex-col justify-between',
        onClick && 'hover:border-zinc-700 cursor-pointer',
      )}
    >
      <span className="text-[11px] text-zinc-400">{label}</span>
      <span className={cn('text-lg font-semibold mono-num mt-0.5 truncate', valueClass)}>
        {value}
      </span>
      <span className="text-[10px] text-zinc-500 mono-num truncate mt-0.5">{sub}</span>
    </div>
  );
}
