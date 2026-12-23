import { useEffect, useRef, useState, type FormEvent } from 'react';
import { ArrowRight, LoaderCircle, Radio, Server } from 'lucide-react';
import { AccessError, YamsApiClient } from '@/core/api-client';
import { isLocalServerInfo, localServerOrigin } from '@/core/hosted';
import { useStudioStore } from '@/core/store';

function trustedFrame() {
  try {
    return window.top === window || (window.top === window.parent && window.parent.location.origin === location.origin);
  } catch {
    return false;
  }
}

function english() {
  try { return localStorage.getItem('yams-language') === 'en'; }
  catch { return false; }
}

export function ConnectPage({ onConnect }: { onConnect: () => void }) {
  const [en] = useState(english);
  const [address, setAddress] = useState(() => useStudioStore.getState().targets[0].httpBaseUrl);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const pending = useRef<AbortController | null>(null);

  useEffect(() => {
    const cancel = () => {
      pending.current?.abort();
      pending.current = null;
      setBusy(false);
    };
    window.addEventListener('pagehide', cancel);
    return () => { window.removeEventListener('pagehide', cancel); cancel(); };
  }, []);

  if (!trustedFrame()) {
    return <a className="block p-8 text-sky-300" href="./" target="_blank" rel="noopener noreferrer">
      {en ? 'Open Studio in a new tab' : '请在独立标签页打开 Studio'}
    </a>;
  }

  async function connect(event: FormEvent) {
    event.preventDefault();
    if (pending.current) return;
    const origin = localServerOrigin(address);
    if (!origin) {
      setError(en ? 'Enter a local HTTP(S) origin. Remove paths, credentials and parameters.'
        : '请输入本机 HTTP(S) 地址，只保留主机和端口，移除路径、凭据和参数。');
      return;
    }
    const controller = new AbortController();
    pending.current = controller;
    setBusy(true);
    setError('');
    const timeout = window.setTimeout(() => controller.abort(), 15000);
    try {
      const info = await new YamsApiClient(origin).fetchServerInfo(controller.signal);
      if (pending.current !== controller) return;
      if (!isLocalServerInfo(info)) {
        setError(en ? 'This port did not return YAMS server information.' : '这个端口没有返回 YAMS 服务信息，请核对 HTTP 端口。');
        return;
      }
      const view = useStudioStore.getState();
      view.upsertTarget({ id: view.activeTargetId, name: 'Local Server', httpBaseUrl: origin });
      view.setServerInfo(info);
      onConnect();
    } catch (cause) {
      if (pending.current !== controller) return;
      setError(cause instanceof AccessError
        ? (en ? 'The server denied access. Use the local-development sample configuration.'
          : '服务端拒绝访问，请用 local-development 示例配置启动。')
        : (en ? 'Check that yam_server is running on this port. Allow local network access for this site and check access.local_browser_origins, then retry.'
          : '请确认服务已启动、HTTP 端口正确，允许此站点访问本地网络，并检查 access.local_browser_origins 后重试。'));
    } finally {
      window.clearTimeout(timeout);
      if (pending.current === controller) {
        pending.current = null;
        setBusy(false);
      }
    }
  }

  return (
    <main lang={en ? 'en' : 'zh-CN'} className="min-h-dvh grid place-items-center px-5 py-10 bg-[radial-gradient(ellipse_at_top,#102923,transparent_70%)]">
      <form className="w-full max-w-md" onSubmit={connect} noValidate>
        <div className="flex items-center gap-2 text-emerald-300 font-medium text-sm">
          <Radio size={19} /> {en ? 'Studio · Browser console' : 'Studio · 浏览器控制台'}
        </div>
        <h1 className="text-3xl font-semibold tracking-tight mt-5">{en ? 'Connect to YAMS Server' : '连接本机的 YAMS Server'}</h1>
        <p className="mt-3 text-sm text-zinc-400 leading-6">
          {en ? 'Start yam_server on this computer. When your browser asks, allow this site to access the local network.'
            : '先在这台电脑上运行 yam_server。点击连接后，若浏览器询问，请允许此站点访问本地网络。'}
        </p>
        <label htmlFor="server-origin" className="mt-7 mb-2 block text-sm font-medium">
          {en ? 'YAMS HTTP address' : 'YAMS HTTP 地址'}
        </label>
        <div className="flex items-center gap-3 rounded-lg border border-zinc-700 bg-zinc-950 px-3 focus-within:border-emerald-400">
          <Server size={16} className="text-zinc-400 shrink-0" />
          <input id="server-origin" type="url" autoComplete="off" spellCheck={false} readOnly={busy}
            className="min-w-0 flex-1 h-12 mono-num text-sm outline-none" value={address}
            aria-describedby="address-help" aria-invalid={!!error}
            onChange={event => { setAddress(event.target.value); setError(''); }} />
        </div>
        <p id="address-help" className="mt-2 text-xs text-zinc-400 leading-5">
          {en ? 'Use 127.0.0.1, localhost or [::1]. Refreshing disconnects this tab.'
            : '支持 127.0.0.1、localhost 和 [::1]。地址仅本次有效，刷新后需重新连接。'}
        </p>
        {error && <p role="alert" className="text-sm text-rose-300 mt-3 leading-6">{error}</p>}
        <button disabled={busy} type="submit"
          className="flex items-center justify-center gap-2 rounded-lg bg-emerald-400 hover:bg-emerald-300 text-zinc-950 font-semibold text-sm w-full mt-6 py-3 cursor-pointer disabled:opacity-60">
          {busy ? <><LoaderCircle size={17} className="animate-spin" />{en ? 'Connecting…' : '正在连接…'}</>
            : <>{en ? 'Connect to server' : '连接服务器'}<ArrowRight size={17} /></>}
        </button>
        <a className="inline-block mt-5 text-sm text-emerald-300 hover:underline" href={en ? '../en/#start' : '../#start'}
          onClick={event => {
            if (window.parent === window) return;
            event.preventDefault();
            window.parent.postMessage('yams:show-setup', location.origin);
          }}>
          {en ? 'Download and run yam_server →' : '下载和运行 yam_server →'}
        </a>
      </form>
    </main>
  );
}
