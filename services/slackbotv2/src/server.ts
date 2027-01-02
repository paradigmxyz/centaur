import pg from 'pg'
import {
  createSlackbotV2,
  MAX_SLACK_WEBHOOK_BODY_BYTES,
  type ProactivityPolicy,
  type SlackbotV2Mode,
  type SlackbotV2Options
} from './index'
import { createBotRegistry } from './bot-registry'
import { parseChannelDefaults } from './channel-defaults'
import { isHarnessEnabled, parseEnabledHarnesses } from './overrides'
import { resolveSlackHomeTeamId } from './session-api'
import { resolveSlackBotUserId } from './slack-user'
import {
  createFlagMessageOverridesStrategy,
  createOpenAiMessageOverridesStrategy
} from './message-overrides-strategy'
import { createOpenAiProactiveClassifier } from './proactive-classifier'
import { loadProactivityRules } from './proactivity-rules'
import { parseGenerativeUiLimits } from './generative-ui'

const port = numberEnv('PORT', 3002)
const apiUrl = stringEnv('CENTAUR_API_URL', 'http://127.0.0.1:8080')
const mode = slackbotModeEnv('SLACKBOTV2_MODE')
const botToken = requiredEnv('SLACK_BOT_TOKEN')
const appToken = mode === 'socket' ? requiredEnv('SLACK_APP_TOKEN') : undefined
const signingSecret = mode === 'webhook' ? requiredEnv('SLACK_SIGNING_SECRET') : optionalEnv('SLACK_SIGNING_SECRET')
const slackApiUrl = optionalEnv('SLACK_API_URL')
const slackApiTimeoutMs = optionalNumberEnv('SLACKBOTV2_SLACK_API_TIMEOUT_MS')
const enabledHarnesses = parseEnabledHarnesses(process.env.SLACKBOTV2_ENABLED_HARNESSES)
const defaultHarnessType = stringEnv('SLACKBOTV2_DEFAULT_HARNESS', 'codex')
if (!isHarnessEnabled(defaultHarnessType, enabledHarnesses)) {
  throw new Error('SLACKBOTV2_DEFAULT_HARNESS must be enabled in SLACKBOTV2_ENABLED_HARNESSES')
}
const botUserId = await resolveSlackBotUserId({
  botToken,
  configuredBotUserId: optionalEnv('SLACK_BOT_USER_ID'),
  slackApiUrl,
  timeoutMs: slackApiTimeoutMs
})
const messageOverridesStrategyMode = messageOverridesStrategyModeEnv(
  'SLACKBOTV2_MESSAGE_OVERRIDES_STRATEGY'
)
const messageOverridesStrategyApiKey =
  optionalEnv('SLACKBOTV2_MESSAGE_OVERRIDES_OPENAI_API_KEY') ?? optionalEnv('OPENAI_API_KEY')

// Default to info: the chat adapter logs entire raw Slack webhook bodies at
// debug, and JSON-serializing those multi-hundred-KB payloads on the hot path
// blocks the event loop long enough to fail the 1s liveness probe.
const LOG_LEVELS = ['debug', 'info', 'warn', 'error'] as const
const minLogLevel: (typeof LOG_LEVELS)[number] = (() => {
  const value = optionalEnv('SLACKBOTV2_LOG_LEVEL')?.toLowerCase()
  return (LOG_LEVELS as readonly string[]).includes(value ?? '')
    ? (value as (typeof LOG_LEVELS)[number])
    : 'info'
})()

const consoleLogger = {
  debug: (message: string, data?: unknown) => log('debug', message, data),
  info: (message: string, data?: unknown) => log('info', message, data),
  warn: (message: string, data?: unknown) => log('warn', message, data),
  error: (message: string, data?: unknown) => log('error', message, data),
  child: () => consoleLogger
}

const options: SlackbotV2Options = {
  apiUrl,
  agentViewEnabled: booleanEnv('SLACKBOTV2_AGENT_VIEW_ENABLED', false),
  apiKey: optionalEnv('SLACKBOT_API_KEY'),
  assistantStatus: optionalEnv('SLACKBOTV2_ASSISTANT_STATUS'),
  activitySummaryStatusEnabled: booleanEnv('SLACKBOTV2_ACTIVITY_SUMMARY_STATUS_ENABLED', false),
  autoJoinCreatedChannels: booleanEnv('SLACKBOTV2_AUTO_JOIN_CREATED_CHANNELS', false),
  botToken,
  botUserId,
  channelDefaults: parseChannelDefaults(optionalEnv('SLACKBOTV2_CHANNEL_DEFAULTS'), reason =>
    consoleLogger.warn('slackbotv2 SLACKBOTV2_CHANNEL_DEFAULTS', { reason })
  ),
  responseMetadataMode: responseMetadataModeEnv('SLACKBOTV2_RESPONSE_METADATA_MODE'),
  responseServiceTierEnabled: booleanEnv('SLACKBOTV2_RESPONSE_SERVICE_TIER_ENABLED', false),
  defaultHarnessType,
  enabledHarnesses,
  generativeUi: {
    enabled: booleanEnv('SLACKBOTV2_GENERATIVE_UI_ENABLED', false),
    limits: parseGenerativeUiLimits(optionalEnv('SLACKBOTV2_GENERATIVE_UI_LIMITS'))
  },
  // Same env vars deployers use to override the sandbox/brain harness model;
  // the chart mirrors them here so displayed defaults track the deployment
  // instead of the baked harness config.
  harnessDefaultModels: {
    ...(optionalEnv('CLAUDE_MODEL') ? { claudecode: optionalEnv('CLAUDE_MODEL')! } : {}),
    ...(optionalEnv('CODEX_MODEL') ? { codex: optionalEnv('CODEX_MODEL')! } : {}),
    ...((optionalEnv('BRAIN_DEFAULT_MODEL') ?? optionalEnv('CODEX_MODEL'))
      ? { nanocode: (optionalEnv('BRAIN_DEFAULT_MODEL') ?? optionalEnv('CODEX_MODEL'))! }
      : {}),
    ...(optionalEnv('CENTAUR_PI_MODEL') ? { pi: optionalEnv('CENTAUR_PI_MODEL')! } : {}),
    ...(optionalEnv('CENTAUR_OMP_MODEL') ? { omp: optionalEnv('CENTAUR_OMP_MODEL')! } : {})
  },
  harnessDefaultReasoning: {
    ...(optionalEnv('CODEX_MODEL_REASONING_EFFORT')
      ? { codex: optionalEnv('CODEX_MODEL_REASONING_EFFORT')! }
      : {}),
    ...((optionalEnv('BRAIN_DEFAULT_THINKING') ?? optionalEnv('CODEX_MODEL_REASONING_EFFORT'))
      ? {
          nanocode: (optionalEnv('BRAIN_DEFAULT_THINKING') ??
            optionalEnv('CODEX_MODEL_REASONING_EFFORT'))!
        }
      : {})
  },
  idleTimeoutMs: optionalNumberEnv('SESSION_IDLE_TIMEOUT_MS'),
  maxDurationMs: optionalNumberEnv('SESSION_MAX_DURATION_MS'),
  messageOverridesStrategy: createMessageOverridesStrategy(),
  proactivity: createProactivityOptions(),
  postgresUrl:
    optionalEnv('SLACKBOTV2_DATABASE_URL') ??
    optionalEnv('DATABASE_URL') ??
    optionalEnv('POSTGRES_URL'),
  renderRecoveryMaxObligationAgeMs: optionalNumberEnv(
    'SLACKBOTV2_RENDER_RECOVERY_MAX_OBLIGATION_AGE_MS'
  ),
  sessionApiTimeoutMs: optionalNumberEnv('SLACKBOTV2_SESSION_API_TIMEOUT_MS'),
  mode,
  appToken,
  onSocketModeFatal: error => {
    log('error', 'slackbotv2_socket_mode_fatal_exit', {
      error: error instanceof Error ? error.message : String(error)
    })
    process.exit(1)
  },
  signingSecret,
  slackApiUrl,
  slackApiTimeoutMs,
  stateKeyPrefix: optionalEnv('SLACKBOTV2_STATE_KEY_PREFIX'),
  ackReactionEnabled: booleanEnv('SLACKBOTV2_ACK_REACTION_ENABLED', true),
  ackReactionName: stringEnv('SLACKBOTV2_ACK_REACTION', 'eyes'),
  steeringReactionEnabled: booleanEnv('SLACKBOTV2_STEERING_REACTION_ENABLED', false),
  steeringReactionName: stringEnv(
    'SLACKBOTV2_STEERING_REACTION',
    'hourglass_flowing_sand'
  ),
  userName: stringEnv('SLACKBOTV2_USER_NAME', 'centaur'),
  logger: consoleLogger
}
options.slackHomeTeamId = await resolveSlackHomeTeamId(options)
if (options.postgresUrl && !options.postgresPool) {
  const sharedPool = new pg.Pool({ connectionString: options.postgresUrl })
  sharedPool.on('error', error => {
    consoleLogger.warn('postgres pool error', { error: String(error) })
  })
  options.postgresPool = sharedPool
}

const { app, drain, start } = createSlackbotV2(options)
const botRegistry = createBotRegistry({ baseOptions: options })
botRegistry.start()
app.post('/api/webhooks/slack/bots/:slug', c =>
  botRegistry.handleWebhook(c.req.param('slug'), c.req.raw)
)
const server = Bun.serve({
  port,
  fetch: app.fetch,
  maxRequestBodySize: MAX_SLACK_WEBHOOK_BODY_BYTES
})
if (start) {
  await start()
}

console.log(
  JSON.stringify({
    timestamp: new Date().toISOString(),
    level: 'info',
    event: 'slackbotv2_started',
    service: 'slackbotv2',
    mode,
    agent_view_enabled: options.agentViewEnabled,
    activity_summary_status_enabled: options.activitySummaryStatusEnabled,
    auto_join_created_channels_enabled: options.autoJoinCreatedChannels,
    message_overrides_strategy: messageOverridesStrategyMode,
    enabled_harnesses: enabledHarnesses,
    generative_ui_enabled: options.generativeUi?.enabled === true,
    generative_ui_limits: options.generativeUi?.limits,
    proactivity_policy: options.proactivity?.policy ?? 'when_mentioned',
    proactivity_classifier: options.proactivity ? proactivityClassifierBackend() : undefined,
    proactivity_debounce_ms: options.proactivity?.debounceMs,
    proactivity_default_rules: options.proactivity ? options.proactivity.rules?.default?.length ?? 0 : undefined,
    proactivity_rule_channels: options.proactivity
      ? Object.keys(options.proactivity.rules?.channels ?? {})
      : undefined,
    message_overrides_strategy_enabled:
      messageOverridesStrategyMode !== 'llm' || Boolean(messageOverridesStrategyApiKey),
    response_metadata_mode: options.responseMetadataMode,
    response_service_tier_enabled: options.responseServiceTierEnabled,
    ack_reaction_enabled: options.ackReactionEnabled,
    ack_reaction_name: options.ackReactionName,
    steering_reaction_enabled: options.steeringReactionEnabled,
    steering_reaction_name: options.steeringReactionName,
    port: server.port,
    api_url: apiUrl
  })
)

// Kubernetes removes a terminating pod from its Service while SIGTERM is
// delivered, so keep accepting requests for a moment before draining.
const SHUTDOWN_LINGER_MS = 5_000
// How long SIGTERM then waits for in-flight replies; linger plus drain stays
// under the pod's termination grace period (30s by default). A reply still
// running then is recovered by the next process from its render obligation.
const shutdownDrainMs = numberEnv('SLACKBOTV2_SHUTDOWN_DRAIN_MS', 20_000)
let shuttingDown = false
const shutdown = async (signal: string): Promise<void> => {
  if (shuttingDown) return
  shuttingDown = true
  log('info', 'slackbotv2_shutdown_started', { signal, drain_ms: shutdownDrainMs })
  await new Promise(resolve => setTimeout(resolve, SHUTDOWN_LINGER_MS))
  const [defaultUnfinished, botsUnfinished] = await Promise.all([
    drain(shutdownDrainMs),
    botRegistry.drain(shutdownDrainMs)
  ])
  const unfinished = defaultUnfinished + botsUnfinished
  // Lets requests still in progress send their responses.
  await server.stop()
  log('info', 'slackbotv2_shutdown_complete', { signal, unfinished })
  process.exit(0)
}
// As PID 1 the process would otherwise ignore SIGTERM until the kubelet's SIGKILL.
process.on('SIGTERM', () => void shutdown('SIGTERM'))
process.on('SIGINT', () => void shutdown('SIGINT'))

function optionalEnv(name: string): string | undefined {
  const value = process.env[name]?.trim()
  return value ? value : undefined
}

function requiredEnv(name: string): string {
  const value = optionalEnv(name)
  if (!value) {
    throw new Error(`${name} is required`)
  }
  return value
}

function stringEnv(name: string, fallback: string): string {
  return optionalEnv(name) ?? fallback
}

function numberEnv(name: string, fallback: number): number {
  return optionalNumberEnv(name) ?? fallback
}

function booleanEnv(name: string, fallback: boolean): boolean {
  const value = optionalEnv(name)
  if (!value) return fallback
  if (['1', 'true', 'yes', 'on'].includes(value.toLowerCase())) return true
  if (['0', 'false', 'no', 'off'].includes(value.toLowerCase())) return false
  throw new Error(`${name} must be a boolean`)
}

function slackbotModeEnv(name: string): SlackbotV2Mode {
  const value = optionalEnv(name)?.toLowerCase()
  if (!value) return 'webhook'
  if (value === 'webhook' || value === 'socket') return value
  throw new Error(`${name} must be "webhook" or "socket"`)
}

function messageOverridesStrategyModeEnv(name: string): 'flags' | 'llm' {
  const value = optionalEnv(name)?.toLowerCase()
  if (!value) return 'flags'
  if (value === 'flags' || value === 'llm') return value
  throw new Error(`${name} must be "flags" or "llm"`)
}

function responseMetadataModeEnv(name: string): 'first' | 'always' | 'never' {
  const value = optionalEnv(name)?.toLowerCase()
  if (!value) return 'first'
  if (value === 'first' || value === 'always' || value === 'never') return value
  throw new Error(`${name} must be "first", "always", or "never"`)
}

function createMessageOverridesStrategy(): SlackbotV2Options['messageOverridesStrategy'] {
  if (messageOverridesStrategyMode !== 'llm') return createFlagMessageOverridesStrategy()
  if (!messageOverridesStrategyApiKey) {
    return async () => ({ overrides: {} })
  }
  return createOpenAiMessageOverridesStrategy({
    apiKey: messageOverridesStrategyApiKey,
    baseUrl: optionalEnv('SLACKBOTV2_MESSAGE_OVERRIDES_OPENAI_BASE_URL'),
    logger: consoleLogger,
    model: stringEnv('SLACKBOTV2_MESSAGE_OVERRIDES_MODEL', 'gpt-6-luna'),
    timeoutMs: optionalNumberEnv('SLACKBOTV2_MESSAGE_OVERRIDES_TIMEOUT_MS')
  })
}

function proactivityClassifierBackend(): string {
  return stringEnv('SLACKBOTV2_PROACTIVITY_CLASSIFIER', 'openai').toLowerCase()
}

function proactivityPolicy(): ProactivityPolicy {
  const value = stringEnv('SLACKBOTV2_PROACTIVITY_POLICY', 'when_mentioned').toLowerCase()
  if (value === 'when_mentioned' || value === 'always' || value === 'single_player') {
    return value
  }
  throw new Error(
    `SLACKBOTV2_PROACTIVITY_POLICY must be "when_mentioned", "always", or "single_player" (got "${value}")`
  )
}

function createProactivityOptions(): SlackbotV2Options['proactivity'] {
  const policy = proactivityPolicy()
  if (policy === 'when_mentioned') return undefined
  return {
    classifier: createProactiveClassifier(proactivityClassifierBackend()),
    debounceMs: optionalNumberEnv('SLACKBOTV2_PROACTIVITY_DEBOUNCE_MS'),
    policy,
    rules: proactivityRules(),
    timeoutMs: optionalNumberEnv('SLACKBOTV2_PROACTIVITY_TIMEOUT_MS')
  }
}

function proactivityRules(): NonNullable<SlackbotV2Options['proactivity']>['rules'] {
  const dir = optionalEnv('SLACKBOTV2_PROACTIVITY_RULES_DIR')
  if (!dir) return undefined
  try {
    return loadProactivityRules(dir)
  } catch (error) {
    // Run without any rules rather than a partial set: a missing empty
    // channel file would otherwise let the default rules apply there.
    consoleLogger.warn('slackbotv2_proactivity_rules_unreadable', {
      dir,
      error: error instanceof Error ? error.message : String(error)
    })
    return undefined
  }
}

// Each model backend implements ProactiveClassifier (see proactive-classifier.ts
// for the shared prompt and schema); add one by adding a case here.
function createProactiveClassifier(
  backend: string
): NonNullable<SlackbotV2Options['proactivity']>['classifier'] {
  switch (backend) {
    case 'openai': {
      const apiKey =
        optionalEnv('SLACKBOTV2_PROACTIVITY_OPENAI_API_KEY') ?? optionalEnv('OPENAI_API_KEY')
      if (!apiKey) {
        throw new Error(
          'SLACKBOTV2_PROACTIVITY_OPENAI_API_KEY or OPENAI_API_KEY is required for the openai proactivity classifier'
        )
      }
      return createOpenAiProactiveClassifier({
        apiKey,
        baseUrl: optionalEnv('SLACKBOTV2_PROACTIVITY_OPENAI_BASE_URL'),
        model: stringEnv('SLACKBOTV2_PROACTIVITY_MODEL', 'gpt-6-luna')
      })
    }
    default:
      throw new Error(`SLACKBOTV2_PROACTIVITY_CLASSIFIER must be "openai" (got "${backend}")`)
  }
}

function optionalNumberEnv(name: string): number | undefined {
  const value = optionalEnv(name)
  if (!value) return undefined
  const parsed = Number.parseInt(value, 10)
  if (!Number.isFinite(parsed) || parsed <= 0) {
    throw new Error(`${name} must be a positive integer`)
  }
  return parsed
}

function log(level: (typeof LOG_LEVELS)[number], message: string, data?: unknown): void {
  if (LOG_LEVELS.indexOf(level) < LOG_LEVELS.indexOf(minLogLevel)) return
  console.log(
    JSON.stringify({
      level,
      service: 'slackbotv2',
      timestamp: new Date().toISOString(),
      event: message,
      ...(data && typeof data === 'object' ? (data as Record<string, unknown>) : {})
    })
  )
}
