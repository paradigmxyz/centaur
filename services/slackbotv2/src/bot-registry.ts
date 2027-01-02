import { createSlackbotV2 } from './index'
import { fetchWithTimeout, resolveSlackHomeTeamId } from './session-api'
import type { SlackbotV2, SlackbotV2Options } from './types'
import { errorMessage } from './utils'

export type ActiveSlackBotConfig = {
  id: string
  slug: string
  name: string
  bot_token: string
  signing_secret?: string | null
  app_token?: string | null
  bot_user_id: string
  app_id: string
  principal_id: string
  principal_foreign_id: string
}

type ManagedBot = {
  fingerprint: string
  instance: SlackbotV2
}

export type BotRegistryOptions = {
  baseOptions: SlackbotV2Options
  pollIntervalMs?: number
  createBot?: (options: SlackbotV2Options) => SlackbotV2
  resolveHomeTeamId?: (options: SlackbotV2Options) => Promise<string | undefined>
}

export type BotRegistry = {
  refresh(): Promise<void>
  start(): void
  stop(): void
  get(slug: string): SlackbotV2 | undefined
  handleWebhook(slug: string, request: Request): Promise<Response>
  drain(timeoutMs: number): Promise<number>
}

const DEFAULT_POLL_INTERVAL_MS = 30_000
const UNKNOWN_SLUG_REFRESH_COOLDOWN_MS = 5_000
const BOTS_FETCH_TIMEOUT_MS = 5_000

function botFingerprint(bot: ActiveSlackBotConfig): string {
  return JSON.stringify([
    bot.slug,
    bot.name,
    bot.bot_token,
    bot.signing_secret ?? null,
    bot.app_token ?? null,
    bot.bot_user_id,
    bot.app_id
  ])
}

export function createBotRegistry(options: BotRegistryOptions): BotRegistry {
  const { baseOptions } = options
  const pollIntervalMs = options.pollIntervalMs ?? DEFAULT_POLL_INTERVAL_MS
  const createBot = options.createBot ?? createSlackbotV2
  const resolveHomeTeamId = options.resolveHomeTeamId ?? (opts => resolveSlackHomeTeamId(opts).catch(() => undefined))
  const fetchFn = baseOptions.fetch ?? fetch
  const logger = baseOptions.logger

  const bots = new Map<string, ManagedBot>()
  let timer: ReturnType<typeof setInterval> | undefined
  let refreshing: Promise<void> | undefined
  let lastOnDemandRefreshAt = 0

  async function fetchActiveBots(): Promise<ActiveSlackBotConfig[] | undefined> {
    const url = new URL('/api/slack/bots', baseOptions.apiUrl.endsWith('/') ? baseOptions.apiUrl : `${baseOptions.apiUrl}/`)
    const headers: Record<string, string> = {}
    if (baseOptions.apiKey) {
      headers.authorization = `Bearer ${baseOptions.apiKey}`
    }
    try {
      const response = await fetchWithTimeout(
        fetchFn,
        url.toString(),
        { headers },
        baseOptions.sessionApiTimeoutMs ?? BOTS_FETCH_TIMEOUT_MS,
        'fetch active Slack bots'
      )
      if (!response.ok) {
        logger?.warn('slackbotv2_bots_fetch_failed', { status: response.status })
        return undefined
      }
      const payload = (await response.json()) as { bots?: ActiveSlackBotConfig[] }
      return Array.isArray(payload.bots) ? payload.bots : []
    } catch (error) {
      logger?.warn('slackbotv2_bots_fetch_error', { error: errorMessage(error) })
      return undefined
    }
  }

  async function refreshOnce(): Promise<void> {
    const active = await fetchActiveBots()
    if (!active) return

    const seen = new Set<string>()
    for (const bot of active) {
      const slug = bot.slug.trim().toLowerCase()
      const appToken = bot.app_token?.trim() || undefined
      const signingSecret = bot.signing_secret?.trim() || undefined
      if (!slug || !bot.bot_token || (!appToken && !signingSecret) || !bot.bot_user_id || !bot.app_id) continue
      const mode = appToken ? 'socket' : 'webhook'
      seen.add(slug)

      const fingerprint = botFingerprint(bot)
      const existing = bots.get(slug)
      if (existing?.fingerprint === fingerprint) continue

      try {
        const prefix = baseOptions.stateKeyPrefix
          ? `${baseOptions.stateKeyPrefix}:bot:${slug}`
          : `slackbotv2:bot:${slug}`
        const slackHomeTeamId = await resolveHomeTeamId({
          ...baseOptions,
          botToken: bot.bot_token,
          slackHomeTeamId: undefined
        })
        const instance = createBot({
          ...baseOptions,
          mode,
          appToken,
          signingSecret,
          slackHomeTeamId,
          socketModeRetryInitialStart: mode === 'socket',
          onSocketModeFatal: error => {
            logger?.error('slackbotv2_bot_socket_mode_fatal', {
              bot_slug: slug,
              error: errorMessage(error)
            })
          },
          botSlug: slug,
          botToken: bot.bot_token,
          botUserId: bot.bot_user_id,
          userName: slug,
          defaultHarnessType: 'nanocode',
          enabledHarnesses: ['nanocode'],
          channelDefaults: undefined,
          autoJoinCreatedChannels: false,
          proactivity: baseOptions.proactivity
            ? { ...baseOptions.proactivity, rules: undefined }
            : undefined,
          state: undefined,
          stateKeyPrefix: prefix
        })
        if (existing) {
          await existing.instance.drain(5_000)
        }
        bots.set(slug, { fingerprint, instance })
        if (mode === 'socket' && instance.start) {
          void instance.start().catch(error => {
            logger?.warn('slackbotv2_bot_socket_mode_start_failed', {
              bot_slug: slug,
              error: errorMessage(error)
            })
          })
        }
        logger?.info('slackbotv2_bot_registered', {
          bot_slug: slug,
          bot_name: bot.name,
          bot_user_id: bot.bot_user_id,
          app_id: bot.app_id,
          mode
        })
      } catch (error) {
        logger?.warn('slackbotv2_bot_register_failed', {
          bot_slug: slug,
          error: errorMessage(error)
        })
      }
    }

    for (const slug of Array.from(bots.keys())) {
      if (!seen.has(slug)) {
        const removed = bots.get(slug)
        bots.delete(slug)
        logger?.info('slackbotv2_bot_removed', { bot_slug: slug })
        if (removed) {
          void removed.instance.drain(5_000)
        }
      }
    }
  }

  async function refresh(): Promise<void> {
    if (!refreshing) {
      refreshing = refreshOnce().finally(() => {
        refreshing = undefined
      })
    }
    return refreshing
  }

  function start(): void {
    if (timer) return
    void refresh()
    timer = setInterval(() => {
      void refresh()
    }, pollIntervalMs)
    if (typeof timer === 'object' && 'unref' in timer) {
      timer.unref()
    }
  }

  function stop(): void {
    if (timer) {
      clearInterval(timer)
      timer = undefined
    }
  }

  function get(slug: string): SlackbotV2 | undefined {
    return bots.get(slug.trim().toLowerCase())?.instance
  }

  async function handleWebhook(slug: string, request: Request): Promise<Response> {
    const normalized = slug.trim().toLowerCase()
    let bot = bots.get(normalized)?.instance
    if (!bot) {
      const now = Date.now()
      if (now - lastOnDemandRefreshAt >= UNKNOWN_SLUG_REFRESH_COOLDOWN_MS) {
        lastOnDemandRefreshAt = now
        await refresh()
        bot = bots.get(normalized)?.instance
      }
    }
    if (!bot) {
      return new Response(JSON.stringify({ error: `Unknown bot: ${normalized}` }), {
        status: 404,
        headers: { 'content-type': 'application/json' }
      })
    }
    const url = new URL(request.url)
    url.pathname = '/api/webhooks/slack'
    const forwarded = new Request(url.toString(), request)
    return bot.app.fetch(forwarded)
  }

  async function drain(timeoutMs: number): Promise<number> {
    stop()
    const results = await Promise.all(
      Array.from(bots.values()).map(entry => entry.instance.drain(timeoutMs))
    )
    return results.reduce((sum, n) => sum + n, 0)
  }

  return { refresh, start, stop, get, handleWebhook, drain }
}
