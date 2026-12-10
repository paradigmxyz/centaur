# linearbot

Linear agent ingress for the Agent K agent. Mirrors `slackbotv2` (session-backed replies) in a
**comment-thread model**: a Linear comment thread maps to one centaur sandbox/context, and the bot
answers *in the thread* with a single, live-edited comment. The session logic is a deliberate clone
of `services/slackbotv2` kept in sync manually (there is no shared package); the Rust `api-rs`
control plane is unchanged (`linear:…` thread keys flow through identically).

> The bot runs the **agent-session model** by default: the work happens in Linear's agent session
> view. See [Agent sessions](#agent-sessions-default).
>
> Set `LINEARBOT_AGENT_SESSIONS=false` to run the comment-thread model described here instead. In
> that model, work is triggered off plain `Comment` and `Issue` webhooks, not `AgentSessionEvent`s,
> and any agent session that opens is **vestigial**: acked and settled with a one-line "I'll reply
> in the comment thread" pointer.

## Behavior

- **`@`-mentioning the bot in a comment** → the bot answers in that comment thread, keyed
  `linear:{issueId}:c:{rootCommentId}` (one thread === one sandbox/context stack). The reply is a
  single comment, live-edited: it posts with the latest reasoning line as a headline above a
  collapsed **Thinking…** section that fills in as the run streams (throttled), then swaps in place
  to the final answer above a collapsed **Chain of thought** section. A 👀 reaction acks the
  triggering comment while the bot works, settling to ✅ / ❌. A mention is encoded by Linear as the
  bot profile's plain URL in the markdown body, so detection matches that (with the user id and a
  typed `@name` as fallbacks).
- **Plain comments in a thread the bot is already active in** (no mention) are appended to that
  thread's session as append-only context — no execution, no reply — so a follow-up like "actually,
  hold off" is seen by the next turn. The bot's own comments are skipped (loop guard) and inactive
  threads are ignored (an issue can host many unrelated threads). Requires the **Comments** webhook
  subscription.
- **Assigning or delegating an issue to the bot** → an assignment turn runs on the issue-level
  thread (`linear:{issueId}`) and posts its result as a comment. Driven by the **Issue** webhook
  (`create`, or `update` gated on the assignee/delegate field actually changing in `updatedFrom`, so
  unrelated edits — labels, descriptions, the bot's own status write bouncing back — don't re-run
  it). The turn posts an "On it" comment immediately (no triggering comment to react to) and runs a
  synthesized "work this issue to the best of your ability" instruction (a bare handoff carries no
  user prompt).
- **Owned issues track progress via workflow status** (mentions never move status — the agent owns
  only issues *assigned/delegated* to it): kicking off an assignment turn moves Todo/Backlog/Triage
  → the team's first started state; at the end the agent either moves the issue itself with the
  `linear` tool or ends its answer with `Linear-Status: done|in_progress|todo`, which is stripped
  from the posted comment and applied by the bot. Status is written **only** on the assignment turn
  (the issue-level thread is the sole status owner); comment turns never write it — so a commenter
  can't force a transition via the marker, and a delegate-plus-mention can't race two threads onto
  the same issue. Best-effort.
- **Ownership contract**: when the issue is assigned or delegated to the bot — on the assignment
  turn AND on comment turns where the bot is the delegate — an ownership note is injected so the
  agent carries the work forward (and knows how to signal status), not just answers, plus the
  recurring-task continuity hint and a no-self-delegation rule.
- **Issue context first**: each turn fetches the issue (identifier, title, state, url, description,
  delegate) and prepends it inline to the execute — full context on the thread's first turn, a
  compact id/title header thereafter — so a recycled sandbox always knows what the task is.
  (`Comment`/`Issue` webhooks carry no `promptContext` blob, unlike agent-session events, so the bot
  fetches the issue itself.)
- `--claude` / `--codex` / `--amp` / `--model …` / `--opus|--sonnet|--haiku` inline flags pick the
  harness/model, same as slackbotv2.

## Agent sessions (default)

Unless `LINEARBOT_AGENT_SESSIONS=false` (Helm `linearbot.agentSessions: false`), the bot works in
Linear's agent session view, and the comment-thread behavior above is replaced. The Linear app's
webhook must subscribe to **Agent session events**, or mentions and delegations get no answer:

- **`@`-mentioning the bot or delegating an issue to it** opens an agent session (Linear does this
  for every agent app), and the session runs the turn, keyed `linear:{issueId}:s:{agentSessionId}`
  (one session === one sandbox/context stack). The matching `Comment` / `Issue` webhook is ignored,
  so nothing is answered twice. No comment is posted and no reaction is added.
- **The run is narrated live** as session activities: an ephemeral "Looking into it…" thought at
  once (Linear expects one within 10 seconds), then a thought per reasoning step and an action per
  tool call as each one starts, and finally a single **response** activity with the answer. A failed
  run ends with an **error** activity instead. Nothing is ever edited; sessions are append-only.
- **A message typed into the session** while a turn is running is handed to that turn (api-rs
  steering), so the run adjusts instead of a second one starting. Only the person the running turn
  belongs to (the person whose message started it) can steer it. Anyone else's message waits and
  runs as a turn of its own, as them, when the running turn finishes; the session shows a note that
  it is waiting. Waiting messages run in the order the bot admitted them, which can differ from
  the order two near-simultaneous webhooks arrived. At most 20 messages wait per session; one more
  is refused with an error in the session and has to be sent again. Once the turn has finished, a
  message runs a new turn on the same session. `src/session-turns.ts` keeps, per session, who is
  running and who is waiting, under a lock.
- **Pressing stop** in the session interrupts the running turn, and the session settles with
  "Stopped."
- **An ordinary comment on the issue** (no mention, not typed into a session) is passed to the
  issue's newest session as context: no turn runs and nothing is posted. If a turn is running for
  someone other than the commenter, the comment is held and added when that turn finishes, so it
  never redirects work another person asked for.
- **Issue status** is owned only by a session opened by delegating the issue to the bot (a session
  with no comment, on an issue whose delegate is the bot): In Progress when work starts, then the
  `Linear-Status:` marker. A mention never moves status.

The Linear app's webhook must subscribe to **Agent session events** as well (see [Auth](#auth)).
If the setting is on and that subscription is missing, mentions and delegations get no answer:
their `Comment` / `Issue` webhooks are ignored and no session event ever arrives.

## Ingress model

Linear delivers **HTTP webhooks** (like Slack, unlike Discord's Gateway): signature-verified
(`LINEARBOT_WEBHOOK_SECRET`, HMAC-SHA256) deliveries to `POST /api/webhooks/linear`. For payloads
that carry user input (`Comment`/`create`, `Issue`/`create|update`, and any
`AgentSessionEvent`) the create/append handoff is awaited before the webhook is acknowledged, so a
retryable session-api failure answers **503** and Linear redelivers. The execute call runs inside
the background render — after the working ack — because cold sandbox spin-up far exceeds Linear's
webhook deadline. Multiple replicas are fine.

## Auth

Linear auth is required. Set one of the three options below. If more than one is set, linearbot uses
the first in this list. Whichever you use, the identity must be one you can `@`-mention and
assign/delegate issues to. It does the same work either way: read issues, post and live-edit
comments, add reactions, and move workflow status on owned issues.

- **OAuth `actor=app` client** (`LINEAR_CLIENT_ID` + `LINEAR_CLIENT_SECRET`). **Recommended for
  `actor=app` installs.** linearbot mints its own token with Linear's `client_credentials` grant
  at startup and caches it in memory. When Linear returns 401, it mints a new token and retries
  the request once. These tokens last about 30 days and have no refresh token, so this is the only
  option that keeps working past expiry with nobody touching it. Each pod mints its own token;
  Linear allows several valid tokens at once. All Linear calls, the adapter's included, use the
  same token. If minting fails, linearbot logs `linearbot_linear_token_mint_failed` with the HTTP
  status and Linear's OAuth error, then waits 30 seconds before trying again. Until the first
  token is minted, webhooks get a 503 so Linear redelivers them. A token request times out after
  10 seconds. Enable client credentials in the app's settings. The scopes requested default to
  `read,write,app:assignable,app:mentionable`; set `LINEAR_CLIENT_SCOPES` to change them.

  Two limits come from Linear:
  - A client-credentials token only works in the workspace where the OAuth app was created. For an
    app installed in another workspace, use that install's `LINEAR_ACCESS_TOKEN` instead.
  - Tokens for the same app coexist only while they have the same scopes. Minting with different
    scopes revokes the app's existing tokens. Every pod, and anything else minting for this app,
    must use the same `LINEAR_CLIENT_SCOPES`. To change them, stop the old pods before starting
    pods with the new scopes, rather than rolling them over.
- **OAuth `actor=app` token** (`LINEAR_ACCESS_TOKEN`). Runs the bot as an app with a token minted
  ahead of time. linearbot cannot replace it, so the bot stops replying when it expires until
  someone stores a new one.
- **Personal `LINEAR_API_KEY`** (simplest). Runs the comment-thread model as a regular Linear user,
  with no OAuth install. There are no scopes to configure: a normal user is natively mentionable
  and assignable, and the key inherits that user's read/write permissions.

Either app option needs an app installed with the `actor=app` authorization parameter (requires
workspace admin) and these scopes:

  | Scope | Why it's needed |
  |-------|-----------------|
  | `read` | always present; reads issues, comments, reactions, the bot's own `viewer`, and team workflow states |
  | `write` | live-edits comments, adds reactions, and moves issue status — none of these are covered by the granular `comments:create` / `issues:create` scopes, so broad `write` is required |
  | `app:mentionable` | puts the bot in the `@`-mention autocomplete — without it the bot can't be mentioned at all, and mentioning is the primary trigger |
  | `app:assignable` | lets an issue be assigned/delegated to the bot (it becomes the issue *delegate*, not assignee) — the ownership/assignment trigger |

Webhook subscriptions needed: **Comments** and **Issues**, plus **Agent session events** when
`LINEARBOT_AGENT_SESSIONS` is on (the default). In the comment-thread model, do **not** subscribe to
**Agent session events** — `app:mentionable` / `app:assignable` make Linear auto-create a native agent session on
every mention/delegate (this can't be turned off), but we never subscribe to those events and drive
work off the plain Comment/Issue webhooks instead; any session that does open is settled as
vestigial (see above). The `app:` scopes are required regardless — they are what make the bot
mentionable and assignable in the first place, not an agent-session add-on.

## Environment

| Var | Required | Notes |
|-----|----------|-------|
| `LINEARBOT_WEBHOOK_SECRET` | ✅ | Signing secret from the linearbot webhook's settings page. Distinct from the api-rs `linear_webhook` workflow's `LINEAR_WEBHOOK_SECRET` (separate Linear webhook → separate secret). |
| `LINEAR_CLIENT_ID` / `LINEAR_CLIENT_SECRET` | ✅* | actor=app OAuth client; linearbot mints and replaces its own `client_credentials` token (*one auth option is required; see [Auth](#auth)). Set both or neither. |
| `LINEAR_CLIENT_SCOPES` | — | Comma-separated scopes for the minted token, default `read,write,app:assignable,app:mentionable`. |
| `LINEAR_ACCESS_TOKEN` | ✅* | A finished actor=app OAuth token. Not replaced when it expires. |
| `LINEAR_API_KEY` | ✅* | Personal API key; the bot runs as that user. |
| `LINEARBOT_DATABASE_URL` | ✅ | Postgres for chat-SDK state (falls back to `DATABASE_URL`). |
| `CENTAUR_API_URL` | — | api-rs control plane, default `http://127.0.0.1:8080`. |
| `LINEARBOT_API_KEY` | — | Dedicated bearer sent to api-rs. |
| `LINEARBOT_USER_NAME` | — | Bot display name for mention parsing, default `centaur` (the bot also derives its real handle/name from its own token). |
| `LINEARBOT_LOG_LEVEL` | — | `debug`/`info`/`warn`/`error`, default `info`. |
| `LINEARBOT_AGENT_SESSIONS` | — | Runs turns in Linear agent sessions unless set to `false`/`0`/`no`/`off`, which keeps the comment-thread model (an unrecognized value logs a warning and stays on). Default on. Helm value `linearbot.agentSessions`. |
| `SESSION_IDLE_TIMEOUT_MS` / `SESSION_MAX_DURATION_MS` | — | Forwarded to api-rs executes. |

## Patched adapter

`patches/@chat-adapter__linear@4.31.0.patch` (registered in `pnpm-workspace.yaml`) carries three
fixes to the agent-session path. They are always applied, and the agent-session model
(`LINEARBOT_AGENT_SESSIONS`) depends on them:

1. Agent-session messages encode their thread id as `linear:{issueId}:s:{agentSessionId}`
   regardless of which comment triggered them, so one Linear agent session maps to exactly one
   centaur session.
2. A `created` event without a root comment (description mention, bare delegation) synthesizes an
   empty trigger comment instead of dropping the event (which left the session unacknowledged
   forever).
3. A `created` event without a creator (automation/triage-rule delegation, or another agent) is
   attributed to a distinct `linear-automation` identity instead of the bot itself — upstream's
   self-attribution made the chat SDK skip the message as the bot's own, silently ignoring every
   automation-created session.

## Tests

`bun test test` — unit tests plus an emulate-style harness (fake Linear GraphQL API + mock api-rs +
signed webhooks) that drives the real patched adapter end-to-end.
