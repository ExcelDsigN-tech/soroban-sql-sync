import { afterEach, describe, expect, it, vi } from 'vitest';
import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { EventsTable, formatData, formatLastRefreshedAt, pageCount } from './EventsTable';

const A = `C${'A'.repeat(55)}`;
const B = `C${'B'.repeat(55)}`;

function event(id: number, data: unknown = { amount: id }) {
  return {
    id, ledger_seq: 1000 + id, tx_hash: `${'f'.repeat(60)}${String(id).padStart(4, '0')}`, contract_id: A,
    event_type: 'transfer', topics: '["transfer"]', data, created_at: '2026-12-01T00:00:00Z',
  };
}
function page(events: unknown[], total: number, pageNo = 1, pageSize = 50) {
  return new Response(JSON.stringify({ contract_id: A, total, page: pageNo, page_size: pageSize, events }), {
    status: 200, headers: { 'Content-Type': 'application/json' },
  });
}
/** A fetch whose responses the test releases one at a time. */
function controllableFetch() {
  const pending: Array<(response: Response) => void> = [];
  const fetchMock = vi.fn((_url: string, _init?: RequestInit) => new Promise<Response>((resolve) => pending.push(resolve)));
  return { fetchMock, respond: (response: Response) => pending.shift()!(response) };
}
const urlOf = (call: unknown[]) => new URL(String(call[0]), 'http://dashboard.test');

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('EventsTable (#109)', () => {
  it('shows and updates the last-refreshed timestamp, with a missing-value fallback', () => {
    const fetchMock = vi.fn();
    vi.stubGlobal('fetch', fetchMock);
    const { rerender } = render(
      <EventsTable contracts={[]} lastRefreshedAt={null} />,
    );
    expect(screen.getByText(/Last refreshed:/)).toHaveTextContent('Unavailable');

    rerender(
      <EventsTable
        contracts={[]}
        lastRefreshedAt="2026-12-22T19:31:08Z"
      />,
    );
    expect(screen.getByText(/Last refreshed:/)).not.toHaveTextContent('Unavailable');
  });

  it('waits for a contract when none is configured, without calling the API', () => {
    const fetchMock = vi.fn();
    vi.stubGlobal('fetch', fetchMock);
    render(<EventsTable contracts={[]} />);
    expect(screen.getByTestId('events-idle')).toBeInTheDocument();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('shows the picked contract\'s events in a table', async () => {
    const { fetchMock, respond } = controllableFetch();
    vi.stubGlobal('fetch', fetchMock);
    render(<EventsTable contracts={[]} />);

    await userEvent.type(screen.getByLabelText('Contract'), A.toLowerCase());
    await userEvent.click(screen.getByRole('button', { name: 'Show events' }));
    expect(screen.getByTestId('events-loading')).toBeInTheDocument();
    const url = urlOf(fetchMock.mock.calls[0]!);
    expect(url.pathname).toBe(`/api/events/${A}`);
    expect(url.searchParams.get('page')).toBe('1');
    expect(url.searchParams.get('page_size')).toBe('50');

    respond(page([event(1), event(2)], 2));
    const table = await screen.findByRole('table');
    const rows = within(table).getAllByRole('row');
    expect(rows).toHaveLength(3); // header + 2 events
    expect(within(rows[1]!).getByText('1,001')).toBeInTheDocument();
    expect(within(rows[1]!).getByText('{"amount":1}')).toBeInTheDocument();
    expect(screen.getByText(/Page 1 of 1 · 2 events/)).toBeInTheDocument();
  });

  it('starts with the first configured contract and offers the others', async () => {
    const { fetchMock, respond } = controllableFetch();
    vi.stubGlobal('fetch', fetchMock);
    const { container } = render(<EventsTable contracts={[A, B]} />);
    expect(urlOf(fetchMock.mock.calls[0]!).pathname).toBe(`/api/events/${A}`);
    expect([...container.querySelectorAll('datalist option')].map((o) => o.getAttribute('value'))).toEqual([A, B]);
    respond(page([event(1)], 1));
    await screen.findByRole('table');
  });

  it('pages with page and page_size', async () => {
    const { fetchMock, respond } = controllableFetch();
    vi.stubGlobal('fetch', fetchMock);
    render(<EventsTable contracts={[A]} />);
    respond(page([event(1)], 120, 1, 50));
    await screen.findByText(/Page 1 of 3 · 120 events/);
    expect(screen.getByRole('button', { name: 'Previous' })).toBeDisabled();

    await userEvent.click(screen.getByRole('button', { name: 'Next' }));
    expect(urlOf(fetchMock.mock.calls[1]!).searchParams.get('page')).toBe('2');
    respond(page([event(51)], 120, 2, 50));
    await screen.findByText(/Page 2 of 3/);

    await userEvent.selectOptions(screen.getByLabelText('Per page'), '100');
    const sized = urlOf(fetchMock.mock.calls[2]!);
    expect(sized.searchParams.get('page_size')).toBe('100');
    expect(sized.searchParams.get('page')).toBe('1'); // a new page size starts over
    respond(page([event(1)], 120, 1, 100));
    await screen.findByText(/Page 1 of 2/);
    await userEvent.click(screen.getByRole('button', { name: 'Next' }));
    respond(page([event(101)], 120, 2, 100));
    await screen.findByText(/Page 2 of 2/);
    expect(screen.getByRole('button', { name: 'Next' })).toBeDisabled();
  });

  it('moves to the last valid page when a refresh shrinks the total', async () => {
    const originalSetInterval = globalThis.setInterval;
    let refresh: (() => void) | undefined;
    vi.spyOn(globalThis, 'setInterval').mockImplementation(((
      handler: TimerHandler,
      timeout?: number,
      ...args: unknown[]
    ) => {
      if (timeout !== 25) return originalSetInterval(handler, timeout, ...(args as never[]));
      refresh = () => {
        if (typeof handler === 'function') handler(...args);
      };
      return 987654321;
    }) as typeof setInterval);
    const { fetchMock, respond } = controllableFetch();
    vi.stubGlobal('fetch', fetchMock);
    render(<EventsTable contracts={[A]} refreshIntervalMs={25} />);

    respond(page([event(1)], 150, 1));
    await screen.findByText(/Page 1 of 3/);
    await userEvent.click(screen.getByRole('button', { name: 'Next' }));
    respond(page([event(2)], 150, 2));
    await screen.findByText(/Page 2 of 3/);
    await userEvent.click(screen.getByRole('button', { name: 'Next' }));
    respond(page([event(3)], 150, 3));
    await screen.findByText(/Page 3 of 3/);

    // A refresh now reports only 60 events: page 3 no longer exists.
    expect(fetchMock).toHaveBeenCalledTimes(3);
    refresh!();
    expect(fetchMock).toHaveBeenCalledTimes(4);
    expect(urlOf(fetchMock.mock.calls[3]!).searchParams.get('page')).toBe('3');
    respond(page([], 60, 3));
    await vi.waitFor(() => {
      const last = urlOf(fetchMock.mock.calls[fetchMock.mock.calls.length - 1]!);
      expect(last.searchParams.get('page')).toBe('2');
    });
    for (const [, text] of [...document.body.textContent!.matchAll(/Page (\d+) of (\d+)/g)].map((m) => [m[1], m[0]])) {
      const [x, y] = text!.match(/\d+/g)!.map(Number);
      expect(x).toBeLessThanOrEqual(y!);
    }
    respond(page([event(4)], 60, 2));
    await screen.findByText(/Page 2 of 2/);
    expect(screen.queryByTestId('events-empty')).not.toBeInTheDocument();
  });

  it('has distinct loading, empty and error states, and retries after an error', async () => {
    const { fetchMock, respond } = controllableFetch();
    vi.stubGlobal('fetch', fetchMock);
    render(<EventsTable contracts={[A]} />);
    expect(screen.getByTestId('events-loading')).toBeInTheDocument();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();

    respond(new Response(JSON.stringify({ error: 'database unavailable', code: 'unavailable' }), { status: 503 }));
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('database unavailable');
    expect(screen.queryByTestId('events-loading')).not.toBeInTheDocument();
    expect(screen.queryByRole('table')).not.toBeInTheDocument();

    await userEvent.click(within(alert).getByRole('button', { name: 'Try again' }));
    expect(fetchMock).toHaveBeenCalledTimes(2);
    respond(page([], 0));
    expect(await screen.findByTestId('events-empty')).toHaveTextContent('No events indexed for this contract yet.');
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    expect(screen.queryByRole('table')).not.toBeInTheDocument();
  });

  it('rejects a malformed contract id without calling the API', async () => {
    const fetchMock = vi.fn();
    vi.stubGlobal('fetch', fetchMock);
    render(<EventsTable contracts={[]} />);
    await userEvent.type(screen.getByLabelText('Contract'), 'not-a-contract');
    await userEvent.click(screen.getByRole('button', { name: 'Show events' }));
    expect(screen.getByText(/Enter a contract id/)).toBeInTheDocument();
    expect(screen.getByLabelText('Contract')).toHaveAttribute('aria-invalid', 'true');
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it('never inserts event fields as HTML', async () => {
    const { fetchMock, respond } = controllableFetch();
    vi.stubGlobal('fetch', fetchMock);
    const { container } = render(<EventsTable contracts={[A]} />);
    const hostile = '<img src=x onerror="alert(1)"><b>bold</b>';
    respond(page([{ ...event(1, hostile), event_type: '<script>x</script>' }], 1));
    await screen.findByRole('table');
    expect(screen.getByText(hostile)).toBeInTheDocument();
    expect(screen.getByText('<script>x</script>')).toBeInTheDocument();
    expect(container.querySelector('img, b, script')).toBeNull();
  });

  it('ignores a slow page that a newer request replaced', async () => {
    const { fetchMock, respond } = controllableFetch();
    vi.stubGlobal('fetch', fetchMock);
    render(<EventsTable contracts={[A]} />);
    respond(page([event(1)], 120));
    await screen.findByText(/Page 1 of 3/);
    await userEvent.click(screen.getByRole('button', { name: 'Next' })); // request 2, still pending

    const input = screen.getByLabelText('Contract');
    await userEvent.clear(input);
    await userEvent.type(input, B);
    await userEvent.click(screen.getByRole('button', { name: 'Show events' })); // request 3
    expect(fetchMock.mock.calls[1]![1]!.signal!.aborted).toBe(true);
    expect(urlOf(fetchMock.mock.calls[2]!).pathname).toBe(`/api/events/${B}`);

    respond(page([event(77)], 120, 2)); // late answer for the aborted page-2 request
    respond(page([], 0)); // B has no events
    expect(await screen.findByTestId('events-empty')).toBeInTheDocument();
    expect(screen.queryByText('1,077')).not.toBeInTheDocument();
  });
});

describe('helpers', () => {
  it('pageCount is at least one', () => {
    expect(pageCount(0, 50)).toBe(1);
    expect(pageCount(50, 50)).toBe(1);
    expect(pageCount(51, 50)).toBe(2);
  });
  it('formatData renders values as plain text', () => {
    expect(formatData(null)).toBe('');
    expect(formatData('<b>x</b>')).toBe('<b>x</b>');
    expect(formatData({ a: [1, 2] })).toBe('{"a":[1,2]}');
  });
  it('formats a refresh timestamp and provides a fallback', () => {
    expect(formatLastRefreshedAt('2026-12-22T19:31:08Z')).not.toBe('Unavailable');
    expect(formatLastRefreshedAt(null)).toBe('Unavailable');
    expect(formatLastRefreshedAt('not-a-timestamp')).toBe('Unavailable');
  });
});
