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

## 3. What's in Redis

### 3.1 Keys

There are three keys per shard `s` (0–63). A job always lives in shard `s = crc32(job_id) % 64`.

| Key | Type | Holds | Written by | Read by |
|---|---|---|---|---|
| `ivk:timers:{s}` | Sorted set | One entry per ACTIVE CRON job. **Member** = `<schema_name>\|<job_id>`, **score** = next fire time in epoch ms (UTC) | API (`ZADD`, `ZREM`), booker and watchdog (`ZADD`) | Ticker (FIRE script) |
| `ivk:fires:{s}` | Stream | One entry per due timer, with fields `job` (the member) and `scheduled_for` (the score) | Ticker (`XADD` inside FIRE) | Booker, through the consumer group |
| `ivk:epoch:{s}` | String | Sentinel: the time this shard was last rebuilt | Booker, after a rebuild | Watchdog (`EXISTS`) |

**`scheduled_for`** is the time the run was *supposed* to happen, the timer's score, not the time any code
ran. It never changes for an occurrence, however many times the fire is delivered. The booker uses it to
check the fire against `cron_next_run_at`, as the execution's `run_at`, in the dedup key
`cron_<job_id>_<scheduled_for>`, and to compute the next fire time, so the schedule never drifts.

Example for one job (workspace schema `payments`, `0 9 * * *` in `Asia/Kolkata`, shard 52):

```text
ivk:timers:{52}   member  "payments|7f3a9c2e-1b4d-4c8a-9e21-5d6f7a8b9c0d"
                  score   1796959800000                      (11 Dec 2026 03:30 UTC = 09:00 IST)

ivk:fires:{52}    entry   1796959740100-0                    (id Redis assigns: ms when moved, then a sequence number)
                  fields  job           "payments|7f3a9c2e-1b4d-4c8a-9e21-5d6f7a8b9c0d"
                          scheduled_for 1796959800000

ivk:epoch:{52}    "1796900000000"                     (example: when shard 52 was last rebuilt)
```

- **`{s}` in braces is a Redis Cluster hash tag.** All three keys of a shard land on the same node. That lets
  one Lua script remove a timer and append the fire in a single atomic step.
- **The member carries the schema name** because each workspace has its own Postgres schema. The booker needs
  it to open the right `jobs` table.
- **One member per job.** `ZADD` with the same member replaces the score, so setting a timer twice is
  harmless.
- **Nothing else is in Redis:** no cron expression, payload, endpoint or status. Those stay in Postgres.
- `ivk` is a configurable prefix (D19).

### 3.2 How the stream is consumed

- **Consumer group:** each fires stream has one consumer group, named `booker`. That makes 64 streams with 64
  groups, all named `booker`. Each booker process creates them at startup and ignores "already exists":
  `XGROUP CREATE ivk:fires:{s} booker 0 MKSTREAM`. The start id is `0`, not `$`, so entries written before the
  group existed aren't skipped.
- **Consumers:** each booker process joins every group as one consumer, named by its worker id. The group
  hands each entry to exactly one consumer.
- **Read:** `XREADGROUP GROUP booker <worker_id> COUNT 100 STREAMS ivk:fires:{s} >`, one shard per call,
  round-robin across the 64 shards. Reading several shards in one call fails with `CROSSSLOT` in Redis
  Cluster.
- **Pending:** an entry that has been read stays in the group's pending list until it is acked.
- **Ack:** only after the Postgres commit and the next timer's `ZADD`: `XACK ivk:fires:{s} booker <id>`, then
  `XDEL ivk:fires:{s} <id>`, which keeps the stream short.
- **Crash recovery:** every 30 s each booker runs
  `XAUTOCLAIM ivk:fires:{s} booker <worker_id> 30000 0-0 COUNT 100`. This takes over entries another booker
  read but didn't ack within 30 s. Booking that entry again is a no-op.
- **Poison:** an entry delivered more than 10 times is logged, counted and acked. If the job is still ACTIVE,
  the watchdog sets its timer again. Failures caused by Postgres being down don't count towards the 10.
- **No `MAXLEN` trimming.** It drops the oldest entries whether or not they were acked, which would lose
  fires.
- **Only the booker uses the group.** The ticker writes to the stream, and the API and watchdog write only
  to the sorted set.

### 3.3 One occurrence through Redis

```text
API      ZADD ivk:timers:{52} 1796959800000 "payments|7f3a…"     timer set when the job is created
         (about 19 hours: nothing reads this job)
Ticker   03:29:00.1  FIRE: ZREM from timers + XADD to fires       entry 1796959740100-0, timer gone
Booker   XREADGROUP → entry pending, owned by this consumer
Booker   Postgres: lock row, book run_at 03:30, advance to 12 Dec 03:30, COMMIT
Booker   ZADD ivk:timers:{52} 1797046200000 "payments|7f3a…"     next timer
Booker   XACK + XDEL 1796959740100-0                               entry gone
Worker   03:30:00  claims the execution, calls the endpoint
```

At any moment an ACTIVE job has a timer in the sorted set, or an entry in the stream (read or not yet read).
Between the booker's `ZADD` and its ack it briefly has both. If it has neither, Redis lost it, and the
watchdog finds it.

## 4. Create

- The API validates the job and computes the first fire in the job's time zone. It inserts the row with
  `cron_next_run_at` set and commits.
- Only then does it set the timer: `ZADD ivk:timers:{s} <fire ms> "<schema>|<job_id>"`, where
  `s = crc32(job_id) % 64`.
- The commit comes first so the booker never receives a fire for a row that doesn't exist yet.
- If Redis is down, the API still returns 201, and the watchdog sets the timer within about 2.5 min (D2).

## 5. Ticker

- One Lua script per shard picks the timers whose score is at most now + 60 s. In one atomic step it removes
  them from the sorted set and appends them to that shard's stream. It reads the time from Redis's clock.
- Any number of ticker pods can run. There's no leader and no locking: if two pods sweep the same shard, the
  second finds nothing left to move.
- Firing 60 s early is deliberate. It gives the booker a minute of slack, and the HTTP call still waits
  for `run_at`.

## 6. Booker (the core)

For each fire `(job, t)`, where `t` is its `scheduled_for`:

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

## 7. Worker

Claims and retries are unchanged. One change: for CRON runs, the worker sends the per-occurrence key as
`x-invokr-idempotency-key` instead of the job's key, so receivers don't drop every run after the first (D11).

## 8. Update and cancel

- **Update:** lock the old row and cancel its unstarted `QUEUED` runs (D8). Retire it, create the new version,
  and commit. Then remove the old timer and set the new one.
- **Cancel:** retire the job and cancel its unstarted `QUEUED` runs (D9). Commit, then remove the timer.
- Removing a timer is best effort. A leftover timer finds the job RETIRED and is dropped.

## 9. Recovery

- **Watchdog, every 30 s:** the booker normally moves `cron_next_run_at` forward 60 s before it is due. So an
  ACTIVE job whose `cron_next_run_at` is more than 2 min in the past has lost its timer, and the watchdog sets
  it again. This should normally find nothing.
- **Sentinel, one marker key per shard:** if the marker is missing, Redis lost that shard's data, and every
  timer in the shard is rebuilt from Postgres.

## 10. What can go wrong

| Case | Result |
|---|---|
| Redis down when a job is created | First run up to about 2.5 min late |
| A ticker pod dies, or two tickers race | Nothing: the Lua step is atomic |
| Every ticker is down | Runs are late by the length of the outage, then follow the misfire policy |
| Redis loses its last second of writes, or a whole node | Duplicate fires are no-ops. Lost timers are restored by the watchdog or a sentinel rebuild |
| A booker dies at any step | The entry is reclaimed after 30 s, with no double booking |
| Postgres down | Fires wait in the stream and are booked on recovery |
| A worker dies mid-call | Retried as today, with the same idempotency key |

## 11. Guarantees

- Postgres is the record, and every timer can be rebuilt from it.
- One occurrence books at most one execution (row lock + equality check + unique index).
- `cron_next_run_at` only moves forward.
- Every ACTIVE job fires: at worst about 2.5 min late after Redis loses data, or late by the length of an
  outage.
- Delivery is at least once, with a per-occurrence idempotency key.

## 12. Redis persistence (AOF) and AWS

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

## 13. What changes compared with today

| Today (pg_cron) | With Redis timers |
|---|---|
| Needs the pg_cron extension (preload, restart, superuser) | Needs Redis 7+ or Valkey with `noeviction`. AOF is optional (§12) |
| Ignores the time zone: a 09:00 IST job fires at 14:30 IST | Fires at 09:00 IST |
| Dedup key built from `now()`, so repeated ticks aren't caught | Dedup key built from the occurrence time |
| `cron_next_run_at` is wrong after the first run | Always holds the next fire |
| Ticks missed during an outage are skipped silently | Handled by the misfire policy |
| A reaper job retires jobs at `ends_at` | The booker retires them |
| Library-mode CRON jobs never fire | They fire (D15) |

There's no schema change in v1. Cutover is per workspace: unschedule pg_cron first, then arm the Redis timers.
If both are live at once, every run happens twice.

## 14. Decisions that need input

- **D10:** fixing time zones changes when existing non-UTC jobs fire. Do we notify their owners before
  cutover?
- **D8 / D9:** should update and cancel also cancel a run that's already booked?
- **D2 / D3:** should the API return 201 when Redis is down, and should the API write to Redis at all?
- **D7:** should the default misfire policy be one run immediately (`FIRE_ONCE`)?
- **D12:** should we remove the reaper?
- **D15:** library mode without Redis needs a Postgres-only fallback. Do we build it?
- **D17:** should pg_cron be removed from the migrations that fresh installs run?
- **D14:** which Redis on AWS: plain ElastiCache Multi-AZ, ElastiCache with durability, or MemoryDB?
