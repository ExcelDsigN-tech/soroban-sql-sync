import { useEffect, useId, useState, type FormEvent } from 'react';
import { configuredContracts, isContractId, PAGE_SIZES, type ContractEvent } from '../api';
import { useEvents } from '../useEvents';

/** Pages needed for `total` events at `pageSize` per page (at least one). */
export function pageCount(total: number, pageSize: number): number {
  return Math.max(1, Math.ceil(total / pageSize));
}

/**
 * Event data as display text. Event data comes from on-chain contracts, so it
 * is only ever rendered as a React text node (escaped), never as HTML.
 */
export function formatData(data: unknown): string {
  if (data === null || data === undefined) return '';
  if (typeof data === 'string') return data;
  try {
    return JSON.stringify(data);
  } catch {
    return String(data);
  }
}

export function formatLastRefreshedAt(value: string | null | undefined): string {
  if (!value) return 'Unavailable';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return 'Unavailable';
  return date.toLocaleString();
}

const short = (value: string) => (value.length > 16 ? `${value.slice(0, 8)}…${value.slice(-6)}` : value);

/**
 * Events for one contract (#109): a contract picker, a table fed by
 * `GET /events/{contract_id}`, and paging with `page` and `page_size`.
 */
export function EventsTable({
  contracts = configuredContracts(),
  refreshIntervalMs,
  lastRefreshedAt,
}: {
  contracts?: string[];
  refreshIntervalMs?: number;
  lastRefreshedAt?: string | null;
}) {
  const [contractId, setContractId] = useState<string | null>(contracts[0] ?? null);
  const [draft, setDraft] = useState(contracts[0] ?? '');
  const [inputError, setInputError] = useState<string | null>(null);
  const [page, setPage] = useState(1);
  const [pageSize, setPageSize] = useState<number>(PAGE_SIZES[1]);
  const { state, retry } = useEvents(contractId, page, pageSize, refreshIntervalMs);
  const inputId = useId();
  const listId = useId();
  const errorId = useId();

  const pick = (event: FormEvent) => {
    event.preventDefault();
    const id = draft.trim().toUpperCase();
    if (!isContractId(id)) {
      setInputError('Enter a contract id: C followed by 55 letters and digits.');
      return;
    }
    setInputError(null);
    setContractId(id);
    setPage(1);
  };

  const pages = state.kind === 'ready' ? pageCount(state.page.total, state.page.page_size) : 1;
  const readyPage = state.kind === 'ready' ? state.page.page : null;

  // A refresh can shrink the total while the user is on a high page. Move to the
  // last valid page so its events load, instead of stranding them on an empty one.
  useEffect(() => {
    if (readyPage !== null && readyPage > pages) setPage(pages);
  }, [readyPage, pages]);

  return (
    <section aria-labelledby={`${listId}-title`} aria-busy={state.kind === 'loading'} className="rounded-lg border border-slate-200 bg-white p-4 shadow-sm">
      <div className="flex items-center justify-between gap-3">
        <h2 id={`${listId}-title`} className="text-base font-semibold">Recent events</h2>
        <p className="text-xs text-slate-500">
          Last refreshed:{' '}
          {formatLastRefreshedAt(lastRefreshedAt)}
        </p>
      </div>

      <form onSubmit={pick} className="mt-3 flex flex-col gap-2 sm:flex-row sm:items-end">
        <div className="flex-1">
          <label htmlFor={inputId} className="block text-sm font-medium text-slate-700">Contract</label>
          <input
            id={inputId}
            list={contracts.length ? listId : undefined}
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            placeholder="C…"
            spellCheck={false}
            autoComplete="off"
            aria-invalid={inputError ? true : undefined}
            aria-describedby={inputError ? errorId : undefined}
            className="mt-1 w-full rounded border border-slate-300 px-2 py-1 font-mono text-sm"
          />
          {contracts.length > 0 && (
            <datalist id={listId}>
              {contracts.map((id) => <option key={id} value={id} />)}
            </datalist>
          )}
        </div>
        <button type="submit" className="rounded bg-slate-900 px-3 py-1.5 text-sm font-medium text-white hover:bg-slate-700">
          Show events
        </button>
      </form>
      {inputError && <p id={errorId} className="mt-1 text-sm text-red-700">{inputError}</p>}

      <div className="mt-4">
        {state.kind === 'idle' && (
          <p data-testid="events-idle" className="text-sm text-slate-600">Pick a contract to see its indexed events.</p>
        )}
        {state.kind === 'loading' && (
          <p data-testid="events-loading" className="animate-pulse text-sm text-slate-500">Loading events…</p>
        )}
        {state.kind === 'error' && (
          <div role="alert" data-testid="events-error" className="rounded border border-red-300 bg-red-50 p-3 text-sm text-red-800">
            <p>Could not load events: {state.message}</p>
            <button type="button" onClick={retry} className="mt-2 font-medium underline">Try again</button>
          </div>
        )}
        {state.kind === 'ready' && state.refreshError && (
          <div role="alert" className="mb-3 rounded border border-red-300 bg-red-50 p-3 text-sm text-red-800">
            <p>Could not refresh events: {state.refreshError}</p>
            <button type="button" onClick={retry} className="mt-2 font-medium underline">Try again</button>
          </div>
        )}
        {state.kind === 'ready' && state.page.events.length === 0 && (
          <p data-testid="events-empty" className="rounded border border-dashed border-slate-300 p-3 text-sm text-slate-600">
            {state.page.total === 0
              ? 'No events indexed for this contract yet.'
              : `No events on page ${Math.min(state.page.page, pages)}. There are ${pages} page(s).`}
          </p>
        )}
        {state.kind === 'ready' && state.page.events.length > 0 && <EventRows events={state.page.events} />}
      </div>

      {state.kind === 'ready' && state.page.total > 0 && (
        <nav aria-label="Event pages" className="mt-3 flex flex-wrap items-center gap-3 text-sm">
          <button type="button" onClick={() => setPage((p) => p - 1)} disabled={page <= 1} className="rounded border border-slate-300 px-2 py-1 disabled:opacity-40">
            Previous
          </button>
          <span>
            Page {Math.min(state.page.page, pages)} of {pages} · {state.page.total.toLocaleString('en-US')} events
          </span>
          <button type="button" onClick={() => setPage((p) => p + 1)} disabled={page >= pages} className="rounded border border-slate-300 px-2 py-1 disabled:opacity-40">
            Next
          </button>
          <label className="ml-auto flex items-center gap-1">
            Per page
            <select
              value={pageSize}
              onChange={(e) => { setPageSize(Number(e.target.value)); setPage(1); }}
              className="rounded border border-slate-300 px-1 py-0.5"
            >
              {PAGE_SIZES.map((size) => <option key={size} value={size}>{size}</option>)}
            </select>
          </label>
        </nav>
      )}
    </section>
  );
}

function EventRows({ events }: { events: ContractEvent[] }) {
  return (
    <div className="overflow-x-auto">
      <table className="w-full text-left text-sm">
        <thead className="border-b border-slate-200 text-slate-600">
          <tr>
            <th scope="col" className="py-1 pr-3 font-medium">Ledger</th>
            <th scope="col" className="py-1 pr-3 font-medium">Type</th>
            <th scope="col" className="py-1 pr-3 font-medium">Transaction</th>
            <th scope="col" className="py-1 font-medium">Data</th>
          </tr>
        </thead>
        <tbody>
          {events.map((event) => (
            <tr key={event.id} className="border-b border-slate-100 align-top">
              <td className="py-1 pr-3 tabular-nums">{event.ledger_seq.toLocaleString('en-US')}</td>
              <td className="py-1 pr-3">{event.event_type ?? '—'}</td>
              <td className="py-1 pr-3 font-mono" title={event.tx_hash}>{short(event.tx_hash)}</td>
              <td className="max-w-xs py-1 font-mono break-all">{formatData(event.data)}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
