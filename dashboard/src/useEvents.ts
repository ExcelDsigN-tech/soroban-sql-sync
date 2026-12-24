import { useCallback, useEffect, useRef, useState } from 'react';
import { fetchEvents, type EventPage } from './api';

export type EventsState =
  | { kind: 'idle' }
  | { kind: 'loading' }
  | { kind: 'error'; message: string }
  | { kind: 'ready'; page: EventPage; refreshError?: string; stale?: boolean };

/**
 * Loads one page of `GET /events/{contract_id}` whenever the contract, page or
 * page size changes, and refreshes it at `intervalMs` when given. Background
 * refreshes keep the current page visible. A request still in flight is
 * cancelled when its inputs change or the component unmounts.
 */
export function useEvents(
  contractId: string | null,
  page: number,
  pageSize: number,
  intervalMs?: number,
): { state: EventsState; retry: () => void } {
  const [state, setState] = useState<EventsState>({ kind: 'idle' });
  const [attempt, setAttempt] = useState(0);
  const inFlight = useRef<AbortController | null>(null);

  const load = useCallback((showLoading: boolean) => {
    if (!contractId) {
      setState({ kind: 'idle' });
      return;
    }
    if (inFlight.current && !inFlight.current.signal.aborted) return;

    const controller = new AbortController();
    inFlight.current = controller;
    if (showLoading) setState({ kind: 'loading' });

    fetchEvents(contractId, page, pageSize, controller.signal).then(
      (result) => {
        if (!controller.signal.aborted) setState({ kind: 'ready', page: result });
      },
      (error: unknown) => {
        if (controller.signal.aborted) return;
        const message = error instanceof Error ? error.message : String(error);
        // #232: always surface a stale marker; keep the last page visible.
        setState((current) =>
          current.kind === 'ready'
            ? { ...current, refreshError: message, stale: true }
            : { kind: 'error', message },
        );
      },
    ).finally(() => {
      if (inFlight.current === controller) inFlight.current = null;
    });
  }, [contractId, page, pageSize]);

  useEffect(() => {
    load(true);
    return () => {
      inFlight.current?.abort();
      inFlight.current = null;
    };
  }, [load, attempt]);

  useEffect(() => {
    if (intervalMs === undefined || !contractId) return;
    const id = setInterval(() => load(false), intervalMs);
    return () => clearInterval(id);
  }, [contractId, intervalMs, load]);

  return { state, retry: () => setAttempt((n) => n + 1) };
}
