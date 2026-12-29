import { LogLevel, SocketModeClient, type Logger as SlackLogger } from '@slack/socket-mode'
import type { Logger } from 'chat'
import { errorMessage, nowMs } from './utils'

export type SocketModeEnvelope = {
  ack: (response?: Record<string, unknown> | string) => Promise<void>
  body: Record<string, unknown>
  envelopeId?: string
  eventType: string
  retryNum?: number
  retryReason?: string
}

export type SocketModeController = {
  start(): Promise<void>
  stop(): Promise<void>
  isConnected(): boolean
  isHealthy(atMs?: number): boolean
}

export type SocketModeControllerOptions = {
  appToken: string
  botSlug?: string
  disconnectStaleMs?: number
  logger: Logger
  onEnvelope: (envelope: SocketModeEnvelope) => Promise<void>
  onFatal?: (error: unknown) => void
  reconnectBaseDelayMs?: number
  reconnectMaxDelayMs?: number
  retryInitialStart?: boolean
  slackApiUrl?: string
}

const DEFAULT_DISCONNECT_STALE_MS = 60_000
const DEFAULT_RECONNECT_BASE_DELAY_MS = 1_000
const DEFAULT_RECONNECT_MAX_DELAY_MS = 30_000

const UNRECOVERABLE_SLACK_ERRORS = new Set([
  'account_inactive',
  'app_disabled',
  'invalid_auth',
  'missing_scope',
  'not_allowed_token_type',
  'not_authed',
  'socket_mode_not_enabled',
  'token_expired',
  'token_revoked'
])

export function isUnrecoverableSocketModeError(error: unknown): boolean {
  if (!error || typeof error !== 'object') return false
  const record = error as { data?: { error?: unknown }; message?: unknown }
  if (typeof record.data?.error === 'string' && UNRECOVERABLE_SLACK_ERRORS.has(record.data.error)) {
    return true
  }
  if (typeof record.message === 'string') {
    for (const code of UNRECOVERABLE_SLACK_ERRORS) {
      if (record.message.includes(code)) return true
    }
  }
  return false
}

function createSlackSocketLogger(logger: Logger, botSlug?: string): SlackLogger {
  let level = LogLevel.INFO
  const fields = botSlug ? { bot_slug: botSlug } : {}
  const format = (msgs: unknown[]) =>
    msgs.map(msg => (typeof msg === 'string' ? msg : errorMessage(msg))).join(' ')
  return {
    debug: (...msgs: unknown[]) => {
      if (level === LogLevel.DEBUG) {
        logger.debug('slackbotv2_socket_mode_sdk', { ...fields, message: format(msgs) })
      }
    },
    info: (...msgs: unknown[]) => {
      logger.info('slackbotv2_socket_mode_sdk', { ...fields, message: format(msgs) })
    },
    warn: (...msgs: unknown[]) => {
      logger.warn('slackbotv2_socket_mode_sdk', { ...fields, message: format(msgs) })
    },
    error: (...msgs: unknown[]) => {
      logger.error('slackbotv2_socket_mode_sdk', { ...fields, message: format(msgs) })
    },
    setLevel: (next: LogLevel) => {
      level = next
    },
    getLevel: () => level,
    setName: () => undefined
  }
}

export function createSocketModeController(
  options: SocketModeControllerOptions
): SocketModeController {
  const { appToken, botSlug, logger, onEnvelope, onFatal, slackApiUrl } = options
  const disconnectStaleMs = options.disconnectStaleMs ?? DEFAULT_DISCONNECT_STALE_MS
  const reconnectBaseDelayMs = options.reconnectBaseDelayMs ?? DEFAULT_RECONNECT_BASE_DELAY_MS
  const reconnectMaxDelayMs = options.reconnectMaxDelayMs ?? DEFAULT_RECONNECT_MAX_DELAY_MS
  const retryInitialStart = options.retryInitialStart === true
  const logFields = botSlug ? { bot_slug: botSlug } : {}

  let client: SocketModeClient | null = null
  let generation = 0
  let started = false
  let stopping = false
  let connected = false
  let fatal = false
  let disconnectedAtMs: number | null = null
  let reconnectAttempt = 0
  let reconnectTimer: ReturnType<typeof setTimeout> | undefined

  function clearReconnectTimer(): void {
    if (reconnectTimer !== undefined) {
      clearTimeout(reconnectTimer)
      reconnectTimer = undefined
    }
  }

  function buildClient(): SocketModeClient {
    const smc = new SocketModeClient({
      appToken,
      autoReconnectEnabled: false,
      logger: createSlackSocketLogger(logger, botSlug),
      ...(slackApiUrl ? { clientOptions: { slackApiUrl } } : {})
    })

    smc.on('connected', () => {
      if (smc !== client) return
      connected = true
      disconnectedAtMs = null
      reconnectAttempt = 0
      logger.info('slackbotv2_socket_mode_connected', logFields)
    })

    smc.on('disconnected', () => {
      if (smc !== client) return
      connected = false
      if (stopping) return
      disconnectedAtMs ??= nowMs()
      logger.warn('slackbotv2_socket_mode_disconnected', logFields)
      scheduleReconnect()
    })

    smc.on('error', (error: unknown) => {
      if (smc !== client) return
      logger.warn('slackbotv2_socket_mode_error', {
        ...logFields,
        error: errorMessage(error)
      })
    })

    smc.on(
      'slack_event',
      async (event: {
        ack: (response?: Record<string, unknown> | string) => Promise<void>
        body?: unknown
        envelope_id?: string
        retry_num?: number
        retry_reason?: string
        type?: string
      }) => {
        if (stopping) return
        const body =
          event.body && typeof event.body === 'object' && !Array.isArray(event.body)
            ? (event.body as Record<string, unknown>)
            : {}
        const eventType = typeof event.type === 'string' ? event.type : 'unknown'
        try {
          await onEnvelope({
            ack: event.ack,
            body,
            envelopeId: event.envelope_id,
            eventType,
            retryNum: event.retry_num,
            retryReason: event.retry_reason
          })
        } catch (error) {
          logger.error('slackbotv2_socket_mode_envelope_error', {
            ...logFields,
            envelope_id: event.envelope_id,
            error: errorMessage(error),
            event_type: eventType
          })
        }
      }
    )

    return smc
  }

  function scheduleReconnect(): void {
    if (stopping || fatal || reconnectTimer !== undefined) return
    reconnectAttempt += 1
    const baseDelay = Math.min(
      reconnectMaxDelayMs,
      reconnectBaseDelayMs * Math.pow(2, reconnectAttempt - 1)
    )
    const jitter = Math.floor(Math.random() * Math.max(1, Math.floor(baseDelay * 0.25)))
    const delayMs = baseDelay + jitter
    logger.info('slackbotv2_socket_mode_reconnect_scheduled', {
      ...logFields,
      attempt: reconnectAttempt,
      delay_ms: delayMs
    })
    reconnectTimer = setTimeout(() => {
      reconnectTimer = undefined
      void attemptReconnect()
    }, delayMs)
    if (typeof reconnectTimer === 'object' && 'unref' in reconnectTimer) {
      reconnectTimer.unref()
    }
  }

  async function attemptReconnect(): Promise<void> {
    if (stopping || fatal) return
    const myGeneration = generation
    const previous = client
    client = null
    if (previous) {
      await previous.disconnect().catch(() => undefined)
    }
    if (stopping || fatal || myGeneration !== generation) return
    const next = buildClient()
    client = next
    try {
      await next.start()
      if (stopping || fatal || myGeneration !== generation) {
        if (client === next) client = null
        await next.disconnect().catch(() => undefined)
        return
      }
      connected = true
      disconnectedAtMs = null
      reconnectAttempt = 0
    } catch (error) {
      if (client === next) client = null
      connected = false
      await next.disconnect().catch(() => undefined)
      if (stopping || myGeneration !== generation) return
      disconnectedAtMs ??= nowMs()
      if (isUnrecoverableSocketModeError(error)) {
        fatal = true
        logger.error('slackbotv2_socket_mode_fatal', {
          ...logFields,
          error: errorMessage(error)
        })
        onFatal?.(error)
        return
      }
      logger.warn('slackbotv2_socket_mode_reconnect_failed', {
        ...logFields,
        attempt: reconnectAttempt,
        error: errorMessage(error)
      })
      scheduleReconnect()
    }
  }

  return {
    async start(): Promise<void> {
      if (started) return
      stopping = false
      fatal = false
      const myGeneration = (generation += 1)
      const initial = buildClient()
      client = initial
      try {
        await initial.start()
        if (stopping || myGeneration !== generation) {
          if (client === initial) client = null
          await initial.disconnect().catch(() => undefined)
          return
        }
        started = true
        connected = true
        disconnectedAtMs = null
        reconnectAttempt = 0
      } catch (error) {
        if (client === initial) client = null
        await initial.disconnect().catch(() => undefined)
        if (stopping || myGeneration !== generation) return
        if (isUnrecoverableSocketModeError(error)) {
          fatal = true
          onFatal?.(error)
          throw error
        }
        if (retryInitialStart) {
          started = true
          connected = false
          disconnectedAtMs = nowMs()
          logger.warn('slackbotv2_socket_mode_initial_start_failed_retrying', {
            ...logFields,
            error: errorMessage(error)
          })
          scheduleReconnect()
          return
        }
        throw error
      }
    },

    async stop(): Promise<void> {
      stopping = true
      generation += 1
      clearReconnectTimer()
      const current = client
      client = null
      connected = false
      if (current) {
        await current.disconnect().catch(() => undefined)
        logger.info('slackbotv2_socket_mode_stopped', logFields)
      }
    },

    isConnected(): boolean {
      return started && connected && !fatal && !stopping
    },

    isHealthy(atMs = nowMs()): boolean {
      if (!started || fatal || stopping) return false
      if (connected) return true
      return disconnectedAtMs !== null && atMs - disconnectedAtMs <= disconnectStaleMs
    }
  }
}
