import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen } from '@testing-library/react';
import { App } from './App';

const healthy = { status: 'ok', database: 'connected', ingestion: 'idle', latest_ledger: 1234567 };

function jsonResponse(body: unknown) {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { 'Content-Type': 'application/json' },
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
});
