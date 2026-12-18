import { lazy, Suspense, useCallback, useEffect, useState } from 'react';
import { BrowserRouter, HashRouter, Navigate, Route, Routes } from 'react-router-dom';
import { useBrowserPublishStore } from '@/components/drawer/browser-publish-store';
import { stopWhepReaders } from '@/components/player/player-registry';
import { AppShell } from '@/components/shell/AppShell';
import { hosted } from '@/core/hosted';
import { useStudioStore } from '@/core/store';
import { useTelemetryCoordinator } from '@/core/telemetry-poller';
import { ConnectPage } from '@/pages/ConnectPage';

const OverviewPage = lazy(() =>
  import('@/pages/OverviewPage').then((m) => ({ default: m.OverviewPage })),
);
const StreamPage = lazy(() =>
  import('@/pages/StreamPage').then((m) => ({ default: m.StreamPage })),
);
const ComparePage = lazy(() =>
  import('@/pages/ComparePage').then((m) => ({ default: m.ComparePage })),
);
const TurnPage = lazy(() =>
  import('@/pages/TurnPage').then((m) => ({ default: m.TurnPage })),
);
const HistoryPage = lazy(() =>
  import('@/pages/HistoryPage').then((m) => ({ default: m.HistoryPage })),
);

function RouteFallback() {
  return (
    <div className="h-full w-full flex items-center justify-center text-xs text-zinc-500 mono-num">
      加载模块中…
    </div>
  );
}

function StudioCoordinatorRoot({ onDisconnect }: { onDisconnect?: () => void }) {
  useTelemetryCoordinator();

  return (
    <Routes>
      <Route element={<AppShell onDisconnect={onDisconnect} />}>
        <Route index element={<Navigate to="/overview" replace />} />
        <Route
          path="/overview"
          element={
            <Suspense fallback={<RouteFallback />}>
              <OverviewPage />
            </Suspense>
          }
        />
        <Route
          path="/streams/:app/:stream"
          element={
            <Suspense fallback={<RouteFallback />}>
              <StreamPage />
            </Suspense>
          }
        />
        <Route
          path="/compare"
          element={
            <Suspense fallback={<RouteFallback />}>
              <ComparePage />
            </Suspense>
          }
        />
        <Route
          path="/turn"
          element={
            <Suspense fallback={<RouteFallback />}>
              <TurnPage />
            </Suspense>
          }
        />
        <Route
          path="/history"
          element={
            <Suspense fallback={<RouteFallback />}>
              <HistoryPage />
            </Suspense>
          }
        />
        <Route path="*" element={<Navigate to="/overview" replace />} />
      </Route>
    </Routes>
  );
}

function HostedStudio() {
  const [connected, setConnected] = useState(false);
  const disconnect = useCallback(() => {
    // Detach both sides synchronously, then finish the bounded reader DELETEs
    // before retiring the captured publisher. A reconnect owns fresh handles.
    void useBrowserPublishStore.getState().stopCurrent(stopWhepReaders()).catch(() => {});
    setConnected(false);
    const view = useStudioStore.getState();
    view.setActiveTarget(view.activeTargetId);
  }, []);
  useEffect(() => {
    if (!connected) return;
    window.addEventListener('pagehide', disconnect);
    return () => window.removeEventListener('pagehide', disconnect);
  }, [connected, disconnect]);

  // Route effects, telemetry and media must not mount until the user confirms the target.
  return connected
    ? <HashRouter><StudioCoordinatorRoot onDisconnect={disconnect} /></HashRouter>
    : <ConnectPage onConnect={() => setConnected(true)} />;
}

export function App() {
  if (hosted) return <HostedStudio />;
  return <BrowserRouter><StudioCoordinatorRoot /></BrowserRouter>;
}
