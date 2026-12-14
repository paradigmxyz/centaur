# Larkbot Guide

## Role

Larkbot is an outbound Lark/Feishu WebSocket client with a lightweight `/health`
server. It turns allowlisted group mentions, subscribed thread replies, and DMs
into durable Centaur sessions and renders progress plus streamed answers back
into the originating Lark thread.

Key modules are `src/gateway.ts`, `src/lark-allowlist.ts`,
`src/lark-narrator.ts`, `src/session-api.ts`, and `src/index.ts`. See
`README.md` for app setup and runtime settings.

## Invariants

- Run exactly one WebSocket consumer per Lark app. Multiple replicas cause
  Lark/Feishu to split or duplicate long-connection event delivery; preserve the
  single-replica/Recreate deployment contract.
- Lark traffic is outbound over WebSocket (`@larksuite/vercel-chat-adapter`). Do
  not add a public webhook route as a substitute, and keep `/health` tied to the
  WebSocket controller's connection state.
- Access control is fail-closed. Empty `chatAllowlist` and `dmAllowlist` mean no
  work; system/anonymous senders remain denied and bot senders stay denied
  unless explicitly listed in `triggerBotAllowlist`.
- Thread keys follow `lark:{chatId}:{rootId}` (using the root message ID, never
  a topic container `omt_*` ID). Initial context fetches must stay bounded to a
  single recent page filtered to `rootId` rather than scanning an entire chat.
- Persist messages before execute and preserve crash-safe render obligations and
  Postgres recovery leases.
- Stream answers through Lark CardKit 2.0 when available and fall back cleanly
  to markdown `postMessage` if CardKit streaming fails before consuming output.

## Validation

From the repository root:

```bash
pnpm --filter larkbot run check:types
pnpm --filter larkbot test
```

The unit suite uses fakes and requires no Lark credentials. Add coverage for
allowlists, context collection, attachment handling, streaming fallback, render
recovery, and Gateway lifecycle whenever those paths change.
