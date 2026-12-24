import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { App } from './App';

const healthy = { status: 'ok', database: 'connected', ingestion: 'idle', latest_ledger: 1234567 };
const contractA = `C${'A'.repeat(55)}`;
const contractB = `C${'B'.repeat(55)}`;

function jsonResponse(body: unknown) {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { 'Content-Type': 'application/json' },
  });
}

function eventsResponse(contractId: string, id: number, pageNo: number) {
  return jsonResponse({
    contract_id: contractId,
    total: 120,
    page: pageNo,
    page_size: 50,
    events: [{
      id,
      ledger_seq: 2000 + id,
      tx_hash: 'f'.repeat(64),
      contract_id: contractId,
      event_type: 'transfer',
      topics: '["transfer"]',
      data: { amount: id },
      created_at: '2026-12-01T00:00:00Z',
    }],
  });
}

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe('App auto-refresh', () => {
  it('offers intervals from 5 to 10 seconds and defaults to 5', () => {
    vi.stubGlobal('fetch', vi.fn(async () => jsonResponse(healthy)));
    render(<App />);

    const select = screen.getByLabelText(/auto-refresh every/i) as HTMLSelectElement;
    expect(select.value).toBe('5');
    expect(Array.from(select.options).map((option) => option.value)).toEqual(['5', '6', '7', '8', '9', '10']);
  });

  it('refreshes in the background without showing the loading state', async () => {
    vi.useFakeTimers();
    const fetchMock = vi.fn(async () => jsonResponse(healthy));
    vi.stubGlobal('fetch', fetchMock);
    render(<App />);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.queryByTestId('health-loading')).toBeNull();
    const afterFirstLoad = fetchMock.mock.calls.length;

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    expect(fetchMock.mock.calls.length).toBe(afterFirstLoad + 1);
    expect(screen.queryByTestId('health-loading')).toBeNull();
    expect(screen.getByText('Soroban SQL Sync')).toBeInTheDocument();
  });

  it('refreshes the selected contract and page at the chosen interval without hiding the table', async () => {
    vi.useFakeTimers();
    const pendingEvents: Array<(response: Response) => void> = [];
    const eventUrls: URL[] = [];
    const fetchMock = vi.fn((input: RequestInfo | URL) => {
      const url = new URL(String(input), 'http://dashboard.test');
      if (url.pathname === '/api/health') return Promise.resolve(jsonResponse(healthy));
      eventUrls.push(url);
      return new Promise<Response>((resolve) => pendingEvents.push(resolve));
    });
    vi.stubGlobal('fetch', fetchMock);
    render(<App />);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });

    fireEvent.change(screen.getByLabelText(/auto-refresh every/i), { target: { value: '7' } });
    const contractInput = screen.getByLabelText('Contract');
    fireEvent.change(contractInput, { target: { value: contractA } });
    fireEvent.click(screen.getByRole('button', { name: 'Show events' }));
    await act(async () => pendingEvents.shift()!(eventsResponse(contractA, 1, 1)));
    fireEvent.click(screen.getByRole('button', { name: 'Next' }));
    await act(async () => pendingEvents.shift()!(eventsResponse(contractA, 51, 2)));

    fireEvent.change(contractInput, { target: { value: contractB } });
    fireEvent.click(screen.getByRole('button', { name: 'Show events' }));
    await act(async () => pendingEvents.shift()!(eventsResponse(contractB, 1, 1)));
    fireEvent.click(screen.getByRole('button', { name: 'Next' }));
    await act(async () => pendingEvents.shift()!(eventsResponse(contractB, 51, 2)));

    expect(screen.getByText('2,051')).toBeInTheDocument();
    expect(screen.getByText(/Page 2 of 3/)).toBeInTheDocument();
    expect(eventUrls).toHaveLength(4);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(6_999);
    });
    expect(eventUrls).toHaveLength(4);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1);
    });

    const refreshedUrl = eventUrls[4]!;
    expect(refreshedUrl.pathname).toBe(`/api/events/${contractB}`);
    expect(refreshedUrl.searchParams.get('page')).toBe('2');
    expect(refreshedUrl.searchParams.get('page_size')).toBe('50');
    expect(screen.getByText('2,051')).toBeInTheDocument();
    expect(screen.queryByTestId('events-loading')).not.toBeInTheDocument();

    await act(async () => pendingEvents.shift()!(eventsResponse(contractB, 99, 2)));
    expect(screen.getByText('2,099')).toBeInTheDocument();
    expect(screen.getByText(/Page 2 of 3/)).toBeInTheDocument();
  });
});
