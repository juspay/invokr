# CRON jobs in invokr: the workflow as built

> **Status:** for discussion
> **Describes:** `main` at [`0fd76ee`][base] (v0.6.3)
> **Scope:** CRON jobs in standalone mode (API + worker + Postgres with pg_cron). Library mode differences are in §11.

## How to use this doc

- Every step has a number (`4.9`, `7.3`, …). To discuss one, comment on that line in the PR or quote the number.
- Steps describe what the code **does today**, with a link to the line that does it. If a step is wrong, that is the first thing to fix.
- Steps don't argue about whether the behaviour is right. Where a step has a problem, it carries a marker like **→ Q5**, and the problem is written up once in §15, *Open questions*.

---

## 1. The moving parts

| Part | What it is | Code |
|---|---|---|
| **API** | HTTP server. Creates, updates and cancels jobs. Never runs them. | [`crates/api`][api] |
| **Workspace schema** | Each workspace has its own Postgres schema with its own `jobs`, `executions`, `attempts`, `execution_logs` and `endpoints` tables. | [`workspace_v1.sql`][ddl] |
| **pg_cron** | A Postgres extension. Keeps schedules in the table `cron.job`, and runs each one's stored SQL command when the schedule matches the current minute. Logs every run in `cron.job_run_details`. | [`20260322000001_pg_cron.sql`][mig] |
| **Worker** | A separate process. Polls each workspace's `executions` table, claims a due row, calls the endpoint and records the result. | [`crates/worker`][worker] |
| **Reaper** | A built-in CRON job in every workspace. It retires CRON jobs whose `ends_at` has passed, and goes through the same path as user jobs. | [`reaper.rs`][reaper] |

**In one sentence:** invokr has no scheduler process. pg_cron inserts one row into `executions` per tick, and the worker handles that row like any other queued execution.

**Words used below:**

- **tick:** one moment when a schedule matches, e.g. 09:00 on a Monday for `0 9 * * MON-FRI`.
- **execution:** one row in `executions`, meaning "run this job once".
- **attempt:** one try at an execution. A retried execution has several attempts.
- **`SKIP LOCKED`:** a Postgres clause. When two workers look for work at the same time, each skips rows the other has locked instead of waiting, so a row can't be claimed twice.

**Who reads and writes what:**

```mermaid
flowchart LR
    CL["Client"] -->|"POST, PUT, cancel /v1/jobs"| API["API process"]
    subgraph PG["Postgres, writer only"]
        subgraph WS["workspace schema"]
            JOBS[("jobs")]
            EPS[("endpoints")]
            EXS[("executions")]
            ATT[("attempts, execution_logs")]
        end
        subgraph CRS["pg_cron"]
            CJ[("cron.job")]
            CRD[("cron.job_run_details")]
            LA["launcher, a background process"]
        end
    end
    subgraph WK["Worker processes"]
        PO["poller"] --> PI["pipeline"]
    end
    API -->|"insert, retire"| JOBS
    API -->|"cron.schedule, cron.unschedule"| CJ
    LA -->|"reads schedules"| CJ
    LA -->|"runs the stored INSERT"| EXS
    LA -.->|"the INSERT reads job and endpoint"| JOBS
    LA -->|"logs each run"| CRD
    PO -->|"claim, SKIP LOCKED"| EXS
    PI -->|"reads"| EPS
    PI -->|"writes"| ATT
    PI -->|"calls"| TGT["Endpoint: HTTP, Kafka, Redis stream"]
```

**How the tables relate:**

```mermaid
erDiagram
    endpoints ||--o{ jobs : "jobs.endpoint = name"
    jobs ||--o{ executions : "job_id"
    executions ||--o{ attempts : "execution_id"
    executions ||--o{ execution_logs : "execution_id"
    jobs ||--o| cron_job : "matched by jobname only, no foreign key"
    cron_job ||--o{ cron_job_run_details : "jobid"
    jobs |o--o| jobs : "previous_version_id"
```

## 2. Overview

```mermaid
sequenceDiagram
    participant C as Client
    participant API as invokr API
    participant PG as Postgres (workspace schema)
    participant CR as pg_cron
    participant W as Worker
    participant EP as Endpoint

    C->>API: POST /v1/jobs with trigger CRON
    API->>PG: BEGIN, then INSERT INTO jobs
    API->>CR: cron.schedule with name, expression and INSERT command
    API->>PG: COMMIT
    API-->>C: 201 with job_id and next_run_at

    loop each minute the expression matches, evaluated in GMT
        CR->>PG: run stored command, INSERT INTO executions as QUEUED
    end

    loop every 200 ms while idle
        W->>PG: BEGIN, claim one due row with SKIP LOCKED, now RUNNING
        W->>EP: call endpoint, transaction still open
        EP-->>W: response
        W->>PG: write attempt, logs and final status, then COMMIT
    end
```

---

## 3. One-time setup (before any CRON job exists)

**3.1** Postgres must load pg_cron at startup, with `shared_preload_libraries=pg_cron` and `cron.database_name=invokr_db` ([docker-compose.yml][compose], [helm README][helm]). `shared_preload_libraries` only takes effect after a Postgres restart.

**3.2** The extension is created by [`20260322000001_pg_cron.sql`][mig] with `CREATE EXTENSION IF NOT EXISTS pg_cron`, which needs superuser (`rds_superuser` on RDS). When it runs, the same migration also registers every ACTIVE CRON job that already exists.

**3.3** `INVOKR_DATABASE_URL` must point at the writer. pg_cron runs jobs only on the primary, so pointed at a reader the API works but nothing ever fires.

**3.4** invokr never sets `cron.timezone`, so pg_cron evaluates **every** schedule in GMT, its default. **→ Q1**

**3.5** Creating a workspace (`POST /v1/orgs/{org}/workspaces`, [`workspaces::create`][ws-create]) does three things, each committed separately:
1. inserts the row into `public.workspaces`;
2. creates the schema and runs `workspace_v1.sql`;
3. installs the reaper (§10).

`schema_version` is set to `1` only after all three succeed. **→ Q14**

**3.6** Workers find workspaces with `SELECT schema_name FROM public.workspaces WHERE status = 'ACTIVE'`, cached for 30 s ([`SchemaRegistry`][registry], [worker main][worker-main]). **→ Q14**

## 4. Step 1: the API creates the CRON job

Example request:

```http
POST /v1/jobs
X-Org-Id: acme
X-Workspace-Id: billing
Content-Type: application/json

{
  "endpoint": "send-invoice-reminders",
  "trigger": "CRON",
  "cron": "0 9 * * MON-FRI",
  "timezone": "UTC",
  "input": { "batch": "daily" },
  "starts_at": "2026-12-14T00:00:00Z",
  "ends_at": "2027-06-30T00:00:00Z",
  "idempotency_key": "invoice-reminders-v1"
}
```

At a glance:

```mermaid
flowchart TD
    A["POST /v1/jobs"] --> B{"Authenticated, and workspace headers resolve to a schema?"}
    B -->|"no"| B1["401, 400 or 404"]
    B -->|"yes"| C{"Body parses, and cron has 5 valid fields?"}
    C -->|"no"| C1["400 INVALID_REQUEST"]
    C -->|"yes"| D{"Endpoint exists and is not INTERNAL?"}
    D -->|"no"| D1["404 ENDPOINT_NOT_FOUND, or 400"]
    D -->|"yes"| E{"Endpoint has a payload spec and input is set?"}
    E -->|"yes"| E2{"input matches the JSON Schema?"}
    E2 -->|"no"| E3["422 INPUT_VALIDATION_FAILED"]
    E2 -->|"yes"| F
    E -->|"no"| F{"idempotency_key already used on this endpoint?"}
    F -->|"yes"| F1["200 with the existing job, nothing created"]
    F -->|"no"| G{"timezone is a valid IANA name?"}
    G -->|"no"| G1["400 INVALID_REQUEST"]
    G -->|"yes"| H["next_run_at = first match after starts_at, in the job time zone. Display only."]
    H --> I
    subgraph TX["One transaction"]
        I["INSERT jobs row: ACTIVE, version 1"] --> J["cron.schedule: name invokr_schema_jobid, the expression, the INSERT command"]
    end
    J --> K{"Both succeeded?"}
    K -->|"no"| K1["ROLLBACK. 409 duplicate key, 404 endpoint gone, or 500"]
    K -->|"yes"| L["COMMIT. 201 with job_id and next_run_at. No execution exists yet."]
```

The handler is [`handlers::jobs::create`][h-create]. In order:

**4.1** The request is authenticated (`AuthenticatedRequest`).

**4.2** The workspace comes from the `X-Org-Id` and `X-Workspace-Id` headers; each can be an ID or a slug. [`resolve_schema`][resolve] turns the pair into the workspace's schema name. Every SQL statement after this runs with `search_path` set to that schema ([`scoped.rs`][scoped]).

**4.3** `cron` is validated while the JSON is parsed ([`PgCronExpr`][cron-expr]); a bad expression gets 400 `INVALID_REQUEST`. It must have exactly five fields (minute, hour, day-of-month, month, day-of-week), and must parse in the Rust `cron` crate once wrapped as `0 <expr> *`. Seconds and years are not allowed, so the smallest interval is one minute.

**4.4** The endpoint must exist in this workspace. `INTERNAL` endpoints are rejected with 400 ([L47][h-internal]).

**4.5** `max_attempts` is computed from the request, or else the endpoint's retry policy ([L56][h-max]), but the CRON branch never uses it. **→ Q3**

**4.6** If the endpoint has a payload spec and `input` is present, `input` is validated against that JSON Schema ([L66][h-validate]). This happens only at create time.

**4.7** If `idempotency_key` is set and a job with the same `(endpoint, idempotency_key)` already exists, the API returns that job with 200 and creates nothing ([L71][h-idem]).

**4.8** `timezone` is required and must be an IANA name such as `Asia/Kolkata`; otherwise the API returns 400.

**4.9** `starts_at` defaults to now. `next_run_at` is the first time after `starts_at` that matches the expression in the job's time zone, stored in UTC ([`compute_next_cron`][h-next]). **Nothing reads this value to decide when to run.** It is only stored and shown. **→ Q1, Q2**

**4.10** One transaction ([L195–263][h-cron]):
1. Inserts the `jobs` row with `status = ACTIVE` and `version = 1` ([`create_cron`][db-create-cron]).
2. Calls `SELECT cron.schedule(name, cron, command)` ([`register_pg_cron_conn`][db-register]). The name is `invokr_<schema>_<job_id>`; the command is shown in §5.
3. Commits. If step 2 fails (pg_cron missing, expression rejected), the job row is rolled back too and the client gets an error.

A duplicate idempotency key returns 409; a missing endpoint returns 404. **→ Q14**

**4.11** The API responds 201 with the job, including `next_run_at`. **No execution exists yet.**

What the `jobs` row holds after step 1:

| Column | Example | Notes |
|---|---|---|
| `job_id` | `3f2b8c1e-…` | `gen_random_uuid()` |
| `trigger_type` / `status` / `version` | `CRON` / `ACTIVE` / `1` | |
| `cron_expression` | `0 9 * * MON-FRI` | A copy. The schedule pg_cron actually uses lives in `cron.job` (5.3). |
| `cron_timezone` | `UTC` | Stored, but not passed to pg_cron. **→ Q1** |
| `cron_starts_at` / `cron_ends_at` | `2026-12-14 00:00Z` / `2027-06-30 00:00Z` | Checked by the tick command (5.2). |
| `cron_next_run_at` | `2026-12-14 09:00Z` | Never updated after this. **→ Q2** |
| `cron_last_tick_at` | `NULL` | No code writes it. **→ Q2** |
| `input` | `{"batch":"daily"}` | Copied into every execution at tick time. |
| `idempotency_key` | `invoice-reminders-v1` | Also used as the downstream idempotency header (7.5). **→ Q4** |

## 5. Step 2: what pg_cron now holds

**5.1** One row in `cron.job` with:
- `jobname = invokr_<schema>_<job_id>`;
- `schedule` = the cron expression;
- `command` = the SQL below;
- `database` = `cron.database_name`;
- `username` = the invokr database user.

**5.2** The stored command, built by [`build_cron_command`][db-cmd]:

```sql
INSERT INTO "<schema>"."executions"
    (job_id, endpoint, endpoint_type, idempotency_key, status, input, run_at, max_attempts)
SELECT j.job_id, j.endpoint, j.endpoint_type,
       'cron_' || j.job_id || '_' || (EXTRACT(EPOCH FROM now()) * 1000)::BIGINT,
       'QUEUED', j.input, now(),
       COALESCE((e.retry_policy->>'max_attempts')::BIGINT, 1)
FROM "<schema>"."jobs" j
JOIN "<schema>"."endpoints" e ON e.name = j.endpoint
WHERE j.job_id = '<job_id>' AND j.status = 'ACTIVE'
  AND (j.cron_starts_at IS NULL OR j.cron_starts_at <= now())
  AND (j.cron_ends_at   IS NULL OR j.cron_ends_at   >  now())
ON CONFLICT (job_id, idempotency_key) WHERE idempotency_key IS NOT NULL DO NOTHING
```

**5.3** The command reads the job row afresh on every tick, so `status`, `input` and the start/end window are always current. **The schedule itself lives only in `cron.job`.** Editing `jobs.cron_expression` directly changes nothing.

**5.4** pg_cron stores the command as text, so values are spliced in rather than bound as parameters. Before building the command, the code checks the schema name against an allowlist and requires `job_id` to parse as a UUID.

**5.5** The same command is hand-copied into the migration [`20260322000001_pg_cron.sql`][mig]. The two copies have to be kept in sync by hand.

**The schedule is split across two places**, and only one of them decides when the job runs:

```mermaid
flowchart LR
    subgraph CJ["cron.job row, owned by pg_cron"]
        C1["schedule: the cron expression"]
        C2["command: the INSERT ... SELECT"]
    end
    subgraph JR["jobs row, workspace schema"]
        J1["cron_expression, a copy"]
        J2["cron_timezone"]
        J3["cron_next_run_at"]
        J4["status, input, starts_at, ends_at"]
    end
    C1 -->|"decides when, in GMT"| C2
    C2 -->|"reads on every tick"| J4
    C2 -->|"inserts"| EXR["executions row"]
    J1 -.->|"not read at run time"| U["Ignored when the job runs"]
    J2 -.->|"not read at run time"| U
    J3 -.->|"not read, never updated"| U
```

## 6. Step 3: each tick

The example is Monday 14 Dec 2026, schedule `0 9 * * MON-FRI`.

```mermaid
flowchart TD
    A["pg_cron launcher checks schedules every minute, in GMT"] --> B{"This job's schedule matches the minute?"}
    B -->|"no"| B1["Nothing happens"]
    B -->|"yes"| C["Open a new connection to invokr_db and run the stored command. At most 32 run at once."]
    C --> D{"Job ACTIVE, and now within starts_at .. ends_at?"}
    D -->|"no"| D1["INSERT 0 0. No execution."]
    D -->|"yes"| E{"Same job_id and key already inserted?"}
    E -->|"yes"| D1
    E -->|"no"| F["INSERT 0 1. New executions row: QUEUED, run_at = now"]
    D1 --> G["One row in cron.job_run_details, status succeeded"]
    F --> G
    F --> H["Picked up by a worker, section 7"]
```

**6.1** pg_cron's launcher, a Postgres background process, checks schedules each minute **in GMT**. At 09:00 GMT this schedule matches. **→ Q1**

**6.2** pg_cron runs the stored command on a new connection to `invokr_db` as the job's user. By default it opens a normal client connection per run and runs at most 32 commands at once (`cron.max_running_jobs`). invokr configures neither. **→ Q11**

**6.3** If the job is ACTIVE and now is within `[starts_at, ends_at)`, the command inserts one `executions` row:

| Column | Value |
|---|---|
| `execution_id` | new UUID |
| `status` | `QUEUED` |
| `run_at` | `now()`, so it is due at once |
| `idempotency_key` | `cron_<job_id>_<epoch ms>`, e.g. `cron_3f2b…_1797238800012` |
| `input` | the job's `input` at this moment |
| `max_attempts` | the endpoint's `retry_policy.max_attempts`, else `1` **→ Q3** |
| `attempt_count` | `0` |

**6.4** Otherwise (job RETIRED, before `starts_at`, or after `ends_at`) it inserts zero rows, and pg_cron still records the run as succeeded. In `cron.job_run_details.return_message`, an `INSERT 0 1` means an execution was created and an `INSERT 0 0` means the guard blocked it.

**6.5** Duplicates are prevented by the unique index on `(job_id, idempotency_key)`. Because the key contains the insert's millisecond, it only stops two inserts in the same millisecond. **→ Q12**

**6.6** pg_cron writes one row per run to `cron.job_run_details`. invokr never deletes these rows. **→ Q10**

**6.7** Nothing else changes: `jobs.cron_next_run_at` and `cron_last_tick_at` stay as they were. **→ Q2**

**6.8** If Postgres is down, restarting or failing over at 09:00, there is no 09:00 run and no make-up run later. **→ Q6**

## 7. Step 4: a worker claims the execution

```mermaid
flowchart TD
    A["Poll loop iteration"] --> B{"Did the last poll find nothing?"}
    B -->|"yes"| B1["Sleep 200 ms"] --> C
    B -->|"no"| C["Wait for a free slot, 50 per process"]
    C --> D["Get the workspace list, cached 30 s"]
    D --> E["Spawn a poll task"]
    E --> A
    E --> T1
    subgraph TASK["Poll task, holds one slot"]
        T1["Take the next workspace in the list"] --> T2["BEGIN with search_path set to that workspace"]
        T2 --> T3["Claim the oldest due QUEUED, RETRYING or PENDING row, FOR UPDATE SKIP LOCKED"]
        T3 --> T4{"Got a row?"}
        T4 -->|"no"| T5{"More workspaces left?"}
        T5 -->|"yes"| T1
        T5 -->|"no"| T6["Mark idle, release the slot"]
        T4 -->|"yes"| T7["Row is RUNNING, attempt_count + 1. Load the job, status not checked."]
        T7 --> T8["Run the pipeline, section 8. Transaction still open."]
        T8 --> T9["COMMIT, release the slot"]
    end
```

**7.1** Each worker process runs one poll loop ([`poller::run`][poll-run]) with 50 slots (`INVOKR_WORKER_MAX_CONCURRENT`). When a poll finds nothing, the loop sleeps 200 ms (`INVOKR_WORKER_POLL_INTERVAL_MS`) before polling again.

**7.2** Each poll takes a slot, then walks the active workspace list in order ([`claim_and_process`][poll-claim]). For each workspace it opens a transaction scoped to that schema and runs the claim query. It stops at the **first** workspace that returns a row. **→ Q8, Q9**

**7.3** The claim query ([`executions::claim`][db-claim]):

```sql
UPDATE executions
SET status = 'RUNNING', worker_id = $1, started_at = now(), attempt_count = attempt_count + 1
WHERE execution_id = (
    SELECT execution_id FROM executions
    WHERE status IN ('QUEUED', 'RETRYING', 'PENDING') AND run_at <= now()
    ORDER BY run_at ASC
    LIMIT 1
    FOR UPDATE SKIP LOCKED
)
RETURNING execution_id, job_id, endpoint, endpoint_type, input, attempt_count, max_attempts
```

There is nothing CRON-specific here. IMMEDIATE, DELAYED (`PENDING`) and retried rows all go through the same query.

**7.4** The worker loads the job row ([L146][poll-job]) **but does not check its `status`**, so an execution of a RETIRED job still runs. **→ Q5**

**7.5** It picks the idempotency key to send to the endpoint: the **job's** `idempotency_key` if set, otherwise the `execution_id` ([L168][poll-key]). The execution's own `cron_…` key is not used. **→ Q4**

**7.6** The transaction opened in 7.2 **stays open** through the endpoint call and the result recording (§8), and is committed at [L189][poll-commit]. While it is open, the row stays locked and one database connection is held for each in-flight execution. **→ Q7**

With idle workers, a tick is usually claimed within about 200 ms of the insert. If every slot is busy, it waits.

## 8. Step 5: dispatch and result

The code is [`pipeline::process_execution`][pipe].

```mermaid
flowchart TD
    A["Claimed execution, RUNNING"] --> B{"Endpoint found?"}
    B -->|"no"| F1["Execution FAILED"]
    B -->|"yes"| C{"Config, secrets and templates resolve?"}
    C -->|"no"| F2["Attempt FAILED, execution FAILED. TEMPLATE_RESOLUTION_FAILED, no retry."]
    C -->|"yes"| D["Log: Dispatching"]
    D --> E["Call the endpoint. HTTP: timeout_ms, default 5 s. Success = status in expected_status_codes."]
    E --> G{"Succeeded?"}
    G -->|"yes"| S1["Attempt SUCCESS, execution SUCCESS with output"]
    G -->|"no"| H{"attempt_count below max_attempts?"}
    H -->|"yes"| R1["Attempt FAILED, execution RETRYING, run_at = now + backoff"]
    H -->|"no"| FX["Attempt FAILED, execution FAILED"]
    S1 --> CM["COMMIT"]
    R1 --> CM
    FX --> CM
    F1 --> CM
    F2 --> CM
    R1 -.->|"once run_at passes, claimed again"| A
    E -.->|"worker dies before COMMIT"| RB["ROLLBACK: row back to its previous status, attempt and logs gone, endpoint called again later"]
```

**8.1** Loads the endpoint by name. If it is missing, the execution is marked FAILED ([L44][pipe-1]).

**8.2** Resolves the endpoint's `config` (cached 60 s) and secrets (decrypted, cached 300 s) ([L67][pipe-2]). On failure the execution is marked FAILED with `TEMPLATE_RESOLUTION_FAILED`, with no retry.

**8.3** Fills the templates in the endpoint spec from the job input, config, secrets and execution values (`idempotency_key`, `attempt_count`, `execution_id`, `job_id`). If the spec has no `body` or `body_template`, the job input becomes the body ([L181][pipe-3]).

**8.4** Writes an INFO log row, `Dispatching <type> to <endpoint>` ([L191][pipe-4]).

**8.5** Dispatches by endpoint type:
- **HTTP** ([`http.rs`][http]):
  - checks the destination against egress rules, which block private addresses;
  - uses the method from the spec (default POST) and its headers;
  - adds `x-invokr-idempotency-key: <key from 7.5>` unless the spec sets that header itself;
  - times out after `timeout_ms` (default **5000**);
  - succeeds if the status is in `expected_status_codes` (default 200, 201, 202, 204).
- **INTERNAL**: an in-process task. Only `reaper` exists (§10).
- **KAFKA / REDIS_STREAM**: only if the worker was built with those feature flags.

**8.6** Records the result ([L225][pipe-5], [`executions.rs`][db-exec]). Each outcome also writes a log row.

| Outcome | `attempts` row | `executions` row |
|---|---|---|
| Success | `SUCCESS`, output | `SUCCESS`, output, `completed_at`, `duration_ms` |
| Failure, `attempt_count < max_attempts` | `FAILED`, error with secrets redacted | `RETRYING`, `run_at = now + backoff`, `worker_id` cleared |
| Failure, no attempts left | `FAILED`, error | `FAILED`, `completed_at`, `duration_ms` |

**8.7** Backoff comes from the endpoint's retry policy ([`backoff.rs`][backoff]). The default is exponential: 1000 ms × 2^(attempt−1), ±25% jitter, capped at 60 000 ms; `fixed` and `linear` also exist. **The default `max_attempts` is 1**, so without a retry policy on the endpoint a failed tick is not retried.

**8.8** A `RETRYING` row goes back into the claim query (7.3) once its `run_at` passes. It keeps the same `execution_id`, and `attempt_count` goes up.

**8.9** COMMIT. If the worker dies or loses its database connection first, Postgres undoes everything since 7.3:
- the row goes back to `QUEUED` with its old `attempt_count`;
- the attempt and log rows disappear;
- another worker picks it up and calls the endpoint again, even if the first call reached it. **→ Q7**

## 9. Changing or stopping a CRON job

**9.1 Update**: `PUT /v1/jobs/{job_id}` ([`handlers::jobs::update`][h-update]).
- Allowed only for CRON jobs that are ACTIVE and not INTERNAL.
- Accepts `cron`, `timezone`, `input`, `starts_at` and `ends_at`. Fields left out keep their old values.
- **Creates a new job row** with a new `job_id`, `version + 1` and `previous_version_id = old` ([`retire_and_replace`][db-replace]). The old row becomes RETIRED.
- The old row's `replaced_by_id` is meant to point at the new row, but it is set to the **old row's own id**. The handler builds `new_job` by cloning the old job, so `new_job.job_id` is still the old id when it is bound. **→ Q14**
- In the same transaction, it unschedules the old pg_cron entry and schedules a new one under the new `job_id` ([L431][h-update-cron]).
- The old job is read without a lock before the transaction, and the retire step doesn't check that it changed a row. Two concurrent updates, or an update racing a cancel, can each create an ACTIVE version with its own pg_cron entry. **→ Q15**
- Computes `next_run_at` from now, not from `starts_at`.
- Doesn't validate `input` against the payload spec, doesn't copy `idempotency_key` to the new row, and can't clear `ends_at` once set. **→ Q14**
- Leaves executions already QUEUED or RETRYING under the old `job_id` alone, so they still run with the old input. **→ Q5**
- From then on the client must use the new `job_id`. `GET /v1/jobs/{id}/versions`, called with the newest id, walks back through `previous_version_id`.

```mermaid
sequenceDiagram
    participant C as Client
    participant API as invokr API
    participant J as jobs table
    participant CR as cron.job
    participant EX as executions
    C->>API: PUT /v1/jobs/J1 with a new cron, input or window
    API->>J: read J1, must be CRON, ACTIVE, not INTERNAL. No lock.
    Note over API,CR: one transaction from here
    API->>J: UPDATE J1 to RETIRED where still ACTIVE, rows changed not checked
    API->>J: INSERT J2 with version 2 and previous_version_id J1
    API->>CR: unschedule invokr_ws_J1
    API->>CR: schedule invokr_ws_J2
    API->>J: COMMIT
    API-->>C: 200 with job_id J2
    Note over EX: J1 executions already QUEUED or RETRYING are untouched and still run, Q5
```

**9.2 Cancel**: `POST /v1/jobs/{job_id}/cancel` ([`handlers::jobs::cancel`][h-cancel]).
- Rejected for INTERNAL jobs and for jobs already RETIRED.
- In one transaction it sets `status = RETIRED` and `retired_at`, and unschedules the pg_cron entry ([L506][h-cancel-cron]).
- For non-CRON jobs it also cancels PENDING and QUEUED executions. **For CRON jobs it doesn't.** **→ Q5**

```mermaid
sequenceDiagram
    participant C as Client
    participant API as invokr API
    participant J as jobs table
    participant CR as cron.job
    participant EX as executions
    C->>API: POST /v1/jobs/J1/cancel
    Note over API,CR: one transaction
    API->>J: UPDATE J1 to RETIRED where ACTIVE
    API->>CR: unschedule invokr_ws_J1
    API->>J: COMMIT
    API-->>C: 200
    Note over EX: J1 executions already QUEUED or RETRYING still run, Q5
```

**9.3 Reaching `ends_at`**
- From the first tick after `ends_at`, the guard in 5.2 turns the insert into a no-op.
- The job stays ACTIVE, with a live pg_cron entry, until the next reaper run (§10) retires it and removes the entry. At the default schedule that is within 15 minutes.

## 10. The reaper

**10.1** It is installed when a workspace is created ([`provision_reaper`][ws-reaper]), in one transaction:
- an INTERNAL endpoint `invokr.reaper` with spec `{"task":"reaper"}`;
- a CRON job in UTC, on `INVOKR_REAPER_CRON_EXPRESSION` (default `*/15 * * * *`);
- that job's pg_cron entry.

Changing the variable later only affects workspaces created afterwards ([config.rs][cfg-reaper]).

**10.2** It runs exactly like a user job: pg_cron tick → `executions` row → worker claims it → INTERNAL dispatcher ([`internal.rs`][internal]) → [`reap_schema`][reap].

```mermaid
sequenceDiagram
    participant CR as pg_cron
    participant EX as executions
    participant W as Worker
    participant J as jobs
    CR->>EX: every 15 min, INSERT a reaper execution as QUEUED
    W->>EX: claim it, SKIP LOCKED so exactly one worker wins
    W->>W: INTERNAL dispatcher runs task reaper
    W->>J: UPDATE ACTIVE CRON jobs past ends_at to RETIRED, RETURNING job_id
    loop each retired job
        W->>CR: cron.unschedule invokr_ws_jobid
    end
    W->>EX: execution SUCCESS with retired_count
    Note over CR,J: all on the worker's one transaction, committed together
```

**10.3** `reap_schema` runs:

```sql
UPDATE jobs SET status = 'RETIRED', retired_at = now()
WHERE trigger_type = 'CRON' AND status = 'ACTIVE'
  AND cron_ends_at IS NOT NULL AND cron_ends_at <= now()
RETURNING job_id
```

It then unschedules each returned job's pg_cron entry. All of this happens on the worker's open transaction, so the retirements, the unschedules and the execution result commit together.

**10.4** Each tick creates only one execution, and `SKIP LOCKED` hands it to one worker, so exactly one pod runs each sweep.

**10.5** The API won't update or cancel the reaper (it rejects INTERNAL jobs). At the default schedule, each workspace gets 96 reaper executions and 96 `cron.job_run_details` rows a day. **→ Q10**

## 11. Library mode differences

**11.1** `InvokrLibraryClient::create_job` with `JobTrigger::Cron` ([client.rs][lib-create]) inserts the `jobs` row directly but **never calls `cron.schedule`**. The job never fires unless something else registers it. The HTTP client (`InvokrHttpClient`) goes through the API and is not affected. **→ Q13**

**11.2** `cancel_job` unschedules on a separate pool connection after updating the row, so it is not atomic the way the API path is.

**11.3** The library caller supplies `first_run_at`, which becomes `next_run_at`.

---

## 12. Worked example: one job, start to finish

The job is `0 9 * * MON-FRI`, timezone `UTC`, `starts_at` 14 Dec 2026, `ends_at` 30 Jun 2027.

| When (UTC) | What happens | Rows after |
|---|---|---|
| Thu 10 Dec, 14:00 | `POST /v1/jobs` | `jobs`: 1 row, ACTIVE, `next_run_at = 14 Dec 09:00`. `cron.job`: 1 row. |
| Fri 11 Dec, 09:00 | pg_cron runs the command; `starts_at` not reached yet | `cron.job_run_details`: `INSERT 0 0` |
| Sat–Sun 09:00 | Expression doesn't match | — |
| Mon 14 Dec, 09:00:00.012 | pg_cron runs the command | `executions`: E1 `QUEUED`, key `cron_3f2b…_1797238800012` |
| 09:00:00.15 | Worker W1 claims E1 | E1 `RUNNING`, `attempt_count = 1` (not visible to others until commit) |
| 09:00:00.40 | Endpoint returns 200; commit | `attempts`: #1 `SUCCESS`. E1 `SUCCESS`. |
| Tue 15 Dec, 09:00 | Same again | E2 … `jobs.next_run_at` still says 14 Dec 09:00 |
| 30 Jun 2027, 00:00 | `ends_at` passes | Later ticks: `INSERT 0 0` |
| Within 15 min | Reaper sweep | Job `RETIRED`; `cron.job` row removed |

**The same job with `"timezone": "Asia/Kolkata"`**, `0 9 * * *`:

- The API stores and returns `next_run_at = 03:30 UTC` (09:00 IST).
- pg_cron evaluates `0 9 * * *` in GMT, so it actually runs at **09:00 UTC = 14:30 IST**. **→ Q1**

```mermaid
flowchart LR
    R["Request: 0 9 * * *, timezone Asia/Kolkata"] --> A["API computes next_run_at = 03:30 UTC, which is 09:00 IST"]
    R --> P["pg_cron receives only 0 9 * * * and reads it in GMT"]
    P --> F["Job actually runs at 09:00 UTC, which is 14:30 IST"]
```

## 13. Status reference

**Job:** `ACTIVE` → `RETIRED`, on cancel (9.2), when replaced by an update (9.1), or by the reaper (9.3).

```mermaid
stateDiagram-v2
    [*] --> ACTIVE: POST /v1/jobs creates the row and the pg_cron entry
    ACTIVE --> RETIRED: cancel, update to a new version, or reaper after ends_at
    RETIRED --> [*]
```

**Execution created by a tick:**

```mermaid
stateDiagram-v2
    [*] --> QUEUED: pg_cron tick inserts the row
    QUEUED --> RUNNING: worker claims it
    RUNNING --> SUCCESS: endpoint succeeded
    RUNNING --> RETRYING: failed, attempts left
    RETRYING --> RUNNING: run_at passed, claimed again
    RUNNING --> FAILED: failed, no attempts left
    QUEUED --> CANCELLED: execution cancel API
    SUCCESS --> [*]
    FAILED --> [*]
    CANCELLED --> [*]
```

If the worker dies before COMMIT, the move to `RUNNING` is rolled back and the row is `QUEUED` or `RETRYING` again. The execution cancel API (`POST /v1/executions/{id}/cancel`) only works on `PENDING` and `QUEUED` rows. `PENDING` is used only by DELAYED jobs.

## 14. Configuration and debugging

| Setting | Default | Effect |
|---|---|---|
| `INVOKR_WORKER_MAX_CONCURRENT` | 50 | Slots (in-flight executions) per worker process |
| `INVOKR_WORKER_POLL_INTERVAL_MS` | 200 | Sleep after a poll that found nothing |
| `INVOKR_DB_POOL_SIZE` | 50 | Connections per process. Each in-flight execution holds one (7.6). |
| `INVOKR_CONFIG_CACHE_TTL_SEC` / `INVOKR_SECRET_CACHE_TTL_SEC` | 60 / 300 | How long config and secret changes take to reach workers |
| `INVOKR_REAPER_CRON_EXPRESSION` | `*/15 * * * *` | Reaper schedule for **new** workspaces |
| Workspace list cache | 30 s (hard-coded) | How long a new workspace waits for workers |
| `cron.timezone`, `cron.max_running_jobs` | GMT, 32 (pg_cron defaults) | Not set by invokr |

```sql
-- 1. Is the job scheduled in pg_cron?
SELECT jobid, jobname, schedule, active
FROM cron.job WHERE jobname = 'invokr_<schema>_<job_id>';

-- 2. Did pg_cron run it, and did it insert anything? (INSERT 0 1 = yes, INSERT 0 0 = guard blocked it)
SELECT d.start_time, d.status, d.return_message
FROM cron.job_run_details d JOIN cron.job j USING (jobid)
WHERE j.jobname = 'invokr_<schema>_<job_id>'
ORDER BY d.start_time DESC LIMIT 20;

-- 3. Which executions did it create, and how did they end?
SELECT execution_id, status, attempt_count, run_at, started_at, completed_at
FROM "<schema>".executions WHERE job_id = '<job_id>'
ORDER BY created_at DESC LIMIT 20;

-- 4. Attempts for one execution
SELECT attempt_number, status, duration_ms, error
FROM "<schema>".attempts WHERE execution_id = '<execution_id>'
ORDER BY attempt_number;

-- 5. ACTIVE CRON jobs with no pg_cron entry (these never fire)
SELECT j.job_id FROM "<schema>".jobs j
WHERE j.trigger_type = 'CRON' AND j.status = 'ACTIVE'
  AND NOT EXISTS (SELECT 1 FROM cron.job c WHERE c.jobname = 'invokr_<schema>_' || j.job_id);
```

---

## 15. Open questions

Each question names the steps it comes from. The aim is to agree, one at a time, whether each is a real problem and what to do about it.

### Q1. A job's time zone is ignored when it runs
- **Steps:** 3.4, 4.9, 6.1.
- **What happens:** `cron_timezone` is stored and used to compute `next_run_at`, but `cron.schedule()` receives only the expression, and pg_cron evaluates it in GMT.
- **Effect:** every non-UTC job fires at the wrong local time, and `next_run_at` disagrees with the real run time (§12). Daylight-saving changes never apply.
- **To decide:** reject non-UTC time zones until they are supported, or support them. pg_cron's `cron.timezone` is one global setting, so per-job support needs something else. Either way, first audit production for non-UTC rows.

### Q2. `next_run_at` is set once; `last_tick_at` is never written
- **Steps:** 4.9, 6.7.
- **Effect:** the API and dashboard show the creation-time value forever. The job row can't tell you whether the job has ever fired, or when it will fire next.
- **To decide:** compute both on read, update them on each tick, or drop them from the API.

### Q3. Per-job `max_attempts` is ignored for CRON jobs
- **Steps:** 4.5, 6.3.
- **What happens:** the API accepts `max_attempts`, but `create_cron` doesn't store it, and the tick uses the endpoint's `retry_policy.max_attempts`, or 1 if unset.
- **Effect:** a caller who sends `max_attempts: 5` silently gets one attempt.
- **To decide:** store it per job and use it in the tick command, or reject the field for CRON.

### Q4. A CRON job with an `idempotency_key` sends the same idempotency header on every tick
- **Steps:** 7.5, 8.5.
- **Effect:** a receiver that de-duplicates on `x-invokr-idempotency-key` treats every tick after the first as a duplicate. Jobs without a key send `execution_id`, which is unique per tick, so they are fine.
- **To decide:** for CRON, send the execution's own key or `execution_id`, and keep the job key only for de-duplicating creates (4.7).

### Q5. Cancel and update don't stop executions already queued or retrying
- **Steps:** 7.4, 9.1, 9.2.
- **What happens:** the worker never checks job status, and cancel only cancels pending executions for non-CRON jobs.
- **Effect:** after a cancel, an already-queued tick or a pending retry can still call the endpoint. After an update, the old version's queued executions run with the old input.
- **To decide:** cancel them in the same transaction, have the worker skip executions whose job is RETIRED, or both.

### Q6. Missed ticks are lost
- **Steps:** 6.8.
- **What happens:** pg_cron has no catch-up.
- **Effect:** any minute when Postgres is restarting or failing over, or the launcher isn't running, produces no execution, and nothing records the gap.
- **To decide:** is that acceptable? If not, do we need a per-job policy for missed ticks (skip, run once, run all)?

### Q7. Endpoint calls happen inside an open database transaction
- **Steps:** 7.6, 8.9.
- **Effect:**
  - (a) Each in-flight call holds a pooled connection and a row lock for its whole duration: up to `timeout_ms`, which an endpoint can set high. The worker's pool (default 50) has to cover all 50 slots plus anything else the worker does.
  - (b) If the worker dies mid-call, the attempt is erased and the call repeated, with no record that the first call happened.
- **To decide:** keep this, or split into short transactions (claim and commit → call → record) with a lease so abandoned rows are picked up again.

### Q8. Busy workspaces can starve the rest
- **Steps:** 7.2.
- **What happens:** every poll walks workspaces in the same order and stops at the first with due work. The list query has no `ORDER BY`, so the order is whatever Postgres returns.
- **Effect:** while the first workspaces have due work, they get every slot.
- **To decide:** rotate the starting workspace, round-robin, or weight by workspace.

### Q9. Idle polling cost grows with the number of workspaces
- **Steps:** 7.1, 7.2.
- **What happens:** a poll that finds nothing opens one transaction per workspace. The loop also keeps spawning polls while earlier ones are still scanning.
- **Effect:** idle load is at least `pods × workspaces × 5` transactions per second, and can be several times that. For example, 4 pods × 200 workspaces is at least 4,000 transactions per second with no work to do.
- **To decide:** is that acceptable at our expected workspace count? If not: one query across schemas, `LISTEN`/`NOTIFY`, or a longer idle interval.

### Q10. Nothing cleans up history
- **Steps:** 6.6, 10.5.
- **What happens:** `cron.job_run_details` gets a row for every tick of every job, including no-op ticks and reaper runs. `executions`, `attempts` and `execution_logs` are never deleted either.
- **To decide:** a retention policy, and which component runs it.

### Q11. pg_cron's operating limits
- **Steps:** 3.1–3.3, 6.2.
- **What happens:** pg_cron:
  - needs superuser to install and a Postgres restart to enable;
  - runs only on the writer, and in a single database;
  - by default opens a new connection per run and runs at most 32 at once;
  - has one-minute resolution and one global time zone.
- All CRON jobs from all workspaces live in one `cron.job` table.
- **To decide:** are these limits acceptable at the job counts we expect? This is the starting point for any decision to move scheduling out of Postgres, so it should be settled first.

### Q12. The tick's de-duplication key doesn't identify the scheduled minute
- **Steps:** 6.5.
- **What happens:** the key is `job_id` plus the insert time in milliseconds, so it only blocks two inserts in the same millisecond.
- **Effect:** if a tick were ever run twice (a manual run, a migration replay, a second scheduler during a cut-over), both executions would be created.
- **To decide:** key on the scheduled minute instead, e.g. `date_trunc('minute', now())`.

### Q13. Library mode never schedules CRON jobs
- **Steps:** 11.1.
- **Effect:** CRON jobs created through `InvokrLibraryClient` never fire.
- **To decide:** call `register_pg_cron_conn` in the library path inside a transaction, or remove `JobTrigger::Cron` from the library client.

### Q14. Smaller gaps
- **Steps:** 3.5, 3.6, 4.10, 9.1.
- (a) Creating a job doesn't check that `ends_at > starts_at`, or that `ends_at` is in the future. Such a job is created, never fires, and is retired by the next reaper sweep.
- (b) Update doesn't validate `input` against the endpoint's payload spec.
- (c) Update drops `idempotency_key`, and can't clear `ends_at`.
- (d) Update computes `next_run_at` from now, ignoring a future `starts_at`.
- (e) Creating a workspace runs in three separate commits; a failure part-way leaves a workspace without `schema_version`.
- (f) A new workspace can wait up to 30 s before any worker polls it.
- (g) Update sets the old row's `replaced_by_id` to the old row's own id instead of the new version's id (9.1). Following the version chain forward from an old id doesn't work.

### Q15. Concurrent updates can leave two ACTIVE versions, both scheduled
- **Steps:** 9.1.
- **What happens:** update reads the job without a lock, then in its transaction runs `UPDATE … SET status = 'RETIRED' WHERE job_id = J1 AND status = 'ACTIVE'` without checking how many rows changed, and always inserts the new version and schedules it.
- **Effect:**
  - Two `PUT`s at the same time: the second one's `UPDATE` waits, then matches zero rows, but it still inserts J3 and schedules it. J2 and J3 are both ACTIVE at version 2, and each tick creates two executions.
  - A `PUT` racing a cancel: the cancelled job comes back as a new ACTIVE version.
- **To decide:** lock the row (`SELECT … FOR UPDATE`) inside the transaction, or fail the update when the retire changes zero rows.

<!-- Permalinks: main @ 0fd76ee -->
[base]: https://github.com/juspay/invokr/tree/0fd76ee1276b45064441906ee92d8c7b58ac43b8
[api]: https://github.com/juspay/invokr/tree/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api
[worker]: https://github.com/juspay/invokr/tree/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker
[ddl]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/migrations/workspace_v1.sql
[mig]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/migrations/20260322000001_pg_cron.sql
[compose]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/docker-compose.yml#L10-L15
[helm]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/helm/README.md
[reaper]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/reaper.rs
[ws-create]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/workspaces.rs#L16-L59
[ws-reaper]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/workspaces.rs#L168-L215
[registry]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/tenant.rs#L160-L182
[worker-main]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/main.rs#L45
[resolve]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/extractors.rs#L129
[scoped]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/scoped.rs
[cron-expr]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/models/pg_cron_expr.rs#L30-L48
[h-create]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L22
[h-internal]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L47
[h-max]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L56-L59
[h-validate]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L61-L68
[h-idem]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L70-L76
[h-cron]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L195-L263
[h-next]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L684-L694
[h-update]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L347-L456
[h-update-cron]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L428-L441
[h-cancel]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L464-L512
[h-cancel-cron]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/api/src/handlers/jobs.rs#L502-L507
[db-create-cron]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/jobs.rs#L113-L143
[db-replace]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/jobs.rs#L313-L347
[db-cmd]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/jobs.rs#L405-L436
[db-register]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/jobs.rs#L469-L487
[db-claim]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/executions.rs#L18-L45
[db-exec]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/db/executions.rs#L47-L108
[poll-run]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/poller.rs#L18-L113
[poll-claim]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/poller.rs#L115-L144
[poll-job]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/poller.rs#L146-L159
[poll-key]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/poller.rs#L168-L171
[poll-commit]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/poller.rs#L188-L194
[pipe]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/pipeline.rs#L29
[pipe-1]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/pipeline.rs#L44-L65
[pipe-2]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/pipeline.rs#L67-L179
[pipe-3]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/pipeline.rs#L181-L189
[pipe-4]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/pipeline.rs#L191-L223
[pipe-5]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/pipeline.rs#L225-L318
[http]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/dispatcher/http.rs#L7-L66
[backoff]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/backoff.rs
[internal]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/dispatcher/internal.rs
[reap]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/reaper.rs#L38-L58
[cfg-reaper]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/common/src/config.rs#L240-L245
[lib-create]: https://github.com/juspay/invokr/blob/0fd76ee1276b45064441906ee92d8c7b58ac43b8/crates/worker/src/client.rs#L223-L244
