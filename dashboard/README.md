# Dashboard

A web dashboard for the indexer: Vite, React, TypeScript and Tailwind CSS. It
reads the indexer's REST API and shows its health and recent events. Both
refresh automatically on the selected 5 to 10 second interval.

## Requirements

- Node.js 22.12+ or 24 (the versions Vitest supports)
- A running indexer (see the [main README](../README.md)); its REST API listens
  on `API_ADDR`, `127.0.0.1:3000` by default

## Run against a local indexer

```bash
cd dashboard
npm install
npm run dev
```

Open the URL Vite prints (http://localhost:5173 by default).

In development, the app calls `/api/*` on the Vite dev server, which forwards
those requests to the indexer. The browser only talks to the dev server, so the
indexer needs no CORS setup. If your indexer is not on `http://localhost:3000`,
set `INDEXER_URL`:

```bash
INDEXER_URL=http://127.0.0.1:3077 npm run dev
```

## Configuration

Copy `.env.example` to `.env` to keep settings between runs.

| Variable | Used by | Default | Description |
|---|---|---|---|
| `VITE_API_URL` | the app, at build time | `/api` | Base URL of the indexer REST API, e.g. `https://indexer.example.com`. Baked into the bundle by `npm run build`. |
| `VITE_CONTRACT_IDS` | the app, at build time | empty | Contracts offered in the events picker, comma or space separated, e.g. the indexer's `CONTRACT_IDS`. The first one is shown on load. Any other contract id can still be typed in. |
| `INDEXER_URL` | `npm run dev` only | `http://localhost:3000` | Where the dev server proxies `/api` to when `VITE_API_URL` is unset. |

Setting `VITE_API_URL` makes the browser call the indexer directly from another
origin. Add the dashboard's origin to the indexer's `CORS_ALLOWED_ORIGINS`, e.g.
`CORS_ALLOWED_ORIGINS=https://dashboard.example.com`. Without CORS, use the dev
proxy, or serve the built app and the API from the same origin behind a reverse
proxy that maps `/api` to the indexer.

## Build and test

```bash
npm run build      # type-checks, then writes the static site to dist/
npm run preview    # serves dist/ locally
npm test           # Vitest and Testing Library, no indexer needed
npm run typecheck
```

## What it shows

**Indexer health**, from `GET /health`:

- `status`, `database` and `ingestion`, each coloured by value: green for
  healthy values such as `ok` and `connected`, amber for `degraded`,
  red for failures such as `stalled` or `unavailable`. Values it does not know are shown
  as-is in grey.
- `latest_ledger`, the highest ledger stored, or "none yet".
- A loading state while the request runs, and an error state with the API's
  message when it fails or the indexer cannot be reached.
- A Refresh button.

**Recent events**, from `GET /events/{contract_id}`:

- A contract picker: type any contract id (`C…`, 56 characters) or pick one
  of `VITE_CONTRACT_IDS`. A malformed id is rejected before any request.
- A table of the contract's events: ledger, event type, transaction hash and
  data. Every field is rendered as text, never as HTML, because event data
  comes from on-chain contracts.
- Previous/Next paging and a page size of 25, 50 or 100, sent to the API as
  `page` and `page_size`.
- Separate loading, empty ("No events indexed for this contract yet") and
  error states; the error state shows the API's message and a Try again
  button. Background refreshes keep the current table and page visible. A
  request that a newer one replaced is cancelled.

## Layout

```
src/
  api.ts                     REST client; reads VITE_API_URL
  useHealth.ts               loads /health and cancels stale requests
  useEvents.ts               loads one /events page and cancels stale requests
  components/HealthWidget.tsx
  components/EventsTable.tsx contract picker, events table and paging (#109)
  App.tsx, main.tsx
```
