import type { Logger } from 'chat'
import type pg from 'pg'
import type { BotRegistry } from './bot-registry'
import type { SlackbotV2 } from './types'
import { errorMessage } from './utils'

export type WatchDispatchRow = {
  id: string
  thread_key: string
  execution_id: string
  resource_key: string
  role: string
  kinds: string[]
}

export type WatchDispatchPollerOptions = {
  pool: Pick<pg.Pool, 'query'>
  defaultBot: SlackbotV2
  botRegistry?: Pick<BotRegistry, 'get'>
  pollIntervalMs?: number
  leaseSeconds?: number
  batchSize?: number
  logger?: Logger
}

export type WatchDispatchPoller = {
  pollOnce(): Promise<number>
  start(): void
  stop(): void
}

const DEFAULT_POLL_INTERVAL_MS = 2_000
const DEFAULT_LEASE_SECONDS = 300
const LEASE_RENEW_INTERVAL_MS = 60_000
const DEFAULT_BATCH_SIZE = 5
const RETRY_DEFER_SECONDS = 10

/**
 * Parses a Centaur Slack session `thread_key` back into the bot slug (when it
 * belongs to a named bot) and the Chat SDK `threadId` (`slack:<channel>:<ts>`).
 */
export function parseSlackWatchThreadKey(
  threadKey: string
): { botSlug?: string; threadId: string } | null {
  if (!threadKey.startsWith('slack:')) return null
  if (threadKey.startsWith('slack:bot:')) {
    const rest = threadKey.slice('slack:bot:'.length)
    const sep = rest.indexOf(':')
    if (sep <= 0 || sep === rest.length - 1) return null
    const botSlug = rest.slice(0, sep).trim().toLowerCase()
    const channelAndTs = rest.slice(sep + 1)
    if (!botSlug || !channelAndTs) return null
    return { botSlug, threadId: `slack:${channelAndTs}` }
  }
  return { threadId: threadKey }
}

function isUndefinedTableError(error: unknown): boolean {
  return (
    typeof error === 'object' &&
    error !== null &&
    (error as { code?: unknown }).code === '42P01'
  )
}

function formatDispatchSummary(row: WatchDispatchRow): string {
  const kinds =
    Array.isArray(row.kinds) && row.kinds.length > 0 ? row.kinds.join(', ') : 'watch.fallback'
  return `Watch wake for ${row.resource_key} (${row.role}): ${kinds}`
}

/**
 * Polls `watch.watch_dispatches` (shared Postgres with `api-rs`) for Slack watch
 * wakes and hands `(thread_key, execution_id)` directly into `slackbotv2`'s
 * native `recoverRenderObligation` / `openSessionEventStream` renderer.
 */
export function createWatchDispatchPoller(
  options: WatchDispatchPollerOptions
): WatchDispatchPoller {
  const pollIntervalMs = options.pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS
  const leaseSeconds = options.leaseSeconds ?? DEFAULT_LEASE_SECONDS
  const batchSize = options.batchSize ?? DEFAULT_BATCH_SIZE
  const logger = options.logger

  let timer: ReturnType<typeof setInterval> | undefined
  let polling = false
  let stopped = false

  async function renewLease(dispatchId: string): Promise<void> {
    try {
      await options.pool.query(
        `UPDATE watch.watch_dispatches
         SET delivery_lease_until = now() + make_interval(secs => $2),
             updated_at = now()
         WHERE id = $1
           AND delivered_at IS NULL`,
        [dispatchId, leaseSeconds]
      )
    } catch (error) {
      logger?.warn('slackbotv2_watch_dispatch_lease_renew_failed', {
        dispatch_id: dispatchId,
        error: errorMessage(error)
      })
    }
  }

  async function releaseLeaseForRetry(dispatchId: string): Promise<void> {
    try {
      await options.pool.query(
        `UPDATE watch.watch_dispatches
         SET delivery_lease_until = now() + make_interval(secs => $2),
             updated_at = now()
         WHERE id = $1
           AND delivered_at IS NULL`,
        [dispatchId, RETRY_DEFER_SECONDS]
      )
    } catch (error) {
      logger?.warn('slackbotv2_watch_dispatch_release_failed', {
        dispatch_id: dispatchId,
        error: errorMessage(error)
      })
    }
  }

  async function markDelivered(dispatchId: string): Promise<void> {
    await options.pool.query(
      `UPDATE watch.watch_dispatches
       SET delivered_at = now(),
           delivery_lease_until = NULL,
           phase = CASE WHEN phase = 'completed' THEN 'delivered' ELSE phase END,
           updated_at = now()
       WHERE id = $1`,
      [dispatchId]
    )
  }

  async function deliverRow(row: WatchDispatchRow): Promise<void> {
    const parsed = parseSlackWatchThreadKey(row.thread_key)
    if (!parsed) {
      logger?.warn('slackbotv2_watch_dispatch_unparseable_thread_key', {
        dispatch_id: row.id,
        thread_key: row.thread_key
      })
      await markDelivered(row.id)
      return
    }

    const targetBot = parsed.botSlug
      ? options.botRegistry?.get(parsed.botSlug)
      : options.defaultBot
    if (!targetBot?.renderWatchExecution) {
      logger?.info('slackbotv2_watch_dispatch_bot_not_ready', {
        bot_slug: parsed.botSlug ?? 'default',
        dispatch_id: row.id
      })
      await releaseLeaseForRetry(row.id)
      return
    }

    const renewTimer = setInterval(
      () => void renewLease(row.id),
      Math.min(LEASE_RENEW_INTERVAL_MS, Math.max(10_000, Math.floor((leaseSeconds * 1000) / 3)))
    )
    try {
      const outcome = await targetBot.renderWatchExecution({
        dispatchId: row.id,
        executionId: row.execution_id,
        summary: formatDispatchSummary(row),
        threadId: parsed.threadId
      })
      if (outcome === 'delivered') {
        await markDelivered(row.id)
      } else {
        await releaseLeaseForRetry(row.id)
      }
    } catch (error) {
      logger?.warn('slackbotv2_watch_dispatch_render_failed', {
        dispatch_id: row.id,
        execution_id: row.execution_id,
        thread_key: row.thread_key,
        error: errorMessage(error)
      })
      await releaseLeaseForRetry(row.id)
    } finally {
      clearInterval(renewTimer)
    }
  }

  async function pollOnce(): Promise<number> {
    if (stopped || polling) return 0
    polling = true
    try {
      const result = await options.pool.query<WatchDispatchRow>(
        `WITH claimed AS (
           SELECT id
           FROM watch.watch_dispatches
           WHERE thread_key LIKE 'slack:%'
             AND execution_id IS NOT NULL
             AND delivered_at IS NULL
             AND phase IN ('submitted', 'completed')
             AND (delivery_lease_until IS NULL OR delivery_lease_until <= now())
           ORDER BY created_at ASC
           LIMIT $1
           FOR UPDATE SKIP LOCKED
         )
         UPDATE watch.watch_dispatches d
         SET delivery_lease_until = now() + make_interval(secs => $2),
             updated_at = now()
         FROM claimed
         WHERE d.id = claimed.id
         RETURNING d.id, d.thread_key, d.execution_id, d.resource_key, d.role, d.kinds`,
        [batchSize, leaseSeconds]
      )
      if (result.rows.length === 0) return 0
      await Promise.all(result.rows.map(row => deliverRow(row)))
      return result.rows.length
    } catch (error) {
      // Tolerate booting before api-rs has applied watch schema migrations.
      if (!isUndefinedTableError(error)) {
        logger?.warn('slackbotv2_watch_dispatch_poll_failed', {
          error: errorMessage(error)
        })
      }
      return 0
    } finally {
      polling = false
    }
  }

  return {
    pollOnce,
    start() {
      if (timer || stopped) return
      void pollOnce()
      timer = setInterval(() => void pollOnce(), pollIntervalMs)
    },
    stop() {
      stopped = true
      if (timer) {
        clearInterval(timer)
        timer = undefined
      }
    }
  }
}
