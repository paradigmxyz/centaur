# Brain durability on Postgres: move to the nanocode gate log

Status: proposed. The brain still runs the design in [README.md](README.md).

## Summary

The brain stores every thread in nanocode's legacy `OneLog` turn-log writer
(`OneLog::over(..).legacy()` over `SqlLog`, in `crates/centaur-brain/src/worker.rs`).
Upstream nanocode has stopped building on that path. Hosted Postgres sessions now
run on the **gate log** (`SqlGates::log`): v8 chunked snapshots, delta gate rows,
and fencing in the database. The `OneLog` writer is due for deletion
([nanocode#1397](https://github.com/nanocodexyz/nanocode/pull/1397) is waiting
only on its last Postgres consumers, a group Centaur belongs to). Legacy stores,
migrations and pre-v8 snapshots are already gone
([nanocode#1418](https://github.com/nanocodexyz/nanocode/pull/1418)).

We pin `ba599897` (2026-12-02), which is 881 commits behind upstream `4434efaa5`.
The brain should move to the gate log in one change, together with the dependency
bump that change needs.

## What upstream measured on Postgres

These numbers come from `nc-gatelog-pg-strict` (PostgreSQL 16.15, EPYC 4245P),
[nanocode#1424](https://github.com/nanocodexyz/nanocode/pull/1424), comparing
`79b2d1e1c` with `2a7046a86`:

| Workload | Cold resume | Open | First request | Resume RSS |
|---|---:|---:|---:|---:|
| W@10K turns | 244 → 25 ms | 21.5 → 16.7 ms | 222 → 7.9 ms | 66 → 43 MB |
| H@10K turns | 350 → 38 ms | 96 → 17 ms | 254 → 21 ms | 83 → 48 MB |
| T@500 turns (large tools) | 817 → 551 ms | 192 → 11 ms | 625 → 540 ms | 774 → 406 MB |

Other results from upstream commits:

- A cold open is one pipelined read batch (snapshot, tip and format check),
  down from three round trips plus a DDL transaction
  ([nanocode#1415](https://github.com/nanocodexyz/nanocode/pull/1415)).
- Delta gate rows take `mws_log` from 408 to 119 B per gate, and the table
  from 3.3 MB to 1.3 MB at 6.4K turns (`cc5645cc7`).
- A warm turn writes and reads about 5 rows, the same at 1K and 6.4K turns.
  Rows below the compaction root are retired (`a82506007`).
- Turn and event queries over 6.4K turns on Postgres drop from 74–90 ms CPU and
  12.8K rows read to about 0.6 ms and 66 rows.

The simulator checks the design's correctness invariants (`docs/CONCURRENCY.md`,
"Minimum write set", D1–D11):

- No acknowledged input, visible reply or executed effect is lost at any crash
  point, including power loss with a torn tail.
- An external effect runs at most once, and a lost result comes back as
  *unknown*.
- A stale epoch can never land a gate.
- A resume reads only the live context.

## Gaps in the current brain design

1. **The write path is being deleted.** `OneLog` legacy, `SqlLog`, `ThreadLogs`
   and the `scope::Wiring` around them, with `LocalLeases`, `NoCheckpoints` and
   `NoRoute`, are the path upstream is removing. Every upstream bump from now on
   gets harder.
2. **Nothing fences a second writer.** `LocalLeases` names every node `local`.
   The only thing preventing two writers is the Deployment's `Recreate` strategy.
   The gate log claims a session before its first append and fences a stale
   writer in the database (D4), so a slow-terminating old pod can no longer
   write.
3. **Cold resume grows with history.** With no checkpoints, a reopen replays the
   thread's log. The gate log resumes in O(1) from its snapshot and tip.
4. **The brain writes every event.** The brain commits a `centaur.durable` host
   record on every publish so that clients see only committed events. The gate
   log writes one gate before each side-effecting tool batch and one before the
   reply, and derives events from those gates with stable cursors
   (`seq * 65536 + i`). Clients still never see an event that a crash takes
   back, and the brain stops writing once per event batch.
5. **Open threads never leave memory.** `Brain::threads` only grows, and one
   global `opening` mutex serializes every cold open. Once resume is cheap,
   idle threads can be dropped and reopened on demand. Opening can then be
   single-flight per thread, which upstream's concurrency rule 3 requires.
6. **The Postgres pool has no deadlines.** `PgPool::new(.., 8)` sets no
   `PgLimits`. Upstream's `PgPool::limited` bounds acquire, statement, lock and
   idle-in-transaction time per access class, and returns typed `Busy` or
   `Unadmitted` errors instead of hanging.

## Target design

```text
api-rs ──HTTP──▶ centaur-brain
                   ├─ PgSql (PgPool::limited) ─▶ SqlGates::log ─▶ nanocode schema: mws_* tables
                   ├─ gate_sessions(gates, extract) ─▶ (GateStateStore, GateLogs)
                   ├─ per thread: GateLog::open(logs.facts().log(session), session)
                   │                .with_cells(GateCells) ─▶ TurnInbox<GateLog>
                   ├─ Nanocode::builder().durability(store).gate_turns(facts)
                   └─ nanocode.thread_sessions / nanocode.thread_activity (brain-owned)
```

The pieces to change, mapped to the current code:

| Today (`worker.rs`, `codemode.rs`, `hands.rs`) | Gate log |
|---|---|
| `log_host`: `SqlLog::migrate` + `SqlLog::new` | `SqlGates::log(PgSql)`, which migrates its own `mws_*` tables in `nanocode` |
| `thread_logs()` + `open_turnlog()` (`ThreadLogs`, `Wiring`, `LegacyPaths`, `LocalLeases`, `NoCheckpoints`, `NoRoute`) | Deleted. `gate_sessions(gates, ClaudeExtract)` once per process, `GateLog::open` per thread |
| `TurnInbox<OneLog>` | `TurnInbox<GateLog>`, using the same `submit`, `pending`, `move_queued`, `cancel` and `drive` calls |
| `parts.gate` / `parts.journals` (OneLog effect gate and cell journals) | `GateLog::with_cells(GateCells)`, `.sink()` and `.journals()`. Effect classes come through `nanocode_gates::Tools`, so `centaur_execute` and `centaur_hand_checkout` stay `External` |
| `impl Turns for OneLog` (token lookup by running turn) | `impl Turns for GateLog`, using `TurnLog::pending` unchanged. Tokens stay in the turn's `Submission.metadata` |
| `Host::publish` writes `centaur.durable` per batch | `publish` only wakes streams and forwards telemetry. `page()` serves gate-derived events |
| `append_event` (activity summaries through `OneLog::append`) | The gate log has no host events: it refuses derivable writes (D6). Store summaries in a brain-owned `nanocode.thread_activity` table keyed by `(thread, request_id, seq)`, and merge them into the projector stream |
| `PgPool::new(opts, 8)` | `PgPool::limited(opts, n, PgLimits::default())`. The read capacity comes from the pool, never set separately |

Things that stay the same: the HTTP API, idempotency by `request_id`, steering,
the turn-restart bound (gate log I22), the SSE event format, projector ids
(`seq * 64 + k` over gate cursors), the prompt pinning in
`nanocode.thread_sessions`, and the role and schema migrations.

## Prerequisites

- **sqlx 0.9 across the workspace.** Upstream's facade depends on
  `nanocode-store-sqlite` (rusqlite 0.38, `libsqlite3-sys` 0.36).
  sqlx-sqlite 0.8.6 requires `libsqlite3-sys` `^0.30.1`, and Cargo's
  `links = "sqlite3"` check fails resolution even with sqlx's `sqlite` feature
  off. sqlx 0.9.1 accepts `>=0.30.1, <0.41`. The workspace sqlx and four direct
  0.8 pins (`absurd-sdk`, `centaur-company-context`, `centaur-token-broker` and
  `centaur-proxy-sync`) have to move together. sqlx 0.9 also renames TLS
  features: `tls-rustls-aws-lc-rs` no longer exists. This is a separate PR that
  should land first.
- **Bump nanocode** in `centaur-brain` and `centaur-hand` to one rev.
- **Register Centaur as a nanocode downstream.** A nanocode format default flips
  only after every listed consumer has run a reader build in production for 24
  hours (nanocode `AGENTS.md`). Centaur is not on the list, so upstream can flip
  a write format that our pinned build cannot read. Either add Centaur to the
  downstream list with its deployed commit, or always bump to a released tag.

## Cutover

The production brain is one replica and opened about 23 sessions in the 7 days
before 2026-12-07. Upstream has no Rust OneLog-to-gate-log migrator any more,
so cut over by rotating sessions instead of migrating them:

1. Migration `0004`: add `nanocode.thread_sessions.log text not null default
   'gate'`, and set existing rows to `'onelog'`.
2. On a thread's first gate-log turn, a row marked `'onelog'` gets a fresh UUIDv7
   `session_id` and becomes `'gate'`. It keeps its pinned system prompt. The
   thread restarts its model context, and its Slack history is untouched.
3. Turns still queued or running on `OneLog` at deploy time are abandoned.
   Deploy while `GET /v1/threads/{thread_key}` shows nothing running for any
   active thread.
4. Drop the `nanocode_log*` tables after a 14-day window.

## Verification

- `cargo test -p centaur-brain`: the existing worker, projector, codemode and
  hands tests, ported to `MemoryGates` in memory.
- A crash test: kill the brain during a `centaur_execute` cell, then check that
  the resumed turn reports the cell's outcome as unknown and does not run it
  again.
- e2e `brain.test.ts` and `hands.test.ts` against the chart with Postgres.
- Production checks over 24 hours:
  - p50 and p99 thread open time, from the `opened session` log.
  - `nanocode` schema size per turn.
  - No `Lock` waits in `pg_stat_activity` for `centaur_brain`.
