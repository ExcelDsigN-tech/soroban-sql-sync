/**
 * Client for the indexer REST API. The base URL comes from `VITE_API_URL` at
 * build time; without it, requests go to `/api` on the same origin, which the
 * dev server proxies to the indexer (see vite.config.ts).
 */

/** `GET /health`, as served by `src/api/handlers.rs`. */
export interface Health {
  status: string;
  database: string;
  ingestion: string;
  latest_ledger: number | null;
  last_refreshed_at: string | null;
}

/** A request that did not produce the expected response. */
export class ApiRequestError extends Error {
  /** HTTP status, or `null` when the request never got a response. */
  readonly status: number | null;

  constructor(message: string, status: number | null) {
    super(message);
    this.name = 'ApiRequestError';
    this.status = status;
  }
}

export function apiBaseUrl(env: ImportMetaEnv = import.meta.env): string {
  const configured = env.VITE_API_URL?.trim();
  return (configured || '/api').replace(/\/+$/, '');
}

async function getJson(
  path: string,
  signal?: AbortSignal,
  acceptBody: (body: unknown) => boolean = () => false,
): Promise<unknown> {
  const url = `${apiBaseUrl()}${path}`;
  let response: Response;
  try {
    response = await fetch(url, { headers: { Accept: 'application/json' }, signal });
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === 'AbortError') throw cause;
    throw new ApiRequestError(`Cannot reach the indexer API at ${url}`, null);
  }

  const body: unknown = await response.json().catch(() => null);
  if (!response.ok && !acceptBody(body)) {
    // The API answers errors with `{ "error": "...", "code": "..." }`.
    const message =
      isRecord(body) && typeof body.error === 'string'
        ? body.error
        : `The indexer API answered ${response.status} ${response.statusText}`.trim();
    throw new ApiRequestError(message, response.status);
  }
  return body;
}

export async function fetchHealth(signal?: AbortSignal): Promise<Health> {
  // An indexer without its database answers 503 with a normal health body.
  const body = await getJson('/health', signal, isHealthBody);
  if (!isHealthBody(body)) {
    throw new ApiRequestError('The /health response is not in the expected format', null);
  }
  return {
    status: body.status,
    database: body.database,
    ingestion: body.ingestion,
    latest_ledger: typeof body.latest_ledger === 'number' ? body.latest_ledger : null,
    last_refreshed_at: typeof body.last_refreshed_at === 'string' ? body.last_refreshed_at : null,
  };
}

/** One stored event from `GET /events/{contract_id}` (`ContractEvent` in `src/storage/models.rs`). */
export interface ContractEvent {
  id: number;
  ledger_seq: number;
  tx_hash: string;
  contract_id: string;
  event_type: string | null;
  topics: string | null;
  data: unknown;
  created_at: string;
}

/** One page of `GET /events/{contract_id}`. */
export interface EventPage {
  contract_id: string;
  total: number;
  page: number;
  page_size: number;
  events: ContractEvent[];
}

/** Page sizes the dashboard offers; the API accepts 1 to 500. */
export const PAGE_SIZES = [25, 50, 100] as const;

/** Soroban contract strkey: `C` followed by 55 base32 characters. */
const CONTRACT_ID = /^C[A-Z2-7]{55}$/;

export function isContractId(value: string): boolean {
  return CONTRACT_ID.test(value);
}

/**
 * Contracts offered in the picker, from `VITE_CONTRACT_IDS` (comma or space
 * separated) at build time. Invalid and duplicate entries are dropped.
 */
export function configuredContracts(env: ImportMetaEnv = import.meta.env): string[] {
  const ids = (env.VITE_CONTRACT_IDS ?? '')
    .split(/[\s,]+/)
    .map((id) => id.trim().toUpperCase())
    .filter(isContractId);
  return [...new Set(ids)];
}

export async function fetchEvents(
  contractId: string,
  page: number,
  pageSize: number,
  signal?: AbortSignal,
): Promise<EventPage> {
  const query = new URLSearchParams({ page: String(page), page_size: String(pageSize) });
  const body = await getJson(`/events/${encodeURIComponent(contractId)}?${query}`, signal);
  if (!isEventPage(body)) {
    throw new ApiRequestError('The /events response is not in the expected format', null);
  }
  return body;
}

function isEventPage(body: unknown): body is EventPage {
  return (
    isRecord(body) &&
    typeof body.contract_id === 'string' &&
    typeof body.total === 'number' &&
    typeof body.page === 'number' &&
    typeof body.page_size === 'number' &&
    Array.isArray(body.events) &&
    body.events.every(isContractEvent)
  );
}

function isContractEvent(event: unknown): event is ContractEvent {
  return (
    isRecord(event) &&
    typeof event.id === 'number' &&
    typeof event.ledger_seq === 'number' &&
    typeof event.tx_hash === 'string' &&
    typeof event.contract_id === 'string' &&
    (event.event_type === null || typeof event.event_type === 'string') &&
    (event.topics === null || typeof event.topics === 'string') &&
    typeof event.created_at === 'string'
  );
}

function isHealthBody(body: unknown): body is Omit<Health, 'latest_ledger'> & { latest_ledger?: number | null; last_refreshed_at?: string | null } {
  return (
    isRecord(body) &&
    typeof body.status === 'string' &&
    typeof body.database === 'string' &&
    typeof body.ingestion === 'string' &&
    (body.latest_ledger === null || body.latest_ledger === undefined || typeof body.latest_ledger === 'number') &&
    (body.last_refreshed_at === undefined ||
      body.last_refreshed_at === null ||
      typeof body.last_refreshed_at === 'string')
  );
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}
