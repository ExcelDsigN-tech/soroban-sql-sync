import { useEffect, useState } from 'react';
import { fetchEvents, type EventPage } from './api';

export type EventsState =
  | { kind: 'idle' }
  | { kind: 'loading' }
  | { kind: 'error'; message: string }
  | { kind: 'ready'; page: EventPage };

/**
 * Loads one page of `GET /events/{contract_id}` whenever the contract, page or
 * page size changes. A request still in flight is cancelled when a new one
 * starts or the component unmounts, so a slow page never replaces a newer one.
 * `retry` re-runs the current request.
 */
export function useEvents(
  contractId: string | null,
  page: number,
  pageSize: number,
): { state: EventsState; retry: () => void } {
  const [state, setState] = useState<EventsState>({ kind: 'idle' });
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    if (!contractId) {
      setState({ kind: 'idle' });
      return;
    }
    const controller = new AbortController();
    setState({ kind: 'loading' });
    fetchEvents(contractId, page, pageSize, controller.signal).then(
      (result) => {
        if (!controller.signal.aborted) setState({ kind: 'ready', page: result });
      },
      (error: unknown) => {
        if (controller.signal.aborted) return;
        setState({ kind: 'error', message: error instanceof Error ? error.message : String(error) });
      },
    );
    return () => controller.abort();
  }, [contractId, page, pageSize, attempt]);

  return { state, retry: () => setAttempt((n) => n + 1) };
}
