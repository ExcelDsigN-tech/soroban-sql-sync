import { useCallback, useEffect, useRef, useState } from 'react';
import { fetchHealth, type Health } from './api';

export type HealthState =
  | { kind: 'loading' }
  | { kind: 'error'; message: string }
  | { kind: 'ready'; health: Health; checkedAt: Date; refreshError?: string };

/**
 * Loads `GET /health` on mount, whenever `refresh` is called, and every
 * `intervalMs` when one is given. A background tick keeps the current data on
 * screen instead of flashing the loading state. A request still in flight is
 * cancelled when a new one starts or the component unmounts, so a slow
 * response never overwrites a newer one.
 */
export function useHealth(intervalMs?: number): { state: HealthState; refresh: () => void } {
  const [state, setState] = useState<HealthState>({ kind: 'loading' });
  const inFlight = useRef<AbortController | null>(null);

  const load = useCallback((showLoading: boolean) => {
    inFlight.current?.abort();
    const controller = new AbortController();
    inFlight.current = controller;
    if (showLoading) setState({ kind: 'loading' });

    fetchHealth(controller.signal).then(
      (health) => {
        if (!controller.signal.aborted) setState({ kind: 'ready', health, checkedAt: new Date() });
      },
      (error: unknown) => {
        if (controller.signal.aborted) return;
        const message = error instanceof Error ? error.message : String(error);
        setState((cur) => (!showLoading && cur.kind === 'ready' ? { ...cur, refreshError: message } : { kind: 'error', message }));
      },
    );
  }, []);

  const refresh = useCallback(() => load(true), [load]);

  useEffect(() => {
    load(true);
    return () => inFlight.current?.abort();
  }, [load]);

  useEffect(() => {
    if (intervalMs === undefined) return;
    const id = setInterval(() => load(false), intervalMs);
    return () => clearInterval(id);
  }, [intervalMs, load]);

  return { state, refresh };
}
