# CRON jobs on Redis timers: end-to-end workflow

**Status:** proposal for discussion. Nothing here is built yet.
**Base:** `main` at [`0fd76ee`][base] (v0.6.3). Every "today" link points at that commit.
**Replaces:** pg_cron as the thing that decides *when* a CRON job runs.
**Short version:** [2026-12-10-cron-redis-scheduling-summary.md](2026-12-10-cron-redis-scheduling-summary.md)

## Read this first: who does what

Today pg_cron does two jobs at once. It notices that a CRON job is due, and it inserts the `executions` row
that the worker then delivers. This design splits that work across a few small pieces. The names below are
used everywhere in this doc.

| Piece | What it does, in plain words | Talks to |
|---|---|---|
| **Timer** | An alarm for one job: "job X is next due at time T". Each ACTIVE CRON job has exactly one, stored in Redis. It holds only the job id and the time: no payload, no endpoint, no status. Timers are split into 64 groups, called *shards*, so the work can be spread across processes | (stored in Redis) |
| **Ticker** | A new background loop, named after its tick every 250 ms. On each tick it picks out the timers that are due (up to 60 s early) and moves them to a waiting line (a Redis Stream). It knows nothing about cron expressions and never touches Postgres | Redis only |
| **Booker** | A new background loop, named because it *books* the run: it writes the `executions` row that the worker will deliver, the same row pg_cron inserts today. It takes each due timer off the waiting line and locks that job's row in Postgres. Then it checks that the timer's time still equals the job's `cron_next_run_at`. If it doesn't, the timer is stale or a repeat, and nothing is booked. If it does, the booker inserts the run, moves `cron_next_run_at` to the next fire time, commits, and sets the job's next timer | Postgres, then Redis |
| **Watchdog** | A check inside the booker that runs every 30 s. It finds ACTIVE jobs whose timer has gone missing from Redis and sets the timer again from Postgres. Each shard also has one marker key (a *sentinel*). If a marker disappears, Redis has lost that shard's data, and the watchdog rebuilds the whole shard from Postgres | Postgres, then Redis |
| **Worker** | The existing loop that claims `QUEUED` executions and makes the HTTP call. **Unchanged** | Postgres |

The ticker, booker and watchdog are new loops in the existing worker binary. You choose which loops a
process runs with `INVOKR_WORKER_ROLES` (§15). The full flow is:

**API saves the job and sets its timer → ticker sees the timer is due → booker books the run in Postgres and
sets the next timer → worker delivers the run.**

§3 has the full vocabulary, including fire, occurrence, lookahead and misfire.

**How to discuss this doc.** Every step has a number (for example **8.4**). Every failure case has an id
(**F1–F20**) and every open decision has an id (**D1–D20**). Comment on the PR line, or quote the number in
your reply ("On 8.4: …") so each thread stays on one point.

---

## Contents

1. [The idea in one minute](#1-the-idea-in-one-minute)
2. [What this replaces on main](#2-what-this-replaces-on-main)
3. [Names used in this doc](#3-names-used-in-this-doc)
4. [The moving parts](#4-the-moving-parts)
5. [End to end, one picture](#5-end-to-end-one-picture)
6. [Worked example: one daily job](#6-worked-example-one-daily-job)
7. [Step 1: the API creates the job](#7-step-1-the-api-creates-the-job)
8. [Step 2: the ticker moves due timers into the stream](#8-step-2-the-ticker-moves-due-timers-into-the-stream)
9. [Step 3: the booker books the run in Postgres](#9-step-3-the-booker-books-the-run-in-postgres)
10. [Step 4: the worker delivers it](#10-step-4-the-worker-delivers-it)
11. [Update and cancel](#11-update-and-cancel)
12. [Recovery: watchdog and sentinels](#12-recovery-watchdog-and-sentinels)
13. [Failure cases](#13-failure-cases)
14. [Guarantees](#14-guarantees)
15. [Running it: roles, config, Redis settings, metrics](#15-running-it-roles-config-redis-settings-metrics)
16. [Capacity](#16-capacity)
17. [Library mode](#17-library-mode)
18. [Moving off pg_cron (cutover)](#18-moving-off-pg_cron-cutover)
19. [Code changes on main, file by file](#19-code-changes-on-main-file-by-file)
20. [Decisions to make (D1–D20)](#20-decisions-to-make-d1d20)
21. [Out of scope](#21-out-of-scope)

---

## 1. The idea in one minute

- **Postgres stays the record.** The `jobs` row keeps the cron expression, the time zone, the status, and
  `cron_next_run_at`. Today `cron_next_run_at` goes stale after the first run. In this design it becomes the
  true next fire time.
- **Redis is only an alarm clock.** For each ACTIVE CRON job it holds one *timer*, "job X next fires at time
  T". The timer holds no payload, no endpoint and no status.
- **A Redis-only loop, the ticker, watches the clock.** Every 250 ms it moves timers that are due (up to 60 s
  early) into a Redis Stream. It never touches Postgres.
- **When a timer goes off, Postgres decides.** The *booker* is a new loop that turns a due timer into a run.
  It reads the timer from the stream, locks the job row, and checks that the timer's time equals
  `cron_next_run_at`. Only then does it insert one `executions` row (this is "booking" the run), move
  `cron_next_run_at` forward and set the next timer.
- **The existing worker delivers the run unchanged.** It claims `QUEUED` executions exactly as it does today.
- **Anything Redis loses can be rebuilt from Postgres.** The *watchdog*, a 30 s check inside the booker,
  finds jobs whose timer went missing and sets it again.

The design rests on one rule: **every failure ends either as a duplicate that changes nothing, or as a
bounded delay.** Nothing is silently lost, and nothing loops silently.

---

## 2. What this replaces on main

Today a CRON job's schedule lives in pg_cron's `cron.job` table, and pg_cron inserts the execution row on
each tick. In more detail:

| Today on main | Where | Problem |
|---|---|---|
| The API calls `cron.schedule(name, expression, INSERT…SELECT)` in the create transaction | [jobs.rs:254][create-register] | Needs the pg_cron extension: `shared_preload_libraries`, a restart, superuser, the writer node. This is what blocks teams |
| pg_cron is given only the expression, not the job's time zone | [jobs.rs:254][create-register], [build_cron_command][build-cmd] | A `0 9 * * *` `Asia/Kolkata` job fires at 09:00 **GMT** (14:30 IST) |
| The execution's dedup key is `cron_<job_id>_<now() in ms>` | [build_cron_command][build-cmd] | The key changes every time the command runs, so the unique index can't catch a repeated tick |
| `cron_next_run_at` is set on create and update only | [create_cron][create-cron] | Wrong after the first run |
| Ticks missed while pg_cron is down are skipped | pg_cron behaviour | Silent loss, no catch-up |
| A reaper CRON job retires jobs past `cron_ends_at` | [reaper.rs][reaper], [provision_reaper][provision-reaper] | Exists only because pg_cron doesn't know about `ends_at` |
| Library mode inserts the CRON row but never schedules it | [client.rs:223-244][lib-cron] | Library-mode CRON jobs never fire |

Everything after the execution row exists (claim, HTTP call, retries, attempts) stays as it is.

---

## 3. Names used in this doc

Each part has one name, used everywhere in this doc. "Read this first" at the top explains the roles in plain
words. This table is the full list for reference.

| Name | What it is |
|---|---|
| **Timer** | One entry in a Redis sorted set: *member* = `<schema_name>\|<job_id>`, *score* = the job's next fire time in epoch milliseconds (UTC) |
| **Shard** | One of 64 buckets the timers are split into. A job always lands in shard `crc32(job_id) % 64` |
| **Fire** | A timer that came due and was moved into the shard's Redis stream, waiting to be booked |
| **Occurrence** / `scheduled_for` | The time a run was *due* (the timer's score), not the time any code happened to run |
| **Ticker** | New loop. Talks to **Redis only**. Moves due timers into the stream. Knows nothing about cron |
| **Booker** | New loop. Reads fires from the stream and *books* the run: writes the `executions` row in **Postgres** after checking the fire against `cron_next_run_at`, then sets the next timer. Also runs the watchdog |
| **Watchdog** | Part of the booker. Every 30 s it finds ACTIVE jobs whose timer went missing and sets it again |
| **Sentinel** | One small Redis key per shard. If it is gone, Redis lost that shard's data, so the shard is rebuilt from Postgres |
| **Worker** | The existing poll loop in `crates/worker/src/poller.rs`. Unchanged |
| **Lookahead** | How early the ticker moves a timer: 60 s. Booking early is harmless, because the execution's `run_at` still holds the HTTP call until the due time |
| **Misfire** | A fire booked more than 5 min after its `scheduled_for` (for example after an outage) |

> **Why not "dispatcher" and "scheduler"?** In the codebase, *dispatcher* already means the delivery code in
> `crates/worker/src/dispatcher/` (HTTP, Kafka, Redis stream, internal). Earlier write-ups of this design
> called the booker "dispatcher" and the ticker "scheduler", and that clash made them hard to follow.
> **→ D20**

---

## 4. The moving parts

### 4.1 Who talks to what

```mermaid
flowchart LR
    Client["Client"] -->|"POST /v1/jobs"| API["API"]
    API -->|"1 INSERT job, COMMIT"| JOBS[("jobs")]
    API -->|"2 ZADD timer"| TIMERS[["timers ZSET, shard s"]]
    TICKER["Ticker, Redis only"] -->|"3 FIRE script every 250 ms"| TIMERS
    TIMERS -->|"due timer moved atomically"| FIRES[["fires STREAM, shard s"]]
    BOOKER["Booker"] -->|"4 XREADGROUP"| FIRES
    BOOKER -->|"5 lock job, book, advance, COMMIT"| JOBS
    BOOKER -->|"5 INSERT QUEUED execution"| EXEC[("executions")]
    BOOKER -->|"6 ZADD next timer"| TIMERS
    BOOKER -->|"7 XACK and XDEL"| FIRES
    WORKER["Worker, unchanged"] -->|"8 claim when run_at is due"| EXEC
    WORKER -->|"9 HTTP call"| EP["Endpoint"]
    subgraph Redis["Redis, can be rebuilt from Postgres"]
        TIMERS
        FIRES
    end
    subgraph Postgres["Postgres, one schema per workspace, the record"]
        JOBS
        EXEC
    end
```

| Role | Connects to | Does | Runs as |
|---|---|---|---|
| API | Postgres, Redis | create / update / cancel. Commits in Postgres first, then `ZADD` / `ZREM` | As today |
| Ticker | Redis only | Runs the FIRE script on all 64 shards every 250 ms | A loop in the worker binary (§15.1) |
| Booker | Postgres, Redis | Reads fires, books executions, advances jobs, re-arms timers, runs the watchdog | A loop in the worker binary |
| Worker | Postgres | Claims `QUEUED` executions and calls the endpoint | As today |

The ticker never touches Postgres. So a slow or failing Postgres can't stop timers from firing on time:
fires queue up in the stream until the booker can write them.

### 4.2 Redis keys (per shard `s`, 0–63)

| Key | Type | Contents | Written by | Removed by |
|---|---|---|---|---|
| `ivk:timers:{s}` | sorted set | member `<schema_name>\|<job_id>`, score = next fire time (epoch ms) | API, booker, watchdog (`ZADD`) | FIRE script; API on update or cancel (`ZREM`) |
| `ivk:fires:{s}` | stream | entries with fields `job` and `scheduled_for`. One consumer group, `booker` | FIRE script (`XADD`) | booker (`XACK` + `XDEL`) |
| `ivk:epoch:{s}` | string | sentinel: time of the last rebuild of this shard | booker, after a rebuild | only by data loss |

- **The `{s}` in braces is deliberate.** Redis Cluster places a key by hashing only the part inside `{}`, so
  all three keys of a shard sit in the same slot on the same node. That is what lets one Lua script remove a
  timer and append a fire in a single atomic step.
- **`ivk` is a prefix**, configurable so two environments can share one Redis (**→ D19**).
- **The member carries the workspace's `schema_name`.** Each workspace has its own Postgres schema with its
  own `jobs` and `executions` tables, so the booker needs it to open the right scope
  ([scoped_transaction][scoped]). Schema names are limited to `[A-Za-z0-9_]`, so `|` is a safe separator.
  Job ids are UUIDs.
- **Nothing else goes into Redis.** The cron expression, time zone, endpoint, input, retry policy and status
  stay in Postgres. Redis never holds a copy that could go stale.

### 4.3 Postgres: what is reused, and what changes

The first version needs **no schema change**. Everything it needs already exists in
[`workspace_v1.sql`][schema-jobs]:

| Already on main | New meaning |
|---|---|
| `jobs.cron_next_run_at` | **The authoritative next fire time.** Moved forward on every booking, in the same transaction |
| `jobs.cron_last_tick_at` (never written today) | `scheduled_for` of the last booked occurrence |
| `idx_jobs_cron_due` on `(cron_next_run_at) WHERE trigger_type='CRON' AND status='ACTIVE'` | Serves the watchdog query, and reads only overdue rows |
| `idx_executions_cron_dedup` UNIQUE `(job_id, idempotency_key)` | One execution per occurrence, **once the key is built from `scheduled_for` instead of `now()`** |

The execution's idempotency key changes from `cron_<job_id>_<now ms>` to **`cron_<job_id>_<scheduled_for ms>`**.

Optional, later: a per-job `cron_misfire_policy` column, which needs a workspace schema v2 step
(**→ D7**).

---

## 5. End to end, one picture

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant A as API
    participant PG as Postgres
    participant R as Redis
    participant T as Ticker
    participant B as Booker
    participant W as Worker
    participant E as Endpoint

    C->>A: POST /v1/jobs (CRON, cron, timezone)
    A->>A: validate, compute first fire in the job time zone
    A->>PG: BEGIN, INSERT jobs (cron_next_run_at = first fire), COMMIT
    A->>R: ZADD ivk:timers:s  score = first fire (ms)  member = schema and job_id
    A-->>C: 201 Created (job_id, next_run_at)

    Note over R: nothing happens until the fire time minus 60 s

    loop every 250 ms, all 64 shards
        T->>R: EVALSHA FIRE (lookahead 60 s, batch 500)
        R->>R: ZRANGE by score, then ZREM and XADD ivk:fires:s, one atomic step
    end

    B->>R: XREADGROUP booker (ivk:fires:s)
    B->>PG: BEGIN, SELECT job FOR UPDATE
    alt job ACTIVE and scheduled_for equals cron_next_run_at
        B->>PG: INSERT execution (QUEUED, run_at = scheduled_for, key cron_job_scheduledfor)
        B->>PG: UPDATE jobs SET cron_next_run_at = next fire, cron_last_tick_at = scheduled_for
    else stale fire, or job RETIRED
        B->>PG: nothing booked
    end
    B->>PG: COMMIT
    B->>R: ZADD next timer (only if the job is still ACTIVE)
    B->>R: XACK and XDEL

    W->>PG: claim QUEUED execution once run_at is reached (existing code)
    W->>E: HTTP call, header x-invokr-idempotency-key
    E-->>W: response
    W->>PG: record attempt, SUCCESS or RETRYING or FAILED (existing code)
```

---

## 6. Worked example: one daily job

A job `0 9 * * *` in `Asia/Kolkata`, created on **10 Dec 2026 at 14:00 IST** (08:30 UTC). Every value below is
real for these inputs. The job id and workspace are made up:

- workspace schema: `payments` (the workspace's `schema_name` in `public.workspaces`)
- job id: `7f3a9c2e-1b4d-4c8a-9e21-5d6f7a8b9c0d`, so the shard is `crc32(job_id) % 64` = **52**
- Redis member: `payments|7f3a9c2e-1b4d-4c8a-9e21-5d6f7a8b9c0d`

| When (UTC) | Who | What happens | State afterwards |
|---|---|---|---|
| 10 Dec 08:30:00.000 | API | Validates. First fire = 11 Dec 09:00 IST = **11 Dec 03:30 UTC**. Inserts the row and commits | `jobs.cron_next_run_at = 2026-12-11 03:30:00+00` |
| 10 Dec 08:30:00.004 | API | `ZADD ivk:timers:{52} 1796959800000 "payments\|7f3a…"`, then returns 201 | One timer, score `1796959800000` |
| *(about 19 hours of nothing)* | | No code reads this job. It is one entry in a sorted set | |
| 11 Dec 03:29:00.1 | Ticker | The score is within now + 60 s, so the FIRE script runs `ZREM` and `XADD ivk:fires:{52} * job "payments\|7f3a…" scheduled_for 1796959800000` | No timer; one stream entry |
| 11 Dec 03:29:00.1 + a few ms | Booker | Reads the entry. Locks the job row. `scheduled_for` equals `cron_next_run_at`, so it inserts the execution with key `cron_7f3a…_1796959800000`, `run_at = 03:30:00`, status `QUEUED`. Next fire = **12 Dec 03:30 UTC**. Commits. `ZADD … 1797046200000`. `XACK` and `XDEL` | `cron_next_run_at = 2026-12-12 03:30:00+00`, `cron_last_tick_at = 2026-12-11 03:30:00+00`, one QUEUED execution, the next timer set |
| 11 Dec 03:30:00.0–0.2 | Worker | The claim query sees `run_at <= now()` (it polls every 200 ms when idle). It claims the row (attempt 1) and calls the endpoint with `x-invokr-idempotency-key: cron_7f3a…_1796959800000` | Execution `SUCCESS` |

On main today the same job runs at **09:00 UTC = 14:30 IST**, because pg_cron ignores the time zone. In this
design it runs at 09:00 IST. That is a behaviour change for existing jobs (**→ D10**).

---

## 7. Step 1: the API creates the job

Today: [jobs.rs:195-263][create]. The only change is in how the job gets scheduled. Validation and the
response stay the same.

```mermaid
flowchart TD
    A["POST /v1/jobs, trigger CRON"] --> B{"cron and timezone valid?"}
    B -->|"no"| X1["400"]
    B -->|"yes"| C["first = next fire after max(now, starts_at), in the job time zone"]
    C --> D{"a fire exists before ends_at?"}
    D -->|"no"| X2["400, schedule never fires"]
    D -->|"yes"| E["BEGIN, INSERT jobs with cron_next_run_at = first, COMMIT"]
    E -->|"unique or FK violation"| X3["409 or 404, as today"]
    E -->|"committed"| F["ZADD ivk:timers:s, retry up to 3 times"]
    F -->|"ok"| G["201"]
    F -->|"Redis still failing"| H["201 anyway, log and count it"]
    H --> I["watchdog re-arms it within about 2.5 min"]
```

**7.1 Validate.** As today: `cron` and `timezone` are required, the expression must parse, and the time zone
must be a valid IANA name.

**7.2 Compute the first fire** with the existing [`compute_next_cron`][next-cron], using
`after = max(now, starts_at)`. Today it uses `starts_at`, which defaults to now. A `starts_at` in the past
therefore produces a first fire in the past, which would show up as an immediate misfire. **→ D18**

**7.3 Reject a schedule that never fires** (no occurrence before `ends_at`). Today such a job is created and
then never fires: pg_cron's `ends_at` guard skips every tick until the reaper retires the job. **→ D18**

**7.4 Insert and commit** with the existing [`create_cron`][create-cron]. Error mapping stays as today (409
on idempotency conflict, 404 on an unknown endpoint). The `register_pg_cron_conn` call at
[jobs.rs:254][create-register] is removed.

**7.5 Only after the commit, set the timer:**

```text
ZADD ivk:timers:{crc32(job_id) % 64}  <first fire, epoch ms>  "<schema_name>|<job_id>"
```

**7.6 If Redis is down**, retry 3 times (about 50, 100 and 200 ms). If it still fails, return **201 anyway**:
the job is durable in Postgres. Log it and increment `invokr_timer_arm_failures_total`. The watchdog
re-arms the job once it is 2 minutes overdue, so its first run can be up to about 2.5 minutes late. It is
never lost. **→ D2**

**Why commit first, then `ZADD`?** The opposite order has a race on normal days. With a 60 s lookahead, a
timer for a job due within a minute can fire straight away. The booker would then look up a row that hasn't
committed yet, see "no such job", and drop the fire. The booker can't tell "not committed yet" from "never
existed". Committing first means every fire has a committed row behind it. The only remaining failure is a
`ZADD` that fails after the commit, and that only happens when Redis is unhealthy. 7.6 and the watchdog
cover it.

| Order | Goes wrong when | Result |
|---|---|---|
| `ZADD` first, then commit | Normal traffic, for any job due within 60 s | Fire dropped; only the watchdog rescues it |
| **Commit first, then `ZADD`** (proposed) | Only when Redis is failing | First run up to about 2.5 min late |

---

## 8. Step 2: the ticker moves due timers into the stream

The ticker is a new loop that talks only to Redis. Every **250 ms**, for each of the **64** shards, it runs
one Lua script. Redis runs each script as a single step that nothing else can interleave with.

```lua
-- FIRE
-- KEYS[1] = ivk:timers:{s}     KEYS[2] = ivk:fires:{s}
-- ARGV[1] = lookahead_ms (60000)   ARGV[2] = batch (500)
local t   = redis.call('TIME')                         -- Redis's clock, never the pod's
local now = t[1] * 1000 + math.floor(t[2] / 1000)
local due = redis.call('ZRANGE', KEYS[1], '-inf', now + ARGV[1],
                       'BYSCORE', 'LIMIT', 0, ARGV[2], 'WITHSCORES')
for i = 1, #due, 2 do
  redis.call('ZREM', KEYS[1], due[i])
  redis.call('XADD', KEYS[2], '*', 'job', due[i], 'scheduled_for', due[i + 1])
end
return #due / 2                                         -- caller repeats at once if == batch
```

```mermaid
flowchart TD
    A["every 250 ms"] --> B["for each shard 0 to 63"]
    B --> C["EVALSHA FIRE on that shard"]
    C --> D{"returned a full batch of 500?"}
    D -->|"yes"| C
    D -->|"no"| E{"more shards?"}
    E -->|"yes"| B
    E -->|"no"| A
```

**8.1 One atomic step.** The timer leaves the sorted set and enters the stream together, or not at all. A
pod crashing mid-script can't leave a timer half-moved.

**8.2 No coordination between ticker pods.** Every ticker pod sweeps every shard. Redis runs scripts one at a
time per node, and the script removes what it returns, so if two pods sweep the same shard at the same
moment the second finds nothing. No leader, no locks, no shard ownership. Shard leases become worth adding
only at about 20 ticker pods, to cut down empty calls.

**8.3 `scheduled_for` is the score, not the time the script ran.** This value travels with the fire and
becomes the execution's idempotency key. It is what makes booking idempotent.

**8.4 Clocks.** The script uses Redis's `TIME`, so clock skew between pods never affects firing. Calling
`TIME` in a script that writes is safe on Redis 7+, which replicates scripts by their effects.

**8.5 Lookahead.** Timers move 60 s before they are due, so the booker has a minute of slack to book the run
before the worker needs it. The execution's `run_at` is the real due time, so the HTTP call still happens on
time. **→ D4**

**8.6 Why 64 shards.** A single sorted set lives on one Redis node, so that node would cap memory and
throughput. With 64 keys, Redis Cluster can spread them over up to 64 nodes. On a single Redis (no Cluster)
they cost nothing extra. Use a stable hash (CRC32): never Rust's `DefaultHasher`, whose output isn't
guaranteed to stay the same across Rust releases. Changing the shard count later means a rebuild from
Postgres, not a data migration. **→ D5**

**8.7 Cost when nothing is due:** 64 calls × 4 per second ≈ 256 calls/s per ticker pod, about 770/s for 3
pods. Trivial for Redis.

---

## 9. Step 3: the booker books the run in Postgres

This is the core of the design. Every decision here is made against the locked Postgres row, never against
what Redis says.

### 9.1 Reading the stream

```text
at startup, for each shard s:   XGROUP CREATE ivk:fires:{s} booker 0 MKSTREAM   (ignore BUSYGROUP)

loop, round-robin over shards:
    entries = XREADGROUP GROUP booker <worker_id> COUNT 100 STREAMS ivk:fires:{s} >
    every 30 s, per shard:
        XAUTOCLAIM ivk:fires:{s} booker <worker_id> 30000 0-0 COUNT 100
```

- **A consumer group** hands each entry to exactly one booker and tracks it as *pending* until it is acked.
- **`XAUTOCLAIM`** takes over entries that another booker read but never acked for 30 s (the pod died).
- **Read each shard separately.** A single `XREADGROUP` across several shards fails with `CROSSSLOT` in Redis
  Cluster.
- **Group start id `0`, not `$`**, so entries written before the group existed are not skipped.
- **Never trim the stream with `MAXLEN`.** Trimming drops the oldest entries whether or not they were acked,
  which would silently lose fires. `XDEL` after `XACK` keeps the stream short.

### 9.2 The booking transaction

For each entry `(job = "<schema>|<job_id>", scheduled_for = t)`:

```text
BEGIN   -- scoped_transaction(pool, schema): search_path = that workspace's schema
  job = SELECT * FROM jobs WHERE job_id = $job_id FOR UPDATE

  if job is missing or job.status <> 'ACTIVE':
      COMMIT, XACK, XDEL, done                          -- 9.3 case A: no booking, no re-arm

  if t <> epoch_ms(job.cron_next_run_at):
      COMMIT, re-arm from the row, XACK, XDEL, done     -- 9.3 case B: stale or already booked

  -- t is exactly the job's next occurrence: book it
  late = now() - t > misfire_grace (5 min)
  INSERT INTO executions (job_id, endpoint, endpoint_type, idempotency_key,
                          status, input, run_at, max_attempts)
  SELECT j.job_id, j.endpoint, j.endpoint_type,
         'cron_' || j.job_id || '_' || $t_ms,           -- per occurrence, not now()
         'QUEUED', j.input,
         CASE WHEN late THEN now() ELSE to_timestamp($t_ms / 1000.0) END,
         COALESCE((e.retry_policy->>'max_attempts')::BIGINT, 1)
  FROM jobs j JOIN endpoints e ON e.name = j.endpoint
  WHERE j.job_id = $job_id
  ON CONFLICT (job_id, idempotency_key) WHERE idempotency_key IS NOT NULL DO NOTHING

  next = compute_next_cron(job.cron_expression, job.cron_timezone,
                           after = (late ? now() : t))
  if next is none or (job.cron_ends_at is set and next >= job.cron_ends_at):
      UPDATE jobs SET status = 'RETIRED', retired_at = now(),
                      cron_next_run_at = NULL, cron_last_tick_at = to_timestamp($t_ms / 1000.0)
  else:
      UPDATE jobs SET cron_next_run_at = next, cron_last_tick_at = to_timestamp($t_ms / 1000.0)
COMMIT

if job is still ACTIVE:  ZADD ivk:timers:{s} epoch_ms(cron_next_run_at) "<schema>|<job_id>"
XACK ivk:fires:{s} booker <entry id>
XDEL ivk:fires:{s} <entry id>
```

The `INSERT … SELECT` keeps today's columns and the same `max_attempts` rule as
[`build_cron_command`][build-cmd]. The rows it writes look exactly like the ones pg_cron writes today, so the
worker needs no change to pick them up.

### 9.3 The decision, as a picture

```mermaid
flowchart TD
    A["fire: schema, job_id, scheduled_for t"] --> B["BEGIN in the workspace schema, lock the job row"]
    B --> C{"job exists and ACTIVE?"}
    C -->|"no"| A1["case A: COMMIT, ack, no re-arm"]
    C -->|"yes"| D{"t equals cron_next_run_at?"}
    D -->|"no"| B1["case B: stale or already booked, COMMIT"]
    B1 --> R["ZADD timer from the committed row"]
    D -->|"yes"| E{"more than 5 min late?"}
    E -->|"no"| F["INSERT execution, run_at = t"]
    E -->|"yes"| G["misfire policy, default: one run now"]
    F --> H["next = next fire after t, in the job time zone"]
    G --> H2["next = next fire after now"]
    H --> I{"next exists and before ends_at?"}
    H2 --> I
    I -->|"yes"| J["UPDATE cron_next_run_at = next, COMMIT"]
    I -->|"no"| K["UPDATE status RETIRED, COMMIT"]
    J --> R
    K --> Ack["XACK and XDEL"]
    R --> Ack
    A1 --> Ack
```

**9.4 Three layers stop double booking:**

- the row lock (`FOR UPDATE`) serialises bookers, the API's update and cancel, and the watchdog's reads for
  the same job;
- the equality check `t = cron_next_run_at` means only the fire for the job's *current* next occurrence can
  book;
- the unique index on `(job_id, idempotency_key)` with the per-occurrence key is the last line of defence.

**9.5 Comparing times.** Compare epoch milliseconds. Cron occurrences fall on whole seconds, so
`timestamptz`'s microseconds never break the equality check.

**9.6 Next fire time.** `compute_next_cron` moves from the API handler ([jobs.rs:684][next-cron]) into
`invokr_common`, so the booker and the API share one implementation. It already converts from the job's
`cron_timezone` to UTC, so Redis only ever compares plain UTC numbers. Daylight-saving rules are handled when
the next time is computed:

- a local time that doesn't exist (spring forward) fires at the first valid instant after the gap;
- a local time that happens twice (fall back) fires once.

IST has no DST, but tests should cover `America/New_York` and `Europe/London`.

**9.7 Misfires** (booked more than 5 min after `scheduled_for`, usually after an outage):

| Policy | Books | Next fire computed after |
|---|---|---|
| **FIRE_ONCE** (proposed default) | One run for the missed occurrence, starting now | now |
| SKIP | Nothing; counts the miss in a metric | now |
| CATCH_UP | Every missed occurrence in `[t, now]`, capped (for example at 100) | now |

Example: an every-5-minutes job, with invokr down for 3 hours. Under FIRE_ONCE it books one run on recovery
and counts 35 missed occurrences. It doesn't fire 36 times at once. **→ D7**

**9.8 Retire at `ends_at`.** When the next occurrence would be at or after `cron_ends_at`, the booker retires
the job in the same transaction and doesn't re-arm. This replaces the reaper's job
([retire_expired_cron_jobs][retire-expired], [reaper.rs][reaper]). **→ D12**

**9.9 Re-arm on every ACTIVE path**, including stale fires (case B), always with the value just committed.
A timer that raced an edit, or that Redis restored stale after a failover, is therefore corrected after at
most one no-op fire.

**9.10 Ack only after the commit and the re-arm.** If the booker dies anywhere before the ack, the entry
stays pending and another booker reclaims it after 30 s. The rerun is harmless (§13, F11–F13).
Hyperswitch's scheduler, also on Redis streams, acks *before* doing the work, which is why a crash there
loses the task.

**9.11 Transient vs permanent errors.**

- **Postgres unreachable or timing out:** leave the entry pending. Don't count it towards the poison limit,
  and pause reclaiming while Postgres is unhealthy, so a long Postgres outage doesn't burn through the
  delivery counts.
- **Permanent errors** (unknown schema because the workspace was deleted, a malformed member): log, ack and
  delete straight away.
- **Anything that fails 10 deliveries** is logged and counted as poison, then acked. If the job is still
  ACTIVE, the watchdog re-arms it.

---

## 10. Step 4: the worker delivers it

**10.1 Claim: unchanged.** The worker's existing claim ([executions.rs:18-45][claim]) picks
`QUEUED`/`RETRYING`/`PENDING` rows with `run_at <= now()`, using `FOR UPDATE SKIP LOCKED`. A run booked 60 s
early simply waits until its `run_at`.

**10.2 Retries: unchanged.** Backoff and `max_attempts` come from the endpoint's `retry_policy`, as today.
Retries belong to their occurrence: a slow retry of the 11 Dec run never delays the 12 Dec timer.

**10.3 Downstream idempotency header: one change.** Today the worker sends the *job's* `idempotency_key` if
it has one, else the execution id ([poller.rs:168-171][poller-key]). For a CRON job created with an
idempotency key, every tick therefore sends the **same** header, and a receiver that dedupes on it drops
every run after the first. Proposed: for CRON executions, send the execution's own key,
`cron_<job_id>_<scheduled_for ms>`. That key is unique per occurrence and stable across retries and
redeliveries. **→ D11**

**10.4 Should the worker skip runs whose job is RETIRED?** Today it loads the job without checking status
([poller.rs:146][poller-job]). With D8 and D9, unstarted runs are cancelled when a job is updated or
cancelled, so this check isn't needed. It's listed under D8.

**10.5 Known worker limits stay as they are.** The worker still holds a database transaction across the HTTP
call (issue #93). That limits throughput (§16) but is independent of scheduling. See §21.

---

## 11. Update and cancel

### 11.1 Update (`PUT /v1/jobs/{id}`)

On main an update creates a **new `job_id`** (version + 1) and retires the old row
([retire_and_replace][retire-replace]). With Redis, the old timer is removed, and the new one may land in a
different shard.

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant A as API
    participant PG as Postgres
    participant R as Redis

    C->>A: PUT /v1/jobs/old_id (cron, timezone, input)
    A->>PG: BEGIN, SELECT old row FOR UPDATE
    Note over A,PG: waits for any booker holding the row, then sees its result
    alt old row not ACTIVE
        A-->>C: 409
    else ACTIVE
        A->>PG: cancel unstarted QUEUED runs of old_id (D8)
        A->>PG: retire_and_replace, old RETIRED, new row version plus 1
        A->>PG: new cron_next_run_at = next fire after max(now, starts_at)
        A->>PG: COMMIT
        A->>R: ZREM ivk:timers:shard_of_old  member of old_id  (best effort)
        A->>R: ZADD ivk:timers:shard_of_new  next fire  member of new_id
        A-->>C: 200 (new job_id)
    end
```

**11.1.1 Lock the old row first** (`SELECT … FOR UPDATE`). Main doesn't lock it today. Two concurrent updates,
or an update racing a cancel, can each create an ACTIVE version, and with Redis that means two live timers.
The lock also orders the update against the booker: whichever commits first wins, and the other sees the
result.

**11.1.2 Cancel the old version's unstarted runs** in the same transaction. Because of the 60 s lookahead,
the old version may already have booked its next occurrence as a `QUEUED` row. Without this step, an edit
made within a minute of a fire would run the old version once more. For an edit that only changes `input`,
both the old booked run and the new version's first run could fire for the same minute, because they have
different `job_id`s and so different dedup keys. **→ D8**

**11.1.3 Commit, then `ZREM` the old member and `ZADD` the new one.** If the `ZREM` fails, the stray old timer
fires later, finds the job RETIRED (case A) and is dropped. If the `ZADD` fails, the watchdog re-arms the new
job.

**11.1.4 Not about scheduling, but noticed while reading the update code:** main sets the old row's
`replaced_by_id` to its **own** id, not the new version's. The handler clones the old job, and
[retire_and_replace][retire-replace] binds `new_job.job_id`, which is still the old id. Open PR #103 fixes
this. This design assumes that fix lands first.

### 11.2 Cancel (`POST /v1/jobs/{id}/cancel`)

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant A as API
    participant PG as Postgres
    participant R as Redis
    participant B as Booker

    C->>A: POST /v1/jobs/id/cancel
    A->>PG: BEGIN, UPDATE jobs SET status RETIRED (takes the row lock)
    A->>PG: cancel unstarted QUEUED runs of this job (D9)
    A->>PG: COMMIT
    A->>R: ZREM ivk:timers:s member (best effort)
    A-->>C: 200
    Note over R,B: if a fire was already in the stream, or the ZREM failed
    B->>PG: lock row, status is RETIRED
    B->>R: XACK and XDEL, no booking, no re-arm
```

**11.2.1 As today:** INTERNAL jobs (the reaper) can't be cancelled through the API, and cancelling a RETIRED
job returns 409.

**11.2.2 New: also cancel unstarted `QUEUED` CRON runs.** On main, cancel calls `cancel_pending_for_job` only
for non-CRON jobs ([jobs.rs:492-494][cancel-pending]), so a CRON run that's already booked still goes out.
**→ D9**

**11.2.3 The `ZREM` is best effort.** A leftover timer costs one no-op fire.

---

## 12. Recovery: watchdog and sentinels

### 12.1 Why a watchdog is needed

A timer can go missing in rare cases:

- Redis crashes and loses its last second of writes;
- a `ZADD` fails after a commit (7.6, 11.1.3);
- a booker crashes between its commit and its re-arm, and the entry is later dropped as poison.

Without a timer the job would never fire again, and nothing would notice.

### 12.2 How it spots a missing timer

The booker moves `cron_next_run_at` forward about **60 s before** that time arrives, thanks to the
lookahead. So in normal operation, no ACTIVE job's `cron_next_run_at` is ever in the past for long. **A job
whose `cron_next_run_at` is more than 2 minutes in the past has lost its timer**, or its fire is stuck.

```sql
-- every 30 s, per workspace schema, by one booker at a time
SELECT pg_try_advisory_xact_lock(hashtext('invokr.watchdog.' || current_schema()));  -- skip if false
SELECT job_id, cron_next_run_at
FROM jobs
WHERE trigger_type = 'CRON' AND status = 'ACTIVE'
  AND cron_next_run_at < now() - interval '2 minutes'
ORDER BY cron_next_run_at
LIMIT 1000;
-- for each row:  ZADD ivk:timers:{crc32(job_id) % 64}  epoch_ms(cron_next_run_at)  "<schema>|<job_id>"
```

- **Served by the existing `idx_jobs_cron_due`.** It reads only overdue rows, normally none, so it stays
  cheap with millions of jobs.
- **Safe to repeat.** Re-adding a timer with the same score changes nothing, and a duplicate fire fails the
  equality check.
- **Why 2 minutes:** far above normal booking lag (milliseconds), and below the 5-minute misfire grace, so
  a rescued occurrence counts as *late*, not *missed*, and books normally. **→ D13**
- **It should always be zero.** Every re-arm means a timer was lost. It's a metric with an alert.

Example:

```text
08:00  Redis crashes and loses job X's timer (due 09:00)
09:00  nothing fires. Postgres still says cron_next_run_at = 09:00
09:02  watchdog: X is ACTIVE and more than 2 min overdue, so ZADD X with score 09:00
09:02  ticker sees an overdue timer and fires it at once
       booker: t equals cron_next_run_at, so it books the run, moves to tomorrow, re-arms
Result: X ran 2 minutes late instead of never.
```

### 12.3 Sentinels: when Redis loses everything

The watchdog only finds jobs that are already overdue. If a Redis node is wiped, the timers for tomorrow and
next month are gone too, but they won't look overdue until their time passes. So each shard has a sentinel
key, `ivk:epoch:{s}`, in the same slot as its timers. If the node is wiped, the sentinel goes with it.

```mermaid
flowchart TD
    A["every watchdog run"] --> B["EXISTS ivk:epoch:s for all 64 shards"]
    B --> C{"any shard missing its sentinel?"}
    C -->|"no"| D["overdue query only"]
    C -->|"yes"| E["for each workspace, page through ACTIVE CRON jobs"]
    E --> F["for jobs whose shard is missing: ZADD from cron_next_run_at"]
    F --> G["SET ivk:epoch:s only after the shard is fully rebuilt"]
    G --> D
```

- **One sentinel per shard, not one global key.** In Redis Cluster one key lives on one node. If a
  *different* node were wiped, a single global key would survive and hide the loss.
- **An interrupted rebuild just repeats** on the next run, because the sentinel is set last.
- **Rebuilding while bookers run is safe.** Any duplicate is a no-op.
- **The same mechanism arms everything the first time**, on an empty Redis (§18).

---

## 13. Failure cases

Every row ends as a no-op duplicate or a bounded delay.

### Creating and changing jobs

| Id | Case | What happens | Worst result |
|---|---|---|---|
| F1 | Redis down when a job is created | Row committed; `ZADD` retried 3 times; 201 returned; the watchdog re-arms | First run up to about 2.5 min late |
| F2 | Update or cancel while an old fire is already in the stream | The booker locks the row, sees RETIRED, acks without booking or re-arming | None |
| F3 | The booker's re-arm races an update and writes a stale score | The stale fire hits the RETIRED check (case A) or the equality check (case B) | One no-op fire |
| F4 | Two concurrent updates of the same job | The row lock (11.1.1) serialises them; the second sees RETIRED and returns 409 | None |
| F5 | Update within 60 s of a fire | The old version's booked run is cancelled in the update transaction (D8) | None |

### Redis side

| Id | Case | What happens | Worst result |
|---|---|---|---|
| F6 | A ticker pod dies mid-script | The script is atomic: the timer moved, or it didn't | None |
| F7 | Two ticker pods sweep the same shard | Scripts run one at a time per node; the second finds nothing | None |
| F8 | Every ticker pod is down | Timers wait in Redis. Overdue ones fire on recovery under the misfire policy | Length of the outage; alert on scheduler lag |
| F9 | Redis loses its most recent writes: a crash restart (about 1 s with AOF `everysec`), or a failover to an asynchronous replica (the normal case on ElastiCache, §15.3) | A lost FIRE loses its `ZREM` and `XADD` together, so the timer comes back and fires again (dedup absorbs it). A lost re-arm is found by the watchdog | One no-op duplicate, or up to about 2.5 min late |
| F10 | A Redis node loses all its data | Its shards' sentinels are missing, so those shards are rebuilt from Postgres | Rebuild time; overdue runs follow the misfire policy |
| F11 | Redis memory full | `noeviction` makes writes fail loudly (F1 path) instead of silently evicting timers | Alert well before this happens |

### Handoff to Postgres

| Id | Case | What happens | Worst result |
|---|---|---|---|
| F12 | A booker dies before its commit | The transaction rolls back; the entry is reclaimed after 30 s | Usually still booked before it's due, thanks to the 60 s lookahead |
| F13 | A booker dies after the commit, before the re-arm | Reclaimed; `t` < `cron_next_run_at`, so nothing is booked (case B); re-armed | None |
| F14 | A booker dies after the re-arm, before the ack | Redelivered; same no-op; `ZADD` with the same score changes nothing | None |
| F15 | Postgres down | No commits, so no acks; fires wait in the streams (9.11). A job's next timer is only set after its fire is booked, so the backlog is at most about one fire per job. The watchdog needs Postgres, so it adds nothing | Length of the outage; misfire policy on recovery |
| F16 | Bookers more than 2 min behind | The watchdog re-arms jobs whose fires are still queued; the extra fires are no-ops | Wasted work; alert on stream lag |
| F17 | Poison entry (workspace deleted, malformed member) | Acked after classification (9.11). If the job is still ACTIVE, the watchdog re-arms it | None |

### Delivery and time

| Id | Case | What happens | Worst result |
|---|---|---|---|
| F18 | Worker crashes mid-call | As today: its transaction rolls back and the execution is claimed again. The call may repeat, with the same idempotency key (D11) | At least once |
| F19 | The previous run is still going when the next occurrence is due | The new occurrence gets its own execution, as today | None |
| F20 | Clock skew between pods | Pod clocks are never used: Redis `TIME` decides firing; Postgres `now()` decides misfires and the claim | None |

---

## 14. Guarantees

| Id | Guarantee | Why it holds |
|---|---|---|
| I1 | **Postgres is the record.** The full set of timers can be derived from Postgres: one per ACTIVE CRON job, with score `cron_next_run_at` | Redis can lose, duplicate or hold stale timers, and none of that changes what gets booked (9.2) |
| I2 | **One occurrence books at most one execution** | Row lock + equality check + unique `(job_id, idempotency_key)` (9.4) |
| I3 | **`cron_next_run_at` only moves forward,** and only inside the transaction that holds the row lock and books the occurrence | 9.2 |
| I4 | **Every ACTIVE job stays live.** At any moment it has a timer, a pending fire, or the watchdog will find it within about 2.5 min of its due time (or a shard rebuild will) | §12 |
| I5 | **HTTP delivery is at least once**, with a per-occurrence idempotency key | §10. Receivers dedupe on `x-invokr-idempotency-key`. No scheduler can promise exactly-once side effects |

---

## 15. Running it: roles, config, Redis settings, metrics

### 15.1 Where the loops run

All three loops run in the existing `invokr-worker` binary, selected by a role list. The worker binary
starts only the poller today ([main.rs:57][worker-main]).

```text
INVOKR_WORKER_ROLES=poller,ticker,booker     (default: all three)
```

- **Small installs:** one Deployment runs everything. Nothing new to deploy except Redis.
- **Larger installs:** the same image as two or three Deployments:
  - `ticker`: 2–3 replicas with a PodDisruptionBudget. That's for availability, not capacity.
  - `booker`: 2 or more, scaled on stream backlog.
  - `poller`: scaled on the due-execution backlog, not CPU.

  Splitting them means slow endpoints, which tie up the poller's database connections, can't delay timers.

**→ D6**

### 15.2 New configuration (proposed names)

| Variable | Default | Meaning |
|---|---|---|
| `INVOKR_REDIS_URL` | none (required when ticker or booker runs, or when the API arms timers) | Redis or Valkey URL. `rediss://` for TLS |
| `INVOKR_REDIS_KEY_PREFIX` | `ivk` | Namespace for all keys (D19) |
| `INVOKR_WORKER_ROLES` | `poller,ticker,booker` | Which loops this process runs |
| `INVOKR_TICKER_INTERVAL_MS` | `250` | Sweep period |
| `INVOKR_TICKER_LOOKAHEAD_MS` | `60000` | How early timers move to the stream |
| `INVOKR_TICKER_BATCH` | `500` | Timers moved per script call |
| `INVOKR_BOOKER_RECLAIM_IDLE_MS` | `30000` | Idle time before `XAUTOCLAIM` takes an entry over |
| `INVOKR_BOOKER_MAX_DELIVERIES` | `10` | Poison threshold |
| `INVOKR_CRON_MISFIRE_POLICY` | `FIRE_ONCE` | Global misfire policy (D7) |
| `INVOKR_CRON_MISFIRE_GRACE_MS` | `300000` | Lateness that counts as a misfire |
| `INVOKR_WATCHDOG_INTERVAL_MS` | `30000` | Watchdog period |
| `INVOKR_WATCHDOG_OVERDUE_MS` | `120000` | Overdue threshold |

The shard count (64) is a constant, not a setting: changing it means a full rebuild.

### 15.3 Redis requirements and persistence (AOF)

**15.3.1 Must have.**

| Requirement | Why |
|---|---|
| Redis 7+ or Valkey | `TIME` inside a script that writes is safe only with effect-based script replication (8.4) |
| Lua scripts (`EVALSHA`) and Streams (`XADD`, `XREADGROUP`, `XAUTOCLAIM`, `XDEL`) | The FIRE script (§8) and the fires stream (9.1) |
| Timers are never evicted: `maxmemory-policy noeviction` | Eviction would silently delete timers. Our keys have no TTL, so a `volatile-*` policy also never evicts them. A full Redis then rejects writes, which takes the F1 path, instead of losing timers |
| At least one replica, with automatic failover | Restarting a primary that has no replica loses everything, which forces a full rebuild (12.3) |

**15.3.2 AOF is optional.** Postgres is the record (I1). Persistence decides how often the watchdog or a
rebuild has to step in. It never decides whether a run is lost.

| What Redis loses | When, without AOF | Effect on CRON runs |
|---|---|---|
| Its most recent writes | Failover to a replica (replication is asynchronous) | A lost FIRE step brings the timer back, and the extra fire is a no-op. A lost re-arm or API `ZADD` is restored by the watchdog, at most about 2.5 min late. A lost `XACK` causes a redelivery, which is a no-op (F9) |
| A whole node's data | A node lost with no replica, or with its replica | The shard's sentinel disappears, and the shard is rebuilt from Postgres. Runs due during the rebuild are late, and past 5 min the misfire policy applies (F10) |

On self-hosted Redis, AOF with `everysec` limits a crash restart to losing about the last second of writes,
at little cost. Turn it on wherever it's available:

```text
# self-hosted Redis >= 7.0, or Valkey
appendonly yes
appendfsync everysec          # optional: at most ~1 s lost in a crash restart
maxmemory-policy noeviction   # required
# at least one replica. Cluster optional: keys are already hash-tagged
```

**15.3.3 On AWS.** Plain ElastiCache doesn't give you AOF. For Redis OSS, AWS documents Multi-AZ and AOF as
mutually exclusive ([failover docs][aws-failover]). The current parameter docs list `appendonly` and
`appendfsync` as not supported ([parameter docs][aws-params]). The choices are:

| Option | Persistence | Effect on this design | Cost |
|---|---|---|---|
| **ElastiCache for Valkey or Redis OSS**, node-based, Multi-AZ, at least 1 replica | No AOF. Replication is asynchronous, so a failover can lose recent writes | Works. Lost timers are restored by the watchdog, at most about 2.5 min late | Baseline |
| **ElastiCache for Valkey + durability, asynchronous writes** ([durability docs][aws-durability]) | Multi-AZ transactional log. Up to the last 10 s can be lost. If the log is more than 10 s behind, the primary rejects writes until it catches up | Works. Failed nodes restore from the log, so whole-shard rebuilds become rare. Rejected writes take the F1 path in the API and the 9.10 path in the booker | No extra cost beyond node-hours |
| **ElastiCache for Valkey + durability, synchronous writes** | No acknowledged write is lost. Writes take single-digit ms | Timers are effectively never lost, so the watchdog should stay at 0 | Extra cost |
| **MemoryDB for Valkey** ([MemoryDB docs][memorydb]) | Every write is acknowledged only after it reaches the Multi-AZ log | Same as synchronous durability | Highest |
| **ElastiCache Serverless** ([limits][aws-serverless]) | Not configurable: no parameter groups, eviction fixed at `volatile-lru`. Durability isn't documented for it | Works: our keys have no TTL, so they are never evicted, and every script call names its keys. No control over persistence | Pay per use |

Notes:

- The ElastiCache default parameter group sets `maxmemory-policy volatile-lru`, on durable clusters too. Use a
  custom parameter group with `noeviction`.
- AWS's failover page mentions durability for Valkey 9.0+. Check which engine versions and regions the team
  can use.
- The AWS pages don't say whether Lua and Streams work with the durability option or on MemoryDB. Both are
  standard on node-based ElastiCache. **Before choosing, smoke-test the chosen option**: `EVALSHA` FIRE (with
  `TIME`), `XREADGROUP`, `XAUTOCLAIM`, `XACK`, `XDEL`, in cluster mode.

**15.3.4 Proposal.**

- **Self-hosted:** Redis 7+ or Valkey, AOF `everysec`, `noeviction`, at least 1 replica.
- **AWS:** ElastiCache for Valkey, node-based, Multi-AZ with at least 1 replica, and a custom parameter group
  with `noeviction`. Turn on asynchronous durability where it's available. Use synchronous durability or
  MemoryDB only if even a 2.5-min-late run after a failover is unacceptable.

**→ D14**

The workspace already depends on the `redis` crate (0.25, `tokio-comp` and `aio`) at [Cargo.toml:54][redis-dep].
Today it's optional, behind the worker's `redis-stream` feature. This change makes it a normal dependency of
`api` and `worker`, plus the `cluster-async` feature if Cluster is supported from day one. **→ D14**

### 15.4 Metrics and alerts (proposed)

| Metric | Healthy | When it moves |
|---|---|---|
| Scheduler lag per shard: now minus the lowest score that is already due | under 1 s | Tickers down or slow |
| Stream pending entries and oldest idle time, per shard | near 0, under 5 s | Bookers behind, or Postgres slow or down |
| Booking lead: commit time minus `scheduled_for` | about −60 s | Close to 0 or positive means late bookings |
| `invokr_watchdog_rearms_total` | 0 | Timers are being lost. Investigate |
| `invokr_shard_rebuilds_total` | 0 | Redis lost data |
| `invokr_timer_arm_failures_total` (API) | 0 | Redis unreachable from the API |
| Redis `evicted_keys`, `used_memory / maxmemory` | 0, under 70% | Capacity |

---

## 16. Capacity

| What | Estimate | Working |
|---|---|---|
| Redis memory for timers | about 150–200 MB per 1M jobs | Sorted-set entry with a ~50-byte member, plus overhead. Measure with `MEMORY USAGE` before sizing |
| Ticker load, idle | about 256 calls/s per pod | 64 shards × 4 per second, nearly all returning nothing |
| Moving a 1M-job spike (everyone at 09:00) into streams | about 3 s | About 15.6k timers per shard ÷ 500 per call ≈ 32 calls per shard |
| **Booking a 1M spike** | 1M ÷ B seconds | One short transaction per fire. At an *assumed* B = 10k tx/s that is 100 s, more than the 60 s lookahead, so the last ~40% book up to ~40 s late. Fixes: batch several fires per transaction, raise the lookahead for such installs, spread `run_at` |
| **Delivering a 1M spike** | rate × call time | Today's worker holds a DB connection per call (pool 20 per pod), so 10 pods do about 400 calls/s at 0.5 s per call. That limit is the worker's, not the scheduler's (§21) |

**Redis is not the bottleneck. Postgres booking and HTTP delivery are.**

---

## 17. Library mode

On main, `InvokrLibraryClient::create_job` with a CRON trigger inserts the row and stops
([client.rs:223-244][lib-cron]). No pg_cron entry is created, so those jobs never fire.

Proposed:

- **17.1** The library client gets the same timer store as the API. After its transaction commits, it arms
  the timer exactly as in 7.5.
- **17.2** The embedded worker can run the `ticker` and `booker` roles inside the host application's process,
  the same way it runs the poller today.
- **17.3** For hosts without Redis, keep a Postgres-only timer store behind the same trait. It polls
  `jobs WHERE cron_next_run_at <= now() + lookahead FOR UPDATE SKIP LOCKED` and books with the same booking
  transaction (9.2). This is roughly the CRON materializer invokr had before pg_cron (removed in `7b568e2`).
  **→ D15**

---

## 18. Moving off pg_cron (cutover)

```mermaid
flowchart TD
    A["Release 1: ship ticker, booker, watchdog and timer store, off by default"] --> B["Publish the list of non-UTC CRON jobs to their teams (D10)"]
    B --> C["Per workspace, one transaction"]
    C --> C1["cron.unschedule every invokr job of the workspace"]
    C1 --> C2["recompute cron_next_run_at = next fire after now, in the job time zone"]
    C2 --> C3["retire jobs with no fire before ends_at"]
    C3 --> C4["mark the workspace as Redis-scheduled, COMMIT"]
    C4 --> D["watchdog sees missing sentinels or overdue jobs and arms every timer"]
    D --> E{"all workspaces moved?"}
    E -->|"no"| C
    E -->|"yes"| F["Release 2: remove pg_cron code, reaper, extension requirement"]
```

**18.1 Unschedule pg_cron before arming Redis.** pg_cron's dedup key uses `now()` and the new key uses
`scheduled_for`, so the unique index can't stop both systems from booking the same minute. They must never
both be live for a workspace.

**18.2 Recompute `cron_next_run_at` at cutover.** It's stale on every existing row (§2).

**18.3 Time zone behaviour changes at cutover.** Every non-UTC job starts firing at its real local time. A
team that noticed the bug and adjusted its expression (for example wrote `30 3 * * *` with
`timezone = Asia/Kolkata` to get 09:00 IST) would now fire at 03:30 IST. Before cutover, list the affected
jobs:

```sql
SELECT job_id, endpoint, cron_expression, cron_timezone
FROM jobs
WHERE trigger_type = 'CRON' AND status = 'ACTIVE'
  AND cron_timezone NOT IN ('UTC', 'Etc/UTC', 'GMT');
```

**→ D10**

**18.4 Per-workspace switch.** Needs a marker, for example a column on `public.workspaces`, so the API knows
whether to call pg_cron or Redis for that workspace during the transition. A single global switch avoids the
column but needs a short freeze on CRON creates and updates. **→ D16**

**18.5 The reaper.** Each workspace has an INTERNAL `invokr.reaper` CRON job (provisioned by
[`provision_reaper`][provision-reaper], called from [workspaces.rs:46][ws-create]). Once the booker retires
jobs at `ends_at` (9.8), the reaper has nothing left to do. Proposal: retire the reaper jobs at cutover, and
stop provisioning them in release 2. **→ D12**

**18.6 Fresh installs.** Migrations are applied by hand today ([helm/values.yaml:161-175][helm-migration]),
and [`20260322000001_pg_cron.sql`][pgcron-mig] runs `CREATE EXTENSION pg_cron` and registers jobs. New
installs must not need it. **→ D17**

---

## 19. Code changes on main, file by file

| Area | Today (main @ 0fd76ee) | Change |
|---|---|---|
| Create | [handlers/jobs.rs:195-263][create] | First fire after `max(now, starts_at)`; reject if no fire before `ends_at`; remove `register_pg_cron_conn` (L254); arm the timer after `tx.commit()` |
| Update | [handlers/jobs.rs:347-456][update] | Lock the old row; cancel its unstarted runs; `retire_and_replace`; commit; `ZREM` old, `ZADD` new (replaces L431–441). `replaced_by_id` fix is in PR #103 |
| Cancel | [handlers/jobs.rs:464-512][cancel] | Cancel unstarted CRON runs too (L492 condition); commit; `ZREM` (replaces L506) |
| Next fire | [handlers/jobs.rs:684][next-cron] `compute_next_cron` | Move to `invokr_common` so the API and booker share it |
| pg_cron glue | [db/jobs.rs:405-524][build-cmd] `build_cron_command`, `register_pg_cron*`, `unregister_pg_cron*` | Delete in release 2 |
| Retire at end | [db/jobs.rs:372][retire-expired], [worker/reaper.rs][reaper], [workspaces.rs:168-215][provision-reaper] | Booker retires in 9.2; remove the reaper and its provisioning in release 2 (D12) |
| Booking | none | New `db` function: lock, insert-select the execution with the per-occurrence key, advance or retire |
| Timer store | none | New module in `invokr_common`: `TimerStore` trait (`arm`, `disarm`), a Redis implementation (keys, CRC32 shard, FIRE script) and a Postgres-only implementation (D15) |
| Ticker, booker, watchdog | none | New loops in `crates/worker/src/`, started from [main.rs:57][worker-main] according to `INVOKR_WORKER_ROLES` |
| Delivery header | [worker/poller.rs:168-171][poller-key] | For CRON executions, send the execution's idempotency key (D11) |
| Library mode | [worker/client.rs:223-244][lib-cron] | Arm after commit; optional ticker and booker in the embedded worker (D15) |
| Config | [config.rs][config-worker] | Variables in §15.2 |
| Dependencies | [Cargo.toml:54][redis-dep] | `redis` becomes a normal dependency of `api` and `worker`; add a CRC32 crate |
| Migrations | [20260322000001_pg_cron.sql][pgcron-mig] | D17 |
| Deploy | `docker-compose.yml`, `docker-compose.prod.yml`, `helm/values.yaml`, `helm/templates/_helpers.tpl`, `helm/templates/NOTES.txt`, `helm/README.md*` | Drop `shared_preload_libraries=pg_cron`; add Redis |
| Docs site | `docs/docs/architecture/{db-driven-scheduling,reaper,exactly-once,overview,dual-deployment,database-schema}.md`, `docs/docs/{intro,quickstart}.md`, `docs/docs/configuration/environment-variables.md`, `docs/docs/guides/versioning.md`, `docs/docs/development/{setup,building,testing}.md` | Rewrite the scheduling sections |

---

## 20. Decisions to make (D1–D20)

Each has a proposal so we can agree or disagree point by point.

| Id | Question | Proposal | Alternatives |
|---|---|---|---|
| D1 | Where do timers live? | Redis or Valkey, behind a `TimerStore` trait | Postgres poller only (no new infrastructure, keeps timing load on Postgres); NATS JetStream 2.14 schedules (native cron and time zones, but new and unproven at millions of schedules) |
| D2 | Redis down when the API creates or updates a CRON job? | 201 and let the watchdog repair (7.6) | 503, so the client retries and the first run is never late |
| D3 | Should the API talk to Redis at all? | Yes: `ZADD` right after the commit | API writes Postgres only, and a sweep arms new jobs. Simpler API, but every new job waits for the sweep, and the sweep polls Postgres |
| D4 | Tick 250 ms, lookahead 60 s, batch 500? | Yes | Longer lookahead for installs with big synchronised schedules (§16) |
| D5 | 64 shards, `crc32(job_id) % 64`? | Yes, fixed | More shards if we expect more than ~64 Redis Cluster nodes |
| D6 | Process layout? | One binary, `INVOKR_WORKER_ROLES`, default all; split into Deployments when needed | A separate `invokr-scheduler` binary |
| D7 | Misfire policy? | Global `FIRE_ONCE`, 5 min grace, now. Per-job column later | Per-job column from day one (needs workspace schema v2) |
| D8 | Edit within the lookahead: what happens to the old version's booked run? | Cancel unstarted `QUEUED` runs of the old version in the update transaction | Let it run with the old settings; or have the worker skip runs of RETIRED jobs |
| D9 | Cancel: what about a run already booked? | Cancel unstarted `QUEUED` CRON runs too | Keep today's behaviour (it still runs) |
| D10 | Time zones at cutover | Honour `cron_timezone` (fixes the bug), after notifying the owners of every non-UTC job | Rewrite existing rows to keep their current UTC behaviour; only new jobs get correct time zones |
| D11 | Idempotency header for CRON runs | `cron_<job_id>_<scheduled_for ms>`, unique per occurrence | Execution id (unique, but differs if an occurrence is ever booked twice); keep today's job key |
| D12 | Reaper | Remove it: the booker retires at `ends_at` | Keep it as a safety net |
| D13 | Watchdog every 30 s, overdue after 2 min? | Yes | Tighter for faster recovery, at the cost of more false alarms when bookers lag |
| D14 | Redis requirements and persistence | Must have: Redis 7+ or Valkey, Lua and Streams, `noeviction`, one replica. AOF optional. On AWS: ElastiCache for Valkey, Multi-AZ, `noeviction` parameter group, asynchronous durability where available (§15.3). Cluster supported from day one, since keys are already hash-tagged | Synchronous durability or MemoryDB for zero timer loss (extra cost); ElastiCache Serverless (no control over persistence); standalone only at first. Smoke-test Lua and Streams on the chosen option either way |
| D15 | Library mode | Arm through the timer store; run ticker and booker in the host process; Postgres-only store when there's no Redis | Require Redis for library-mode CRON |
| D16 | Cutover granularity | Per workspace, with a marker on `public.workspaces` | All at once, with a short freeze on CRON writes |
| D17 | `CREATE EXTENSION pg_cron` in `migrations/20260322000001_pg_cron.sql` for fresh installs | Move pg_cron setup out of the default migration path (an optional script for installs still on pg_cron during the transition) | Leave it in (fresh installs still need pg_cron until release 2) |
| D18 | Create-time checks | First fire after `max(now, starts_at)`; 400 if no fire before `ends_at` | Keep today's behaviour |
| D19 | Key prefix | Configurable, default `ivk` | Fixed prefix; one Redis per environment |
| D20 | Names | ticker and booker | scheduler and dispatcher (clashes with `crates/worker/src/dispatcher/`) |

---

## 21. Out of scope

- **The worker's transaction held across the HTTP call** (issue #93), and a lease-based claim to replace it.
  It limits delivery throughput (§16) but is independent of how runs are scheduled. This design writes the
  same `executions` rows the worker reads today, so the two can land in either order.
- **Workspace fairness in the worker poll loop** (it walks schemas in order and stops at the first one with
  work).
- **Overlap policies** (skip or serialise a new occurrence while the previous run is still going). Today
  every occurrence gets its own execution, and that stays.
- **Retention** of old `executions` and `attempts` rows.

[base]: https://github.com/juspay/invokr/tree/0fd76ee1276b45064441906ee92d8c7b58ac43b8
[create]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L195-L263
[create-register]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L254
[update]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L347-L456
[cancel]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L464-L512
[cancel-pending]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L492-L494
[next-cron]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L684-L694
[create-cron]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/jobs.rs#L113
[retire-replace]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/jobs.rs#L313-L347
[retire-expired]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/jobs.rs#L372
[build-cmd]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/jobs.rs#L405-L524
[claim]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/executions.rs#L18-L45
[poller-job]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/poller.rs#L146
[poller-key]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/poller.rs#L168-L171
[worker-main]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/main.rs#L57
[reaper]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/reaper.rs#L38-L58
[ws-create]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/workspaces.rs#L46
[provision-reaper]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/workspaces.rs#L168-L215
[lib-cron]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/client.rs#L223-L244
[schema-jobs]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/migrations/workspace_v1.sql#L48-L116
[scoped]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/scoped.rs#L18-L32
[pgcron-mig]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/migrations/20260322000001_pg_cron.sql
[redis-dep]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/Cargo.toml#L54
[config-worker]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/config.rs#L140-L151
[helm-migration]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/helm/values.yaml#L161-L175
[aws-failover]: https://docs.aws.amazon.com/AmazonElastiCache/latest/dg/AutoFailover.html
[aws-params]: https://docs.aws.amazon.com/AmazonElastiCache/latest/dg/ParameterGroups.Engine.html
[aws-durability]: https://docs.aws.amazon.com/AmazonElastiCache/latest/dg/Durability.Options.html
[aws-serverless]: https://docs.aws.amazon.com/AmazonElastiCache/latest/dg/RedisConfiguration.html
[memorydb]: https://docs.aws.amazon.com/memorydb/latest/devguide/what-is-memorydb.html
