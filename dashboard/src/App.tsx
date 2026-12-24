import { useState } from 'react';
import { EventsTable } from './components/EventsTable';
import { HealthWidget } from './components/HealthWidget';
import { apiBaseUrl } from './api';
import { useHealth } from './useHealth';

const REFRESH_SECONDS = [5, 6, 7, 8, 9, 10];

export function App() {
  const [refreshSeconds, setRefreshSeconds] = useState(REFRESH_SECONDS[0]);
  const { state, refresh } = useHealth(refreshSeconds * 1000);
  const lastRefreshedAt =
    state.kind === 'ready'
      ? state.health.last_refreshed_at ?? null
      : null;

  return (
    <div className="mx-auto max-w-5xl px-4 py-8 sm:px-6">
      <header className="mb-6 flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
        <div>
          <h1 className="text-xl font-semibold tracking-tight">Soroban SQL Sync</h1>
          <p className="mt-1 break-all text-sm text-slate-600">
            Sync status of the indexer at <code className="font-mono">{apiBaseUrl()}</code>
          </p>
        </div>
        <label className="flex items-center gap-2 text-sm text-slate-700">
          Auto-refresh every
          <select
            value={refreshSeconds}
            onChange={(event) => setRefreshSeconds(Number(event.target.value))}
            className="rounded-md border border-slate-300 bg-white px-2 py-1 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-indigo-600"
          >
            {REFRESH_SECONDS.map((seconds) => (
              <option key={seconds} value={seconds}>
                {seconds} s
              </option>
            ))}
          </select>
        </label>
      </header>
      <main className="grid gap-6 md:grid-cols-3">
        <div className="md:col-span-1">
          <HealthWidget state={state} onRefresh={refresh} />
        </div>
        <div className="md:col-span-2">
          <EventsTable refreshIntervalMs={refreshSeconds * 1000} lastRefreshedAt={lastRefreshedAt} />
        </div>
      </main>
    </div>
  );
}
