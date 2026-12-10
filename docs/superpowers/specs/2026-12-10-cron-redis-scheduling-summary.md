# CRON jobs on Redis timers: summary

**Proposal, not built yet.** This is the short version.
[The full workflow](2026-12-10-cron-redis-scheduling-workflow.md) has the details, the failure cases (F1–F20)
and the open decisions (D1–D20). The ids here match it.

## 1. Who does what

| Piece | What it does | Talks to |
|---|---|---|
| **Timer** | One alarm per ACTIVE CRON job, kept in Redis: the job id and its next fire time, nothing else | (stored in Redis) |
| **Ticker** | New loop. Every 250 ms it moves timers due within the next 60 s into a Redis Stream | Redis only |
| **Booker** | New loop. Takes a due timer off the stream and *books* the run: inserts the `executions` row (the row pg_cron inserts today), moves `cron_next_run_at` forward and sets the next timer | Postgres, then Redis |
| **Watchdog** | Runs inside the booker every 30 s. Sets a timer again for any job whose timer Redis lost | Postgres, then Redis |
| **Worker** | Existing. Claims the `QUEUED` row when `run_at` arrives and calls the endpoint. Unchanged | Postgres |

The ticker, booker and watchdog run in the existing worker binary
(`INVOKR_WORKER_ROLES=poller,ticker,booker`).

**Rule:** Postgres decides and Redis only reminds. If Redis loses or duplicates a timer, the result is either
a no-op or a short delay.

## 2. The flow

```mermaid
sequenceDiagram
    participant A as API
    participant PG as Postgres
    participant R as Redis
    participant T as Ticker
    participant B as Booker
    participant W as Worker
    A->>PG: INSERT job with cron_next_run_at = first fire, COMMIT
    A->>R: ZADD timer, score = first fire
    T->>R: every 250 ms, move timers due within 60 s to the stream, one atomic Lua step
    B->>R: read the fire from the stream
    B->>PG: lock job row, check fire time equals cron_next_run_at
    B->>PG: INSERT QUEUED execution, advance cron_next_run_at, COMMIT
    B->>R: ZADD next timer, then ack the fire
    W->>PG: claim the execution when run_at arrives, as today
```

## 3. Create

- The API validates the job and computes the first fire in the job's time zone. It inserts the row with
  `cron_next_run_at` set and commits.
- Only then does it set the timer: `ZADD ivk:timers:{s} <fire ms> "<schema>|<job_id>"`, where
  `s = crc32(job_id) % 64`.
- The commit comes first so the booker never receives a fire for a row that doesn't exist yet.
- If Redis is down, the API still returns 201, and the watchdog sets the timer within about 2.5 min (D2).

## 4. Ticker

- One Lua script per shard picks the timers whose score is at most now + 60 s. In one atomic step it removes
  them from the sorted set and appends them to that shard's stream. It reads the time from Redis's clock.
- Any number of ticker pods can run. There's no leader and no locking: if two pods sweep the same shard, the
  second finds nothing left to move.
- Firing 60 s early is deliberate. It gives the booker a minute of slack, and the HTTP call still waits
  for `run_at`.

## 5. Booker (the core)

For each fire `(job, t)`:

1. Lock the job row (`SELECT … FOR UPDATE`).
2. If the job is gone or not ACTIVE: ack the fire and stop.
3. If `t` doesn't equal `cron_next_run_at`, the fire is stale or already booked. Set the timer again from the
   row, ack, and stop.
4. Otherwise, insert one `QUEUED` execution with `run_at = t` and the key `cron_<job_id>_<t ms>`. The key is
   unique per occurrence. Today's key uses `now()`, so the unique index can't catch a repeat.
5. Move `cron_next_run_at` to the next fire, or retire the job if that fire falls past `ends_at`. Commit.
6. Set the next timer, then ack the stream entry.

If the booker dies before the ack, another booker reclaims the entry after 30 s. The retry books nothing new.
A fire more than 5 min late (after an outage) follows the misfire policy. The default books one run
immediately (D7).

## 6. Worker

Claims and retries are unchanged. One change: for CRON runs, the worker sends the per-occurrence key as
`x-invokr-idempotency-key` instead of the job's key, so receivers don't drop every run after the first (D11).

## 7. Update and cancel

- **Update:** lock the old row and cancel its unstarted `QUEUED` runs (D8). Retire it, create the new version,
  and commit. Then remove the old timer and set the new one.
- **Cancel:** retire the job and cancel its unstarted `QUEUED` runs (D9). Commit, then remove the timer.
- Removing a timer is best effort. A leftover timer finds the job RETIRED and is dropped.

## 8. Recovery

- **Watchdog, every 30 s:** the booker normally moves `cron_next_run_at` forward 60 s before it is due. So an
  ACTIVE job whose `cron_next_run_at` is more than 2 min in the past has lost its timer, and the watchdog sets
  it again. This should normally find nothing.
- **Sentinel, one marker key per shard:** if the marker is missing, Redis lost that shard's data, and every
  timer in the shard is rebuilt from Postgres.

## 9. What can go wrong

| Case | Result |
|---|---|
| Redis down when a job is created | First run up to about 2.5 min late |
| A ticker pod dies, or two tickers race | Nothing: the Lua step is atomic |
| Every ticker is down | Runs are late by the length of the outage, then follow the misfire policy |
| Redis loses its last second of writes, or a whole node | Duplicate fires are no-ops. Lost timers are restored by the watchdog or a sentinel rebuild |
| A booker dies at any step | The entry is reclaimed after 30 s, with no double booking |
| Postgres down | Fires wait in the stream and are booked on recovery |
| A worker dies mid-call | Retried as today, with the same idempotency key |

## 10. Guarantees

- Postgres is the record, and every timer can be rebuilt from it.
- One occurrence books at most one execution (row lock + equality check + unique index).
- `cron_next_run_at` only moves forward.
- Every ACTIVE job fires: at worst about 2.5 min late after Redis loses data, or late by the length of an
  outage.
- Delivery is at least once, with a per-occurrence idempotency key.

## 11. Redis persistence (AOF) and AWS

**AOF is optional.** Postgres is the record, so persistence only decides how often the watchdog has to step in:

- If Redis loses its last few writes (for example, a failover to an asynchronous replica), the extra fires are
  no-ops, and the watchdog restores any lost timer at most about 2.5 min late.
- If Redis loses a whole node, that shard's sentinel disappears and the shard is rebuilt from Postgres.

**Must have:** Redis 7+ or Valkey, Lua scripts and Streams, `maxmemory-policy noeviction`, at least one
replica.

| Where | Choice | What can be lost |
|---|---|---|
| Self-hosted | Redis 7+ or Valkey, AOF `everysec`, `noeviction`, 1 replica | About 1 s of writes in a crash restart |
| **AWS (proposed)** | ElastiCache for Valkey, node-based, Multi-AZ, at least 1 replica, custom parameter group with `noeviction` (the default is `volatile-lru`) | Recent writes on failover. ElastiCache has no AOF: AWS documents Multi-AZ and AOF as mutually exclusive for Redis OSS |
| AWS, add-on | ElastiCache durability, asynchronous writes. No extra cost | Up to 10 s. Failed nodes restore from a Multi-AZ log, so rebuilds become rare |
| AWS, zero loss | ElastiCache durability with synchronous writes, or MemoryDB. Extra cost, and writes take single-digit ms | No acknowledged write |
| AWS, serverless | ElastiCache Serverless | Works (our keys have no TTL, so nothing is evicted), but persistence isn't configurable |

Before choosing, smoke-test Lua and Streams on the chosen AWS option. The AWS docs don't say whether they work
with the durability option or on MemoryDB. Details are in §15.3 and D14 of the full doc.

## 12. What changes compared with today

| Today (pg_cron) | With Redis timers |
|---|---|
| Needs the pg_cron extension (preload, restart, superuser) | Needs Redis 7+ or Valkey with `noeviction`. AOF is optional (§11) |
| Ignores the time zone: a 09:00 IST job fires at 14:30 IST | Fires at 09:00 IST |
| Dedup key built from `now()`, so repeated ticks aren't caught | Dedup key built from the occurrence time |
| `cron_next_run_at` is wrong after the first run | Always holds the next fire |
| Ticks missed during an outage are skipped silently | Handled by the misfire policy |
| A reaper job retires jobs at `ends_at` | The booker retires them |
| Library-mode CRON jobs never fire | They fire (D15) |

There's no schema change in v1. Cutover is per workspace: unschedule pg_cron first, then arm the Redis timers.
If both are live at once, every run happens twice.

## 13. Decisions that need input

- **D10:** fixing time zones changes when existing non-UTC jobs fire. Do we notify their owners before
  cutover?
- **D8 / D9:** should update and cancel also cancel a run that's already booked?
- **D2 / D3:** should the API return 201 when Redis is down, and should the API write to Redis at all?
- **D7:** should the default misfire policy be one run immediately (`FIRE_ONCE`)?
- **D12:** should we remove the reaper?
- **D15:** library mode without Redis needs a Postgres-only fallback. Do we build it?
- **D17:** should pg_cron be removed from the migrations that fresh installs run?
- **D14:** which Redis on AWS: plain ElastiCache Multi-AZ, ElastiCache with durability, or MemoryDB?
