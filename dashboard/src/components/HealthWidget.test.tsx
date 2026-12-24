import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { App } from '../App';
import { toneOf } from './HealthWidget';

const healthy = { status: 'ok', database: 'connected', ingestion: 'idle', latest_ledger: 1234567 };

function jsonResponse(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

/** A fetch whose responses the test releases one at a time. */
function controllableFetch() {
  const pending: Array<(response: Response) => void> = [];
  const fetchMock = vi.fn(
    () => new Promise<Response>((resolve) => pending.push(resolve)),
  );
  return { fetchMock, respond: (response: Response) => pending.shift()!(response) };
}

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe('HealthWidget', () => {
  it('shows a loading state, then the live health data', async () => {
    const { fetchMock, respond } = controllableFetch();
    vi.stubGlobal('fetch', fetchMock);
    render(<App />);

    expect(screen.getByTestId('health-loading')).toBeInTheDocument();
    expect(screen.getByRole('region', { name: 'Indexer health' })).toHaveAttribute('aria-busy', 'true');
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();

    respond(jsonResponse(200, healthy));

    const status = await screen.findByText('Status');
    const list = status.closest('dl')!;
    expect(within(list).getByText('ok')).toHaveAttribute('data-tone', 'good');
    expect(within(list).getByText('connected')).toHaveAttribute('data-tone', 'good');
    expect(within(list).getByText('idle')).toHaveAttribute('data-tone', 'warn');
    expect(within(list).getByText('1,234,567')).toBeInTheDocument();
    expect(screen.queryByTestId('health-loading')).not.toBeInTheDocument();
    expect(fetchMock).toHaveBeenCalledWith('/api/health', expect.any(Object));
  });

  it('says when no ledger has been indexed yet', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(200, { ...healthy, latest_ledger: null })));
    render(<App />);
    expect(await screen.findByText('none yet')).toBeInTheDocument();
  });

  it('shows an error state distinct from loading, and recovers on refresh', async () => {
    const { fetchMock, respond } = controllableFetch();
    vi.stubGlobal('fetch', fetchMock);
    render(<App />);

    respond(jsonResponse(500, { error: 'An internal server error occurred', code: 'internal_error' }));
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('Cannot load indexer health');
    expect(alert).toHaveTextContent('An internal server error occurred');
    expect(screen.queryByTestId('health-loading')).not.toBeInTheDocument();

    await userEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    expect(screen.getByTestId('health-loading')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Refresh' })).toBeDisabled();

    respond(jsonResponse(200, healthy));
    expect(await screen.findByText('1,234,567')).toBeInTheDocument();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('shows an unreachable API as an error', async () => {
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new TypeError('Failed to fetch')));
    render(<App />);
    expect(await screen.findByRole('alert')).toHaveTextContent('Cannot reach the indexer API at /api/health');
  });

  it('colours unknown status values neutrally instead of hiding them', () => {
    expect(toneOf('OK')).toBe('good');
    expect(toneOf('disconnected')).toBe('bad');
    expect(toneOf('something-new')).toBe('neutral');
  });

  it('keeps the last health reading on background refresh failure and clears the warning on recovery', async () => {
    vi.useFakeTimers();
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(200, healthy))
      .mockResolvedValueOnce(
        jsonResponse(503, { error: 'Database temporarily unavailable', code: 'unavailable' }),
      )
      .mockResolvedValueOnce(
        jsonResponse(200, { ...healthy, latest_ledger: 2345678 }),
      );
    vi.stubGlobal('fetch', fetchMock);
    render(<App />);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByText('1,234,567')).toBeInTheDocument();
    expect(screen.queryByTestId('health-refresh-error')).not.toBeInTheDocument();

    // First background tick fails: keep existing values and show a non-blocking warning.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    expect(screen.getByText('1,234,567')).toBeInTheDocument();
    expect(screen.queryByTestId('health-loading')).not.toBeInTheDocument();
    const warning = screen.getByTestId('health-refresh-error');
    expect(warning).toHaveTextContent('Could not refresh indexer health: Database temporarily unavailable');

    // Next background tick succeeds: clear the warning and update the reading.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    expect(screen.queryByTestId('health-refresh-error')).not.toBeInTheDocument();
    expect(screen.getByText('2,345,678')).toBeInTheDocument();
  });

  it('still shows loading and full error state on manual refresh after a background failure', async () => {
    vi.useFakeTimers();
    const { fetchMock, respond } = controllableFetch();
    vi.stubGlobal('fetch', fetchMock);
    render(<App />);

    await act(async () => {
      respond(jsonResponse(200, healthy));
    });
    expect(screen.getByText('1,234,567')).toBeInTheDocument();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_000);
    });
    await act(async () => {
      respond(jsonResponse(500, { error: 'Transient error', code: 'internal_error' }));
    });
    expect(screen.getByTestId('health-refresh-error')).toBeInTheDocument();

    // Manual retry via the warning's Try again button triggers a full loading/error cycle.
    await act(async () => {
      screen.getByRole('button', { name: 'Try again' }).click();
    });
    expect(screen.getByTestId('health-loading')).toBeInTheDocument();

    await act(async () => {
      respond(jsonResponse(500, { error: 'Still down', code: 'internal_error' }));
    });
    expect(screen.getByRole('alert')).toHaveTextContent('Cannot load indexer health');
    expect(screen.getByRole('alert')).toHaveTextContent('Still down');
  });
});
