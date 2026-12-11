# Slackbot v2 Guide

## Role

Slackbot v2 is the Slack transport and renderer for the durable session API.
`src/index.ts` wires Chat SDK callbacks and recovery, `src/session-api.ts` owns
the control-plane client, `src/conflate.ts` and display helpers shape output,
and `src/server.ts` owns runtime configuration and the HTTP server.

Keep this service thin: it may collect Slack context, persist messages, start
or interrupt executions, replay events, and deliver Slack output. Sandbox
lifecycle, harness formatting, and durable execution state belong in `api-rs`.

## Invariants

- Verify Slack signatures and policy gates before processing an event. Ignore
  bot/self events and unsupported event shapes without creating sessions.
- For user-input webhooks, wait only for the create/append handoff needed to
  make Slack retry a transient failure. Do not hold the webhook open for cold
  sandbox execution or rendering.
- Preserve the boundary between create/reuse, durable append, execute, SSE
  replay, and final Slack delivery. Each phase needs its own timeout, retry,
  metrics, and idempotency behavior.
- Use stable client message and execution idempotency keys so Slack redelivery
  cannot produce a second turn. Serialize work that targets the same session.
- Postgres-backed Chat SDK state and render obligations are crash-recovery
  state. A terminal execution without a delivered terminal render still needs
  recovery.
- Keep Slack API side effects bounded by the existing timeout helpers. Respect
  message, block, attachment, and rate limits, including fallback text.
- Avoid serializing raw webhook bodies on the hot path or in normal logs. Never
  log bot tokens, signing secrets, private file URLs, or user file contents.
- Preserve mentioned stop commands, harness/model overrides, late-file repair,
  initial thread context, and mention-gated subscribed-message semantics when
  refactoring the main callback flow. Unmentioned replies must not be appended
  to or interrupt an active execution; collect them when the next mention
  refreshes the Slack thread context. The only exception is proactivity
  (`when_mentioned` disables it, `single_player` restricts it to threads with at
  most one non-bot participant, `always` allows all eligible threads): an
  unmentioned message the classifier accepts, in a thread a mention or
  proactive reply made eligible or anywhere in a channel with proactivity
  rules, is handled like a mentioned follow-up: it starts an execution or
  steers the active one, but never stops it; only a mention can. Only one proactive handoff per thread may start an
  execution at a time. A failed or timed-out classifier decision means no
  reply. With a debounce, an idle thread classifies only the last message
  of a burst, judging the burst together; an active turn is never debounced. A matched rule's context rides only on the first execution it starts
  in a thread, never on a steer; a harness restart resets that record.
  A reply to an execution a proactive message started carries a small "Mute" button
  on its own row under the footer; clicking it relabels it "Muted" and silences proactive replies in that thread like a stop does (until
  the next mention) without interrupting a running execution, and is handled in
  slackbotv2 rather than dispatched as a workflow event. The mute also drops
  proactive handoffs already past the classifier (including retries); only a
  mention clears it.

## Validation

From the repository root:

```bash
pnpm --filter slackbotv2 run check:types
pnpm --filter slackbotv2 test
```

Use targeted tests while iterating, especially `test/session-api.test.ts`,
`test/chat-sdk-emulate.test.ts`, `test/conflate.test.ts`, and recovery/metrics
tests. For changes to acknowledgement, retry, or rendering, deploy locally and
exercise a signed emulated event through the HTTP route; prove the webhook
status, durable execution count, replayed terminal event, and final rendered
message.
