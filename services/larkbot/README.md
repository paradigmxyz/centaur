# larkbot

Lark / Feishu chat ingress for the Centaur agent, built on Vercel's Chat SDK
with `@larksuite/vercel-chat-adapter` and `@chat-adapter/state-pg`. Follows the
same durable session contract as `slackbotv2` and `discordbot`.

## Behavior

- **Group `@`-mention** → subscribes to the message thread (`lark:{chatId}:{rootId}`)
  and streams the agent's reply back in that reply chain.
- **Group follow-up in a subscribed thread** → non-mention replies append context
  to the durable session; mentioning the bot triggers a new execution turn.
- **Direct message (`p2p`)** → allowlisted users can message the bot directly
  without `@`-mentioning it.
- **Progress & streaming** → adds a `Typing` reaction on start, posts throttled
  activity summaries as blockquotes, streams the answer via Lark CardKit 2.0
  (falling back to rich-text markdown `postMessage` if CardKit is disabled or
  lacks permission), and settles the reaction to `DONE` or `CrossMark`.

## Ingress model

Lark/Feishu delivers events over an **outbound WebSocket long connection**, so
no public HTTP ingress is required. The service only exposes `GET /health` for
Kubernetes probes.

> **Run exactly one replica.** Multiple pods on the same Lark app credentials
> split event delivery across connections. Deploy with `replicas: 1` and
> `strategy: Recreate`.

## Environment

| Var | Required | Notes |
|-----|----------|-------|
| `LARK_APP_ID` | Yes | Lark/Feishu self-built app ID (`cli_*`). |
| `LARK_APP_SECRET` | Yes | Lark/Feishu app secret. |
| `LARK_DOMAIN` | – | `"lark"` (`open.larksuite.com`, default), `"feishu"` (`open.feishu.cn`), or a private `https://` origin. |
| `LARKBOT_CHAT_ALLOWLIST` | Yes for groups | Comma/space-separated group `chat_id`s (`oc_*`). Fail-closed when empty. |
| `LARKBOT_DM_ALLOWLIST` | Yes for DMs | Comma/space-separated user `open_id`s (`ou_*`) permitted to DM the bot. Fail-closed when empty. |
| `LARKBOT_USER_ALLOWLIST` | – | Optional sender `open_id` allowlist enforced inside allowlisted group chats. |
| `LARKBOT_TRIGGER_BOT_ALLOWLIST` | – | Optional bot author IDs allowed to trigger/append despite being bot-authored. |
| `LARKBOT_API_KEY` | – | Scoped bearer token sent to `api-rs` (restricted to `lark:` sessions). |
| `CENTAUR_API_URL` | – | `api-rs` base URL (default `http://127.0.0.1:8080`). |
| `LARKBOT_DATABASE_URL` / `DATABASE_URL` / `POSTGRES_URL` | Yes | Postgres state store for subscriptions, thread state, and render recovery leases. |
| `LARKBOT_USER_NAME` | – | Bot display name (default `centaur`). |
| `LARKBOT_STATE_KEY_PREFIX` | – | Postgres state key prefix (default `centaur-larkbot`). |
| `LARKBOT_STREAM_ANSWERS` | – | Set `false` to disable CardKit 2.0 streaming and post finalized markdown messages instead. |
| `LARKBOT_DOWNLOAD_ATTACHMENTS` | – | Set `false` to skip downloading received Lark images/files into base64 payloads. |
| `LARKBOT_MAX_ATTACHMENT_BYTES` | – | Maximum bytes per downloaded attachment (default 25 MiB). |
| `LARKBOT_MAX_CONCURRENT_EXECUTIONS_PER_CHAT` | – | Per-chat concurrency limit (default 3). |
| `LARKBOT_ACTIVE_EXECUTION_TTL_MS` | – | Staleness TTL for persisted `activeExecution` state (default 30 min). |
| `PORT` | – | Health server port (default `3001`). |
| `SESSION_IDLE_TIMEOUT_MS` / `SESSION_MAX_DURATION_MS` | – | Forwarded to `api-rs` execute. |

## Lark / Feishu app setup

1. Create a self-built app at [open.larksuite.com/app](https://open.larksuite.com/app)
   (Lark, `LARK_DOMAIN=lark`) or [open.feishu.cn/app](https://open.feishu.cn/app)
   (Feishu, `LARK_DOMAIN=feishu`).
2. Enable the **Bot** capability and note **App ID** (`LARK_APP_ID`) and
   **App Secret** (`LARK_APP_SECRET`).
3. Under **Events & Callbacks**, choose **Long Connection** (WebSocket) and
   subscribe to `im.message.receive_v1`.
4. Grant permissions:
   - `im:message`, `im:message:send_as_bot`, `im:message.group_at_msg:readonly`, `im:message.p2p_msg:readonly`
   - `im:message.group_msg` (optional, for backfilling prior replies in a thread)
   - `im:resource` (optional, for downloading user attachments)
   - `im:chat:readonly` (optional, for resolving chat display names)
   - `cardkit:card:write` (optional, for native CardKit 2.0 streaming; falls back to markdown posts when absent)
5. Publish a version of the app and configure `LARKBOT_CHAT_ALLOWLIST` and/or
   `LARKBOT_DM_ALLOWLIST`.

## Develop / test

```bash
bun run check:types
bun test test
bun run dev
```
