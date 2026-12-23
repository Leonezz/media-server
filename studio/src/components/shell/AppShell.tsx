import { useMemo, useState } from 'react';
import { NavLink, Outlet, useLocation, useNavigate } from 'react-router-dom';
import {
  Activity,
  Columns2,
  History,
  LayoutGrid,
  PanelLeftClose,
  PanelLeftOpen,
  Plus,
  Radio,
  Search,
  Server,
  Shuffle,
} from 'lucide-react';
import { Button, Popover, PopoverContent, PopoverTrigger } from '@/components/ui/primitives';
import { resolveEndpoints } from '@/core/api-client';
import { currentStreamRoute, streamHref, validHttpBase } from '@/core/media/media-request';
import { useStudioStore } from '@/core/store';
import { cn } from '@/lib/utils';
import { CommandPalette } from './CommandPalette';
import { StreamDrawer } from '@/components/drawer/StreamDrawer';

export function AppShell({ onDisconnect }: { onDisconnect?: () => void }) {
  const [collapsed, setCollapsed] = useState(false);
  const [newUrl, setNewUrl] = useState('http://127.0.0.1:8000');
  const [newName, setNewName] = useState('');

  const location = useLocation();
  const navigate = useNavigate();

  const targets = useStudioStore((s) => s.targets);
  const setManagementToken = useStudioStore((s) => s.setManagementToken);
  const activeTargetId = useStudioStore((s) => s.activeTargetId);
  const setActiveTarget = useStudioStore((s) => s.setActiveTarget);
  const upsertTarget = useStudioStore((s) => s.upsertTarget);
  const serverInfo = useStudioStore((s) => s.serverInfo);
  const serverReachable = useStudioStore((s) => s.serverReachable);
  const eventGap = useStudioStore((s) => s.eventGap);
  const lastError = useStudioStore((s) => s.lastError);
  const sseStatus = useStudioStore((s) => s.sseStatus);
  const streams = useStudioStore((s) => s.streams);
  const setCommandOpen = useStudioStore((s) => s.setCommandOpen);
  const openDrawer = useStudioStore((s) => s.openDrawer);

  const activeTarget = useMemo(
    () => targets.find((t) => t.id === activeTargetId) ?? targets[0],
    [targets, activeTargetId],
  );
  const endpoints = useMemo(
    () => resolveEndpoints(activeTarget, serverInfo),
    [activeTarget, serverInfo],
  );

  const activeStreams = useMemo(
    () => streams.filter((s) => s.lifecycle.state === 'active'),
    [streams],
  );

  const handleAddServer = () => {
    const trimmed = newUrl.trim();
    if (!validHttpBase(trimmed)) return;
    upsertTarget({
      id: `srv-${Date.now()}`,
      name: newName.trim() || trimmed.replace(/^https?:\/\//, ''),
      httpBaseUrl: trimmed,
    });
    setNewName('');
  };

  const defaultStreamHref =
    activeStreams.length > 0
      ? streamHref(activeStreams[0].snapshot.app, activeStreams[0].snapshot.stream_name)
      : '/streams/live/camera_01';

  return (
    <div className="h-screen w-screen overflow-hidden flex flex-col bg-[#09090b] text-zinc-100">
      {/* ==================== Top Control Bar (48px) ==================== */}
      <header className="h-12 px-3 border-b border-zinc-800/90 bg-[#0d0d10] flex items-center justify-between gap-3 shrink-0">
        <div className="flex items-center gap-2.5 min-w-0">
          <button
            onClick={() => setCollapsed((v) => !v)}
            title={collapsed ? '展开导航栏' : '折叠导航栏'}
            className="p-1.5 rounded text-zinc-400 hover:text-zinc-100 hover:bg-zinc-800/70 cursor-pointer"
          >
            {collapsed ? (
              <PanelLeftOpen className="w-4 h-4" />
            ) : (
              <PanelLeftClose className="w-4 h-4" />
            )}
          </button>

          <div
            onClick={() => navigate('/overview')}
            className="flex items-center gap-2 cursor-pointer shrink-0"
          >
            <span className="inline-flex items-center justify-center w-6 h-6 rounded bg-sky-500/15 border border-sky-500/40 text-sky-400 font-bold text-xs mono-num">
              Y
            </span>
            <span className="text-sm font-semibold tracking-tight text-zinc-100">YAMS Server · Studio</span>
          </div>

          <span className="text-zinc-700 text-xs hidden sm:inline">/</span>
          <span className="text-xs text-zinc-400 mono-num truncate hidden sm:inline">
            {location.pathname}
          </span>
        </div>

        {/* Center Command Trigger */}
        <button
          onClick={() => setCommandOpen(true)}
          className="hidden md:flex items-center justify-between gap-3 px-3 h-8 w-80 rounded-md bg-zinc-950 border border-zinc-800 text-xs text-zinc-400 hover:border-zinc-700 cursor-pointer"
        >
          <span className="flex items-center gap-2 truncate">
            <Search className="w-3.5 h-3.5 text-zinc-500" />
            <span>搜索流 app/stream 或会话 ID…</span>
          </span>
          <kbd className="px-1.5 py-0.5 rounded bg-zinc-900 border border-zinc-800 text-[10px] mono-num">
            ⌘K
          </kbd>
        </button>

        {/* Right Controls: Server Target Switcher + StreamDrawer Trigger */}
        <div className="flex items-center gap-2 shrink-0">
          {onDisconnect ? (
            <button type="button" onClick={onDisconnect}
              className="flex items-center gap-2 px-2 py-1.5 text-xs rounded-md border border-zinc-800 bg-zinc-900 hover:border-zinc-600 cursor-pointer"
              title={activeTarget.httpBaseUrl}>
              <span className={cn('w-2 h-2 rounded-full', !serverReachable ? 'bg-rose-500' :
                sseStatus === 'connected' ? 'bg-emerald-400' : 'bg-amber-400')} />
              <span className="hidden sm:inline mono-num">{endpoints.host}:{endpoints.httpPort}</span>
              <span className="text-zinc-400">{serverReachable ? '断开连接' : '更换地址'}</span>
            </button>
          ) : <Popover>
            <PopoverTrigger asChild>
              <button className="h-8 px-2.5 rounded-md bg-zinc-900/90 border border-zinc-800 hover:border-zinc-700 flex items-center gap-2 text-xs mono-num cursor-pointer">
                <span
                  className={cn(
                    'w-2 h-2 rounded-full',
                    !serverReachable
                      ? 'bg-rose-500'
                      : sseStatus === 'connected'
                        ? 'bg-emerald-400'
                        : 'bg-amber-400',
                  )}
                />
                <Server className="w-3.5 h-3.5 text-zinc-400" />
                <span className="text-zinc-200 max-w-36 truncate">
                  {endpoints.host}:{endpoints.httpPort}
                </span>
                <span className="text-[10px] text-zinc-500 hidden sm:inline">
                  {sseStatus === 'connected' ? 'SSE' : serverReachable ? 'REST' : '离线'}
                </span>
              </button>
            </PopoverTrigger>
            <PopoverContent>
              <div className="space-y-3 text-xs">
                <div className="flex items-center justify-between">
                  <span className="font-semibold text-zinc-200">目标服务器实例</span>
                  <span className="text-[11px] text-zinc-500 mono-num">
                    {serverInfo ? `v${serverInfo.version}` : '未连接'}
                  </span>
                </div>

                {/* Discovered Protocol Ports */}
                <div className="p-2.5 rounded bg-zinc-950 border border-zinc-800 grid grid-cols-2 gap-1.5 text-[11px] mono-num">
                  <div className="flex justify-between">
                    <span className="text-zinc-500">HTTP/FLV:</span>
                    <span className="text-emerald-400">:{endpoints.httpPort}</span>
                  </div>
                  <div className="flex justify-between">
                    <span className="text-zinc-500">WebRTC UDP:</span>
                    <span className={endpoints.webrtcEnabled ? 'text-sky-400' : 'text-zinc-600'}>
                      :{endpoints.webrtcUdpPort}
                    </span>
                  </div>
                  <div className="flex justify-between">
                    <span className="text-zinc-500">RTMP:</span>
                    <span className={endpoints.rtmpEnabled ? 'text-orange-400' : 'text-zinc-600'}>
                      :{endpoints.rtmpPort}
                    </span>
                  </div>
                  <div className="flex justify-between">
                    <span className="text-zinc-500">RTSP:</span>
                    <span className={endpoints.rtspEnabled ? 'text-violet-400' : 'text-zinc-600'}>
                      :{endpoints.rtspPort}
                    </span>
                  </div>
                </div>

                {/* Target List */}
                <div className="space-y-1">
                  {targets.map((t) => (
                    <button
                      key={t.id}
                      onClick={() => setActiveTarget(t.id)}
                      className={cn(
                        'w-full px-2.5 py-1.5 rounded flex items-center justify-between text-left mono-num cursor-pointer',
                        t.id === activeTargetId
                          ? 'bg-sky-500/15 border border-sky-500/40 text-sky-300'
                          : 'bg-zinc-900/60 text-zinc-300 hover:bg-zinc-800',
                      )}
                    >
                      <span className="truncate">{t.name}</span>
                      <span className="text-[11px] text-zinc-500 truncate ml-2">{t.httpBaseUrl}</span>
                    </button>
                  ))}
                </div>

                {lastError && <p role="alert" className="text-rose-400">{lastError}</p>}
                {eventGap && <p role="status" className="text-amber-400">较早的事件已过期，当前显示可恢复的最新记录。</p>}
                <form key={activeTargetId} className="flex gap-1.5" onSubmit={(event) => {
                  event.preventDefault();
                  const form = event.currentTarget;
                  setManagementToken(String(new FormData(form).get('managementToken') ?? ''));
                  form.reset();
                }}>
                  <input type="password" name="managementToken" autoComplete="off"
                    placeholder="当前实例令牌（仅内存）"
                    className="flex-1 h-7 px-2 rounded bg-zinc-950 border border-zinc-800 text-xs text-zinc-200" />
                  <Button type="submit" size="xs">应用</Button>
                </form>
                {/* Add New Instance */}
                <div className="pt-2 border-t border-zinc-800 space-y-2">
                  <input
                    value={newName}
                    onChange={(e) => setNewName(e.target.value)}
                    placeholder="实例备注名 (可选)"
                    className="w-full h-7 px-2 rounded bg-zinc-950 border border-zinc-800 text-xs text-zinc-200"
                  />
                  <div className="flex gap-1.5">
                    <input
                      value={newUrl}
                      onChange={(e) => setNewUrl(e.target.value)}
                      placeholder="http://127.0.0.1:8000"
                      className="flex-1 h-7 px-2 rounded bg-zinc-950 border border-zinc-800 text-xs text-zinc-200 mono-num"
                    />
                    <Button size="xs" variant="primary" disabled={!validHttpBase(newUrl)} onClick={handleAddServer}>
                      切换
                    </Button>
                  </div>
                  {newUrl && !validHttpBase(newUrl) && (
                    <p className="text-xs text-amber-300">请输入不含凭据、查询参数或片段的 HTTP(S) 地址</p>
                  )}
                </div>
              </div>
            </PopoverContent>
          </Popover>}

          <Button
            variant="primary"
            size="sm"
            onClick={() => {
              openDrawer(currentStreamRoute(location.pathname) ?? undefined);
            }}
          >
            <Plus className="w-3.5 h-3.5" />
            <span>推流 / 拉流</span>
          </Button>
        </div>
      </header>

      {/* ==================== Body: Left Rail + Stage ==================== */}
      <div className="flex-1 flex min-h-0 min-w-0">
        <aside
          className={cn(
            'border-r border-zinc-800/90 bg-[#0d0d10] flex flex-col justify-between shrink-0 transition-all',
            collapsed ? 'w-14' : 'w-52',
          )}
        >
          <div className="p-2 space-y-1 overflow-y-auto">
            <RailItem
              to="/overview"
              icon={<LayoutGrid className="w-4 h-4" />}
              label="概览"
              badge={activeStreams.length > 0 ? String(activeStreams.length) : undefined}
              collapsed={collapsed}
            />
            <RailItem
              to={defaultStreamHref}
              activeMatch="/streams/"
              icon={<Activity className="w-4 h-4" />}
              label="流详情"
              collapsed={collapsed}
            />

            {/* Active Streams Tree under 流详情 */}
            {!collapsed && activeStreams.length > 0 && (
              <div className="ml-4 pl-2.5 border-l border-zinc-800 space-y-0.5 py-1">
                {activeStreams.map((st) => {
                  const href = streamHref(st.snapshot.app, st.snapshot.stream_name);
                  const isCur = location.pathname === href;
                  const stalling = (st.snapshot.ingest_stall?.current_freeze_ms ?? 0) > 0;
                  return (
                    <button
                      key={st.meta.key}
                      onClick={() => navigate(href)}
                      className={cn(
                        'w-full px-2 py-1 rounded text-xs mono-num flex items-center justify-between gap-1.5 text-left cursor-pointer',
                        isCur
                          ? 'bg-zinc-800 text-zinc-100 font-medium'
                          : 'text-zinc-400 hover:text-zinc-200 hover:bg-zinc-900',
                      )}
                    >
                      <span className="truncate">{st.meta.key}</span>
                      <span
                        className={cn(
                          'w-1.5 h-1.5 rounded-full shrink-0',
                          stalling ? 'bg-rose-500' : st.snapshot.ingest_stall ? 'bg-emerald-400' : 'bg-zinc-500',
                        )}
                      />
                    </button>
                  );
                })}
              </div>
            )}

            <RailItem
              to="/compare"
              icon={<Columns2 className="w-4 h-4" />}
              label="协议对比"
              collapsed={collapsed}
            />
            <RailItem
              to="/turn"
              icon={<Shuffle className="w-4 h-4" />}
              label="STUN / TURN"
              collapsed={collapsed}
            />
            <RailItem
              to="/history"
              icon={<History className="w-4 h-4" />}
              label="历史与指标"
              collapsed={collapsed}
            />
          </div>

          {!collapsed && (
            <div className="p-3 border-t border-zinc-800/80 text-[11px] text-zinc-500 flex items-center justify-between mono-num">
              <span className="flex items-center gap-1.5">
                <Radio className="w-3.5 h-3.5 text-sky-400" />
                <span>全协议媒体台</span>
              </span>
              <span>⌘K</span>
            </div>
          )}
        </aside>

        <main className="flex-1 min-w-0 min-h-0 overflow-hidden bg-[#09090b]">
          <Outlet />
        </main>
      </div>

      <CommandPalette />
      <StreamDrawer />
    </div>
  );
}

function RailItem({
  to,
  activeMatch,
  icon,
  label,
  badge,
  collapsed,
}: {
  to: string;
  activeMatch?: string;
  icon: React.ReactNode;
  label: string;
  badge?: string;
  collapsed: boolean;
}) {
  const location = useLocation();
  const forceActive = activeMatch ? location.pathname.startsWith(activeMatch) : false;

  return (
    <NavLink
      to={to}
      title={collapsed ? label : undefined}
      className={({ isActive }) =>
        cn(
          'h-9 px-2.5 rounded-md flex items-center justify-between gap-2 text-xs transition',
          isActive || forceActive
            ? 'bg-zinc-800/90 text-zinc-100 font-medium border border-zinc-700/70'
            : 'text-zinc-400 hover:text-zinc-100 hover:bg-zinc-900',
          collapsed && 'justify-center px-0',
        )
      }
    >
      <span className="flex items-center gap-2.5 min-w-0">
        <span className="shrink-0">{icon}</span>
        {!collapsed && <span className="truncate">{label}</span>}
      </span>
      {!collapsed && badge && (
        <span className="px-1.5 py-0.5 rounded bg-zinc-900 border border-zinc-700 text-[10px] mono-num text-zinc-300">
          {badge}
        </span>
      )}
    </NavLink>
  );
}
