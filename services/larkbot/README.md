# larkbot

Lark / Feishu chat ingress for the Centaur agent, built on Vercel's Chat SDK
with `@larksuite/vercel-chat-adapter` and `@chat-adapter/state-pg`. Follows the
same durable session contract as `slackbotv2` and `discordbot`.

## Behavior

- **Group `@`-mention** → subscribes to the message thread (`lark:{chatId}:{rootId}`),
  hydrates thread/card/`merge_forward` context, and streams progress + answer back
  in that reply chain.
- **Group follow-up in a subscribed thread** → non-mention replies append context
  (or live-steer an active run with an `OK` reaction); mentioning the bot triggers
  a new execution turn and rehydrates any buffered thread attachments.
- **Direct messages (1:1 `p2p`)** → execute directly without requiring an `@`-mention.
  Set `LARKBOT_DM_SESSION_MODE=chat` for continuous multi-turn DM conversations
  (use `/new` or `/reset` to start a fresh session), or keep `thread` to isolate
  each top-level message.
- **Live CardKit 2.0 progress & native cards** → streams thinking/tool steps into
  a single in-place CardKit 2.0 progress card with a live elapsed timer, an
  interactive **⏹ Stop** button (`card.action.trigger`), and an auto-collapsing
  `collapsible_panel` upon completion. Assistant replies fenced in ```` ```lark-card ````
  render as native CardKit 2.0 cards (including VChart `chart`, `table`, `column_set`,
  and `collapsible_panel` elements) with automatic Markdown fallback.
- **Interrupt & commands** → reply `stop` / `cancel` / `停止` or click **⏹ Stop** to
  interrupt an active run; use `/new`, `/status`, `/help`, and inline overrides
  (`--claude`, `--codex`, `--opus`, `--sonnet`, `--model <id>`, `-rsn <effort>`,
  `--persona <id>`).
- **Outbound WebSocket only** → uses Lark's long-connection event & card-action
  transport with keepalive watchdog and graceful shutdown drain. No public webhook
  URL or Ingress is required.

## Configuration

| Variable | Required | Default | Description |
| --- | --- | --- | --- |
| `LARK_APP_ID` | yes | — | Lark / Feishu self-built app ID |
| `LARK_APP_SECRET` | yes | — | Lark / Feishu self-built app secret |
| `LARKBOT_DATABASE_URL` | yes* | — | Postgres URL for `@chat-adapter/state-pg` (*falls back to `DATABASE_URL` / `POSTGRES_URL`) |
| `CENTAUR_API_URL` | no | `http://127.0.0.1:8080` | Centaur `api-rs` base URL |
| `LARKBOT_API_KEY` | no | — | Bearer token for `api-rs` (scoped to `lark:` sessions) |
| `LARK_DOMAIN` | no | `lark` | `"lark"`, `"feishu"`, or a private `https://` origin |
| `LARKBOT_USER_NAME` | no | `centaur` | Bot display/mention handle |
| `LARKBOT_CHAT_ALLOWLIST` | no** | empty | Comma/space-separated group `chat_id`s (`oc_*`) |
| `LARKBOT_DM_ALLOWLIST` | no** | empty | Comma/space-separated user `open_id`s (`ou_*`) |
| `LARKBOT_USER_ALLOWLIST` | no | empty | Optional sender `open_id` allowlist inside allowlisted groups |
| `LARKBOT_TRIGGER_BOT_ALLOWLIST` | no | empty | Optional bot/app sender IDs allowed to trigger or append |
| `LARKBOT_ALLOWLIST_FILE` | no | — | Optional JSON file polled for hot-reloaded allowlist additions |
| `LARKBOT_DEFAULT_HARNESS` | no | `codex` | Default harness passed as `default_harness_type` for new sessions |
| `LARKBOT_DM_SESSION_MODE` | no | `thread` | `"chat"` (continuous DM + `/new`) or `"thread"` (per-message) |
| `LARKBOT_CHAT_DEFAULTS` | no | — | JSON map of `chat_id` (or `"*"`) to default harness/model/persona/reasoning |
| `LARKBOT_LOG_LEVEL` | no | `info` | Structured log level (`debug`, `info`, `warn`, `error`) |
| `LARKBOT_STREAM_ANSWERS` | no | `true` | Stream answers & progress cards via CardKit 2.0 |
| `LARKBOT_DOWNLOAD_ATTACHMENTS` | no | `true` | Stream-bounded download of received Lark images/files |
| `LARKBOT_MAX_ATTACHMENT_BYTES` | no | `26214400` | Per-attachment size cap in bytes (25 MiB) |
| `LARKBOT_SESSION_API_TIMEOUT_MS` | no | `30000` | Timeout in ms for Centaur session API requests |
| `LARKBOT_HTTP_TIMEOUT_MS` | no | `30000` | Timeout in ms for outbound Lark Open API calls |
| `LARKBOT_RESOLVE_SENDER_NAMES` | no | `true` | Resolve display names via cached chat roster lookups |
| `LARKBOT_REPLY_IN_THREAD` | no | `false` | Send replies inside Lark topic threads when available |
| `LARKBOT_WELCOME_ON_JOIN` | no | `false` | Post a brief onboarding hint when added to a group |
| `LARKBOT_SCHEDULES` | no | — | Optional JSON array of built-in daily schedules (`[{ name, chatId, time, timezone, prompt }]`, Postgres-deduped) |
| `LARKBOT_INTERNAL_TRIGGER_TOKEN` | no | — | Optional bearer token enabling `POST /internal/trigger` and `/internal/deliver` |
| `LARKBOT_STATE_KEY_PREFIX` | no | `centaur-larkbot` | Postgres state table key prefix |
| `LARKBOT_MAX_CONCURRENT_EXECUTIONS_PER_CHAT` | no | `3` | Per-chat cap on concurrently executing runs |
| `PORT` | no | `3001` | HTTP server port (`/health`, `/metrics`, optional `/internal/trigger`) |

**Fail-closed**: if both `LARKBOT_CHAT_ALLOWLIST` and `LARKBOT_DM_ALLOWLIST`
(and any `LARKBOT_ALLOWLIST_FILE`) are empty, the bot stays inert and ignores
all inbound messages.

## Lark / Feishu App Setup

1. Create a self-built app in the Lark Developer Console (`LARK_DOMAIN=lark`)
   or Feishu Open Platform (`LARK_DOMAIN=feishu`).
2. Enable the **Bot** capability and grant permissions:
   - Required: `im:message`, `im:message:send_as_bot`, `im:message.group_msg`,
     `im:message.p2p_msg:readonly`, `im:message:readonly`, `im:chat:readonly`,
     `im:resource`, `cardkit:card:write`
   - Recommended: `im:chat.members:readonly` (display names), `im:message.reactions:write_only`
3. Under **Events & Callbacks**, choose **Receive events through persistent
   connection (WebSocket)**, subscribe to `im.message.receive_v1` (and optionally
   `im.chat.member.bot.added_v1`), and enable the `card.action.trigger` callback
   for interactive Stop buttons.
4. Publish the app version and invite the bot to an allowlisted group.

## Development

```bash
pnpm --filter larkbot run check:types
pnpm --filter larkbot test
```
