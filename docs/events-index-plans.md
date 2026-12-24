# Events query plans and the `contract_id` index

Plans for the two queries behind `GET /events/{contract_id}`, before and after
`20261219000000_events_by_contract_composite.sql`, and what they mean for the
older single-column index (#209).

## Decision

**Keep `idx_contract_events_contract_id`.** The composite index does not make it
unused:

- Every `/events` request runs a count next to the page query. Without a ledger
  range, PostgreSQL still picks the single-column index for that count, and for
  a busy contract the count is the slowest part of the request.
- Equal `contract_id` values are deduplicated, so the single-column index is
  2.6 MB where the composite index is 30 MB. Counting the busiest contract's
  50,942 events reads 45 buffers instead of 649 and takes about 11 ms instead of
  about 16 ms.
- In 300 requests through the API with both indexes in place it served 260
  scans (see [Index usage](#index-usage)).

The price is one more index to maintain: inserting 50,000 rows took about 14%
longer with it. Ingestion is limited by RPC pages of at most 10,000 events, so
the read side wins.

The index could be dropped if the API stops returning an exact `total`, or
returns an estimate. Without that count, the only plans that still use it are
the type-filtered ones and deep pages, where the composite index costs about the
same.

Nothing else depends on it. The only queries on `contract_events` that filter by
contract are `get_events_by_contract_filtered` and
`count_events_by_contract_filtered`. The table's one foreign key is `ledger_seq`,
whose cascading deletes use `idx_contract_events_ledger_seq`. `redecode` reads by
`event_type` and `id`. `scripts/load-test.sh` deletes with
`contract_id LIKE 'CLOADTEST%'`, which neither index serves in a non-C collation.

## Setup

- PostgreSQL 17.12 (x86_64, Linux) with the default configuration
  (`shared_buffers` 128 MB, `work_mem` 4 MB), `en_US.UTF-8`, on a laptop with an
  Intel Core i5-1145G7. A desktop session was running, so read the times as
  relative; buffer counts do not depend on that.
- The first three migrations, then 300,000 events with the script below: 60,000
  ledgers with 5 events each and 200 contracts with a skewed share of them.
- Three states in turn: **before** (single-column index only), **both** (after
  the composite migration and `ANALYZE`), and **composite only** (after dropping
  `idx_contract_events_contract_id`).
- Contracts: *hot* has 50,942 events, *mid* (the median) 797 and *cold* (the
  smallest) 481.
- The SQL is the text `EventRepository` builds, as a prepared statement with the
  same parameters. Each was executed twice to warm the cache and then run with
  `EXPLAIN (ANALYZE, BUFFERS)`. Filters: ledgers 1,030,000 to 1,035,000 and type
  `approve` (10% of events), with `LIMIT 50`. Page 101 is `OFFSET 5000`, which is
  past the end for *mid* and *cold*.

<details>
<summary>Seed script</summary>

```sql
-- 300,000 events over 60,000 ledgers and 200 contracts, inserted in ledger
-- order like live ingestion. The cubed random() skews events towards a few
-- busy contracts.
SELECT setseed(0.42);

INSERT INTO ledgers (sequence, timestamp)
SELECT 1000000 + s, TIMESTAMPTZ '2026-01-01' + s * INTERVAL '5 seconds'
FROM generate_series(0, 59999) AS s;

INSERT INTO contract_events
    (event_id, ledger_seq, tx_hash, contract_id, event_type, topics, data)
SELECT lpad(n::text, 19, '0') || '-0000000000',
       1000000 + n / 5,
       md5(n::text) || md5('tx' || n),
       'C' || upper(substr(md5(c::text) || md5('c' || c), 1, 55)),
       t,
       json_build_array(t, 'G' || upper(substr(md5('a' || n) || md5('b' || n), 1, 55)))::text,
       jsonb_build_object('asset', 'USDC', 'amount', (n * 1000)::text)
FROM (
    SELECT n,
           floor(200 * power(random(), 3))::int AS c,
           (ARRAY['transfer','transfer','transfer','transfer','transfer','transfer',
                  'swap','swap','mint','approve'])[1 + floor(random() * 10)::int] AS t
    FROM generate_series(0, 299999) AS n
    OFFSET 0
) AS e
ORDER BY n;

VACUUM (ANALYZE) ledgers, contract_events;
```

</details>

## Before and after

### Page query, smallest contract

Before, the planner walks every contract's events from the newest ledger and
throws away those of other contracts:

```text
Limit  (cost=34.39..1726.31 rows=50 width=268) (actual time=7.787..14.059 rows=50 loops=1)
  Buffers: shared hit=4161
  ->  Incremental Sort  (cost=34.39..20845.03 rows=615 width=268) (actual time=7.785..14.047 rows=50 loops=1)
        Sort Key: ledger_seq DESC, id DESC
        Presorted Key: ledger_seq
        Full-sort Groups: 2  Sort Method: quicksort  Average Memory: 41kB  Peak Memory: 41kB
        Buffers: shared hit=4161
        ->  Index Scan using idx_contract_events_ledger_seq on contract_events  (cost=0.42..20817.42 rows=615 width=268) (actual time=0.107..13.972 rows=51 loops=1)
              Filter: ((contract_id)::text = 'C0E65972DCE68DAD4D52D063967F0A705EF79C1FB82ABA242AABED10'::text)
              Rows Removed by Filter: 37461
              Buffers: shared hit=4161
Planning Time: 0.240 ms
Execution Time: 14.094 ms
```

After, it reads exactly the 50 rows it returns, already in order:

```text
Limit  (cost=0.42..199.15 rows=50 width=268) (actual time=0.013..0.062 rows=50 loops=1)
  Buffers: shared hit=53
  ->  Index Scan using idx_contract_events_contract_id_ledger_seq on contract_events  (cost=0.42..2436.77 rows=613 width=268) (actual time=0.012..0.055 rows=50 loops=1)
        Index Cond: ((contract_id)::text = 'C0E65972DCE68DAD4D52D063967F0A705EF79C1FB82ABA242AABED10'::text)
        Buffers: shared hit=53
Planning Time: 0.117 ms
Execution Time: 0.080 ms
```

### Page query, busiest contract

This contract has a sixth of all events, so walking the ledger index finds 50 of
them almost at once and the planner keeps doing so. Before:

```text
Limit  (cost=1.00..23.00 rows=50 width=268) (actual time=0.118..0.177 rows=50 loops=1)
  Buffers: shared hit=39
  ->  Incremental Sort  (cost=1.00..22613.93 rows=51390 width=268) (actual time=0.117..0.169 rows=50 loops=1)
        Sort Key: ledger_seq DESC, id DESC
        Presorted Key: ledger_seq
        Full-sort Groups: 2  Sort Method: quicksort  Average Memory: 41kB  Peak Memory: 41kB
        Buffers: shared hit=39
        ->  Index Scan using idx_contract_events_ledger_seq on contract_events  (cost=0.42..20817.42 rows=51390 width=268) (actual time=0.014..0.124 rows=51 loops=1)
              Filter: ((contract_id)::text = 'CCFCD208495D565EF66E7DFF9F98764DAB0FCE403C178FA57404C1CC'::text)
              Rows Removed by Filter: 280
              Buffers: shared hit=39
Planning Time: 0.112 ms
Execution Time: 0.196 ms
```

After:

```text
Limit  (cost=1.01..23.14 rows=50 width=268) (actual time=0.127..0.188 rows=50 loops=1)
  Buffers: shared hit=39
  ->  Incremental Sort  (cost=1.01..22598.74 rows=51040 width=268) (actual time=0.126..0.180 rows=50 loops=1)
        Sort Key: ledger_seq DESC, id DESC
        Presorted Key: ledger_seq
        Full-sort Groups: 2  Sort Method: quicksort  Average Memory: 41kB  Peak Memory: 41kB
        Buffers: shared hit=39
        ->  Index Scan using idx_contract_events_ledger_seq on contract_events  (cost=0.42..20817.42 rows=51040 width=268) (actual time=0.015..0.134 rows=51 loops=1)
              Filter: ((contract_id)::text = 'CCFCD208495D565EF66E7DFF9F98764DAB0FCE403C178FA57404C1CC'::text)
              Rows Removed by Filter: 280
              Buffers: shared hit=39
Planning Time: 0.151 ms
Execution Time: 0.210 ms
```

sqlx prepares its statements, so PostgreSQL may switch to a generic plan after
five executions on a connection. That plan does use the composite index:

```text
Limit  (cost=576.89..1153.35 rows=150 width=268) (actual time=0.025..0.057 rows=50 loops=1)
  Buffers: shared hit=18
  ->  Index Scan using idx_contract_events_contract_id_ledger_seq on contract_events  (cost=0.42..5765.05 rows=1500 width=268) (actual time=0.024..0.049 rows=50 loops=1)
        Index Cond: ((contract_id)::text = $1)
        Buffers: shared hit=18
Planning Time: 0.012 ms
Execution Time: 0.074 ms
```

### Count query, busiest contract

Before:

```text
Aggregate  (cost=1260.22..1260.23 rows=1 width=8) (actual time=11.912..11.912 rows=1 loops=1)
  Buffers: shared hit=45
  ->  Index Only Scan using idx_contract_events_contract_id on contract_events  (cost=0.42..1131.75 rows=51390 width=0) (actual time=0.020..6.690 rows=50942 loops=1)
        Index Cond: (contract_id = 'CCFCD208495D565EF66E7DFF9F98764DAB0FCE403C178FA57404C1CC'::text)
        Heap Fetches: 0
        Buffers: shared hit=45
Planning Time: 0.119 ms
Execution Time: 11.935 ms
```

With both indexes, the single-column index is still chosen:

```text
Aggregate  (cost=1249.22..1249.23 rows=1 width=8) (actual time=11.795..11.796 rows=1 loops=1)
  Buffers: shared hit=45
  ->  Index Only Scan using idx_contract_events_contract_id on contract_events  (cost=0.42..1121.62 rows=51040 width=0) (actual time=0.018..6.613 rows=50942 loops=1)
        Index Cond: (contract_id = 'CCFCD208495D565EF66E7DFF9F98764DAB0FCE403C178FA57404C1CC'::text)
        Heap Fetches: 0
        Buffers: shared hit=45
Planning Time: 0.098 ms
Execution Time: 11.817 ms
```

Composite index only:

```text
Aggregate  (cost=3649.22..3649.23 rows=1 width=8) (actual time=17.009..17.010 rows=1 loops=1)
  Buffers: shared hit=649
  ->  Index Only Scan using idx_contract_events_contract_id_ledger_seq on contract_events  (cost=0.42..3521.62 rows=51040 width=0) (actual time=0.027..11.781 rows=50942 loops=1)
        Index Cond: (contract_id = 'CCFCD208495D565EF66E7DFF9F98764DAB0FCE403C178FA57404C1CC'::text)
        Heap Fetches: 0
        Buffers: shared hit=649
Planning Time: 0.159 ms
Execution Time: 17.038 ms
```

The same count, five runs at a time, alternating between the two states:

```text
composite only: 21.264 ms 19.496 ms 15.883 ms 15.652 ms 25.208 ms
both: 10.882 ms 10.865 ms 10.791 ms 10.928 ms 10.723 ms
composite only: 15.681 ms 15.600 ms 15.628 ms 15.787 ms 15.042 ms
both: 10.667 ms 10.733 ms 10.392 ms 10.857 ms 10.649 ms
composite only: 15.821 ms 15.934 ms 15.629 ms 15.925 ms 15.781 ms
both: 10.825 ms 10.626 ms 10.527 ms 10.980 ms 10.956 ms
```

## All filter variants

Each cell lists the indexes used, the execution time and the shared buffers touched.
*single* is `idx_contract_events_contract_id`, *composite* is
`idx_contract_events_contract_id_ledger_seq`, *ledger* is
`idx_contract_events_ledger_seq` and *type* is `idx_contract_events_event_type`.

### Custom plans (planned for the actual values)

| Contract | Query | Before | Both indexes | Composite only |
|---|---|---|---|---|
| hot | page 1, no filter | ledger, 0.196 ms, 39 | ledger, 0.210 ms, 39 | ledger, 0.210 ms, 39 |
| hot | page 101, no filter | ledger, 16.317 ms, 3312 | ledger, 15.955 ms, 3312 | ledger, 16.314 ms, 3312 |
| hot | page 1, ledger range | ledger, 0.400 ms, 33 | ledger, 0.221 ms, 33 | ledger, 0.206 ms, 33 |
| hot | page 1, type | ledger, 1.188 ms, 325 | ledger, 1.164 ms, 325 | ledger, 1.203 ms, 325 |
| hot | page 1, range and type | ledger, 1.228 ms, 353 | ledger, 1.253 ms, 353 | ledger, 1.310 ms, 353 |
| hot | count, no filter | single, 11.935 ms, 45 | single, 11.817 ms, 45 | composite, 17.038 ms, 649 |
| hot | count, ledger range | ledger, 9.559 ms, 2774 | composite, 1.481 ms, 58 | composite, 1.461 ms, 58 |
| hot | count, type | single + type, 19.127 ms, 4215 | single + type, 19.178 ms, 4215 | composite + type, 21.229 ms, 4819 |
| hot | count, range and type | ledger, 9.678 ms, 2774 | ledger, 9.360 ms, 2774 | ledger, 9.219 ms, 2774 |
| mid | page 1, no filter | ledger, 6.776 ms, 2162 | composite, 0.100 ms, 51 | composite, 0.195 ms, 51 |
| mid | page 101, no filter | single, 2.457 ms, 772 | single, 2.368 ms, 772 | composite, 2.478 ms, 782 |
| mid | page 1, ledger range | ledger + single, 2.172 ms, 128 | composite, 0.212 ms, 63 | composite, 0.199 ms, 63 |
| mid | page 1, type | single + type, 4.753 ms, 92 | single + type, 4.765 ms, 92 | composite + type, 4.818 ms, 102 |
| mid | page 1, range and type | single + type, 4.705 ms, 92 | composite, 0.184 ms, 63 | composite, 0.153 ms, 63 |
| mid | count, no filter | single, 0.253 ms, 4 | single, 0.215 ms, 4 | composite, 0.318 ms, 14 |
| mid | count, ledger range | ledger + single, 2.118 ms, 128 | composite, 0.079 ms, 5 | composite, 0.060 ms, 5 |
| mid | count, type | single + type, 4.703 ms, 92 | single + type, 4.669 ms, 92 | composite + type, 4.928 ms, 102 |
| mid | count, range and type | single + type, 6.422 ms, 92 | composite, 0.145 ms, 63 | composite, 0.144 ms, 63 |
| cold | page 1, no filter | ledger, 14.094 ms, 4161 | composite, 0.080 ms, 53 | composite, 0.083 ms, 53 |
| cold | page 101, no filter | single, 1.561 ms, 469 | single, 1.493 ms, 469 | composite, 1.520 ms, 476 |
| cold | page 1, ledger range | ledger + single, 3.085 ms, 100 | composite, 0.135 ms, 34 | composite, 0.119 ms, 34 |
| cold | page 1, type | single + type, 4.763 ms, 86 | single + type, 4.891 ms, 86 | composite + type, 4.891 ms, 93 |
| cold | page 1, range and type | single + type, 6.747 ms, 86 | composite, 0.108 ms, 34 | composite, 0.099 ms, 34 |
| cold | count, no filter | single, 0.151 ms, 4 | single, 0.157 ms, 4 | composite, 0.200 ms, 11 |
| cold | count, ledger range | ledger + single, 1.967 ms, 100 | composite, 0.048 ms, 4 | composite, 0.046 ms, 4 |
| cold | count, type | single + type, 4.545 ms, 86 | single + type, 4.576 ms, 86 | composite + type, 4.634 ms, 93 |
| cold | count, range and type | single + type, 4.686 ms, 86 | composite, 0.101 ms, 34 | composite, 0.102 ms, 34 |

### Generic plans (`plan_cache_mode = force_generic_plan`)

| Contract | Query | Before | Both indexes | Composite only |
|---|---|---|---|---|
| hot | page 1, no filter | ledger, 0.195 ms, 39 | composite, 0.074 ms, 18 | composite, 0.062 ms, 18 |
| hot | page 101, no filter | ledger, 17.096 ms, 3312 | composite, 3.950 ms, 1299 | composite, 3.941 ms, 1299 |
| hot | page 1, ledger range | ledger, 0.185 ms, 33 | composite, 0.069 ms, 15 | composite, 0.093 ms, 15 |
| hot | page 1, type | single + type, 23.703 ms, 4215 | composite, 0.232 ms, 129 | composite, 0.242 ms, 129 |
| hot | page 1, range and type | ledger + single, 11.868 ms, 1141 | composite, 4.605 ms, 1088 | composite, 4.159 ms, 1088 |
| hot | count, no filter | single, 11.387 ms, 45 | single, 11.839 ms, 45 | composite, 17.046 ms, 649 |
| hot | count, ledger range | ledger + single, 11.406 ms, 1141 | composite, 1.505 ms, 58 | composite, 1.470 ms, 58 |
| hot | count, type | single + type, 18.898 ms, 4215 | single + type, 19.688 ms, 4215 | composite + type, 21.443 ms, 4819 |
| hot | count, range and type | ledger + single, 11.784 ms, 1141 | composite, 3.728 ms, 1088 | composite, 4.072 ms, 1088 |
| mid | page 1, no filter | ledger, 6.997 ms, 2162 | composite, 0.120 ms, 51 | composite, 0.089 ms, 51 |
| mid | page 101, no filter | ledger, 108.785 ms, 33262 | composite, 0.959 ms, 782 | composite, 0.865 ms, 782 |
| mid | page 1, ledger range | ledger, 7.657 ms, 2333 | composite, 0.118 ms, 52 | composite, 0.085 ms, 52 |
| mid | page 1, type | single + type, 4.769 ms, 92 | composite, 0.762 ms, 671 | composite, 0.742 ms, 671 |
| mid | page 1, range and type | ledger + single, 2.022 ms, 128 | composite, 0.119 ms, 63 | composite, 0.180 ms, 63 |
| mid | count, no filter | single, 0.232 ms, 4 | single, 0.236 ms, 4 | composite, 0.328 ms, 14 |
| mid | count, ledger range | ledger + single, 2.084 ms, 128 | composite, 0.106 ms, 5 | composite, 0.082 ms, 5 |
| mid | count, type | single + type, 4.570 ms, 92 | single + type, 5.002 ms, 92 | composite + type, 4.795 ms, 102 |
| mid | count, range and type | ledger + single, 2.201 ms, 128 | composite, 0.148 ms, 63 | composite, 0.109 ms, 63 |
| cold | page 1, no filter | ledger, 13.546 ms, 4161 | composite, 0.087 ms, 53 | composite, 0.106 ms, 53 |
| cold | page 101, no filter | ledger, 107.689 ms, 33262 | composite, 0.555 ms, 476 | composite, 0.559 ms, 476 |
| cold | page 1, ledger range | ledger, 9.134 ms, 2774 | composite, 0.084 ms, 34 | composite, 0.084 ms, 34 |
| cold | page 1, type | single + type, 4.774 ms, 86 | composite, 0.457 ms, 433 | composite, 0.482 ms, 433 |
| cold | page 1, range and type | ledger + single, 1.887 ms, 100 | composite, 0.077 ms, 34 | composite, 0.111 ms, 34 |
| cold | count, no filter | single, 0.217 ms, 4 | single, 0.153 ms, 4 | composite, 0.177 ms, 11 |
| cold | count, ledger range | ledger + single, 1.950 ms, 100 | composite, 0.069 ms, 4 | composite, 0.073 ms, 4 |
| cold | count, type | single + type, 4.633 ms, 86 | single + type, 4.617 ms, 86 | composite + type, 4.611 ms, 93 |
| cold | count, range and type | ledger + single, 1.937 ms, 100 | composite, 0.105 ms, 34 | composite, 0.106 ms, 34 |

## Verifying composite index usage

To confirm on a running instance that `idx_contract_events_contract_id_ledger_seq`
(added in `migrations/20261219000000_events_by_contract_composite.sql`) is present
and being scanned by PostgreSQL, run:

```sql
SELECT indexrelname,
       idx_scan,
       idx_tup_read,
       idx_tup_fetch,
       idx_scan > 0 AS used
FROM pg_stat_user_indexes
WHERE relname = 'contract_events'
ORDER BY idx_scan DESC, indexrelname;
```

Or run the helper script against your database:

```bash
DATABASE_URL=postgres://postgres:postgres@localhost:5432/soroban_sql_sync \
  ./scripts/verify-composite-index.sh
```

At service startup, `storage::check_composite_index_usage` also queries
`pg_stat_user_indexes` and logs `idx_scan`, `idx_tup_read`, `idx_tup_fetch`, and
`used` for `idx_contract_events_contract_id_ledger_seq`. Expect `idx_scan > 0`
once `/events/{contract_id}` page queries have been served for typical contracts
(or after five executions on a connection when PostgreSQL switches to the generic
plan).

## Single-event lookups by `event_id`

`migrations/20261205000000_contract_event_id.sql` creates a unique B-tree index
`idx_contract_events_event_id` on `contract_events(event_id)`. In PostgreSQL a
unique B-tree index serves equality lookups (`WHERE event_id = $1`) with an
`Index Scan using idx_contract_events_event_id` just as efficiently as a
non-unique B-tree index, while also enforcing idempotent `ON CONFLICT (event_id)
DO NOTHING` inserts. Adding a second non-unique index on `event_id` would
duplicate storage and write overhead with no read benefit.

## Index usage

`pg_stat_user_indexes` after `pg_stat_reset()` and 300 requests to the running
API with both indexes in place: 20 for each of the three contracts and the five
filter variants above.

```text
                indexrelname                | idx_scan | idx_tup_read | idx_tup_fetch | used 
--------------------------------------------+----------+--------------+---------------+------
 idx_contract_events_contract_id_ledger_seq |      265 |       223140 |          4390 | t
 idx_contract_events_contract_id            |      260 |      3184320 |             0 | t
 idx_contract_events_event_type             |      100 |      3007000 |             0 | t
 idx_contract_events_ledger_seq             |       75 |       803705 |        803705 | t
 contract_events_pkey                       |        0 |            0 |             0 | f
 idx_contract_events_event_id               |        0 |            0 |             0 | f
 idx_contract_events_created_at             |        0 |            0 |             0 | f
(7 rows)
```

## Insert cost

Inserting the newest 50,000 events again under new event ids, in a transaction
that is rolled back, with a `VACUUM` between runs:

```text
both: 2583.700 ms (00:02.584)
composite only: 2261.361 ms (00:02.261)
both: 2568.735 ms (00:02.569)
composite only: 2227.224 ms (00:02.227)
both: 2786.132 ms (00:02.786)
composite only: 2283.779 ms (00:02.284)
both: 2588.378 ms (00:02.588)
composite only: 2467.419 ms (00:02.467)
```
