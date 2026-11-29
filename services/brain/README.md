# Brain

`centaur-brain` runs agent turns for the `nanocode` harness outside any
sandbox. Each Centaur thread is a nanocode session with a durable turn inbox
over its own session log, so the brain owns turn queueing, steering,
cancellation, crash recovery, and the transcript. api-rs stays the front door:
it authorizes the caller, then submits turns, interrupts, and proxies the
event stream. It writes no execution rows or session events for these turns.
The service is off by default (`brain.enabled`); enabling it also runs the Code
Mode executor (`codemode.executor`), which it requires.

## HTTP

The service listens on `0.0.0.0:8790`:

```bash
centaur-brain serve --listen 0.0.0.0:8790
```

Thread keys are percent-encoded path segments. Every `/v1/threads/*` route
requires `Authorization: Bearer <token>`, a short-lived Ed25519 JWT minted by
api-rs (`iss = "centaur-api"`, `aud = "centaur-brain"`, bound to `thread_key`)
and verified with `CENTAUR_CODEMODE_TOKEN_PUBLIC_KEY`. Its audience is distinct
from Code Mode turn tokens (`aud = "centaur-codemode"`), so neither kind of
token can be accepted as the other. `/healthz` is unauthenticated for probes.

| Route | Purpose |
|-------|---------|
| `GET /healthz` | Readiness and liveness. |
| `POST /v1/threads/{thread_key}/turns` | Submit a turn: `{"request_id", "input_line", "steer", "tool_token", "hands_token", "system_prompt"}`. Idempotent by `request_id`; a different input under the same id is a 409. `steer: true` folds the turn into the running one when there is one. The tokens and `system_prompt` are optional; see [Code Mode](#code-mode), [Hands](#hands), and [System prompt](#system-prompt). |
| `GET /v1/threads/{thread_key}` | The thread's unfinished turns: `{"running", "queued"}`. |
| `POST /v1/threads/{thread_key}/interrupt` | Cancel the running turn. |
| `GET /v1/threads/{thread_key}/events?after_event_id=N[&execution_id=R]` | The thread's session event stream, in the same SSE format as api-rs `/api/session/{key}/events`. |

`input_line` is one blocks-protocol user line, as api-rs would write it to a
harness. The request id is the execution id clients see. A thread gets a fresh
UUIDv7 nanocode session id the first time it appears, recorded in
`nanocode.thread_sessions` (in memory without a database).

## Event stream

Events are projected from the session log on every read, so any cursor can be
replayed and the stream survives restarts. Each turn yields
`session.execution_started`, `session.output.line` events carrying Codex
app-server notifications (translated from nanocode events by harness-server's
turn normalizer), `session.first_token`, and exactly one of
`session.execution_completed` (with `result_text`), `session.execution_failed`,
or `session.execution_cancelled`. Event ids are `seq * 64 + k` for log seq
`seq`: they increase monotonically per thread and are stable across replay.
With `execution_id`, the stream carries only that turn and ends after its
terminal event.

The brain commits the log before it publishes events, so a client never sees an
event that a crash could take back. After a crash, nanocode resumes an
interrupted turn from its last commit point, up to three times.

## System prompt

Each thread's model sees nanocode's own system prompt for its provider, then
the brain's instructions: OpenAI models get them as additional developer
instructions, Anthropic models as project instructions. The brain's
instructions are, separated by horizontal rules:

1. the base prompt, `crates/centaur-brain/src/prompts/base.md`;
2. the Code Mode tool instructions;
3. the hand tool instructions, when hands are on;
4. the deployment's custom system prompt, when it is not empty.

The custom prompt is edited on the Console's System Settings page. api-rs reads
it for every `nanocode` turn and sends it as `system_prompt`, absent when none
is set or it cannot be read (the turn then runs without it).

A thread's first turn pins the prompt it brings, empty for none, in
`nanocode.thread_sessions.system_prompt`, and the thread keeps that prompt for
life: nanocode fixes a session's instructions when it opens the session, so a
Console edit applies to new threads. A restart reopens a thread with its pinned
prompt.

Only a submitted turn sets a thread up. The brain checks the input line before
it pins anything, so a rejected request leaves no trace, and the turn creates
the nanocode session with its own model. Status, event, and interrupt requests
never create a session: for a thread without one they answer empty, and an
event stream waiting on such a thread looks again as soon as a thread opens.

## Code Mode

Code Mode is required: the brain refuses to start without
`CENTAUR_CODEMODE_EXECUTOR_URL` and `CENTAUR_CODEMODE_TOKEN_PUBLIC_KEY`, since
its turns have no other tools. Every thread gets three native nanocode tools,
defined by `centaur_codemode_protocol::tools`:
`centaur_catalog_search` and `centaur_catalog_load` call the executor's catalog
(`/v1/search`, `/v1/load`), and `centaur_execute` runs a cell on it (`/v1/exec`,
with the model's tool call id as `cell_id`). The Code Mode instructions join the
thread's instructions (see [System prompt](#system-prompt)).

api-rs sends a turn token as `tool_token` with each turn it submits. The brain
verifies it (signature, issuer, audience, expiry) and that its `thread_key` is
the thread's. A token that fails is logged and dropped: the turn still runs,
only without Code Mode, so a key mismatch never fails every turn.

The token lives in its turn's own nanocode metadata, and nowhere else: nanocode
stores it with the turn, keeps it across a restart for a resumed turn, and
retires it with the turn. A tool call reads the thread's running turn and uses
the token in that turn's record, so a turn queued behind it, with another
requester's token, never changes the running turn's access, and a turn
submitted without a token has none. A retry of the same request keeps the
token it was first submitted with. A steer mints no token and folds into the
running turn, so it uses that turn's.

Each tool call sends the turn's token as `Authorization: Bearer` and
nothing else, directly rather than through any egress proxy. The executor
verifies it, runs the cell or catalog call in-process, and presents the same
token to the tenant's iron-proxy for connector upstream credentials, so the
brain never holds a credential of its own. A turn that never received a
token, or whose token has expired, gets an error result instead of a call.
Search and load time out after 20 s, cells after 12 minutes, and answers are
capped at 24 MiB. A `503` from the executor tells the model to retry; a `401`
means the turn's access was refused or has expired, and reads as such.

Search and load have no effect class, so a resumed turn simply repeats them.
`centaur_execute` is an external effect: its call is committed to the session
log before the cell runs, and a turn resumed after a crash mid-cell records
the cell's outcome as unknown instead of running it again. Tool calls appear on
the event stream as Codex `mcpToolCall` items (server `centaur`) with their
arguments and result text or error.

## Hands

With `CENTAUR_HANDS_URL` set (api-rs's base URL), every thread gets one native
nanocode tool, `centaur_hand_checkout {size?}`. A hand is a single-use Linux
machine that api-rs leases from a warm pool: a shell, files, git, and network
access whose credentials its own proxy injects, so the hand holds placeholders
only. Nothing about a hand survives its turn: the brain releases it when the
turn reaches a terminal state, and the next turn in the same thread checks out
a new hand. Workspace persistence across turns is not implemented.

api-rs sends a separate hands token as `hands_token` next to `tool_token` when
hands are enabled. It has the same grant and TTL but the `centaur-hands`
audience, so the Code Mode token that goes to the executor and tenancy proxy
cannot authorize a lease. The brain verifies it with the same public key and
requires its `thread_key` to be this thread's; a token for another thread is a
`400`, while a token that does not verify is logged and dropped. The verified
claims (`principal`, `requester`, `exp`, `execution_id`) and the token are kept
in the turn's own metadata as `hands_token`. Every lease call uses that token
and never `tool_token`; a turn submitted without one has no hand access, and
checkout reports that hands are unavailable for the turn.

A lease belongs to exactly one execution: `(thread_key, execution_id,
principal, requester)` from the hands token. Checkout calls
`POST /api/hands/leases` with the turn's hands token. api-rs returns the
thread's live lease when it is for the same `execution_id` and identity, so a
retry within the turn is idempotent; a live lease for an earlier execution is
retired by the lease API and a fresh hand is leased. The brain treats an
existing attachment for this exact execution as the answer, without calling the
lease API again, and tears down an attachment for any other execution before
checking out.

Checkout connects to the returned hand through a private runner pool, inserts
only a gated host into the runtime's executors, selects it for the session, and
writes the lease's `env` to `~/.centaur/env.sh` on the hand with its shell
tool. It returns the hand's name and description. A failed attach deletes the
lease rather than leaving a machine leased but unused.

The brain's hand-call gate is that `GatedHost`, so every dispatch (cells,
nested tool calls, waits, recovery, and capability requests) goes through it
and no nanocode path can bypass it. It reads the running turn from the session
log on every call and allows it only when the running turn's request/execution
id is the attached lease's `execution_id`; otherwise the model gets a readable
refusal and nothing reaches the hand. Local tool callbacks passed into a hand's
cells are wrapped by the same gate, so a callback retained by a cell from an
ended turn is refused. Cancel and detach paths stay ungated so a cancel always
works, but a detach for an ended turn passes no observer, so it delivers no
output.

When a turn ends, the worker releases that execution's attachment: it cancels
the hand's turn work with no observer, deselects and removes the host from the
runtime's executors, disconnects the private pool, drops the relay, and then
sends `DELETE /api/hands/leases/{id}` (success is `202 Accepted`). The cleanup
is best effort and runs outside any lock across its remote calls. The lease API
also expires leases at `leased_at + hands.leaseSeconds` and its sweeper retires
an expired lease, as the backstop for a brain that died mid-turn. There is no
renewal or reattachment, and a brain restart mid-turn leaves the old lease to
expire.

Hands need nanocode's own code mode, so with hands on a thread is exposed
`DirectAndCodeMode` (`exec` and `wait` in addition to the direct tools) instead
of `DirectOnly`. `centaur_hand_checkout` is registered `DirectOnly`, so a Code
Mode cell cannot re-enter the hand lifecycle. A hand's tools are called from
inside a cell, for example
`return await tools.exec_command({ cmd: "pwd" })`, and `tools.hands()` lists
the attached hand with its tools. The hands note joins whatever instructions
Code Mode already contributes, and only when hands are configured.

nanocode refuses a plaintext attachment target whose host is not literal
loopback, while a lease names the hand by its pod IP. The brain therefore opens
a loopback relay per hand and connects through that; the relay forwards bytes
unchanged, and the hand token still authenticates the WebSocket handshake. The
relay owns its per-connection pumps, so dropping it closes every open
connection, not only its listener.

`centaur_hand_checkout` is an external effect: its call is committed to the
session log before it runs, and a turn resumed after a crash mid-call records
the outcome as unknown rather than repeating it.

## Migrations

The brain owns its schema, separately from api-rs. `centaur-brain migrate`
applies `crates/centaur-brain/migrations` (the `nanocode` schema and the
`centaur_brain` role, created NOLOGIN) using `DATABASE_URL`, a role that may
create schemas and roles. It records them in its own
`centaur_brain_migrations._sqlx_migrations` table, apart from api-rs's tracking
table and out of the brain role's reach. Given `BRAIN_DATABASE_URL` too, it then
sets the role's login password from that DSN, which must connect as
`centaur_brain`. The chart runs it as an init container of the brain Deployment
when `brain.databaseUrl` is set; only that init container receives the owner
DSN. nanocode creates its own tables inside `nanocode` at runtime.

## Environment

- `BRAIN_DATABASE_URL` — optional Postgres DSN for nanocode durability,
  connecting as the `centaur_brain` role, whose default search_path is the
  `nanocode` schema. When unset the service keeps state in memory, which is for
  local development only. Store the DSN, with a password you choose, in a
  Secret named by `brain.databaseUrl.existingSecretName`; the migration init
  container enables the login with that password on every start, so rotating
  it means changing the Secret and restarting the pod.
- `CENTAUR_CODEMODE_TOKEN_PUBLIC_KEY` — required SPKI PEM Ed25519 key that
  verifies turn tokens, including the `centaur-hands` token.
- `CENTAUR_CODEMODE_EXECUTOR_URL` — required base URL of the Code Mode
  executor.
- `CENTAUR_HANDS_URL` — api-rs base URL. When set, every thread gets the
  checkout tool and nanocode's code mode to run its tools in.
- `BRAIN_DEFAULT_MODEL` — default model for turns that name none; defaults to
  `luna`.
- `BRAIN_DEFAULT_THINKING` — default reasoning effort; defaults to `low`.
- `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` — model provider credentials. The chart
  sets the placeholders `OPENAI_API_KEY` and `ANTHROPIC_API_KEY` (the same
  literal strings) unless `brain.extraEnv` overrides them: behind a proxy those
  placeholders are what iron-proxy substitutes on the wire, and a direct key can
  be supplied through `extraEnv` instead.
- `OPENAI_BASE_URL` — optional API base override, from `brain.openaiBaseUrl`.
  Empty uses the provider default, `https://api.openai.com/v1`, and nanocode
  calls its Responses API over HTTPS with SSE (`{base}/responses`,
  `Accept: text/event-stream`).
- `HTTPS_PROXY`, `SSL_CERT_FILE`, `SSL_CERT_DIR`, `NO_PROXY` — honored
  process-wide, so the service can reach model providers through an egress
  proxy. nanocode does not merge these over the platform store: when
  `SSL_CERT_FILE` or `SSL_CERT_DIR` is set it loads trust roots only from those
  paths. `brain.trustReleaseCa` therefore keeps `SSL_CERT_FILE` on the image's
  public bundle (`/etc/ssl/certs/ca-certificates.crt`, 148 roots) and adds the
  release CA through `SSL_CERT_DIR=/etc/centaur-ca`; nanocode reads every regular
  PEM file in that directory and unions the two sets. A single concatenated file
  built by an init container would also work, but this needs no writable volume,
  no extra container, and no file assembly.

Model traffic goes directly over HTTPS. Production model egress should go
through a dedicated iron-proxy with a model-only principal; that is a
follow-up, not part of this deployment wiring.

## Chart

The chart renders a Deployment, Service, and NetworkPolicies when
`brain.enabled=true` and points api-rs at the Service with
`CENTAUR_BRAIN_URL`.

`brain.trustReleaseCa=true` mounts `firewall.existingCaSecretName` (the public
`ca-cert.pem` entry; the private key lives in a separate Secret and is never
projected) at `/etc/centaur-ca` and sets the two trust variables above. This is
how the e2e stack makes provider hostnames — which CoreDNS rewrites to its fake
model server — verify: that server's certificate is signed by the release CA.
