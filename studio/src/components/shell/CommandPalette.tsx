import { useEffect, useMemo, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { Search, ArrowRight } from 'lucide-react';
import { Dialog, DialogContent } from '@/components/ui/primitives';
import { useStudioStore } from '@/core/store';
import { protocolBadgeStyle, cn } from '@/lib/utils';

export function CommandPalette() {
  const open = useStudioStore((s) => s.commandOpen);
  const setOpen = useStudioStore((s) => s.setCommandOpen);
  const streams = useStudioStore((s) => s.streams);
  const sessions = useStudioStore((s) => s.sessions);
  const openDrawer = useStudioStore((s) => s.openDrawer);
  const setSelectedNodeKey = useStudioStore((s) => s.setSelectedNodeKey);

  const [query, setQuery] = useState('');
  const navigate = useNavigate();

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setOpen(!useStudioStore.getState().commandOpen);
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [setOpen]);

  const items = useMemo(() => {
    const q = query.trim().toLowerCase();
    const list: {
      id: string;
      category: string;
      label: string;
      sub?: string;
      badge?: string;
      action: () => void;
    }[] = [
      {
        id: 'act-publish',
        category: '快捷操作',
        label: '打开发起 推流 / 拉流 抽屉',
        badge: 'ACTION',
        action: () => openDrawer(),
      },
      {
        id: 'nav-overview',
        category: '页面跳转',
        label: '概览 (Overview)',
        action: () => navigate('/overview'),
      },
      {
        id: 'nav-compare',
        category: '页面跳转',
        label: '协议对比 (Compare)',
        action: () => navigate('/compare'),
      },
      {
        id: 'nav-turn',
        category: '页面跳转',
        label: 'TURN 中继',
        action: () => navigate('/turn'),
      },
      {
        id: 'nav-history',
        category: '页面跳转',
        label: '历史与指标 (History & Metrics)',
        action: () => navigate('/history'),
      },
    ];

    for (const st of streams) {
      list.push({
        id: `stream-${st.meta.key}-${st.lifecycle.state}`,
        category: '媒体流',
        label: st.meta.key,
        sub: st.lifecycle.state === 'active' ? `${st.snapshot.video_fps.toFixed(1)} fps` : '已关闭',
        badge: st.snapshot.topology.publisher.protocol || 'stream',
        action: () => navigate(`/streams/${st.snapshot.app}/${st.snapshot.stream_name}`),
      });
    }

    for (const sess of sessions.slice(0, 60)) {
      const streamRef = sess.meta.labels?.stream || (sess.snapshot as any)?.stream_id;
      list.push({
        id: `sess-${sess.meta.kind}-${sess.meta.key}`,
        category: '协议会话',
        label: sess.meta.key,
        sub: streamRef ? `流: ${streamRef}` : sess.lifecycle.state,
        badge: sess.meta.kind.replace('_session', ''),
        action: () => {
          setSelectedNodeKey(`${sess.meta.kind}:${sess.meta.key}`);
          if (streamRef && typeof streamRef === 'string' && streamRef.includes('/')) {
            const [app, sname] = streamRef.split('/');
            navigate(`/streams/${app}/${sname}`);
          } else if (sess.meta.kind === 'turn_allocation') {
            navigate('/turn');
          } else {
            navigate('/history');
          }
        },
      });
    }

    // Allow jumping directly to an arbitrary typed `app/stream` room even if not yet published!
    if (q.includes('/') && !streams.some((s) => s.meta.key.toLowerCase() === q)) {
      const [app, stream] = q.split('/');
      if (app && stream) {
        list.unshift({
          id: `custom-${q}`,
          category: '进入待命流房间',
          label: `${app}/${stream}`,
          sub: '打开空流详情页并准备推流',
          badge: 'NEW',
          action: () => navigate(`/streams/${app}/${stream}`),
        });
      }
    }

    if (!q) return list.slice(0, 18);
    return list
      .filter(
        (it) =>
          it.label.toLowerCase().includes(q) ||
          it.category.toLowerCase().includes(q) ||
          (it.sub && it.sub.toLowerCase().includes(q)),
      )
      .slice(0, 20);
  }, [navigate, openDrawer, query, sessions, setSelectedNodeKey, streams]);

  const runItem = (fn: () => void) => {
    setOpen(false);
    setQuery('');
    fn();
  };

  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogContent title="快速搜索跳转">
        <div className="flex items-center gap-2.5 px-3.5 py-3 border-b border-zinc-800">
          <Search className="w-4 h-4 text-zinc-400 shrink-0" />
          <input
            autoFocus
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="输入 app/stream 进入流详情，或粘贴 session_id 搜索…"
            className="flex-1 bg-transparent text-xs text-zinc-100 placeholder:text-zinc-500 focus:outline-none mono-num"
          />
          <kbd className="text-[10px] px-1.5 py-0.5 rounded bg-zinc-900 border border-zinc-800 text-zinc-400 mono-num">
            ESC
          </kbd>
        </div>

        <div className="max-h-80 overflow-y-auto p-2 space-y-1">
          {items.map((it) => (
            <button
              key={it.id}
              onClick={() => runItem(it.action)}
              className="w-full px-3 py-2 rounded-md hover:bg-zinc-800/80 flex items-center justify-between gap-2 text-left text-xs cursor-pointer"
            >
              <div className="flex items-center gap-2 min-w-0">
                <span className="text-[11px] text-zinc-500 shrink-0">{it.category}</span>
                <span className="text-zinc-100 font-medium mono-num truncate">{it.label}</span>
                {it.badge && (
                  <span
                    className={cn(
                      'px-1.5 py-0.5 rounded border text-[10px] uppercase mono-num',
                      protocolBadgeStyle(it.badge),
                    )}
                  >
                    {it.badge}
                  </span>
                )}
              </div>
              <div className="flex items-center gap-2 text-[11px] text-zinc-400 mono-num shrink-0">
                {it.sub && <span>{it.sub}</span>}
                <ArrowRight className="w-3.5 h-3.5 text-zinc-500" />
              </div>
            </button>
          ))}
        </div>
      </DialogContent>
    </Dialog>
  );
}
