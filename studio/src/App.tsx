import { BrowserRouter, Navigate, Route, Routes } from 'react-router-dom';
import { AppShell } from '@/components/shell/AppShell';
import { useTelemetryCoordinator } from '@/core/telemetry-poller';
import { ComparePage } from '@/pages/ComparePage';
import { HistoryPage } from '@/pages/HistoryPage';
import { OverviewPage } from '@/pages/OverviewPage';
import { StreamPage } from '@/pages/StreamPage';
import { TurnPage } from '@/pages/TurnPage';

function StudioCoordinatorRoot() {
  useTelemetryCoordinator();

  return (
    <Routes>
      <Route element={<AppShell />}>
        <Route index element={<Navigate to="/overview" replace />} />
        <Route path="/overview" element={<OverviewPage />} />
        <Route path="/streams/:app/:stream" element={<StreamPage />} />
        <Route path="/compare" element={<ComparePage />} />
        <Route path="/turn" element={<TurnPage />} />
        <Route path="/history" element={<HistoryPage />} />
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
