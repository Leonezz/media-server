import { lazy, Suspense } from 'react';
import { BrowserRouter, Navigate, Route, Routes } from 'react-router-dom';
import { AppShell } from '@/components/shell/AppShell';
import { useTelemetryCoordinator } from '@/core/telemetry-poller';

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

function StudioCoordinatorRoot() {
  useTelemetryCoordinator();

  return (
    <Routes>
      <Route element={<AppShell />}>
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

export function App() {
  return (
    <BrowserRouter>
      <StudioCoordinatorRoot />
    </BrowserRouter>
  );
}
