import { AsyncLocalStorage } from 'node:async_hooks'
import { Buffer } from 'node:buffer'
import { randomUUID } from 'node:crypto'
import { Hono, type Context } from 'hono'
import {
  Chat,
  Message as ChatSdkMessage,
  parseMarkdown,
  type Adapter,
  type ActionEvent,
  type Attachment,
  type CardElement,
  type Logger,
  type Message as ChatMessage,
  type SerializedMessage,
  type StateAdapter,
  type Thread
} from 'chat'
import { createSlackAdapter } from '@chat-adapter/slack'
import { verifySlackSignature } from '@chat-adapter/slack/webhook'
import {
  assertSlackOk,
  callSlackApi,
  fetchSlackThreadReplies
} from '@chat-adapter/slack/api'
import { createPostgresState } from '@chat-adapter/state-pg'
import pg from 'pg'
import {
  harnessToChatSdkStream,
  EMPTY_FINAL_ANSWER_TEXT,
  type CodexAppServerToChatStreamOptions,
  type ChatSDKStreamChunk,
  type RendererEvent
} from '@centaur/rendering'
import { conflateChatSdkStream } from './conflate'
import {
  buildGenerativeUiCard,
  extractGenerativeUiBlocks,
  GENERATIVE_UI_FAILED_NOTE,
  generativeUiNoteFingerprint,
  GenerativeUiSpecError,
  generativeUiTurnNote,
  stripGenerativeUiBlocks,
  type GenerativeUiCapture,
  type GenerativeUiFailureReason
} from './generative-ui'
import { CitationTextFilter, stripUnresolvedCitations } from './citation-text'
import { observeSeconds, slackbotMetrics } from './metrics'
import {
  isPlainTextOnlyRequest,
  renderSlackDisplayText,
  slackMessagePromptText,
  slackRichTextMentionsUser
} from './slack-display-text'
import { slackUserIdForMessage } from './slack-user'
import {
  collectInitialContext,
  dispatchSlackBlockAction,
  fetchWithTimeout,
  forwardToSessionApi,
  harnessRestartPreamble,
  interruptSessionExecution,
  isRetryableSessionApiError,
  isSessionPrincipalAdmissionDenied,
  isSlackFileUrl,
  NON_SLACK_FILE_URL_ERROR,
  openSessionEventStream,
  serializeAttachment,
  serializeMessageLinks,
  serializeMessage,
  SESSION_STEERING_DELIVERED_EVENT,
  SESSION_STEERING_FAILED_EVENT,
  sessionStreamError,
  slackApiTimeoutMs,
  WORKFLOW_ACTION_PREFIX,
  withSlackApiTimeout
} from './session-api'
import {
  buildProactiveMuteBlock,
  buildSlackResponseContextBlock,
  defaultModelForHarness,
  defaultServiceTierForHarness,
  effectiveReasoningForHarness,
  personaFallbackNotice,
  PROACTIVE_MUTE_ACTION_ID,
  PROACTIVE_MUTED_NOTICE,
  proactiveMutedBlocks,
  reasoningForModel,
  type SlackContextBlock,
  type SlackStopBlock
} from './response-context'
import { configuredModels, findConfiguredModel } from './model-catalog'
import { resolveChannelDefault } from './channel-defaults'
import { proactiveThreadMessage } from './proactive-classifier'
import { resolveProactivityRules, type ProactivityRule } from './proactivity-rules'
import {
  extractMessageOverrides,
  extractPersonaOverride,
  isHarnessEnabled,
  isMultiProviderHarness,
  namesRequestedSelection,
  validateStrategyOverrides,
  type HarnessOverrides
} from './overrides'
import { createFlagMessageOverridesStrategy } from './message-overrides-strategy'
import {
  isAllowedSlackMessage,
  isAllowedSlackPayload,
  isAllowedSlackWebhookBody,
  SlackExternalTeamIdsUnavailableError,
  parseSlackWebhookPayload,
  slackStreamRecipientUserId
} from './slack-events'
import {
  createSocketModeController,
  type SocketModeController,
  type SocketModeEnvelope
} from './socket-mode'
import { isSlackStopCommand } from './stop-command'
import {
  createSteeringReactionController,
  type SteeringReactionAck,
  type SteeringReactionController
} from './steering-reaction'
import type {
  ForwardSessionInput,
  JsonObject,
  ProactiveDecision,
  SlackbotV2,
  SlackbotV2ApiAttachment,
  SlackbotV2AppendSteering,
  SlackbotV2BlockActionPayload,
  SlackbotV2ApiMessage,
  SlackbotV2ExecuteSessionResponse,
  SlackbotV2MessageMode,
  SlackbotV2PendingTurn,
  SlackbotV2Options,
  SlackbotV2ProactivityOptions,
  SlackbotV2RenderObligation,
  SlackbotV2RendererSource,
  SlackbotV2ThreadState,
  SlackbotV2Trace
} from './types'
import {
  elapsedMs,
  errorMessage,
  escapeRegExp,
  isJsonObject,
  noopLogger,
  nowMs,
  startPendingOperationLog,
  stringValue,
  traceLog,
  traceWarn
} from './utils'

export type {
  ProactiveClassifier,
  ProactiveClassifierInput,
  ProactiveDecision,
  ProactiveThreadMessage,
  ProactivityPolicy,
  SlackbotV2,
  SlackbotV2ApiAttachment,
  SlackbotV2ApiAuthor,
  SlackbotV2BlockActionPayload,
  SlackbotV2ApiMessage,
  SlackbotV2AppendMessagesRequest,
  SlackbotV2AppendSteering,
  SlackbotV2CreateSessionRequest,
  SlackbotV2ExecuteSessionRequest,
  SlackbotV2ExecuteSessionResponse,
  SlackbotV2Fetch,
  SlackbotV2Mode,
  SlackbotV2Options,
  SlackbotV2ProactivityOptions,
  SlackbotV2SessionMessage,
  SlackbotV2SessionMessageRole
} from './types'

type WaitUntilContext = {
  waitUntil(promise: Promise<unknown>): void
}

type SlackAssistantAdapter = {
  setSessionStatus?(
    channelId: string,
    threadTs: string,
    status: 'processing' | 'active'
  ): Promise<void>
  setAssistantStatus?(
    channelId: string,
    threadTs: string,
    status: string,
    loadingMessages?: string[]
  ): Promise<void>
  setAssistantTitle?(channelId: string, threadTs: string, title: string): Promise<void>
}

export const MAX_SLACK_WEBHOOK_BODY_BYTES = 2 * 1024 * 1024
const MAX_SLACK_MESSAGE_ATTACHMENTS = 20

type SlackbotV2RequestContext = {
  waitUntil(promise: Promise<unknown>): void
  actionError?: unknown
}

type StateConnectionStatus = {
  attempts: number
  connected: boolean
  lastError?: string
}

const requestContext = new AsyncLocalStorage<SlackbotV2RequestContext>()
const RENDER_OBLIGATION_INDEX_KEY = 'slackbotv2:render:index'
const RENDER_OBLIGATION_INDEX_MAX_LENGTH = 2000
const RENDER_INDEX_APPEND_MAX_ATTEMPTS = 4
const RENDER_INDEX_APPEND_BACKOFF_MS = 100
const RENDER_INDEX_TTL_MS = 30 * 24 * 60 * 60 * 1000
const RENDER_RECOVERY_LEASE_TTL_MS = 2 * 60 * 1000
const RENDER_LEASE_REFRESH_INTERVAL_MS = 60 * 1000
const RENDER_RECOVERY_MAX_OBLIGATION_AGE_MS = 24 * 60 * 60 * 1000
const RENDER_RECOVERY_THREAD_TIMEOUT_MS = 2 * 60 * 1000
const RENDER_RECOVERY_MAX_THREAD_FAILURES = 5
const RENDER_RETRY_INITIAL_DELAY_MS = 250
const RENDER_RETRY_MAX_DELAY_MS = 5_000
const ASSISTANT_STATUS_MAX_CHARS = 50
const SLACK_TASK_DETAILS_MAX_CHARS = 256
const SLACK_FALLBACK_TEXT_MAX_CHARS = 35_000
// Leave room below Slack's 12,000-character limit for adapter mention and emoji expansion.
const SLACK_FALLBACK_MARKDOWN_MAX_CHARS = 11_500
const POSTGRES_CONNECT_INITIAL_DELAY_MS = 250
const POSTGRES_CONNECT_MAX_DELAY_MS = 10_000
const HANDOFF_RETRY_DELAYS_MS: readonly number[] = [5_000, 30_000, 120_000]
const LATE_SLACK_FILE_MATCH_WINDOW_MS = 15_000
const LATE_SLACK_FILE_PENDING_TTL_MS = 60_000
const LATE_SLACK_FILE_CONSUMED_TTL_MS = 5 * 60_000
const LATE_SLACK_FILE_IDLE_WAIT_MS = 90_000
const LATE_SLACK_FILE_IDLE_POLL_MS = 500
const LATE_SLACK_FILE_MESSAGE_TEXT = 'Late Slack file attachment for the previous message.'
const SLACK_BLOCK_ACTION_DEDUPE_TTL_MS = 24 * 60 * 60 * 1000
const SLACK_BLOCK_ACTION_LEASE_TTL_MS = 60 * 1000
const PROACTIVE_CLASSIFIER_TIMEOUT_MS = 2_000
const PROACTIVE_HISTORY_MESSAGES = 20
// Caps the one-time Slack history scan for pre-existing human participants in single_player mode.
const PROACTIVE_PARTICIPANT_SCAN_MAX = 100
const PROACTIVE_PARTICIPANTS_MAX = 50
const PROACTIVE_PARTICIPANTS_TTL_MS = 30 * 24 * 60 * 60 * 1000
// Bounds a crashed handoff's claim; a live one releases it once its execution starts.
const PROACTIVE_CLAIM_TTL_MS = 60 * 1000
// How long an accepted message waits for another handoff's turn to start.
const PROACTIVE_CLAIM_WAIT_MS = 30 * 1000
const PROACTIVE_CLAIM_POLL_MS = 250
/**
 * Raw queue entries kept per thread; beyond this the oldest drops, with a
 * warning. Each entry is one unanswered mention.
 */
const PENDING_TURN_MAX = 100
const PENDING_TURN_TTL_MS = 24 * 60 * 60 * 1000
const PENDING_TURN_BLOCKED_RETRIES = 3
// Pending burst messages outlive the debounce by this much, covering handler
// latency between recording a message and reading the burst.
const PROACTIVE_PENDING_GRACE_MS = 60 * 1000
const PROACTIVE_PENDING_MAX = 50
// Mentions and proactive replies make a thread eligible; DMs already treat
// every message as a mention.
const PROACTIVE_ELIGIBILITY_TRIGGERS = new Set(['new_mention', 'proactive', 'subscribed_message'])

type PendingLateSlackFileMention = {
  channel: string
  message: ChatMessage
  mentionTs: string
  teamId: string
  thread: Thread<SlackbotV2ThreadState>
  user: string
}

type StickyThreadOverrides = Pick<
  SlackbotV2ThreadState,
  'harnessType' | 'model' | 'personaId' | 'provider'
>
const DEFAULT_MESSAGE_OVERRIDES_STRATEGY = createFlagMessageOverridesStrategy()

export async function messageOverridesForText(
  options: SlackbotV2Options,
  text: string,
  trace: SlackbotV2Trace
): Promise<{ cleanedText?: string; overrides: HarnessOverrides }> {
  const strategy = options.messageOverridesStrategy ?? DEFAULT_MESSAGE_OVERRIDES_STRATEGY
  const persona = extractPersonaOverride(text)
  let result: { cleanedText?: string; overrides: HarnessOverrides }
  try {
    result = await strategy({ text: persona.cleanedText })
  } catch (error) {
    traceWarn(options, 'slackbotv2_message_overrides_strategy_failed', trace, {
      error: errorMessage(error)
    })
    result = await DEFAULT_MESSAGE_OVERRIDES_STRATEGY({ text: persona.cleanedText })
  }
  const { personaId: _strategyPersonaId, ...strategyOverrides } = result.overrides
  return {
    ...result,
    ...(persona.personaId && result.cleanedText === undefined
      ? { cleanedText: persona.cleanedText }
      : {}),
    overrides: {
      ...strategyOverrides,
      ...(persona.personaId ? { personaId: persona.personaId } : {})
    }
  }
}

function stickyThreadOverrideUpdate(
  overrides: StickyThreadOverrides
): StickyThreadOverrides | undefined {
  const update: StickyThreadOverrides = {}
  if (overrides.harnessType) {
    update.harnessType = overrides.harnessType
    if (!overrides.model) update.model = null
    if (!overrides.provider) update.provider = null
  }
  if (overrides.model) update.model = overrides.model
  if (overrides.personaId) update.personaId = overrides.personaId
  if (overrides.provider) {
    update.provider = overrides.provider
    if (!overrides.model) update.model = null
  }
  return Object.keys(update).length > 0 ? update : undefined
}

function hasStickyModelOverride(overrides: StickyThreadOverrides): boolean {
  return Boolean(overrides.harnessType || overrides.model || overrides.provider)
}

function resolveStickyThreadOverrides(
  state: SlackbotV2ThreadState,
  update: StickyThreadOverrides | undefined
): {
  harnessType?: string
  model?: string
  personaId?: string
  provider?: string
} {
  return {
    harnessType: stickyOverrideValue(state, update, 'harnessType'),
    model: stickyOverrideValue(state, update, 'model'),
    personaId: stickyOverrideValue(state, update, 'personaId'),
    provider: stickyOverrideValue(state, update, 'provider')
  }
}

function personaOnlyStickyOverride(
  update: StickyThreadOverrides | undefined
): StickyThreadOverrides | undefined {
  return update?.personaId ? { personaId: update.personaId } : undefined
}

function preservePinnedPersona(
  state: SlackbotV2ThreadState,
  update: StickyThreadOverrides | undefined
): StickyThreadOverrides | undefined {
  if (
    !update?.personaId ||
    !Object.prototype.hasOwnProperty.call(state, 'personaId')
  ) {
    return update
  }
  return { ...update, personaId: state.personaId ?? null }
}

function stickyOverrideValue(
  state: SlackbotV2ThreadState,
  update: StickyThreadOverrides | undefined,
  key: keyof StickyThreadOverrides
): string | undefined {
  if (update && Object.prototype.hasOwnProperty.call(update, key)) return stringValue(update[key])
  return stringValue(state[key])
}

// Like stickyOverrideValue but keeps an explicit `null` — the tombstone a
// harness switch writes to clear the old model/provider — so callers can tell
// "cleared" (null) from "never set" (undefined).
function stickyOverrideRaw(
  state: SlackbotV2ThreadState,
  update: StickyThreadOverrides | undefined,
  key: keyof StickyThreadOverrides
): string | null | undefined {
  return update && Object.prototype.hasOwnProperty.call(update, key) ? update[key] : state[key]
}

export function createSlackbotV2(options: SlackbotV2Options): SlackbotV2 {
  const mode = options.mode ?? 'webhook'
  if (mode === 'socket' && !options.appToken) {
    throw new Error('appToken is required in socket mode')
  }
  if (mode === 'webhook' && !options.signingSecret) {
    throw new Error('signingSecret is required in webhook mode')
  }
  const userName = options.userName ?? 'centaur'
  const logger = options.logger ?? noopLogger
  // In socket mode, keep the Chat SDK adapter in webhook mode with an internal
  // per-process forwarding secret so it does not open a second unmanaged socket
  // and does not require a signing secret, while still routing socket envelopes
  // through our allowlist, metrics, raw-event hooks, and waitUntil tracking.
  const socketForwardingSecret = mode === 'socket' ? randomUUID() : undefined
  const slack = createSlackAdapter({
    agentView: options.agentViewEnabled === true,
    // Titles come from durable session events, including recovery.
    sessionTitle: false,
    apiUrl: options.slackApiUrl,
    botToken: options.botToken,
    botUserId: options.botUserId,
    ...(mode === 'socket'
      ? {
          mode: 'webhook' as const,
          socketForwardingSecret,
          webhookVerifier: () => {
            throw new Error('Webhooks are disabled in socket mode')
          }
        }
      : { signingSecret: options.signingSecret }),
    streamSegmentMaxAgeMs: Number(process.env.SLACK_STREAM_SEGMENT_MAX_AGE_MS) || undefined,
    userName,
    logger
  })
  const state = options.state ?? createDefaultState(options, logger)
  // Renders dedupe replayed progress updates through the shared state.
  options = { ...options, state }
  const chat = new Chat<{ slack: typeof slack }, SlackbotV2ThreadState>({
    userName,
    adapters: { slack },
    state,
    onLockConflict: 'force',
    logger
  })
  // The Slack adapter already flags real mentions (app_mention events and
  // <@bot> tokens). Chat SDK's fallback also matches plain-text "@centaur",
  // so prose that merely names the bot (changelogs, docs) started executions.
  Object.assign(chat, { detectMention: () => false })
  const background = createBackgroundWork()
  const steeringReactions = createSteeringReactionController(options)
  const lateSlackFiles = createLateSlackFileRepair(options, state, steeringReactions)
  const stateConnectionStatus: StateConnectionStatus = { attempts: 0, connected: false }
  const stateConnected = ensureStateConnected(state, options, stateConnectionStatus)
  backgroundWaitUntil(stateConnected)

  chat.onAction(async event => {
    const payload = slackBlockActionPayload(event)
    if (payload.action_id === PROACTIVE_MUTE_ACTION_ID) {
      await handleProactiveMuteAction(chat.thread(event.threadId), event, payload, options)
      return
    }
    const workflowAction = payload.action_id.startsWith(WORKFLOW_ACTION_PREFIX)
    // Workflow starts deduplicate durably using the Slack click identity.
    // A temporary ingress lease must never acknowledge a lost click.
    const dedupeKey = workflowAction ? undefined : slackBlockActionDedupeKey(payload)
    const leaseToken = randomUUID()
    if (
      dedupeKey
      && !(await state.setIfNotExists(dedupeKey, leaseToken, SLACK_BLOCK_ACTION_LEASE_TTL_MS))
    ) {
      traceLog(options, 'slackbotv2_block_action_duplicate_ignored', undefined, {
        action_id: payload.action_id,
        action_ts: payload.action_ts,
        channel_id: payload.channel_id,
        message_ts: payload.message_ts,
        team_id: payload.team_id
      })
      return
    }
    try {
      const result = await dispatchSlackBlockAction(options, payload)
      // The workflow owns the message and its final button state. Successful
      // handoff (including redelivery) only needs Slack's native acknowledgment;
      // a separate success message adds noise before the actual result arrives.
      if (result?.outcome === 'unavailable' && payload.channel_id) {
        backgroundWaitUntil(
          withSlackApiTimeout(options, 'post workflow action feedback', () =>
            callSlackApi('chat.postEphemeral', {
              channel: payload.channel_id,
              user: payload.user_id,
              ...(payload.thread_ts ? { thread_ts: payload.thread_ts } : {}),
              text: 'This request is no longer available.'
            }, {
              apiUrl: options.slackApiUrl,
              fetch: options.fetch as typeof globalThis.fetch | undefined,
              token: options.botToken
            })
          ).catch(error => {
            traceWarn(options, 'slackbotv2_action_feedback_failed', undefined, {
              error: errorMessage(error)
            })
          })
        )
      }
    } catch (error) {
      const context = requestContext.getStore()
      if (workflowAction && context) context.actionError = error
      try {
        if (dedupeKey && (await state.get(dedupeKey)) === leaseToken) {
          await state.delete(dedupeKey)
        }
      } catch (cleanupError) {
        traceWarn(options, 'slackbotv2_block_action_dedupe_cleanup_failed', undefined, {
          action_id: payload.action_id,
          action_ts: payload.action_ts,
          error: errorMessage(cleanupError)
        })
      }
      traceWarn(options, 'slackbotv2_block_action_dispatch_failed', undefined, {
        action_id: payload.action_id,
        channel_id: payload.channel_id,
        error: errorMessage(error),
        message_ts: payload.message_ts,
        team_id: payload.team_id,
        thread_ts: payload.thread_ts
      })
      throw error
    }
    if (dedupeKey) {
      try {
        await state.set(dedupeKey, true, SLACK_BLOCK_ACTION_DEDUPE_TTL_MS)
      } catch (error) {
        traceWarn(options, 'slackbotv2_block_action_dedupe_persist_failed', undefined, {
          action_id: payload.action_id,
          action_ts: payload.action_ts,
          error: errorMessage(error)
        })
      }
    }
    traceLog(options, 'slackbotv2_block_action_dispatched', undefined, {
      action_id: payload.action_id,
      channel_id: payload.channel_id,
      message_ts: payload.message_ts,
      team_id: payload.team_id,
      thread_ts: payload.thread_ts,
      workflow_event_name: workflowAction ? undefined : `slack.block_action.${payload.action_id}`
    })
  })

  if (options.agentViewEnabled) {
    chat.onDirectMessage(async (_thread, message) => {
      if (!(await isAllowedSlackMessage(message, options, logger))) return
      const raw = isJsonObject(message.raw) ? message.raw : {}
      const channel = stringValue(raw.channel)
      const threadTs = stringValue(raw.thread_ts) ?? stringValue(raw.ts)
      if (!channel || !threadTs) return
      // Legacy DMs leave a conversation-wide subscription behind. The SDK
      // preserves that routing for proactive bots; our agent sessions always
      // follow Slack's thread roots, including after toggling modes.
      const threadId = slack.encodeThreadId({ channel, threadTs })
      const thread = chat.thread(threadId)
      const directMessage = new ChatSdkMessage({
        attachments: message.attachments,
        author: message.author,
        formatted: message.formatted,
        id: message.id,
        isMention: true,
        links: message.links,
        metadata: message.metadata,
        raw: message.raw,
        text: message.text,
        threadId
      })
      lateSlackFiles.rememberFilelessMention(thread, directMessage)
      await handleSlackMessageHandoff(thread, directMessage, {
        assistantStatusRequested: true,
        mode: 'execute',
        options,
        state,
        steeringReactions,
        subscribe: true,
        trigger: 'direct_message'
      })
    })
  }

  chat.onNewMention(async (thread, message) => {
    if (!(await isAllowedSlackMessage(message, options, logger))) return
    lateSlackFiles.rememberFilelessMention(thread, message)
    await handleSlackMessageHandoff(thread, message, {
      assistantStatusRequested: true,
      mode: 'execute',
      options,
      state,
      steeringReactions,
      subscribe: true,
      trigger: 'new_mention'
    })
  })

  // Classify after acknowledging Slack: a decision can take seconds and a
  // declined or failed one leaves nothing to retry.
  const scheduleProactiveMessage = (
    thread: Thread<SlackbotV2ThreadState>,
    message: ChatMessage,
    proactivity: SlackbotV2ProactivityOptions
  ) => {
    backgroundWaitUntil(
      handleProactiveMessage(thread, message, {
        options,
        proactivity,
        state,
        steeringReactions
      }).catch(error => {
        const trace = createHandoffTrace(thread, message, 'execute')
        traceWarn(options, 'slackbotv2_proactive_failed', trace, { error: errorMessage(error) })
      })
    )
  }

  // Slack does not classify mentions inside Block Kit or legacy attachments as
  // app_mention events. Alertmanager uses attachment.pretext, so inspect rich
  // payloads after Chat SDK has verified the webhook and before executing.
  chat.onNewMessage(/^.*$/s, async (thread, message) => {
    if (!slackRichTextMentionsUser(message.raw, options.botUserId)) {
      // Outside subscribed threads only a rule match can reply. Check for
      // rules first so other channels' traffic is neither gated nor counted.
      const proactivity = options.proactivity
      if (
        proactivity
        && resolveProactivityRules(proactivity.rules, thread.id) !== undefined
        && (await isAllowedSlackMessage(message, options, logger))
      ) {
        scheduleProactiveMessage(thread, message, proactivity)
      }
      return
    }
    if (!(await isAllowedSlackMessage(message, options, logger))) return
    message.isMention = true
    await handleSlackMessageHandoff(thread, message, {
      assistantStatusRequested: true,
      mode: 'execute',
      options,
      state,
      steeringReactions,
      subscribe: true,
      trigger: 'new_mention'
    })
  })

  chat.onSubscribedMessage(async (thread, message) => {
    if (!(await isAllowedSlackMessage(message, options, logger))) return
    if (isSinglePlayerPolicy(options.proactivity)) {
      await recordProactiveHumanParticipants(state, thread.id, [message])
    }
    if (slackRichTextMentionsUser(message.raw, options.botUserId)) message.isMention = true
    if (message.isMention !== true) {
      const proactivity = options.proactivity
      if (proactivity) {
        scheduleProactiveMessage(thread, message, proactivity)
        return
      }
      traceLog(
        options,
        'slackbotv2_subscribed_message_without_mention_ignored',
        createHandoffTrace(thread, message, 'append'),
        { trigger: 'subscribed_message' }
      )
      return
    }
    lateSlackFiles.rememberFilelessMention(thread, message)
    await handleSlackMessageHandoff(thread, message, {
      assistantStatusRequested: true,
      mode: 'execute',
      options,
      state,
      steeringReactions,
      trigger: 'subscribed_message'
    })
  })

  // Slack's native Stop button. The adapter only aborts its local turn and
  // resets the Slack session status; the execution itself runs in api-rs.
  chat.onAgentSessionStopped(async event => {
    const thread = chat.thread(event.threadId)
    const trace: SlackbotV2Trace = {
      includeContext: false,
      messageId: event.threadTs,
      mode: 'append',
      openStream: false,
      slackUserId: stringValue(event.userId),
      startedAtMs: nowMs(),
      threadId: thread.id
    }
    try {
      await interruptThreadExecution(thread, options, trace, 'agent_session_stopped')
    } catch {
      // Slack already shows the session as stopped, so say the stop may
      // not have taken effect.
      await withSlackApiTimeout(options, 'post stop failure notice', () =>
        thread.postEphemeral(
          event.userId,
          "Couldn't confirm the stop. The agent may still be working.",
          { fallbackToDM: false }
        )
      ).catch(error => {
        traceWarn(options, 'slackbotv2_stop_notice_failed', trace, { error: errorMessage(error) })
      })
    }
  })

  const dispatchSlackPayload = async (input: {
    payload: Record<string, unknown> | null
    buildRequest: () => Request | null
    route: string
    retryFields: JsonObject
    extraKeepAlive?: (promise: Promise<unknown>) => void
  }): Promise<{
    allowed: boolean
    oversized?: boolean
    response?: Response
    unavailable?: boolean
    workflowActionFailed?: boolean
  }> => {
    const { payload, buildRequest, route, retryFields, extraKeepAlive } = input
    const webhookFields = {
      ...slackPayloadLogFields(payload),
      ...retryFields
    }
    let allowed: boolean
    try {
      allowed = await isAllowedSlackPayload(payload, options, logger)
    } catch (error) {
      if (!(error instanceof SlackExternalTeamIdsUnavailableError)) throw error
      return { allowed: false, unavailable: true }
    }
    if (!allowed) {
      return { allowed: false }
    }
    const request = buildRequest()
    if (!request) {
      return { allowed: true, oversized: true }
    }
    const workflowAction = isWorkflowBlockActionPayload(payload)
    const awaitHandoff = workflowAction || shouldAwaitSlackPayloadHandoff(payload)
    const handoffTasks: Promise<unknown>[] = []
    const keepAlive = (promise: Promise<unknown>) => {
      background.track(promise)
      extraKeepAlive?.(promise)
    }
    const context: SlackbotV2RequestContext = { waitUntil: keepAlive }
    const response = await requestContext.run(context, () => {
      return chat.webhooks.slack(request, {
        waitUntil: promise => {
          if (awaitHandoff) {
            background.track(promise)
            handoffTasks.push(promise)
          } else {
            keepAlive(promise)
          }
        }
      })
    })
    const channelCreatedJoinTask = response.ok && options.autoJoinCreatedChannels === true
      ? joinSlackChannelCreatedPayload(payload, options)
      : null
    if (channelCreatedJoinTask) keepAlive(channelCreatedJoinTask)
    if (awaitHandoff && response.ok) {
      const waitStartedAtMs = nowMs()
      const waitFields = {
        ...webhookFields,
        route,
        response_status: response.status,
        task_count: handoffTasks.length
      }
      traceLog(options, 'slackbotv2_webhook_handoff_wait_started', undefined, waitFields)
      const stopPendingLog = startPendingOperationLog(
        options,
        'slackbotv2_webhook_handoff_wait_pending',
        undefined,
        waitFields,
        waitStartedAtMs
      )
      let waitError: unknown
      try {
        await Promise.all(handoffTasks)
      } catch (error) {
        waitError = error
      } finally {
        stopPendingLog()
        traceLog(options, 'slackbotv2_webhook_handoff_wait_complete', undefined, {
          ...waitFields,
          error: waitError ? errorMessage(waitError) : undefined,
          phase_ms: elapsedMs(waitStartedAtMs)
        })
      }
      if (workflowAction && (waitError || context.actionError)) {
        return { allowed: true, response, workflowActionFailed: true }
      }
    }
    const lateFileTask = response.ok ? lateSlackFiles.repairFromPayload(payload) : null
    if (lateFileTask) keepAlive(lateFileTask)
    return { allowed: true, response }
  }

  const handleSocketEnvelope = async (envelope: SocketModeEnvelope): Promise<void> => {
    const startedAtMs = nowMs()
    const route = 'socket_mode'
    const payload = envelope.body
    const eventType = slackPayloadEventType(payload)
    const retryFields = socketRetryLogFields(envelope)
    let outcome = 'success'
    try {
      traceLog(options, 'slackbotv2_socket_event_received', undefined, {
        envelope_id: envelope.envelopeId,
        route,
        socket_event_type: envelope.eventType,
        ...slackPayloadLogFields(payload),
        ...retryFields
      })
      const result = await dispatchSlackPayload({
        payload,
        buildRequest: () => {
          const serialized = JSON.stringify({
            type: 'socket_event',
            eventType: envelope.eventType,
            body: envelope.body,
            retryNum: envelope.retryNum,
            timestamp: Date.now()
          })
          if (Buffer.byteLength(serialized, 'utf8') > MAX_SLACK_WEBHOOK_BODY_BYTES) {
            logger.warn('slackbotv2_socket_event_too_large', {
              envelope_id: envelope.envelopeId,
              max_bytes: MAX_SLACK_WEBHOOK_BODY_BYTES,
              route
            })
            return null
          }
          return new globalThis.Request('http://socket-mode.local/api/webhooks/slack', {
            method: 'POST',
            headers: {
              'content-type': 'application/json',
              'x-slack-socket-token': socketForwardingSecret!
            },
            body: serialized
          })
        },
        route,
        retryFields
      })
      if (result.unavailable) {
        outcome = 'error'
        // Omit ack() so Slack retries events_api deliveries once the allowlist recovers.
        return
      }
      if (result.oversized) {
        outcome = 'error'
        await envelope.ack()
        return
      }
      if (!result.allowed) {
        outcome = 'ignored'
        await envelope.ack()
        return
      }
      if (result.workflowActionFailed) {
        outcome = 'error'
        return
      }
      outcome = result.response?.ok ? 'success' : 'error'
      await envelope.ack()
    } catch (error) {
      outcome = 'error'
      throw error
    } finally {
      slackbotMetrics.webhookRequests.inc({ event_type: eventType, outcome, route })
      slackbotMetrics.webhookDuration.observe(
        { event_type: eventType, outcome, route },
        observeSeconds(startedAtMs)
      )
    }
  }

  const socketController: SocketModeController | undefined =
    mode === 'socket'
      ? createSocketModeController({
          appToken: options.appToken!,
          botSlug: options.botSlug,
          disconnectStaleMs: options.socketModeDisconnectStaleMs,
          logger,
          onEnvelope: handleSocketEnvelope,
          onFatal: options.onSocketModeFatal,
          retryInitialStart: options.socketModeRetryInitialStart,
          slackApiUrl: options.slackApiUrl
        })
      : undefined

  const app = new Hono()
  app.get('/health', c => healthResponse(c, stateConnectionStatus, socketController))
  app.get('/metrics', c =>
    c.text(slackbotMetrics.expose(), 200, {
      'Content-Type': 'text/plain; version=0.0.4; charset=utf-8'
    })
  )
  const handleSlackWebhook = async (c: Context) => {
    if (mode === 'socket') {
      return new globalThis.Response('Webhooks are disabled in socket mode', { status: 405 })
    }
    const webhookStartedAtMs = nowMs()
    const route = c.req.path
    let eventType = 'unverified'
    let outcome = 'success'
    try {
      const rawBody = await readBoundedWebhookBody(c.req.raw, MAX_SLACK_WEBHOOK_BODY_BYTES)
      if (rawBody === null) {
        outcome = 'error'
        logger.warn('slackbotv2_webhook_body_too_large', {
          max_bytes: MAX_SLACK_WEBHOOK_BODY_BYTES,
          route
        })
        return new globalThis.Response('Payload too large', { status: 413 })
      }
      // Verify the Slack signature and timestamp before parsing the body or
      // recording webhook telemetry. The adapter verifies again before
      // dispatch.
      try {
        await verifySlackSignature(rawBody, c.req.raw.headers, {
          signingSecret: options.signingSecret!
        })
      } catch (error) {
        outcome = 'error'
        logger.warn('slackbotv2_webhook_signature_rejected', {
          error: errorMessage(error),
          route
        })
        return new globalThis.Response('Invalid signature', { status: 401 })
      }
      const payload = parseSlackWebhookPayload(rawBody)
      eventType = slackPayloadEventType(payload)
      const retryFields = slackRetryLogFields(c.req.raw.headers)
      traceLog(options, 'slackbotv2_webhook_received', undefined, {
        body_bytes: Buffer.byteLength(rawBody, 'utf8'),
        route,
        ...slackPayloadLogFields(payload),
        ...retryFields
      })
      const verifiedRequest = new globalThis.Request(c.req.raw.url, {
        body: rawBody,
        headers: c.req.raw.headers,
        method: c.req.raw.method
      })
      const result = await dispatchSlackPayload({
        payload,
        buildRequest: () => verifiedRequest,
        route,
        retryFields,
        extraKeepAlive: promise => waitUntil(c, promise)
      })
      if (result.unavailable) {
        outcome = 'error'
        return new globalThis.Response('Slack Connect allowlist is unavailable. Please retry.', { status: 503 })
      }
      if (!result.allowed) {
        outcome = 'ignored'
        return new globalThis.Response('ok', { status: 200 })
      }
      if (result.workflowActionFailed) {
        outcome = 'error'
        return new globalThis.Response('Workflow action could not be recorded. Please retry.', { status: 503 })
      }
      const response = result.response!
      outcome = response.ok ? 'success' : 'error'
      return new globalThis.Response(await response.text(), {
        headers: response.headers,
        status: response.status
      })
    } catch (error) {
      outcome = 'error'
      throw error
    } finally {
      slackbotMetrics.webhookRequests.inc({ event_type: eventType, outcome, route })
      slackbotMetrics.webhookDuration.observe(
        { event_type: eventType, outcome, route },
        observeSeconds(webhookStartedAtMs)
      )
    }
  }
  app.post('/api/webhooks/slack', handleSlackWebhook)
  app.post('/api/slack/events', handleSlackWebhook)
  app.post('/api/slack/actions', handleSlackWebhook)
  app.post('/api/slack/options', handleSlackWebhook)
  app.post('/api/slack/commands', handleSlackWebhook)

  if (options.recoverRenderObligationsOnStart !== false) {
    scheduleRenderObligationRecovery(chat, state, options, stateConnected, steeringReactions)
  }

  return {
    app,
    chat,
    async start(): Promise<void> {
      if (socketController) {
        await socketController.start()
      }
    },
    async drain(timeoutMs: number): Promise<number> {
      if (socketController) {
        await socketController.stop()
      }
      return background.drain(timeoutMs)
    }
  }
}

async function handleSlackMessageHandoff(
  thread: Thread<SlackbotV2ThreadState>,
  message: ChatMessage,
  input: {
    assistantStatusRequested: boolean
    mode: SlackbotV2MessageMode
    options: SlackbotV2Options
    state: StateAdapter
    steeringReactions: SteeringReactionController
    subscribe?: boolean
    /** An unmentioned message the proactive classifier accepted; it steers like a mention. */
    proactive?: boolean
    /** The operator rule this message matched, to tell the agent how to respond. */
    proactiveRule?: ProactivityRule
    trigger: string
  }
): Promise<void> {
  const trace = createHandoffTrace(thread, message, input.mode)
  traceLog(input.options, 'slackbotv2_handoff_started', trace, {
    assistant_status_requested: input.assistantStatusRequested,
    subscribe: input.subscribe === true,
    trigger: input.trigger
  })
  let initialAssistantStatusVisible = false
  let assistantStatus = Promise.resolve(false)
  let syncInput: SyncThreadMessageInput | undefined
  try {
    // Only a mention can stop a run; an accepted unmentioned "stop that"
    // steers it like any other message.
    if (!input.proactive && await handleStopCommand(thread, message, input.options, input.trigger)) {
      return
    }
    if (isSinglePlayerPolicy(input.options.proactivity)) {
      await recordProactiveHumanParticipants(input.state, thread.id, [message])
    }
    if (input.proactive) {
      const handoffState = (await thread.state) ?? {}
      if (proactiveMuted(handoffState)) {
        traceLog(input.options, 'slackbotv2_proactive_handoff_muted', trace, { trigger: input.trigger })
        return
      }
      if (
        isSinglePlayerPolicy(input.options.proactivity)
        && await isProactiveMultiplayer(input.state, thread.id)
      ) {
        traceLog(input.options, 'slackbotv2_proactive_handoff_multiplayer', trace, { trigger: input.trigger })
        return
      }
    }
    if (input.options.proactivity && PROACTIVE_ELIGIBILITY_TRIGGERS.has(input.trigger)) {
      // Only a mention lifts a mute; the mute marker outranks a proactive
      // handoff that races the click and sets eligibility again.
      await thread.setState(input.proactive
        ? { proactiveEligible: true }
        : { proactiveEligible: true, proactiveMutedAt: null })
    }
    // Assistant status is thread-wide. A mentioned follow-up that steers an
    // active execution must not clear or replace the status owned by that run.
    const assistantStatusRequested =
      input.assistantStatusRequested && ((await thread.state)?.activeExecution !== true)
    assistantStatus = assistantStatusRequested
      ? setInitialAssistantStatus(thread, input.options, trace).then(visible => {
          initialAssistantStatusVisible = visible
          return visible
        })
      : Promise.resolve(false)
    if (assistantStatusRequested) {
      backgroundWaitUntil(assistantStatus.then(() => undefined).catch(() => undefined))
    }
    if (input.subscribe) {
      await subscribeSlackThreadForHandoff(thread, input.options, trace, input.trigger)
    }
    traceLog(input.options, 'slackbotv2_handoff_sync_starting', trace, {
      initial_assistant_status_deferred:
        assistantStatusRequested && !initialAssistantStatusVisible,
      initial_assistant_status_visible: initialAssistantStatusVisible,
      trigger: input.trigger
    })
    syncInput = {
      initialAssistantStatus: assistantStatus,
      initialAssistantStatusRequested: assistantStatusRequested,
      initialAssistantStatusVisible,
      mode: input.mode,
      options: input.options,
      proactive: input.proactive,
      proactiveRule: input.proactiveRule,
      state: input.state,
      steeringReactions: input.steeringReactions
    }
    await syncThreadMessageToSession(thread, message, syncInput)
    traceLog(input.options, 'slackbotv2_handoff_complete', trace, {
      trigger: input.trigger
    })
  } catch (error) {
    traceWarn(input.options, 'slackbotv2_handoff_failed', trace, {
      error: errorMessage(error),
      trigger: input.trigger
    })
    if (syncInput) finishSteeringReaction(syncInput, trace)
    backgroundWaitUntil(
      assistantStatus
        .then(async visible => {
          if (!visible || (await thread.state)?.activeExecution === true) return
          await setAssistantStatus(thread, '', input.options, trace)
        })
        .then(() => undefined)
        .catch(() => undefined)
    )
    throw error
  }
}

async function handleStopCommand(
  thread: Thread<SlackbotV2ThreadState>,
  message: ChatMessage,
  options: SlackbotV2Options,
  trigger: string
): Promise<boolean> {
  if (!isSlackStopCommand(message)) return false
  await interruptThreadExecution(thread, options, createHandoffTrace(thread, message, 'append'), trigger)
  return true
}

async function interruptThreadExecution(
  thread: Thread<SlackbotV2ThreadState>,
  options: SlackbotV2Options,
  trace: SlackbotV2Trace,
  trigger: string
): Promise<void> {
  traceLog(options, 'slackbotv2_stop_command_started', trace, { trigger })
  const latest = (await thread.state) ?? {}
  const reason = `Interrupted from Slack by ${trace.slackUserId ?? 'unknown user'}`
  try {
    // Record the stop before interrupting: an execution api-rs has not
    // started yet sees it in its handoff (see stopRequestedFor), and one it
    // has started is visible to the interrupt below. A stop also ends
    // proactive replies until the next mention.
    await thread.setState({ proactiveEligible: false, stopRequestedAt: Date.now() })
    const response = await interruptSessionExecution(options, thread.id, reason)
    // With nothing interrupted, a handoff may still own this state.
    if (response.interrupted) {
      await thread.setState({
        activeExecution: false,
        lastEventId: latest.lastEventId ?? latest.renderObligation?.afterEventId ?? 0,
        renderObligation: null
      })
    }
    await setAssistantStatus(thread, '', options, trace)
    traceLog(options, 'slackbotv2_stop_command_complete', trace, {
      execution_id: response.execution_id,
      interrupted: response.interrupted,
      trigger
    })
  } catch (error) {
    traceWarn(options, 'slackbotv2_stop_command_failed', trace, {
      error: errorMessage(error),
      trigger
    })
    throw error
  }
}

/**
 * Silences proactive replies in the thread, as a stop does, until the next
 * mention. Unlike a stop it leaves a running execution alone. The button is
 * then swapped for a notice so the thread shows it is muted.
 */
async function handleProactiveMuteAction(
  thread: Thread<SlackbotV2ThreadState>,
  event: ActionEvent,
  payload: SlackbotV2BlockActionPayload,
  options: SlackbotV2Options
): Promise<void> {
  const fields = {
    channel_id: payload.channel_id,
    message_ts: payload.message_ts,
    thread_ts: payload.thread_ts,
    user_id: payload.user_id
  }
  await thread.setState({ proactiveEligible: false, proactiveMutedAt: Date.now() })
  traceLog(options, 'slackbotv2_proactive_muted', undefined, fields)
  if (!payload.channel_id || !payload.message_ts) return
  const raw = isJsonObject(event.raw) ? event.raw : {}
  const message = isJsonObject(raw.message) ? raw.message : {}
  const blocks = Array.isArray(message.blocks) ? proactiveMutedBlocks(message.blocks) : undefined
  const slack = {
    apiUrl: options.slackApiUrl,
    fetch: options.fetch as typeof globalThis.fetch | undefined,
    token: options.botToken
  }
  try {
    if (blocks) {
      // Slack reports most failures as HTTP 200 with ok: false.
      assertSlackOk('chat.update', await withSlackApiTimeout(options, 'mark proactive reply muted', () =>
        callSlackApi('chat.update', {
          channel: payload.channel_id,
          ts: payload.message_ts,
          text: stringValue(message.text) ?? PROACTIVE_MUTED_NOTICE,
          blocks
        }, slack)))
      return
    }
  } catch (error) {
    traceWarn(options, 'slackbotv2_proactive_mute_update_failed', undefined, {
      ...fields,
      error: errorMessage(error)
    })
  }
  // Without an editable message, confirm to the clicker alone.
  try {
    assertSlackOk('chat.postEphemeral', await withSlackApiTimeout(options, 'post proactive mute feedback', () =>
      callSlackApi('chat.postEphemeral', {
        channel: payload.channel_id,
        user: payload.user_id,
        ...(payload.thread_ts ? { thread_ts: payload.thread_ts } : {}),
        text: PROACTIVE_MUTED_NOTICE
      }, slack)))
  } catch (error) {
    traceWarn(options, 'slackbotv2_proactive_mute_feedback_failed', undefined, {
      ...fields,
      error: errorMessage(error)
    })
  }
}

/** Whether the mute button silenced proactive replies in this thread. */
function proactiveMuted(state: SlackbotV2ThreadState): boolean {
  return state.proactiveMutedAt != null
}

/** Whether a stop was requested after this message was sent. */
function stopRequestedFor(state: SlackbotV2ThreadState, message: ChatMessage): boolean {
  return (state.stopRequestedAt ?? 0) >= message.metadata.dateSent.getTime()
}

async function handleProactiveMessage(
  thread: Thread<SlackbotV2ThreadState>,
  message: ChatMessage,
  input: {
    options: SlackbotV2Options
    proactivity: SlackbotV2ProactivityOptions
    state: StateAdapter
    steeringReactions: SteeringReactionController
  }
): Promise<void> {
  const { options, proactivity } = input
  const trace = createHandoffTrace(thread, message, 'execute')
  const startedAtMs = nowMs()
  const record = (outcome: string, fields: JsonObject = {}) => {
    slackbotMetrics.proactiveDecisions.inc({ outcome })
    traceLog(options, 'slackbotv2_proactive_decision', trace, {
      outcome,
      phase_ms: elapsedMs(startedAtMs),
      ...fields
    })
  }
  const singlePlayer = isSinglePlayerPolicy(proactivity)
  const rules = resolveProactivityRules(proactivity.rules, thread.id)
  let state = (await thread.state) ?? {}
  let skipReason = proactiveSkipReason(
    rules,
    state,
    message,
    singlePlayer && await isProactiveMultiplayer(input.state, thread.id)
  )
  if (skipReason) {
    record(`skip_${skipReason}`)
    return
  }
  // An idle thread waits for a pause so a message sent in parts is judged,
  // and answered, once. An active turn takes messages as steers right away.
  const debounceMs = state.activeExecution === true ? 0 : proactivity.debounceMs ?? 0
  let burstIds = new Set<string>()
  if (debounceMs > 0) {
    const earlierBurstIds = await waitForBurstEnd(thread, message, input.state, debounceMs)
    if (!earlierBurstIds) {
      record('skip_superseded')
      return
    }
    state = (await thread.state) ?? {}
    // A turn that started during the wait, such as a mention's, may already
    // carry the message; its burst must not count what that turn has.
    const forwarded = new Set(state.forwardedMessageIds ?? [])
    if (forwarded.has(message.id)) {
      record('skip_forwarded')
      return
    }
    skipReason = proactiveSkipReason(
      rules,
      state,
      message,
      singlePlayer && await isProactiveMultiplayer(input.state, thread.id)
    )
    if (skipReason) {
      record(`skip_${skipReason}`)
      return
    }
    burstIds = new Set(earlierBurstIds.filter(id => !forwarded.has(id)))
  }
  // Each applicable layer asks its own question; any acceptance replies.
  const layers = proactiveLayers(rules, state)
  const decisionFields: JsonObject = {}
  let decisions: Array<PromiseSettledResult<ProactiveDecision>>
  try {
    // A top-level message starts its thread, so it has no earlier messages.
    const alreadyChecked = singlePlayer
      ? (await input.state.get<string>(proactiveHumansCheckedKey(thread.id))) === '1'
      : true
    const historyResult = isSlackThreadReply(message)
      ? await withSlackApiTimeout(options, 'collect proactive thread history', () =>
          proactiveThreadHistory(thread, message, {
            scanAllParticipants: singlePlayer && !alreadyChecked
          })
        )
      : {
          earlier: [] as ChatMessage[],
          observedHumanIds: proactiveHumanIds([message])
        }
    if (singlePlayer) {
      const multiplayer = await recordProactiveHumanIds(
        input.state,
        thread.id,
        historyResult.observedHumanIds
      )
      if (!alreadyChecked) {
        await input.state.set(proactiveHumansCheckedKey(thread.id), '1', PROACTIVE_PARTICIPANTS_TTL_MS)
      }
      if (multiplayer) {
        record('skip_multiplayer')
        return
      }
    }
    const { earlier } = historyResult
    const history = earlier.filter(item => !burstIds.has(item.id)).map(proactiveThreadMessage)
    const burst = earlier.filter(item => burstIds.has(item.id)).map(proactiveThreadMessage)
    if (burst.length > 0) decisionFields.burst_messages = burst.length + 1
    const signal = AbortSignal.timeout(proactivity.timeoutMs ?? PROACTIVE_CLASSIFIER_TIMEOUT_MS)
    const aborted = new Promise<never>((_, reject) => {
      signal.addEventListener('abort', () => reject(signal.reason), { once: true })
    })
    decisions = await Promise.allSettled(layers.map(layer => Promise.race([
      proactivity.classifier(
        {
          botName: options.userName ?? 'centaur',
          ...(burst.length > 0 ? { burst } : {}),
          history,
          message: proactiveThreadMessage(message),
          ...(layer === 'rules' ? { rules } : {})
        },
        signal
      ),
      aborted
    ])))
  } catch (error) {
    record('error', { ...decisionFields, error: errorMessage(error) })
    return
  }
  layers.forEach((layer, index) => {
    const result = decisions[index]!
    if (result.status === 'fulfilled' && result.value.probability !== undefined) {
      decisionFields[`${layer}_probability`] = result.value.probability
    }
  })
  const respondingLayer = layers.find((_, index) => {
    const result = decisions[index]!
    return result.status === 'fulfilled' && result.value.respond
  })
  if (!respondingLayer) {
    const failure = decisions.find(result => result.status === 'rejected')
    if (failure) {
      record('error', { ...decisionFields, error: errorMessage(failure.reason) })
    } else {
      record('decline', decisionFields)
    }
    return
  }
  decisionFields.layer = respondingLayer
  // A matching rule shapes the reply even when the mentioned-thread layer
  // also accepted the message.
  const rulesDecision = decisions[layers.indexOf('rules')]
  const matchedRule = rulesDecision?.status === 'fulfilled' && rulesDecision.value.respond
    ? rules?.find(rule => rule.name === rulesDecision.value.rule)
    : undefined
  if (matchedRule) decisionFields.rule = matchedRule.name
  const claim = await claimThreadTurn(thread, input.state)
  if (!claim) {
    record('skip_claimed', decisionFields)
    return
  }
  const releaseClaim = claim.release
  try {
    // A stop, mute, second human, or another execution may have landed while the classifier ran.
    const lateSkipReason = proactiveSkipReason(
      rules,
      (await thread.state) ?? {},
      message,
      singlePlayer && await isProactiveMultiplayer(input.state, thread.id)
    )
    if (lateSkipReason) {
      record(`skip_${lateSkipReason}`, decisionFields)
      return
    }
    record('respond', decisionFields)
    await handleSlackMessageHandoff(thread, message, {
      assistantStatusRequested: true,
      mode: 'execute',
      options,
      proactive: true,
      proactiveRule: matchedRule,
      state: input.state,
      steeringReactions: input.steeringReactions,
      // A rule match may start a thread under a top-level message.
      subscribe: true,
      trigger: 'proactive'
    })
  } finally {
    await releaseClaim()
  }
}

/**
 * Until a handoff records its execution as active, a second accepted message
 * in the thread would queue a second turn. A claim in shared state lets one
 * proactive reply or pending turn start a turn at a time, across replicas;
 * others wait until the turn is active and then steer it. Mentions do not
 * wait on it, so a Slack webhook is never held behind another handoff.
 * Resolves with `claimed: false` when the thread became active first, or
 * undefined when the wait times out.
 */
async function claimThreadTurn(
  thread: Thread<SlackbotV2ThreadState>,
  state: StateAdapter
): Promise<{ claimed: boolean; release: () => Promise<void> } | undefined> {
  // The key predates pending turns taking the claim; it is kept so replicas
  // on either side of a rollout exclude each other.
  const key = `slackbotv2:proactive:claim:${thread.id}`
  const token = randomUUID()
  const deadline = Date.now() + PROACTIVE_CLAIM_WAIT_MS
  while (true) {
    if (await state.setIfNotExists(key, token, PROACTIVE_CLAIM_TTL_MS)) {
      return {
        claimed: true,
        release: async () => {
          if ((await state.get(key)) === token) await state.delete(key)
        }
      }
    }
    // Steering an active turn cannot start another one.
    if ((await thread.state)?.activeExecution === true) {
      return { claimed: false, release: async () => {} }
    }
    if (Date.now() >= deadline) return undefined
    await sleep(PROACTIVE_CLAIM_POLL_MS)
  }
}

type ProactiveLayer = 'mentioned' | 'rules'

/** The kinds of proactivity that may answer an unmentioned message in this thread. */
function proactiveLayers(
  rules: ProactivityRule[] | undefined,
  state: SlackbotV2ThreadState
): ProactiveLayer[] {
  const layers: ProactiveLayer[] = []
  if (proactiveMuted(state)) return layers
  if (state.proactiveEligible === true) layers.push('mentioned')
  // A stop silences rule matches in its thread until the next mention.
  if (rules !== undefined && state.proactiveEligible !== false) layers.push('rules')
  return layers
}

/** Tells the agent why it is replying unmentioned and how the operators want it to. */
function proactiveRuleContext(rule: ProactivityRule): string {
  const reason =
    `You were not mentioned. This message matched the operators' proactive reply rule "${rule.name}".`
  return rule.context ? `${reason} Their instructions for responding:\n${rule.context}` : reason
}

function isSinglePlayerPolicy(proactivity: SlackbotV2ProactivityOptions | undefined): boolean {
  return proactivity !== undefined && (proactivity.policy ?? 'single_player') === 'single_player'
}

/** Why an unmentioned message gets no proactive reply, or undefined when it may. */
function proactiveSkipReason(
  rules: ProactivityRule[] | undefined,
  state: SlackbotV2ThreadState,
  message: ChatMessage,
  multiplayer: boolean
): string | undefined {
  if (proactiveLayers(rules, state).length === 0) return 'not_eligible'
  if (multiplayer) return 'multiplayer'
  if (!message.text.trim()) return 'empty'
  return undefined
}

function proactiveHumansKey(threadId: string): string {
  return `slackbotv2:proactive:humans:${threadId}`
}

function proactiveHumansCheckedKey(threadId: string): string {
  return `slackbotv2:proactive:humans-checked:${threadId}`
}

/** Non-bot human Slack userId, or undefined for bot messages / missing userId. */
function proactiveHumanParticipantId(message: ChatMessage): string | undefined {
  if (message.author.isMe === true || message.author.isBot === true) return undefined
  return message.author.userId || undefined
}

function proactiveHumanIds(messages: readonly ChatMessage[]): string[] {
  const ids = new Set<string>()
  for (const item of messages) {
    const id = proactiveHumanParticipantId(item)
    if (id) ids.add(id)
  }
  return Array.from(ids)
}

/**
 * Atomically appends unseen non-bot human userIds to a thread-scoped list outside
 * `thread.state` so concurrent read-merge-write state updates cannot erase multiplayer.
 * Returns whether more than one distinct human has been observed in the thread.
 */
async function recordProactiveHumanIds(
  state: StateAdapter,
  threadId: string,
  ids: readonly string[]
): Promise<boolean> {
  const key = proactiveHumansKey(threadId)
  const existing = new Set(await state.getList<string>(key))
  for (const id of ids) {
    if (existing.has(id)) continue
    await state.appendToList(key, id, {
      maxLength: PROACTIVE_PARTICIPANTS_MAX,
      ttlMs: PROACTIVE_PARTICIPANTS_TTL_MS
    })
    existing.add(id)
  }
  return existing.size > 1
}

async function recordProactiveHumanParticipants(
  state: StateAdapter,
  threadId: string,
  messages: readonly ChatMessage[]
): Promise<boolean> {
  const ids = proactiveHumanIds(messages)
  if (ids.length === 0) return false
  return recordProactiveHumanIds(state, threadId, ids)
}

async function isProactiveMultiplayer(state: StateAdapter, threadId: string): Promise<boolean> {
  return new Set(await state.getList<string>(proactiveHumansKey(threadId))).size > 1
}

/**
 * Records the message as pending in its thread, waits, and resolves to the
 * earlier pending messages it ends the burst of, or undefined when a newer one
 * is pending or a burst already ended at or after it. Pending messages are
 * ordered by Slack timestamp, not by when their handlers ran, so a slow
 * handler cannot hide a newer message. Both keys live outside thread state so
 * that writing them never races its read-merge-write updates.
 */
async function waitForBurstEnd(
  thread: Thread<SlackbotV2ThreadState>,
  message: ChatMessage,
  state: StateAdapter,
  debounceMs: number
): Promise<string[] | undefined> {
  const pendingKey = `slackbotv2:proactive:pending:${thread.id}`
  const endKey = `slackbotv2:proactive:burst-end:${thread.id}`
  const ttlMs = debounceMs + PROACTIVE_PENDING_GRACE_MS
  await state.appendToList(pendingKey, message.id, { maxLength: PROACTIVE_PENDING_MAX, ttlMs })
  await sleep(debounceMs)
  const pending = await state.getList<string>(pendingKey)
  if (pending.some(id => compareSlackTs(id, message.id) > 0)) return undefined
  const lastEnd = await state.get<string>(endKey)
  if (lastEnd && compareSlackTs(lastEnd, message.id) >= 0) return undefined
  await state.set(endKey, message.id, ttlMs)
  // Some adapters keep expired list entries, so older bursts are excluded by
  // age as well as by the last burst end.
  const oldestMs = slackTsToMs(message.id) - ttlMs
  return pending.filter(id =>
    compareSlackTs(id, message.id) < 0
    && slackTsToMs(id) >= oldestMs
    && (!lastEnd || compareSlackTs(id, lastEnd) > 0)
  )
}

async function proactiveThreadHistory(
  thread: Thread<SlackbotV2ThreadState>,
  current: ChatMessage,
  options: { scanAllParticipants?: boolean } = {}
): Promise<{ earlier: ChatMessage[]; observedHumanIds: string[] }> {
  const history: ChatMessage[] = []
  const humanIds = new Set<string>(proactiveHumanIds([current]))
  let scanned = 0
  for await (const item of thread.messages) {
    if (item.id === current.id || compareSlackTs(item.id, current.id) > 0) continue
    scanned += 1
    if (history.length < PROACTIVE_HISTORY_MESSAGES) history.push(item)
    const id = proactiveHumanParticipantId(item)
    if (id) humanIds.add(id)
    if (options.scanAllParticipants) {
      if (humanIds.size > 1 || scanned >= PROACTIVE_PARTICIPANT_SCAN_MAX) break
    } else if (history.length >= PROACTIVE_HISTORY_MESSAGES) {
      break
    }
  }
  return {
    earlier: history.reverse(),
    observedHumanIds: Array.from(humanIds)
  }
}

async function subscribeSlackThreadForHandoff(
  thread: Thread<SlackbotV2ThreadState>,
  options: SlackbotV2Options,
  trace: SlackbotV2Trace,
  trigger: string
): Promise<void> {
  const startedAtMs = nowMs()
  const fields = { trigger }
  traceLog(options, 'slackbotv2_handoff_subscribe_started', trace, fields)
  const stopPendingLog = startPendingOperationLog(
    options,
    'slackbotv2_handoff_subscribe_pending',
    trace,
    fields,
    startedAtMs
  )
  try {
    await thread.subscribe()
    traceLog(options, 'slackbotv2_handoff_subscribe_complete', trace, {
      ...fields,
      phase_ms: elapsedMs(startedAtMs)
    })
  } catch (error) {
    traceWarn(options, 'slackbotv2_handoff_subscribe_failed', trace, {
      ...fields,
      error: errorMessage(error),
      phase_ms: elapsedMs(startedAtMs)
    })
    throw error
  } finally {
    stopPendingLog()
  }
}

function createHandoffTrace(
  thread: Thread<SlackbotV2ThreadState>,
  message: ChatMessage,
  mode: SlackbotV2MessageMode
): SlackbotV2Trace {
  return {
    includeContext: mode === 'execute',
    messageId: message.id,
    mode,
    openStream: mode === 'execute',
    slackUserId: slackUserIdForMessage(message),
    startedAtMs: nowMs(),
    threadId: thread.id
  }
}

const KNOWN_SLACK_WEBHOOK_EVENT_TYPES = new Set([
  'app_home_opened',
  'app_mention',
  'app_rate_limited',
  'assistant_thread_context_changed',
  'assistant_thread_started',
  'block_actions',
  'block_suggestion',
  'channel_created',
  'event_callback',
  'file_shared',
  'member_joined_channel',
  'member_left_channel',
  'message',
  'message_action',
  'reaction_added',
  'reaction_removed',
  'shortcut',
  'url_verification',
  'view_closed',
  'view_submission'
])

const SLACK_RETRY_NUM_PATTERN = /^\d{1,3}$/
const SLACK_RETRY_REASON_PATTERN = /^[a-z0-9_]{1,32}$/

async function readBoundedWebhookBody(
  request: Request,
  maxBytes: number
): Promise<string | null> {
  const contentLengthHeader = request.headers.get('content-length')
  if (contentLengthHeader !== null) {
    const contentLength = Number(contentLengthHeader)
    if (Number.isFinite(contentLength) && contentLength > maxBytes) {
      return null
    }
  }
  if (!request.body) return ''
  const reader = request.body.getReader()
  const chunks: Uint8Array[] = []
  let totalBytes = 0
  try {
    while (true) {
      const { done, value } = await reader.read()
      if (done) break
      if (!value || value.byteLength === 0) continue
      totalBytes += value.byteLength
      if (totalBytes > maxBytes) {
        await reader.cancel()
        return null
      }
      chunks.push(value)
    }
  } finally {
    reader.releaseLock()
  }
  const combined = new Uint8Array(totalBytes)
  let offset = 0
  for (const chunk of chunks) {
    combined.set(chunk, offset)
    offset += chunk.byteLength
  }
  return new TextDecoder().decode(combined)
}

function slackPayloadEventType(payload: Record<string, unknown> | null): string {
  if (!payload) return 'invalid_payload'
  const event = payload.event
  const rawType = isJsonObject(event) ? stringValue(event.type) : stringValue(payload.type)
  if (!rawType) return 'unknown'
  return KNOWN_SLACK_WEBHOOK_EVENT_TYPES.has(rawType) ? rawType : 'other'
}

function slackRetryLogFields(headers: Headers): JsonObject {
  const rawNum = stringValue(headers.get('x-slack-retry-num'))
  const rawReason = stringValue(headers.get('x-slack-retry-reason'))
  return {
    slack_retry_num: rawNum && SLACK_RETRY_NUM_PATTERN.test(rawNum) ? rawNum : undefined,
    slack_retry_reason: rawReason && SLACK_RETRY_REASON_PATTERN.test(rawReason) ? rawReason : undefined
  }
}

function socketRetryLogFields(envelope: SocketModeEnvelope): JsonObject {
  const rawNum = envelope.retryNum !== undefined ? String(envelope.retryNum) : undefined
  const rawReason = stringValue(envelope.retryReason)
  return {
    slack_retry_num: rawNum && SLACK_RETRY_NUM_PATTERN.test(rawNum) ? rawNum : undefined,
    slack_retry_reason: rawReason && SLACK_RETRY_REASON_PATTERN.test(rawReason) ? rawReason : undefined
  }
}

function slackChannelCreatedJoinInput(payload: Record<string, unknown> | null): {
  channelId: string
  channelName?: string
  eventId?: string
  teamId?: string
} | null {
  if (!payload || payload.type !== 'event_callback') return null
  const event = slackWebhookEvent(payload)
  if (!event || stringValue(event.type) !== 'channel_created') return null
  const channel = isJsonObject(event.channel) ? event.channel : undefined
  const channelId = stringValue(channel?.id) ?? stringValue(event.channel)
  if (!channelId) return null
  return {
    channelId,
    channelName: stringValue(channel?.name),
    eventId: stringValue(payload.event_id),
    teamId: slackEventTeamId(payload, event) || undefined
  }
}

function joinSlackChannelCreatedPayload(
  payload: Record<string, unknown> | null,
  options: SlackbotV2Options
): Promise<void> | null {
  const input = slackChannelCreatedJoinInput(payload)
  if (!input) return null

  return (async () => {
    const startedAtMs = nowMs()
    const fields = {
      channel_id: input.channelId,
      channel_name: input.channelName,
      slack_event_id: input.eventId,
      team_id: input.teamId
    }
    traceLog(options, 'slackbotv2_channel_created_join_started', undefined, fields)
    try {
      const result = await joinSlackChannel(input.channelId, options)
      traceLog(options, 'slackbotv2_channel_created_join_complete', undefined, {
        ...fields,
        already_joined: result.alreadyJoined,
        phase_ms: elapsedMs(startedAtMs)
      })
    } catch (error) {
      traceWarn(options, 'slackbotv2_channel_created_join_failed', undefined, {
        ...fields,
        error: errorMessage(error),
        phase_ms: elapsedMs(startedAtMs)
      })
    }
  })()
}

async function joinSlackChannel(
  channelId: string,
  options: SlackbotV2Options
): Promise<{ alreadyJoined: boolean }> {
  const fetchFn = options.fetch ?? fetch
  const timeoutFetch = Object.assign(
    (input: RequestInfo | URL, init?: RequestInit) =>
      fetchWithTimeout(
        fetchFn,
        input,
        init ?? {},
        slackApiTimeoutMs(options),
        'Slack API conversations.join'
      ),
    { preconnect: fetch.preconnect }
  )
  const payload = await callSlackApi(
    'conversations.join',
    { channel: channelId },
    {
      apiUrl: options.slackApiUrl,
      fetch: timeoutFetch,
      token: options.botToken
    }
  )
  const alreadyJoined =
    stringValue(payload.warning) === 'already_in_channel'
    || payload.response_metadata?.warnings?.includes('already_in_channel') === true
  assertSlackOk('conversations.join', payload)
  return { alreadyJoined }
}

function slackBlockActionPayload(event: ActionEvent): SlackbotV2BlockActionPayload {
  const raw = isJsonObject(event.raw) ? event.raw : {}
  const action = Array.isArray(raw.actions)
    ? raw.actions.find(value => isJsonObject(value) && value.action_id === event.actionId)
    : undefined
  const rawAction = isJsonObject(action) ? action : {}
  const team = isJsonObject(raw.team) ? raw.team : {}
  const user = isJsonObject(raw.user) ? raw.user : {}
  const channel = isJsonObject(raw.channel) ? raw.channel : {}
  const message = isJsonObject(raw.message) ? raw.message : {}
  const container = isJsonObject(raw.container) ? raw.container : {}
  const messageTs = stringValue(message.ts) ?? stringValue(container.message_ts)
  const messageId = event.messageId.startsWith('ephemeral:') ? (messageTs ?? '') : event.messageId
  return removeUndefinedValues({
    ...(event.actionId.startsWith(WORKFLOW_ACTION_PREFIX) && Array.isArray(message.blocks)
      ? { workflow_message: { text: stringValue(message.text) ?? '', blocks: message.blocks } }
      : {}),
    action_id: event.actionId,
    action_ts: stringValue(rawAction.action_ts),
    block_id: stringValue(rawAction.block_id),
    channel_id: stringValue(channel.id) ?? stringValue(container.channel_id),
    message_id: messageId,
    message_ts: messageTs,
    team_id: stringValue(team.id) ?? stringValue(user.team_id),
    thread_id: event.threadId,
    thread_ts: stringValue(message.thread_ts) ?? stringValue(container.thread_ts) ?? messageTs,
    type: 'block_actions',
    user_id: event.user.userId,
    user_name: event.user.userName,
    value: event.value
  }) as SlackbotV2BlockActionPayload
}

function slackBlockActionDedupeKey(payload: SlackbotV2BlockActionPayload): string | undefined {
  if (!payload.action_ts) return undefined
  return [
    'slackbotv2:block-action',
    payload.team_id,
    payload.channel_id,
    payload.message_ts,
    payload.user_id,
    payload.action_id,
    payload.action_ts
  ].join(':')
}

function removeUndefinedValues<T extends Record<string, unknown>>(value: T): Partial<T> {
  return Object.fromEntries(
    Object.entries(value).filter(([, item]) => item !== undefined)
  ) as Partial<T>
}

function recordForward(
  mode: SlackbotV2MessageMode,
  outcome: string,
  startedAtMs: number
): void {
  slackbotMetrics.forwardMessages.inc({ mode, outcome })
  slackbotMetrics.forwardDuration.observe({ mode, outcome }, observeSeconds(startedAtMs))
}

/**
 * Whether the thread's active state still belongs to this turn rather than a
 * newer one. A turn is named by the message that started it, recorded when
 * the handoff marks the thread active, so a newer turn is recognized even
 * before it commits its render obligation. State written before that field
 * existed falls back to the obligation's execution.
 */
function ownsThreadExecution(
  state: SlackbotV2ThreadState,
  turn: { executionId?: string; messageId: string }
): boolean {
  if (state.activeTurnMessageId) return state.activeTurnMessageId === turn.messageId
  const current = state.renderObligation?.executionId
  return current === undefined || turn.executionId === undefined || current === turn.executionId
}

function recordRenderAttempt(source: string, outcome: string, startedAtMs: number): void {
  slackbotMetrics.renderAttempts.inc({ outcome, source })
  slackbotMetrics.renderAttemptDuration.observe({ outcome, source }, observeSeconds(startedAtMs))
  slackbotMetrics.sessionDelivery.inc({ delivery_status: deliveryStatusForRenderOutcome(outcome) })
  if (outcome === 'complete' || outcome === 'fallback' || outcome === 'answer_visible') {
    slackbotMetrics.lastSuccessfulRenderTimestamp.set(
      { source },
      Math.floor(Date.now() / 1000)
    )
  }
}

function deliveryStatusForRenderOutcome(outcome: string): string {
  switch (outcome) {
    case 'complete':
      return 'streamed'
    case 'fallback':
      return 'fallback_sent'
    case 'answer_visible':
      return 'answer_visible'
    case 'retry':
      return 'deferred'
    case 'stream_error_rendered':
      return 'error_visible'
    case 'size_limit_no_replacement':
      return 'failed_size_limit'
    default:
      return 'failed'
  }
}

function recordRecoveryScan(
  outcome: string,
  startedAtMs: number,
  counts: { deferred: number; indexedThreads: number; pending: number }
): void {
  slackbotMetrics.renderRecoveryScans.inc({ outcome })
  slackbotMetrics.renderRecoveryScanDuration.observe({ outcome }, observeSeconds(startedAtMs))
  slackbotMetrics.renderRecoveryObligations.set(
    { state: 'indexed_threads' },
    counts.indexedThreads
  )
  slackbotMetrics.renderRecoveryObligations.set({ state: 'pending' }, counts.pending)
  slackbotMetrics.renderRecoveryObligations.set({ state: 'deferred' }, counts.deferred)
}

function recordRecoveryThreadEvent(event: string): void {
  slackbotMetrics.renderRecoveryThreadEvents.inc({ event })
}

function recordFallback(outcome: string, startedAtMs: number): void {
  slackbotMetrics.renderFallbacks.inc({ outcome })
  slackbotMetrics.renderFallbackDuration.observe({ outcome }, observeSeconds(startedAtMs))
  if (outcome === 'complete') {
    slackbotMetrics.lastSuccessfulRenderTimestamp.set(
      { source: 'fallback' },
      Math.floor(Date.now() / 1000)
    )
  }
}

function createDefaultState(options: SlackbotV2Options, logger: Logger): StateAdapter {
  const stateLogger = logger.child('postgres-state')
  // Own the pool so we can attach an error handler. pg.Pool emits 'error' for
  // idle clients whose connection drops (Postgres restart, or a transient blip
  // while the pod's network is still being programmed at startup). With no
  // listener, node-postgres rethrows it as an uncaught exception and the process
  // crashes/spews. Logging and swallowing lets the pool reconnect on the next query.
  const pool =
    options.postgresPool ??
    (() => {
      const owned = new pg.Pool({ connectionString: options.postgresUrl })
      owned.on('error', error => {
        stateLogger.warn('postgres pool error', { error: errorMessage(error) })
      })
      return owned
    })()
  return createPostgresState({
    client: pool,
    keyPrefix: options.stateKeyPrefix ?? 'centaur-slackbotv2',
    logger: stateLogger
  })
}

function healthResponse(
  c: Context,
  stateConnectionStatus: StateConnectionStatus,
  socketController?: SocketModeController
): Response {
  const socketHealthy = !socketController || socketController.isHealthy()
  const socketFields = socketController
    ? { socket_mode_connected: socketController.isConnected() }
    : {}
  if (stateConnectionStatus.connected && socketHealthy) {
    return c.json({
      ok: true,
      service: 'slackbotv2',
      database_connected: true,
      ...socketFields
    })
  }
  return c.json(
    {
      ok: false,
      service: 'slackbotv2',
      database_connected: stateConnectionStatus.connected,
      ...(stateConnectionStatus.connected
        ? {}
        : {
            database_status: 'connecting',
            database_connect_attempts: stateConnectionStatus.attempts
          }),
      ...socketFields
    },
    503
  )
}

/**
 * Blocks until the state backend accepts a connection, retrying with exponential
 * backoff. The first DB connection fires within milliseconds of process start and
 * can lose a race with the pod's network programming (a one-off ECONNREFUSED).
 * Retrying instead of throwing absorbs that race; the first successful connect
 * also flips the adapter's `connected` flag, so the message path comes alive too.
 */
async function ensureStateConnected(
  state: StateAdapter,
  options: SlackbotV2Options,
  status: StateConnectionStatus
): Promise<void> {
  for (let attempt = 0; ; attempt++) {
    status.attempts = attempt + 1
    try {
      await state.connect()
      status.connected = true
      status.lastError = undefined
      if (attempt > 0) {
        traceLog(options, 'slackbotv2_postgres_connected', undefined, { attempts: attempt + 1 })
      }
      return
    } catch (error) {
      status.connected = false
      status.lastError = errorMessage(error)
      const delayMs = Math.min(
        POSTGRES_CONNECT_INITIAL_DELAY_MS * 2 ** attempt,
        POSTGRES_CONNECT_MAX_DELAY_MS
      )
      traceLog(options, 'slackbotv2_postgres_connect_retry', undefined, {
        attempt: attempt + 1,
        delay_ms: delayMs,
        error: status.lastError
      })
      await sleep(delayMs)
    }
  }
}

type SyncThreadMessageInput = {
  initialAssistantStatus?: Promise<boolean>
  initialAssistantStatusRequested?: boolean
  initialAssistantStatusVisible?: boolean
  mode: SlackbotV2MessageMode
  options: SlackbotV2Options
  /** An unmentioned message the proactive classifier accepted; it steers like a mention. */
  proactive?: boolean
  /** The operator rule this message matched, to tell the agent how to respond. */
  proactiveRule?: ProactivityRule
  /** Number of in-process retries already spent on this message's handoff. */
  retryAttempt?: number
  /** Resolved once per local handoff chain so retryable failures stay idempotent. */
  resolvedMessageOverrides?: Awaited<ReturnType<typeof messageOverridesForText>>
  state: StateAdapter
  steeringReactionAck?: SteeringReactionAck
  steeringReactions: SteeringReactionController
  /** Set when running a queued pending turn (see runPendingTurns). */
  pendingTurn?: boolean
  /** Set by scheduleHandoffRetry once a pending turn's retry is being recorded. */
  pendingRetryRecorded?: Promise<void>
}

type PendingTurnRunner = {
  options: SlackbotV2Options
  state: StateAdapter
  steeringReactions: SteeringReactionController
}

/**
 * api-rs guarantees no harness saw a steer with these statuses. A message
 * that expects a reply then needs a turn of its own. `delivery_unknown` is
 * excluded: the harness may already have it, and a new turn could answer it
 * twice.
 */
function steerNeedsOwnTurn(steering: SlackbotV2AppendSteering | undefined): boolean {
  return steering?.status === 'no_active_execution' || steering?.status === 'not_delivered'
}

function pendingTurnFor(message: ChatMessage, input: SyncThreadMessageInput): SlackbotV2PendingTurn {
  return {
    message: message.toJSON(),
    ...(input.proactive ? { proactive: true } : {}),
    ...(input.proactiveRule ? { proactiveRuleName: input.proactiveRule.name } : {}),
    queuedAt: Date.now()
  }
}

function chatMessageFromPendingTurn(
  turn: SlackbotV2PendingTurn,
  options: SlackbotV2Options
): ChatMessage {
  const message = ChatSdkMessage.fromJSON(turn.message as SerializedMessage)
  // Serialization drops the byte loaders; Slack files reload from their URL.
  for (const attachment of message.attachments) {
    const url = attachment.fetchMetadata?.url ?? attachment.url
    if (!attachment.fetchData && url) attachment.fetchData = () => fetchSlackFile(options, url)
  }
  return message
}

/**
 * Pending turns live outside thread state: Chat SDK's setState is a
 * read-merge-write, so concurrent enqueues and removals there could drop one
 * another. The list append is atomic, and a turn is retired by setting its
 * own done key rather than rewriting the list.
 */
function pendingTurnsKey(threadId: string): string {
  return `slackbotv2:pending-turns:${threadId}`
}

function pendingTurnDoneKey(threadId: string, messageId: string): string {
  return `slackbotv2:pending-turn:done:${threadId}:${messageId}`
}

async function enqueuePendingTurn(
  thread: Thread<SlackbotV2ThreadState>,
  message: ChatMessage,
  input: SyncThreadMessageInput,
  trace: SlackbotV2Trace
): Promise<void> {
  const key = pendingTurnsKey(thread.id)
  const entries = await input.state.getList<SlackbotV2PendingTurn>(key)
  // A handoff retry of the same message must not take a second slot.
  if (entries.some(turn => turn?.message?.id === message.id)) return
  if (entries.length >= PENDING_TURN_MAX) {
    traceWarn(input.options, 'slackbotv2_pending_turn_queue_full', trace, {
      dropped_message_id: entries[0]?.message?.id,
      max_entries: PENDING_TURN_MAX
    })
  }
  await input.state.appendToList(key, pendingTurnFor(message, input), {
    maxLength: PENDING_TURN_MAX,
    ttlMs: PENDING_TURN_TTL_MS
  })
  // Index the thread so the startup recovery sweep finds the queue.
  await indexRenderObligation(input.state, { options: input.options, threadId: thread.id, trace })
}

/** Queued turns not yet retired, oldest first, one per message. */
async function listPendingTurns(
  state: StateAdapter,
  threadId: string
): Promise<SlackbotV2PendingTurn[]> {
  const seen = new Set<string>()
  const turns: SlackbotV2PendingTurn[] = []
  for (const turn of await state.getList<SlackbotV2PendingTurn>(pendingTurnsKey(threadId))) {
    const id = turn?.message?.id
    if (!id || seen.has(id)) continue
    seen.add(id)
    if (await state.get(pendingTurnDoneKey(threadId, id))) continue
    turns.push(turn)
  }
  return turns
}

async function retirePendingTurn(
  state: StateAdapter,
  threadId: string,
  messageId: string
): Promise<void> {
  await state.set(pendingTurnDoneKey(threadId, messageId), true, PENDING_TURN_TTL_MS)
}

/**
 * A pending turn's retry budget and backoff, kept per message so that every
 * trigger (a render, the sweep, a restart) honours them, not only the timer.
 */
type PendingTurnRetry = { attempt: number; notBefore: number }

function pendingTurnRetryKey(threadId: string, messageId: string): string {
  return `slackbotv2:pending-turn:retry:${threadId}:${messageId}`
}

/**
 * Starts queued pending turns once the thread is idle. A message is queued
 * when it was appended while the thread looked active but api-rs had no
 * execution to steer: the turn ended (turn.completed) before its render
 * finalized. Any replica runs the queue: from a render's finalization, from
 * the append when the thread is already idle, or from the recovery sweep.
 */
function schedulePendingTurns(
  thread: Thread<SlackbotV2ThreadState>,
  runner: PendingTurnRunner,
  trace?: SlackbotV2Trace
): void {
  backgroundWaitUntil(
    (async () => {
      // A claim left by a crashed holder lapses after its TTL; outwait it.
      for (let attempt = 0; attempt < PENDING_TURN_BLOCKED_RETRIES; attempt++) {
        if ((await runPendingTurns(thread, runner, trace)) !== 'blocked') return
        await sleep(PROACTIVE_CLAIM_TTL_MS)
      }
      traceWarn(runner.options, 'slackbotv2_pending_turn_blocked', trace, { thread_id: thread.id })
    })().catch(error => {
      traceWarn(runner.options, 'slackbotv2_pending_turn_failed', trace, {
        error: errorMessage(error),
        thread_id: thread.id
      })
    })
  )
}

/**
 * What keeps the queue from starting a turn, if anything: `obligated` is an
 * undelivered answer whose render obligation survives a failed render after
 * activeExecution cleared, and `idle` is a live turn or handoff already
 * scheduled to finalize and run the queue.
 */
async function pendingTurnBlocker(
  thread: Thread<SlackbotV2ThreadState>
): Promise<'idle' | 'obligated' | undefined> {
  const current = await thread.state
  if (current?.activeExecution === true) return 'idle'
  if (current?.renderObligation) return 'obligated'
  return undefined
}

/**
 * Resolves to `blocked` when another holder kept the turn claim past the
 * wait, `waiting` when the next turn's retry backoff has not elapsed,
 * `obligated` when an outstanding render obligation owns the thread (all
 * three still need a run), and `idle` otherwise.
 */
async function runPendingTurns(
  thread: Thread<SlackbotV2ThreadState>,
  runner: PendingTurnRunner,
  trace?: SlackbotV2Trace
): Promise<'blocked' | 'idle' | 'obligated' | 'waiting'> {
  const { options, state } = runner
  if ((await listPendingTurns(state, thread.id)).length === 0) return 'idle'
  // Starting a turn now would replace the obligation and lose recovery for
  // the earlier answer; finalizing it schedules the queue again.
  const blocked = await pendingTurnBlocker(thread)
  if (blocked) return blocked
  const claim = await claimThreadTurn(thread, state)
  if (!claim) {
    traceWarn(options, 'slackbotv2_pending_turn_claim_timeout', trace, { thread_id: thread.id })
    return 'blocked'
  }
  try {
    // Without the claim the thread went active: that turn's render runs the queue.
    if (!claim.claimed) return 'idle'
    const maxAgeMs =
      options.renderRecoveryMaxObligationAgeMs ?? RENDER_RECOVERY_MAX_OBLIGATION_AGE_MS
    while (true) {
      const blocker = await pendingTurnBlocker(thread)
      if (blocker) return blocker
      const [next] = await listPendingTurns(state, thread.id)
      if (!next) return 'idle'
      const retry = await state.get<PendingTurnRetry>(pendingTurnRetryKey(thread.id, next.message.id))
      // Its retry timer runs it; after a restart, the recovery sweep does.
      if (retry && retry.notBefore > Date.now()) return 'waiting'
      const fields = {
        message_id: next.message.id,
        queued_ms: Date.now() - next.queuedAt,
        retry_attempt: retry?.attempt ?? 0,
        thread_id: thread.id
      }
      if (Date.now() - next.queuedAt > maxAgeMs) {
        traceWarn(options, 'slackbotv2_pending_turn_stale_dropped', trace, fields)
        await retirePendingTurn(state, thread.id, next.message.id)
        continue
      }
      const message = chatMessageFromPendingTurn(next, options)
      const proactiveRule = next.proactiveRuleName
        ? resolveProactivityRules(options.proactivity?.rules, thread.id)
          ?.find(rule => rule.name === next.proactiveRuleName)
        : undefined
      traceLog(options, 'slackbotv2_pending_turn_starting', trace, fields)
      // Show the status as a mention's handoff does, keeping the promise so
      // that every early exit (admission denied, stop, retry) can clear it.
      const statusTrace = createHandoffTrace(thread, message, 'execute')
      const initialAssistantStatus = setInitialAssistantStatus(thread, options, statusTrace)
      backgroundWaitUntil(initialAssistantStatus.then(() => undefined).catch(() => undefined))
      const turnInput: SyncThreadMessageInput = {
        initialAssistantStatus,
        initialAssistantStatusRequested: true,
        initialAssistantStatusVisible: false,
        mode: 'execute',
        options,
        pendingTurn: true,
        proactive: next.proactive,
        proactiveRule,
        retryAttempt: retry?.attempt,
        state,
        steeringReactions: runner.steeringReactions
      }
      let outcome: SyncOutcome
      try {
        outcome = await syncThreadMessageToSession(thread, message, turnInput)
        await turnInput.pendingRetryRecorded
      } catch (error) {
        // Not a deferral: stay queued for the next trigger (a render, the
        // sweep, a restart) instead of retiring an unanswered message. The
        // trigger is not immediate, so a persistent failure cannot spin.
        traceWarn(options, 'slackbotv2_pending_turn_handoff_failed', trace, {
          ...fields,
          error: errorMessage(error)
        })
        return 'idle'
      }
      // Retire only on an explicit, non-deferred return: a crash leaves the
      // turn queued for the recovery sweep, and the execute idempotency key
      // keeps a rerun from starting it twice.
      // Deferred: the thread went active, or a retry runs the queue later.
      if (outcome === 'deferred') return 'idle'
      await retirePendingTurn(state, thread.id, next.message.id)
    }
  } finally {
    await claim.release()
  }
}

/** `deferred`: a pending turn stays queued (the thread went active, or a retry is due). */
type SyncOutcome = 'deferred' | undefined

/**
 * Schedules an in-process retry of a Slack→session handoff after a retryable
 * session API failure. Slack's own webhook redelivery cannot drive retries:
 * Slack times deliveries out after ~3s, so its redelivery races the
 * still-running original attempt, is deduped by the chat SDK, and is
 * acknowledged before the original attempt fails. Retrying locally keeps the
 * dedupe intact and never depends on Slack redelivering.
 *
 * Returns false when the retry budget is exhausted; the caller then surfaces
 * the failure instead of retrying.
 */
function scheduleHandoffRetry(
  thread: Thread<SlackbotV2ThreadState>,
  message: ChatMessage,
  input: SyncThreadMessageInput,
  error: unknown,
  trace: SlackbotV2Trace
): boolean {
  const delays = input.options.handoffRetryDelaysMs ?? HANDOFF_RETRY_DELAYS_MS
  const attempt = input.retryAttempt ?? 0
  if (attempt >= delays.length) return false
  const delayMs = delays[attempt] ?? 0
  slackbotMetrics.handoffRetries.inc({ outcome: 'scheduled' })
  traceLog(input.options, 'slackbotv2_handoff_retry_scheduled', trace, {
    attempt: attempt + 1,
    delay_ms: delayMs,
    error: errorMessage(error),
    max_attempts: delays.length,
    pending_turn: input.pendingTurn === true
  })
  if (input.pendingTurn) {
    // The turn stays queued, and the retry runs through the queue so it
    // holds the turn claim. Its budget and backoff are stored with the
    // message (before the runner lets go of the claim), so a restart or
    // another trigger honours them too.
    finishSteeringReaction(input, trace)
    const retry: PendingTurnRetry = { attempt: attempt + 1, notBefore: Date.now() + delayMs }
    input.pendingRetryRecorded = input.state
      .set(pendingTurnRetryKey(thread.id, message.id), retry, PENDING_TURN_TTL_MS)
      .then(() => {
        backgroundWaitUntil(sleep(delayMs).then(() => schedulePendingTurns(thread, input, trace)))
      })
    return true
  }
  backgroundWaitUntil(
    (async () => {
      await sleep(delayMs)
      await syncThreadMessageToSession(thread, message, { ...input, retryAttempt: attempt + 1 })
    })().catch(async retryError => {
      traceWarn(input.options, 'slackbotv2_handoff_retry_failed', trace, {
        attempt: attempt + 1,
        error: errorMessage(retryError)
      })
      finishSteeringReaction(input, trace)
      // A retry chain that dies outside the normal failure paths (which clear
      // the status themselves) must not leave "Thinking..." stuck on the thread.
      if (input.mode === 'execute' && input.initialAssistantStatusRequested) {
        try {
          await setAssistantStatus(thread, '', input.options, trace)
        } catch {
          // Best-effort; the original failure is already logged.
        }
      }
    })
  )
  return true
}

function finishSteeringReaction(
  input: SyncThreadMessageInput,
  trace?: SlackbotV2Trace
): void {
  const ack = input.steeringReactionAck
  if (!ack) return
  input.steeringReactionAck = undefined
  backgroundWaitUntil(input.steeringReactions.complete(ack, trace))
}

/**
 * Persists a Slack thread update into the session API. In execute mode the create/append/execute
 * handoff completes before Slack is acknowledged; SSE rendering continues in background.
 */
async function syncThreadMessageToSession(
  thread: Thread<SlackbotV2ThreadState>,
  message: ChatMessage,
  input: SyncThreadMessageInput
): Promise<SyncOutcome> {
  const traceStartedAtMs = nowMs()
  const state = (await thread.state) ?? {}
  const messageIds = new Set(state.forwardedMessageIds ?? [])
  const executedMessageIds = new Set(state.executedMessageIds ?? [])
  const shouldStartExecution =
    input.mode === 'execute' && state.activeExecution !== true && !executedMessageIds.has(message.id)
  const shouldRefreshThreadContext = shouldStartExecution && isSlackThreadReply(message)
  const shouldIncludeContext =
    shouldStartExecution && (state.historyForwarded !== true || shouldRefreshThreadContext)
  const isDuplicateIncrementalMessage =
    messageIds.has(message.id) && !shouldStartExecution && !shouldIncludeContext
  const trace: SlackbotV2Trace = {
    includeContext: shouldIncludeContext,
    messageId: message.id,
    mode: input.mode,
    openStream: shouldStartExecution,
    slackUserId: slackUserIdForMessage(message),
    startedAtMs: traceStartedAtMs,
    threadId: thread.id
  }
  if (input.pendingTurn && !shouldStartExecution) {
    if (state.activeExecution === true && !executedMessageIds.has(message.id)) {
      // Another turn got the thread first; this one runs after it.
      traceLog(input.options, 'slackbotv2_pending_turn_deferred', trace)
      return 'deferred'
    }
    traceLog(input.options, 'slackbotv2_pending_turn_already_executed', trace)
    recordForward(input.mode, 'duplicate_skipped', traceStartedAtMs)
    return
  }
  if (isDuplicateIncrementalMessage) {
    traceLog(input.options, 'slackbotv2_forward_duplicate_skipped', trace)
    finishSteeringReaction(input, trace)
    if (input.initialAssistantStatusVisible && state.activeExecution !== true) {
      await setAssistantStatus(thread, '', input.options, trace)
    }
    recordForward(input.mode, 'duplicate_skipped', traceStartedAtMs)
    return
  }
  // A mute or newly multiplayer thread also catches proactive handoffs already
  // past the classifier, including in-process retries.
  if (input.proactive && proactiveMuted(state)) {
    traceLog(input.options, 'slackbotv2_forward_proactive_muted', trace)
    finishSteeringReaction(input, trace)
    if (input.initialAssistantStatusVisible && state.activeExecution !== true) {
      await setAssistantStatus(thread, '', input.options, trace)
    }
    recordForward(input.mode, 'muted', traceStartedAtMs)
    return
  }
  if (
    input.proactive
    && isSinglePlayerPolicy(input.options.proactivity)
    && await isProactiveMultiplayer(input.state, thread.id)
  ) {
    traceLog(input.options, 'slackbotv2_forward_proactive_multiplayer', trace)
    finishSteeringReaction(input, trace)
    if (input.initialAssistantStatusVisible && state.activeExecution !== true) {
      await setAssistantStatus(thread, '', input.options, trace)
    }
    recordForward(input.mode, 'multiplayer', traceStartedAtMs)
    return
  }
  traceLog(input.options, 'slackbotv2_forward_started', trace, {
    active_execution: state.activeExecution === true,
    history_forwarded: state.historyForwarded === true
  })
  const assistantStatusVisible = shouldStartExecution
    ? input.initialAssistantStatusVisible === true ||
      input.initialAssistantStatusRequested === true
    : false
  // Acknowledge the turn before slower serialization, context, and sandbox
  // startup; a handoff retry carries the same acknowledgement forward.
  if (shouldStartExecution && !input.steeringReactionAck) {
    input.steeringReactionAck = input.steeringReactions.begin(thread, message, 'ack', trace)
  }
  if (shouldStartExecution && input.initialAssistantStatusVisible === undefined) {
    backgroundWaitUntil(
      setInitialAssistantStatus(thread, input.options, trace)
        .then(() => undefined)
        .catch(() => undefined)
    )
  }
  if (
    !shouldStartExecution
    && input.initialAssistantStatusVisible
    && state.activeExecution !== true
  ) {
    await setAssistantStatus(thread, '', input.options, trace)
  }

  const serializeStartedAtMs = nowMs()
  const serializedMessage = await serializeMessage(message, input.options)
  // Inspect the original text before the strategy strips recognized flags.
  // This is the authority for whether a sticky thread selection may change.
  const explicitOverrides = extractMessageOverrides(serializedMessage.text)
  const messageOverrides =
    input.resolvedMessageOverrides ??
    (input.resolvedMessageOverrides = await messageOverridesForText(
      input.options,
      serializedMessage.text,
      trace
    ))
  if (messageOverrides.cleanedText !== undefined) {
    setMessageText(serializedMessage, messageOverrides.cleanedText)
  }
  let overrides = messageOverrides.overrides
  const selectionError = overrides.selectionError
  if (selectionError) {
    // A proactive reply was not addressed to the bot, so flag-like text in it
    // is discussion, not a command: never answer it with a selection error.
    if (input.proactive !== true) {
      await withSlackApiTimeout(input.options, 'post model selection error', () =>
        thread.post(selectionError))
    }
    if (shouldStartExecution && input.proactive !== true) {
      // Reject the explicit command instead of running it on an unintended model.
      finishSteeringReaction(input, trace)
      await setAssistantStatus(thread, '', input.options, trace)
      recordForward(input.mode, 'selection_rejected', traceStartedAtMs)
      return
    }
    // Otherwise deliver the message (proactive turn or steer of an active run)
    // without the invalid selection, so it is not lost from the session.
    overrides = overrides.personaId ? { personaId: overrides.personaId } : {}
  }
  const requestedStickyOverrides = preservePinnedPersona(
    state,
    stickyThreadOverrideUpdate(overrides)
  )
  // A pinned selection changes only for flags or a classifier selection that
  // actually names its target. The persona is handled separately by
  // preservePinnedPersona and never moves after the API persists it.
  const preserveStickyModelOverrides = Boolean(
    requestedStickyOverrides &&
      hasStickyModelOverride(requestedStickyOverrides) &&
      hasStickyModelOverride(state) &&
      !hasStickyModelOverride(explicitOverrides) &&
      !namesRequestedSelection(serializedMessage.text, overrides)
  )
  let stickyOverridesUpdate = preserveStickyModelOverrides
    ? personaOnlyStickyOverride(requestedStickyOverrides)
    : requestedStickyOverrides
  if (preserveStickyModelOverrides) {
    traceLog(input.options, 'slackbotv2_forward_sticky_overrides_preserved', trace, {
      pinned_harness_type: state.harnessType,
      requested_harness_type: requestedStickyOverrides?.harnessType
    })
  }
  // Naming a model outside a catalogued provider's models leaves that provider
  // (its own models arrive with their provider already set). Clear it rather
  // than naming a replacement: the harness owns the default-provider rule.
  if (stickyOverridesUpdate?.model && stickyOverridesUpdate.provider === undefined &&
    state.provider && configuredModels().some(model => model.provider === state.provider)) {
    stickyOverridesUpdate.provider = null
  }
  const effectiveOverrides = resolveStickyThreadOverrides(state, stickyOverridesUpdate)
  // The default response-metadata mode renders on the first assistant message
  // in a thread (the reply to the first message that starts an execution).
  const isFirstAssistantMessage = shouldStartExecution && executedMessageIds.size === 0
  // Channel default: below a per-thread flag, above the deployment default, and
  // (unlike it) ridden on the input line to take effect. harness/model/provider
  // are sticky (effectiveOverrides); reasoning is per-turn.
  const channelDefault = resolveChannelDefault(input.options.channelDefaults, thread.id)
  const selectedHarnessType =
    effectiveOverrides.harnessType ?? channelDefault?.harnessType ??
    input.options.defaultHarnessType ?? 'codex'
  const rawModelHarness = validateStrategyOverrides({
    model: stickyOverrideRaw(state, stickyOverridesUpdate, 'model') === null
      ? undefined : effectiveOverrides.model ?? channelDefault?.model
  }).harnessType
  const modelHarness =
    isMultiProviderHarness(selectedHarnessType) &&
    (rawModelHarness === 'codex' || rawModelHarness === 'claudecode' || rawModelHarness === 'nanocode')
      ? selectedHarnessType
      : rawModelHarness ?? selectedHarnessType
  if (!isHarnessEnabled(selectedHarnessType, input.options.enabledHarnesses) ||
    !isHarnessEnabled(modelHarness, input.options.enabledHarnesses)) {
    const fallbackHarness = input.options.defaultHarnessType ?? 'codex'
    stickyOverridesUpdate = {
      ...stickyOverridesUpdate,
      harnessType: fallbackHarness,
      model: null,
      provider: null
    }
    effectiveOverrides.harnessType = fallbackHarness
    effectiveOverrides.model = undefined
    effectiveOverrides.provider = undefined
    traceLog(input.options, 'slackbotv2_disabled_harness_reset', trace, {
      disabled_harness: selectedHarnessType,
      fallback_harness: fallbackHarness
    })
  }
  // Only explicit user/sticky selections override persona defaults or restart
  // existing threads; a channel default harness rides default_harness_type.
  const explicitHarnessType = effectiveOverrides.harnessType
  const defaultHarnessType = channelDefault?.harnessType ?? input.options.defaultHarnessType
  const effectiveHarnessType = explicitHarnessType ?? defaultHarnessType ?? 'codex'
  // A `null` sticky model/provider is a tombstone from a harness switch: honor
  // it, don't re-pair a stale channel default with the new harness. Only
  // `undefined` (never set) falls through to the channel default.
  const resolvedModel =
    stickyOverrideRaw(state, stickyOverridesUpdate, 'model') === null
      ? undefined
      : effectiveOverrides.model ?? channelDefault?.model
  const resolvedProvider =
    stickyOverrideRaw(state, stickyOverridesUpdate, 'provider') === null
      ? undefined
      : effectiveOverrides.provider ?? channelDefault?.provider
  // A `null` sticky persona means the session was created without one; it is
  // pinned, so a channel default added later must not apply.
  const resolvedPersonaId =
    stickyOverrideRaw(state, stickyOverridesUpdate, 'personaId') === null
      ? undefined
      : effectiveOverrides.personaId ?? channelDefault?.personaId
  // Where the persona sent on session creation came from, for tracing. A pinned
  // thread persona overrides any later flag (see preservePinnedPersona).
  const personaSource =
    resolvedPersonaId === undefined
      ? undefined
      : Object.prototype.hasOwnProperty.call(state, 'personaId')
        ? 'thread'
        : overrides.personaId
          ? 'flag'
          : 'channel'

  // Without an explicit override or channel default the harness runs its
  // configured default (CLAUDE_MODEL/CODEX_MODEL, else the baked harness
  // config); show and record that instead of dropping the model entirely.
  const effectiveModel =
    resolvedModel ??
    defaultModelForHarness(effectiveHarnessType, input.options.harnessDefaultModels)
  const requestedReasoning = overrides.reasoning ?? channelDefault?.reasoning
  const resolvedReasoning = reasoningForModel(
    effectiveHarnessType,
    effectiveModel,
    requestedReasoning,
    resolvedProvider
  )
  const effectiveReasoning = effectiveHarnessType === 'codex' &&
    findConfiguredModel(effectiveModel, resolvedProvider)
    ? resolvedReasoning
    : effectiveReasoningForHarness(
      effectiveHarnessType, resolvedReasoning, input.options.harnessDefaultReasoning
    )
  const responseMetadataMode = input.options.responseMetadataMode ?? 'first'
  const modelSelectionChanged = stickyOverridesUpdate &&
    (['model', 'provider', 'harnessType'] as const).some(key =>
      stickyOverridesUpdate?.[key] !== undefined && stickyOverridesUpdate?.[key] !== state[key])
  const includeResponseMetadata =
    responseMetadataMode === 'always' ||
    (responseMetadataMode === 'first' && (isFirstAssistantMessage || Boolean(modelSelectionChanged)))
  if (
    overrides.harnessType ||
    overrides.model ||
    overrides.personaId ||
    overrides.provider ||
    overrides.reasoning
  ) {
    traceLog(input.options, 'slackbotv2_forward_overrides_parsed', trace, {
      harness_type: overrides.harnessType,
      model: overrides.model,
      persona_id: overrides.personaId,
      provider: overrides.provider,
      reasoning: overrides.reasoning
    })
  }
  if (shouldStartExecution && personaSource) {
    traceLog(input.options, 'slackbotv2_forward_persona_resolved', trace, {
      persona_id: resolvedPersonaId,
      persona_source: personaSource
    })
  }
  traceLog(input.options, 'slackbotv2_forward_message_serialized', trace, {
    attachment_count: serializedMessage.attachments.length,
    raw_slack_attachment_count: serializedMessage.rawSlackAttachmentCount,
    raw_slack_block_count: serializedMessage.rawSlackBlockCount,
    slack_display_text_chars: slackMessagePromptText(serializedMessage).length,
    slack_text_source: serializedMessage.displayTextSource,
    phase_ms: elapsedMs(serializeStartedAtMs)
  })
  let context: SlackbotV2ApiMessage[] | undefined
  let contextDegraded = false

  if (shouldIncludeContext) {
    const contextStartedAtMs = nowMs()
    try {
      context = shouldRefreshThreadContext
        ? await withSlackApiTimeout(input.options, 'collect Slack thread context', () =>
            collectSlackThreadContext(input.options, message)
          )
        : await withSlackApiTimeout(input.options, 'collect initial thread context', () =>
            collectInitialContext(thread, message, input.options)
          )
    } catch (error) {
      contextDegraded = true
      context = [serializedMessage]
      traceWarn(input.options, 'slackbotv2_forward_context_degraded', trace, {
        error: errorMessage(error),
        phase_ms: elapsedMs(contextStartedAtMs)
      })
    }
    // collectInitialContext re-serializes the current message; mirror the
    // flag-stripped text on that copy too.
    for (const item of context) {
      if (item.id === serializedMessage.id) copyMessageTextFields(item, serializedMessage)
    }
    traceLog(input.options, 'slackbotv2_forward_context_collected', trace, {
      degraded: contextDegraded,
      message_count: context.length,
      phase_ms: elapsedMs(contextStartedAtMs)
    })
  } else {
    traceLog(input.options, 'slackbotv2_forward_context_skipped', trace, {
      message_count: 1
    })
  }

  let lastEventId = state.lastEventId ?? 0
  const renderLease: { release: (() => Promise<void>) | null } = { release: null }
  const candidateMessages = context ?? [serializedMessage]
  const messagesToAppend = candidateMessages.filter(item => !messageIds.has(item.id))

  if (
    state.activeExecution === true
    && (message.isMention === true || input.proactive === true)
    && messagesToAppend.some(item => item.id === message.id)
    && !input.steeringReactionAck
  ) {
    input.steeringReactionAck = input.steeringReactions.begin(thread, message, 'steering', trace)
  }

  // A rule's context rides only on the first turn it starts in this thread;
  // later turns have it in the session's context.
  let proactiveRule =
    shouldStartExecution
    && input.proactiveRule
    && !(state.proactiveRulesSent ?? []).includes(input.proactiveRule.name)
      ? input.proactiveRule
      : undefined
  // The generative UI note likewise rides only on the first execute turn of
  // the thread (or the first after the note changed); later turns have it in
  // the session's context, so it is not resent on every message.
  const pendingGenerativeUiNote = shouldStartExecution
    ? generativeUiNoteForTurn(input.options, serializedMessage)
    : undefined
  let generativeUiNote =
    pendingGenerativeUiNote
    && state.generativeUiNoteSent !== generativeUiNoteFingerprint(pendingGenerativeUiNote)
      ? pendingGenerativeUiNote
      : undefined
  const forwardInput: ForwardSessionInput = {
    afterEventId: lastEventId,
    executeContextMessages:
      shouldStartExecution && shouldIncludeContext ? candidateMessages : undefined,
    executeMessage: shouldStartExecution ? serializedMessage : undefined,
    // Sticky harness changes only apply when a message starts an execution;
    // restarting the thread out from under an active execution would kill it.
    harnessType: shouldStartExecution ? explicitHarnessType : undefined,
    defaultHarnessType: shouldStartExecution ? defaultHarnessType : undefined,
    metadataHarnessType: shouldStartExecution ? effectiveHarnessType : undefined,
    messages: messagesToAppend,
    model: shouldStartExecution ? resolvedModel : undefined,
    metadataModel: shouldStartExecution ? effectiveModel : undefined,
    personaId: shouldStartExecution ? resolvedPersonaId : undefined,
    proactiveContext: proactiveRule && proactiveRuleContext(proactiveRule),
    generativeUiNote,
    provider: shouldStartExecution ? resolvedProvider : undefined,
    reasoning: resolvedReasoning,
    onEventId: eventId => {
      lastEventId = Math.max(lastEventId, eventId)
    },
    openStream: false,
    threadId: thread.id,
    trace
  }

  // The previous harness's conversation state dies with its sandbox on a
  // restart, so re-feed the Slack thread transcript with this turn.
  const handleSessionRestarted = async (): Promise<void> => {
    let history = context
    let restartContextDegraded = contextDegraded
    if (!history) {
      const restartContextStartedAtMs = nowMs()
      try {
        history = await withSlackApiTimeout(
          input.options,
          'collect restart thread context',
          () => collectInitialContext(thread, message, input.options)
        )
      } catch (error) {
        restartContextDegraded = true
        history = [serializedMessage]
        traceWarn(input.options, 'slackbotv2_forward_restart_context_degraded', trace, {
          error: errorMessage(error),
          phase_ms: elapsedMs(restartContextStartedAtMs)
        })
      }
    }
    forwardInput.contextPreamble = harnessRestartPreamble(history, serializedMessage.id)
    // The restart preamble replays Slack messages only, so rule contexts the
    // old harness saw are gone: forget them and resend the current one.
    await thread.setState({ generativeUiNoteSent: null, proactiveRulesSent: [] })
    if (pendingGenerativeUiNote) {
      generativeUiNote = pendingGenerativeUiNote
      forwardInput.generativeUiNote = generativeUiNote
    }
    if (shouldStartExecution && input.proactiveRule) {
      proactiveRule = input.proactiveRule
      forwardInput.proactiveContext = proactiveRuleContext(proactiveRule)
    }
    traceLog(input.options, 'slackbotv2_forward_restart_context_built', trace, {
      degraded: restartContextDegraded,
      history_message_count: history.length,
      preamble_chars: forwardInput.contextPreamble?.length ?? 0
    })
  }

  // The steer outcome api-rs reported for this message, when it was meant to
  // steer the active turn.
  let steering: SlackbotV2AppendSteering | undefined
  let queuedPendingTurn = false
  const commitMessagesAppended = async (
    result: { steering?: SlackbotV2AppendSteering } = {}
  ): Promise<void> => {
    const steersThisMessage =
      !shouldStartExecution
      && input.mode === 'execute'
      && messagesToAppend.some(item => item.id === message.id)
    if (steersThisMessage) steering = result.steering
    queuedPendingTurn = steersThisMessage && steerNeedsOwnTurn(result.steering)
    const latest = (await thread.state) ?? {}
    const latestMessageIds = new Set(latest.forwardedMessageIds ?? [])
    for (const item of messagesToAppend) latestMessageIds.add(item.id)
    const steeringReactionAck = input.steeringReactionAck
    const holdSteeringReaction =
      steeringReactionAck !== undefined && latest.activeExecution === true
    // Queue the turn before marking the message forwarded, so no crash can
    // leave it forwarded yet unanswered.
    if (queuedPendingTurn) await enqueuePendingTurn(thread, message, input, trace)
    await thread.setState({
      ...(stickyOverridesUpdate ?? {}),
      forwardedMessageIds: Array.from(latestMessageIds).slice(-1000),
      historyForwarded: latest.historyForwarded || (shouldIncludeContext && !contextDegraded),
      lastEventId
    })
    if (holdSteeringReaction) {
      input.steeringReactions.hold(steeringReactionAck)
      input.steeringReactionAck = undefined
    }
    traceLog(input.options, 'slackbotv2_forward_messages_committed', trace, {
      appended_message_count: messagesToAppend.length,
      forwarded_message_count: Math.min(latestMessageIds.size, 1000)
    })
  }

  const commitExecutionStarted = async (
    execution: SlackbotV2ExecuteSessionResponse
  ): Promise<void> => {
    const latest = (await thread.state) ?? {}
    const latestExecutedMessageIds = new Set(latest.executedMessageIds ?? [])
    latestExecutedMessageIds.add(serializedMessage.id)
    const steeringReactionAck = input.steeringReactionAck
    forwardInput.executionId = execution.execution_id
    if (stopRequestedFor(latest, message)) {
      // The stop landed while execute was in flight. Interrupt in the
      // background; the live render shows the interrupted result.
      traceLog(input.options, 'slackbotv2_forward_stop_requested_during_execute', trace, {
        execution_id: execution.execution_id
      })
      backgroundWaitUntil(
        interruptSessionExecution(input.options, thread.id, 'Interrupted from Slack').catch(error => {
          traceWarn(input.options, 'slackbotv2_forward_stop_interrupt_failed', trace, {
            error: errorMessage(error),
            execution_id: execution.execution_id
          })
        })
      )
    }
    // Take the render lease before the obligation becomes visible so a
    // concurrent recovery sweep never claims it while this process is about
    // to render it live.
    try {
      renderLease.release = await acquireRenderLease(input.state, thread.id)
    } catch (error) {
      traceLog(input.options, 'slackbotv2_render_lease_acquire_failed', trace, {
        error: errorMessage(error)
      })
    }
    await thread.setState({
      ...(stickyOverridesUpdate ?? {}),
      activeExecution: true,
      activeTurnMessageId: serializedMessage.id,
      executedMessageIds: Array.from(latestExecutedMessageIds).slice(-1000),
      lastEventId,
      ...(generativeUiNote
        ? { generativeUiNoteSent: generativeUiNoteFingerprint(generativeUiNote) }
        : {}),
      ...(proactiveRule
        ? {
            proactiveRulesSent: Array.from(
              new Set([...(latest.proactiveRulesSent ?? []), proactiveRule.name])
            )
          }
        : {}),
      renderObligation: {
        afterEventId: lastEventId,
        executionId: execution.execution_id,
        message: serializedMessage
      }
    })
    if (steeringReactionAck) {
      input.steeringReactions.hold(steeringReactionAck)
      input.steeringReactionAck = undefined
    }
    await indexRenderObligation(input.state, {
      options: input.options,
      threadId: thread.id,
      trace
    })
    traceLog(input.options, 'slackbotv2_forward_execution_committed', trace, {
      execution_id: execution.execution_id,
      executed_message_count: Math.min(latestExecutedMessageIds.size, 1000)
    })
  }

  if (!shouldStartExecution) {
    try {
      if (messagesToAppend.length > 0) {
        await forwardToSessionApi(input.options, forwardInput, {
          onMessagesAppended: commitMessagesAppended
        })
      }
    } catch (error) {
      if (isSessionPrincipalAdmissionDenied(error)) {
        finishSteeringReaction(input, trace)
        traceLog(input.options, 'slackbotv2_session_admission_denied', trace)
        recordForward(input.mode, 'admission_denied', traceStartedAtMs)
        return
      }
      if (isRetryableSessionApiError(error)) {
        if (scheduleHandoffRetry(thread, message, input, error, trace)) {
          recordForward(input.mode, 'retry_scheduled', traceStartedAtMs)
          return input.pendingTurn ? 'deferred' : undefined
        }
        slackbotMetrics.handoffRetries.inc({ outcome: 'exhausted' })
        traceWarn(input.options, 'slackbotv2_handoff_retry_exhausted', trace, {
          error: errorMessage(error)
        })
      }
      finishSteeringReaction(input, trace)
      recordForward(input.mode, 'error', traceStartedAtMs)
      throw error
    }
    if (steering && steering.status !== 'delivered') {
      traceWarn(input.options, 'slackbotv2_steer_undelivered', trace, {
        pending_turn_queued: queuedPendingTurn,
        steering_execution_id: steering.execution_id,
        steering_status: steering.status
      })
    }
    // The thread may already be idle, with no render left to run the queue.
    if (queuedPendingTurn) schedulePendingTurns(thread, input, trace)
    finishSteeringReaction(input, trace)
    traceLog(input.options, 'slackbotv2_forward_complete', trace)
    recordForward(input.mode, 'complete', traceStartedAtMs)
    if (input.retryAttempt) slackbotMetrics.handoffRetries.inc({ outcome: 'succeeded' })
    return
  }

  let responseContextParams: Parameters<typeof buildSlackResponseContextBlock>[0] | undefined
  let stoppedBeforeExecute = false
  try {
    await thread.setState({ activeExecution: true, activeTurnMessageId: serializedMessage.id })
    traceLog(input.options, 'slackbotv2_forward_active_execution_marked', trace)
    await forwardToSessionApi(input.options, forwardInput, {
      shouldExecute: async () => {
        const latest = (await thread.state) ?? {}
        stoppedBeforeExecute = stopRequestedFor(latest, message)
          || (input.proactive === true && proactiveMuted(latest))
        return !stoppedBeforeExecute
      },
      onExecutionStarted: async execution => {
        // Prefer the effective model/reasoning reported by the API/brain over
        // pre-execution estimates (e.g. principal default bots or brain defaults).
        if (responseContextParams && (execution.model || execution.reasoning)) {
          const execModel = execution.model?.trim() || undefined
          const execReasoning = execution.reasoning?.trim() || undefined
          responseContextParams = {
            ...responseContextParams,
            model: execModel ?? responseContextParams.model,
            reasoning: execReasoning ?? responseContextParams.reasoning,
            provider:
              execModel && execModel !== responseContextParams.model
                ? undefined
                : responseContextParams.provider
          }
        }
        await commitExecutionStarted(execution)
      },
      onMessagesAppended: commitMessagesAppended,
      onSessionCreated: async outcome => {
        const fallbackNotice = personaFallbackNotice(
          outcome.unavailableRequestedPersonaId,
          outcome.personaId
        )
        if (outcome.personaId !== undefined) {
          const requestedPersonaId = forwardInput.personaId
          stickyOverridesUpdate = {
            ...(stickyOverridesUpdate ?? {}),
            personaId: outcome.personaId
          }
          forwardInput.personaId = outcome.personaId ?? undefined
          if (requestedPersonaId !== undefined && outcome.personaId !== requestedPersonaId) {
            traceLog(input.options, 'slackbotv2_session_persona_reconciled', trace, {
              requested_persona_id: requestedPersonaId,
              requested_persona_source: personaSource,
              resolved_persona_id: outcome.personaId,
              unavailable_requested_persona_id: outcome.unavailableRequestedPersonaId
            })
          }
        }
        const harnessType = outcome.harnessType ?? effectiveHarnessType
        forwardInput.metadataHarnessType = harnessType
        // A persona- or bot-pinned model overrides any model or provider selection.
        const personaModel = outcome.personaModel
        let model = effectiveModel
        let reasoning = effectiveReasoning
        if (harnessType !== effectiveHarnessType || personaModel) {
          model =
            personaModel ??
            resolvedModel ??
            defaultModelForHarness(harnessType, input.options.harnessDefaultModels)
          // Validate the raw request: resolvedReasoning was filtered against
          // the model expected before the session resolved.
          const provider = personaModel ? undefined : resolvedProvider
          const modelReasoning = reasoningForModel(harnessType, model, requestedReasoning, provider)
          reasoning = harnessType === 'codex' && findConfiguredModel(model, provider)
            ? modelReasoning
            : effectiveReasoningForHarness(
              harnessType, modelReasoning, input.options.harnessDefaultReasoning
            )
          forwardInput.metadataModel = model
          forwardInput.reasoning = modelReasoning
          if (personaModel) {
            // The API ignores model and provider selections on a pinned thread;
            // don't send them, so a rejected pin isn't blamed on a sticky model.
            forwardInput.model = undefined
            forwardInput.provider = undefined
          }
          traceLog(input.options, 'slackbotv2_session_harness_resolved', trace, {
            persona_model: personaModel,
            requested_harness_type: effectiveHarnessType,
            resolved_harness_type: harnessType
          })
        }
        responseContextParams = {
          harnessType,
          metadataEnabled: includeResponseMetadata,
          provider: personaModel ? undefined : resolvedProvider,
          model,
          notice: fallbackNotice,
          reasoning,
          serviceTier:
            input.options.responseServiceTierEnabled === true && (personaModel || !resolvedProvider || resolvedProvider === 'openai')
              ? defaultServiceTierForHarness(harnessType)
              : undefined
        }
      },
      onSessionRestarted: handleSessionRestarted
    })
    finishSteeringReaction(input, trace)
    if (stoppedBeforeExecute) {
      const latest = (await thread.state) ?? {}
      const latestExecutedMessageIds = new Set(latest.executedMessageIds ?? [])
      latestExecutedMessageIds.add(serializedMessage.id)
      await thread.setState({
        activeExecution: false,
        executedMessageIds: Array.from(latestExecutedMessageIds).slice(-1000)
      })
      if (assistantStatusVisible) await setAssistantStatus(thread, '', input.options, trace)
      traceLog(input.options, 'slackbotv2_forward_stopped_before_execute', trace)
      recordForward(input.mode, 'stopped', traceStartedAtMs)
      return
    }
    const responseContextBlock = responseContextParams
      ? buildSlackResponseContextBlock(responseContextParams)
      : undefined
    scheduleExecutionRender(
      thread,
      serializedMessage,
      input.options,
      forwardInput,
      () => lastEventId,
      renderLease,
      assistantStatusVisible,
      input,
      trace,
      [
        ...(responseContextBlock ? [responseContextBlock] : []),
        // A proactive reply was not asked for, so it carries a way to opt out.
        ...(input.proactive === true ? [buildProactiveMuteBlock()] : [])
      ]
    )
    traceLog(input.options, 'slackbotv2_forward_complete', trace, {
      last_event_id: lastEventId
    })
    recordForward(input.mode, 'complete', traceStartedAtMs)
    if (input.retryAttempt) slackbotMetrics.handoffRetries.inc({ outcome: 'succeeded' })
  } catch (error) {
    // The live render is not happening; let the recovery sweep claim the
    // obligation (if one was committed) as soon as it scans.
    await renderLease.release?.()
    const latest = (await thread.state) ?? {}
    await thread.setState({
      activeExecution: false,
      lastEventId: Math.max(latest.lastEventId ?? 0, lastEventId)
    })
    if (isSessionPrincipalAdmissionDenied(error)) {
      finishSteeringReaction(input, trace)
      backgroundWaitUntil(
        (async () => {
          const initialStatusVisible = input.initialAssistantStatus
            ? await input.initialAssistantStatus.catch(() => false)
            : input.initialAssistantStatusVisible === true
          if (initialStatusVisible && (await thread.state)?.activeExecution !== true) {
            await setAssistantStatus(thread, '', input.options, trace)
          }
        })().catch(() => undefined)
      )
      traceLog(input.options, 'slackbotv2_session_admission_denied', trace)
      recordForward(input.mode, 'admission_denied', traceStartedAtMs)
      return
    }
    if (isRetryableSessionApiError(error)) {
      // The assistant status stays visible through the retry window; a
      // successful retry replaces it with the live render, and exhaustion
      // falls through to the visible error notice below (which clears it).
      //
      // If another mention starts an execution before the retry fires, the
      // retry recomputes eligibility and downgrades to append/no-op. That is
      // intentional: this message was already appended (or will be appended)
      // to the session, so the newer execution sees it — the same conflation
      // that happens when two mentions arrive seconds apart on a healthy
      // system. The thread is never left silent in that case.
      if (scheduleHandoffRetry(thread, message, input, error, trace)) {
        recordForward(input.mode, 'retry_scheduled', traceStartedAtMs)
        return input.pendingTurn ? 'deferred' : undefined
      }
      slackbotMetrics.handoffRetries.inc({ outcome: 'exhausted' })
      traceWarn(input.options, 'slackbotv2_handoff_retry_exhausted', trace, {
        error: errorMessage(error)
      })
    }
    try {
      await renderExecutionStream(
        thread,
        streamError(error),
        serializedMessage,
        input.options,
        trace,
        assistantStatusVisible
      )
    } catch (renderError) {
      // The error notice is best-effort; a Slack render failure here must not
      // mask the original forward failure.
      traceLog(input.options, 'slackbotv2_forward_error_notice_render_failed', trace, {
        error: errorMessage(renderError)
      })
    }
    finishSteeringReaction(input, trace)
    traceLog(input.options, 'slackbotv2_forward_complete', trace, {
      latest_active_execution: latest.activeExecution === true,
      last_event_id: lastEventId
    })
    recordForward(input.mode, 'error_notice_rendered', traceStartedAtMs)
  }
}

function scheduleExecutionRender(
  thread: Thread<SlackbotV2ThreadState>,
  message: SlackbotV2ApiMessage,
  options: SlackbotV2Options,
  input: ForwardSessionInput,
  getLastEventId: () => number,
  renderLease: { release: (() => Promise<void>) | null },
  assistantStatusVisible: boolean,
  runner: PendingTurnRunner,
  trace?: SlackbotV2Trace,
  stopBlocks: SlackStopBlock[] = []
): void {
  const promise = (async () => {
    slackbotMetrics.activeLiveRenders.inc()
    try {
      let attempt = 0
      while (true) {
        const result = await renderExecutionAttempt(
          thread,
          message,
          options,
          input,
          getLastEventId,
          assistantStatusVisible,
          runner,
          trace,
          stopBlocks
        )
        if (result === 'complete') return
        const delayMs = renderRetryDelayMs(attempt)
        attempt += 1
        traceLog(options, 'slackbotv2_render_retry_scheduled', trace, {
          retry_delay_ms: delayMs,
          retry_attempt: attempt
        })
        await sleep(delayMs)
      }
    } finally {
      slackbotMetrics.activeLiveRenders.dec()
      await renderLease.release?.()
    }
  })()
  backgroundWaitUntil(promise)
}

function setMessageText(message: SlackbotV2ApiMessage, text: string): void {
  const displayText = renderSlackDisplayText({ raw: message.raw, text })
  message.text = text
  message.displayText = displayText.text
  message.displayTextSource = displayText.source
  message.rawSlackAttachmentCount = displayText.rawAttachmentCount
  message.rawSlackBlockCount = displayText.rawBlockCount
}

function copyMessageTextFields(target: SlackbotV2ApiMessage, source: SlackbotV2ApiMessage): void {
  target.text = source.text
  target.displayText = source.displayText
  target.displayTextSource = source.displayTextSource
  target.rawSlackAttachmentCount = source.rawSlackAttachmentCount
  target.rawSlackBlockCount = source.rawSlackBlockCount
}

async function renderExecutionAttempt(
  thread: Thread<SlackbotV2ThreadState>,
  message: SlackbotV2ApiMessage,
  options: SlackbotV2Options,
  input: ForwardSessionInput,
  getLastEventId: () => number,
  assistantStatusVisible: boolean,
  runner: PendingTurnRunner,
  trace?: SlackbotV2Trace,
  stopBlocks: SlackStopBlock[] = []
): Promise<'complete' | 'retry'> {
  const { steeringReactions } = runner
  const renderStartedAtMs = nowMs()
  let outcome = 'failure'
  let rendered = false
  let retry = false
  let fallbackLastEventId = 0
  const generativeUi = newGenerativeUiCapture(options)
  try {
    const streamResult = await renderExecutionStream(
      thread,
      clearRejectedStickyModel(thread, input, streamSessionAfterHandoff(options, input), options),
      message,
      options,
      trace,
      assistantStatusVisible,
      stopBlocks,
      generativeUi
    )
    rendered = true
    outcome = 'complete'
    let divergenceReconciled = false
    if (streamResult.diverged && streamResult.messageId) {
      // The live answer stream diverged from the recomposed answer, so the delta
      // stream was frozen at the last clean prefix to avoid interleaving. Swap
      // the (possibly truncated) streamed message for the durable, de-duplicated
      // final answer so the user sees the complete response instead of a message
      // that looks cut off. Reuses the final-answer fallback, which derives the
      // answer from the terminal result rather than the doubled live buffer.
      const reconciled = await renderFallbackFinalAnswer(
        thread,
        options,
        {
          afterEventId: input.afterEventId,
          executionId: input.executionId,
          plainTextOnly: isPlainTextOnlyRequest(slackMessagePromptText(message)),
          threadId: input.threadId
        },
        trace,
        { replaceMessageId: streamResult.messageId }
      )
      if (reconciled) {
        divergenceReconciled = true
        fallbackLastEventId = reconciled.lastEventId
      }
    }
    // A reconcile re-renders the durable final answer, card included, so the
    // block captured from the live stream is delivered only without one.
    if (!divergenceReconciled) await deliverGenerativeUiCard(thread, generativeUi, options, trace)
    traceLog(options, 'slackbotv2_render_complete', trace, {
      answer_diverged: streamResult.diverged,
      divergence_reconciled: divergenceReconciled
    })
    return 'complete'
  } catch (error) {
    // Check the Slack adapter's delivery annotation before retryability:
    // Slack network failures can surface as TypeError/AbortError, which would
    // otherwise be misclassified as retryable session API errors and re-render
    // the whole stream instead of posting the durable final answer.
    const answerLost = slackAnswerLost(error)
    if (answerLost === undefined && isRetryableSessionApiError(error)) {
      retry = true
      outcome = 'retry'
      traceLog(
        options,
        'slackbotv2_render_deferred',
        trace,
        {
          error: errorMessage(error),
          last_event_id: getLastEventId()
        },
        'warn'
      )
      return 'retry'
    }
    if (answerLost === false) {
      // The Slack stream broke only after the final answer became visible
      // (for example a progress-card stop failed). Reposting would duplicate
      // the answer, so record the failure and finish. The json-render block
      // was already stripped from the visible answer, so deliver its card.
      rendered = true
      outcome = 'answer_visible'
      await deliverGenerativeUiCard(thread, generativeUi, options, trace)
      traceLog(
        options,
        'slackbotv2_render_failed_answer_visible',
        trace,
        {
          error: errorMessage(error)
        },
        'warn'
      )
      return 'complete'
    }
    traceLog(
      options,
      'slackbotv2_render_failed',
      trace,
      {
        error: errorMessage(error),
        slack_answer_lost: answerLost ?? 'unknown'
      },
      'warn'
    )
    const replaceMessageId = isSlackStreamSizeLimitError(error)
      ? slackStreamMessageId(error)
      : undefined
    if (isSlackStreamSizeLimitError(error) && !replaceMessageId) {
      // Size-limit failures should be prevented by stream segmentation. If
      // Slack still rejects a stream as too large but does not expose the
      // failed stream message id, do not post a separate duplicate fallback.
      rendered = true
      outcome = 'size_limit_no_replacement'
      await deliverGenerativeUiCard(thread, generativeUi, options, trace)
      traceLog(
        options,
        'slackbotv2_render_failed_size_limit_no_replacement',
        trace,
        {
          error: errorMessage(error),
          slack_answer_lost: answerLost ?? 'unknown'
        },
        'warn'
      )
      return 'complete'
    }
    const fallback = await renderFallbackFinalAnswer(
      thread,
      options,
      {
        afterEventId: input.afterEventId,
        executionId: input.executionId,
        plainTextOnly: isPlainTextOnlyRequest(slackMessagePromptText(message)),
        threadId: input.threadId
      },
      trace,
      replaceMessageId ? { replaceMessageId } : undefined
    )
    if (fallback) {
      rendered = true
      outcome = 'fallback'
      fallbackLastEventId = fallback.lastEventId
      return 'complete'
    }
    throw error
  } finally {
    const latest = (await thread.state) ?? {}
    // Leave a newer execution's state alone: clearing it would let a second
    // turn start beside it and drop its obligation from recovery.
    const owned = ownsThreadExecution(latest, { executionId: input.executionId, messageId: message.id })
    const finalized = rendered && owned
    await thread.setState({
      ...(owned ? { activeExecution: retry } : {}),
      lastEventId: Math.max(latest.lastEventId ?? 0, getLastEventId(), fallbackLastEventId),
      ...(finalized ? { renderObligation: null } : {})
    })
    if (finalized) {
      // A newer turn's acknowledgements end with that turn's render.
      await steeringReactions.completeThread(thread.id, trace)
      // Only after delivery: a failed render keeps its obligation for recovery,
      // which the next turn's would overwrite.
      schedulePendingTurns(thread, runner, trace)
    }
    traceLog(options, 'slackbotv2_render_finalized', trace, {
      execution_owned: owned,
      obligation_cleared: finalized,
      render_duration_ms: elapsedMs(renderStartedAtMs),
      retry_scheduled: retry,
      last_event_id: getLastEventId()
    })
    recordRenderAttempt('live', outcome, renderStartedAtMs)
  }
}

async function* clearRejectedStickyModel(
  thread: Thread<SlackbotV2ThreadState>,
  input: ForwardSessionInput,
  stream: AsyncIterable<SlackbotV2RendererSource>,
  options: SlackbotV2Options
): AsyncIterable<SlackbotV2RendererSource> {
  for await (const event of stream) {
    if (input.model && isRejectedModelEvent(event)) {
      const latest = (await thread.state) ?? {}
      // A newer turn may already have replaced the sticky model while this
      // stream was finishing. Clear only the value rejected by this execution.
      if (latest.model === input.model) {
        await thread.setState({ model: null })
        traceLog(options, 'slackbotv2_rejected_sticky_model_cleared', input.trace, {
          model: input.model
        })
      }
    }
    yield event
  }
}

function isRejectedModelEvent(event: SlackbotV2RendererSource): boolean {
  if (!event || typeof event !== 'object') return false
  const eventKind = String(
    'eventKind' in event ? event.eventKind : 'event' in event ? event.event : ''
  )
  if (eventKind !== 'session.execution_failed' && eventKind !== 'session.stream_error') {
    return false
  }
  const detail = JSON.stringify('data' in event ? event.data : event).toLowerCase()
  return (
    detail.includes('model_not_found') ||
    (/\bmodel\b/.test(detail) &&
      (detail.includes('does not exist') ||
        detail.includes('not supported') ||
        detail.includes('unsupported model') ||
        detail.includes('invalid model')))
  )
}

/**
 * Reads the delivery annotation the Slack chat adapter attaches to streaming
 * errors. `false` means the stream's final answer was confirmed visible before
 * the failure; `true` means it was definitely not; `undefined` means the error
 * did not come through the adapter's streaming path.
 */
function slackAnswerLost(error: unknown): boolean | undefined {
  if (!error || typeof error !== 'object') return undefined
  const value = (error as { slackAnswerLost?: unknown }).slackAnswerLost
  return typeof value === 'boolean' ? value : undefined
}

function isSlackStreamSizeLimitError(error: unknown): boolean {
  const code = slackStreamErrorCode(error)
  return code.includes('msg_too_long') || code.includes('msg_blocks_too_long')
}

function slackStreamMessageId(error: unknown): string | undefined {
  if (!error || typeof error !== 'object') return undefined
  const value = (error as { slackStreamMessageId?: unknown }).slackStreamMessageId
  return typeof value === 'string' && value.length > 0 ? value : undefined
}

function slackStreamErrorCode(error: unknown): string {
  if (!error || typeof error !== 'object') return typeof error === 'string' ? error : ''
  const record = error as Record<string, unknown>
  if (typeof record.error === 'string') return record.error
  const data = record.data
  if (data && typeof data === 'object' && !Array.isArray(data)) {
    const dataError = (data as Record<string, unknown>).error
    if (typeof dataError === 'string') return dataError
  }
  return typeof record.message === 'string' ? record.message : ''
}

const FALLBACK_OPEN_MAX_ATTEMPTS = 4

/**
 * Delivers the durable final answer as a CommonMark thread post after the live
 * Slack streaming render failed. Replays the session event stream from the
 * execution's starting position (the control plane keeps the events durably,
 * so the terminal result is replayable even when the failed render already
 * consumed it), drains it without making Slack calls, and posts the terminal
 * result text once. Slack streaming is best-effort; this is the delivery
 * guarantee. Returns null when nothing could be delivered.
 */
async function renderFallbackFinalAnswer(
  thread: Thread,
  options: SlackbotV2Options,
  source: {
    afterEventId: number
    executionId?: string
    /** The user opted out of rich output, so no card is extracted. */
    plainTextOnly?: boolean
    threadId: string
  },
  trace?: SlackbotV2Trace,
  replacement?: { replaceMessageId: string }
): Promise<{ lastEventId: number } | null> {
  const startedAtMs = nowMs()
  let outcome = 'error'
  let lastEventId = source.afterEventId
  try {
    let stream: AsyncIterable<SlackbotV2RendererSource> | undefined
    for (let attempt = 0; ; attempt++) {
      try {
        stream = await openSessionEventStream(options, {
          afterEventId: source.afterEventId,
          executionId: source.executionId,
          onEventId: eventId => {
            lastEventId = Math.max(lastEventId, eventId)
          },
          threadId: source.threadId,
          trace
        })
        break
      } catch (error) {
        if (!isRetryableSessionApiError(error) || attempt + 1 >= FALLBACK_OPEN_MAX_ATTEMPTS) {
          throw error
        }
        await sleep(renderRetryDelayMs(attempt))
      }
    }
    const fallback = new SlackRenderFallback()
    const chatStream = fallback.collectChatSdk(
      slackSafeChatSdkStream(
        harnessToChatSdkStream(
          fallback.collectSource(stream),
          fallback.withRendererOptions(fallbackRendererOptions(options))
        )
      )
    )
    for await (const _chunk of chatStream) {
      void _chunk
    }
    const capturedText = fallback.text()
    if (!capturedText && !fallback.isInterrupted()) {
      outcome = 'empty'
      traceLog(options, 'slackbotv2_render_fallback_empty', trace, {
        last_event_id: lastEventId,
        phase_ms: elapsedMs(startedAtMs)
      })
      return null
    }
    const text = fallback.textOrDefault()
    if (!text) {
      // A stop ended the turn before any answer: there is nothing to post.
      outcome = 'interrupted'
      traceLog(options, 'slackbotv2_render_fallback_interrupted', trace, {
        last_event_id: lastEventId,
        phase_ms: elapsedMs(startedAtMs)
      })
      return { lastEventId }
    }
    // With generative UI on, json-render blocks always leave the markdown: a
    // valid one becomes a card posted after it, a rejected one is dropped (the
    // logs keep the reason) so a raw spec never reaches the reader.
    const generativeUi = generativeUiEnabled(options) && !source.plainTextOnly
      ? extractGenerativeUiBlocks(text)
      : undefined
    let markdownText = generativeUi && generativeUi.blockCount > 0 ? generativeUi.markdown : text
    let card: CardElement | undefined
    let cardBlock: string | undefined
    if (generativeUi?.block !== undefined) {
      try {
        card = buildGenerativeUiCard(generativeUi.block, options.generativeUi?.limits)
        cardBlock = generativeUi.block
      } catch (error) {
        recordGenerativeUiRejection(generativeUiFailure(error), generativeUi.block, options, trace)
      }
    } else if (generativeUi && generativeUi.blockCount > 1) {
      recordGenerativeUiRejection(
        { reason: 'multiple_blocks', issues: [`${generativeUi.blockCount} json-render blocks in one answer`] },
        text,
        options,
        trace
      )
    }
    let cardMessageId: string | undefined
    let cardOnlyPosted = false
    if (card && cardBlock !== undefined && !markdownText.trim()) {
      // The answer was only a card: it takes the place of the markdown post.
      // A Slack rejection or timeout falls back to a short note below, so the
      // thread never ends on an empty reply.
      const onlyCard = card
      try {
        const sent = await withSlackApiTimeout(options, 'post generative ui card', () =>
          replacement
            ? thread.adapter.editMessage(thread.id, replacement.replaceMessageId, onlyCard)
            : thread.post(onlyCard)
        )
        cardMessageId = sent?.id
        cardOnlyPosted = true
        slackbotMetrics.generativeUiCards.inc({ outcome: 'rendered' })
        traceLog(options, 'slackbotv2_generative_ui_card_posted', trace, {
          elements: onlyCard.children.length,
          message_id: sent?.id
        })
      } catch (error) {
        recordGenerativeUiRejection(
          { reason: 'post_failed', issues: [errorMessage(error)] },
          cardBlock,
          options,
          trace
        )
      }
      card = undefined
    }
    if (!cardOnlyPosted && generativeUi && generativeUi.blockCount > 0 && !markdownText.trim()) {
      markdownText = GENERATIVE_UI_FAILED_NOTE
    }
    if (!cardOnlyPosted) {
      const fallbackMarkdown = truncateSlackText(
        markdownText,
        SLACK_FALLBACK_MARKDOWN_MAX_CHARS,
        'Slack final answer'
      )
      if (replacement) {
        await thread.adapter.editMessage(
          thread.id,
          replacement.replaceMessageId,
          { markdown: fallbackMarkdown }
        )
      } else {
        await thread.post({ markdown: fallbackMarkdown })
      }
    }
    if (card && cardBlock !== undefined) {
      cardMessageId = await postGenerativeUiCard(thread, card, cardBlock, options, trace)
    }
    traceLog(options, 'slackbotv2_render_fallback_complete', trace, {
      chars: text.length,
      ...(cardMessageId ? { generative_ui_message_id: cardMessageId } : {}),
      last_event_id: lastEventId,
      replacement_message_id: replacement?.replaceMessageId,
      phase_ms: elapsedMs(startedAtMs)
    })
    outcome = 'complete'
    return { lastEventId }
  } catch (error) {
    outcome = 'error'
    traceLog(
      options,
      'slackbotv2_render_fallback_failed',
      trace,
      {
        error: errorMessage(error),
        phase_ms: elapsedMs(startedAtMs)
      },
      'error'
    )
    return null
  } finally {
    recordFallback(outcome, startedAtMs)
  }
}

function scheduleRenderObligationRecovery(
  chat: Chat<Record<string, Adapter>, SlackbotV2ThreadState>,
  state: StateAdapter,
  options: SlackbotV2Options,
  stateConnected: Promise<void>,
  steeringReactions: SteeringReactionController
): void {
  backgroundWaitUntil(
    recoverRenderObligationsWithRetry(
      chat,
      { options, state, steeringReactions },
      stateConnected
    )
  )
}

async function recoverRenderObligationsWithRetry(
  chat: Chat<Record<string, Adapter>, SlackbotV2ThreadState>,
  runner: PendingTurnRunner,
  stateConnected: Promise<void>
): Promise<void> {
  const { options } = runner
  // Wait for the startup Postgres connection before scanning for obligations.
  await stateConnected
  const failureCounts = new Map<string, number>()
  let attempt = 0
  while (true) {
    try {
      const deferredCount = await recoverRenderObligations(chat, runner, failureCounts)
      if (deferredCount === 0) return
      const delayMs = renderRetryDelayMs(attempt)
      attempt += 1
      recordRenderRecoveryRetry(options, { attempt, deferredCount, delayMs })
      await sleep(delayMs)
    } catch (error) {
      recordRecoveryScan('error', nowMs(), {
        deferred: 0,
        indexedThreads: 0,
        pending: 0
      })
      traceLog(
        options,
        'slackbotv2_render_recovery_failed',
        undefined,
        {
          error: errorMessage(error)
        },
        'error'
      )
      return
    }
  }
}

async function recoverRenderObligations(
  chat: Chat<Record<string, Adapter>, SlackbotV2ThreadState>,
  runner: PendingTurnRunner,
  failureCounts: Map<string, number>
): Promise<number> {
  const { options, state } = runner
  const startedAtMs = nowMs()
  await chat.initialize()
  const indexedThreadIds = await state.getList<string>(RENDER_OBLIGATION_INDEX_KEY)
  const threadIds = Array.from(new Set(indexedThreadIds))
  const maxObligationAgeMs =
    options.renderRecoveryMaxObligationAgeMs ?? RENDER_RECOVERY_MAX_OBLIGATION_AGE_MS
  const timeoutMs = options.renderRecoveryThreadTimeoutMs ?? RENDER_RECOVERY_THREAD_TIMEOUT_MS
  let abandonedCount = 0
  let activeObligationCount = 0
  let deferredCount = 0
  let failedCount = 0
  let leaseSkippedCount = 0
  let resolvedCount = 0
  let retryableDeferredCount = 0
  let staleSkippedCount = 0
  let timedOutCount = 0
  traceLog(options, 'slackbotv2_render_recovery_scan', undefined, {
    indexed_thread_count: threadIds.length,
    obligation_count: threadIds.length,
    phase_ms: elapsedMs(startedAtMs)
  })

  for (const threadId of threadIds) {
    try {
      const thread = chat.thread(threadId)
      const threadState = await thread.state
      const obligation = threadState?.renderObligation
      if (!obligation) {
        // Pending turns left by a crash or restart. A claim still held (for
        // example by a crashed process, until its TTL) keeps the sweep going,
        // as does an obligation a turn committed after this pass read the
        // thread: its recovery finalizes it and then runs the queue.
        const queued = await runPendingTurns(thread, runner)
        if (queued !== 'idle') deferredCount += 1
        if (queued === 'obligated') activeObligationCount += 1
        continue
      }
      activeObligationCount += 1

      const obligationAgeMs = renderObligationAgeMs(obligation)
      if (obligationAgeMs !== undefined && obligationAgeMs > maxObligationAgeMs) {
        staleSkippedCount += 1
        recordRecoveryThreadEvent('stale_skipped')
        traceLog(options, 'slackbotv2_render_recovery_stale_obligation_skipped', undefined, {
          ...renderObligationFields(obligation),
          max_obligation_age_ms: maxObligationAgeMs,
          thread_id: threadId
        })
        await thread.setState({
          activeExecution: false,
          lastEventId: threadState?.lastEventId ?? 0,
          renderObligation: null
        })
        schedulePendingTurns(thread, runner)
        continue
      }

      // An obligation that keeps failing non-retryably (for example corrupt
      // state that can never address a Slack thread) must not poison the
      // retry loop forever: give up on it and unwedge the thread.
      if ((failureCounts.get(threadId) ?? 0) >= RENDER_RECOVERY_MAX_THREAD_FAILURES) {
        abandonedCount += 1
        recordRecoveryThreadEvent('abandoned')
        traceLog(
          options,
          'slackbotv2_render_recovery_abandoned',
          undefined,
          {
            ...renderObligationFields(obligation),
            failure_count: failureCounts.get(threadId),
            thread_id: threadId
          },
          'error'
        )
        await thread.setState({
          activeExecution: false,
          lastEventId: threadState?.lastEventId ?? 0,
          renderObligation: null
        })
        schedulePendingTurns(thread, runner)
        continue
      }

      const leaseToken = randomUUID()
      const leaseAcquired = await state.setIfNotExists(
        renderRecoveryLeaseKey(threadId),
        leaseToken,
        RENDER_RECOVERY_LEASE_TTL_MS
      )
      if (!leaseAcquired) {
        // Another holder (or a lease from a crashed pass, pending TTL expiry)
        // owns this thread. Count it as deferred so the retry loop keeps
        // running until the obligation is actually resolved.
        deferredCount += 1
        leaseSkippedCount += 1
        recordRecoveryThreadEvent('lease_skipped')
        traceLog(options, 'slackbotv2_render_recovery_lease_skipped', undefined, {
          thread_id: threadId
        })
        continue
      }
      const releaseLease = renewRenderLease(state, threadId, leaseToken)

      // A single hung recovery (for example an event stream that never
      // produces a chunk) must not block every obligation queued behind it.
      // Race a deadline; on timeout move on and leave the attempt running
      // detached - it may still finish and clear the obligation, which is why
      // the lease is renewed until the detached attempt actually settles.
      const recovery = recoverRenderObligation(chat, runner, threadId, obligation)
        .finally(releaseLease)
      let outcome: { timedOut: true } | { timedOut: false; deferred: boolean }
      let timeout: ReturnType<typeof setTimeout> | undefined
      try {
        outcome = await Promise.race([
          recovery.then(deferred => ({ timedOut: false as const, deferred })),
          new Promise<{ timedOut: true }>(resolve => {
            timeout = setTimeout(() => resolve({ timedOut: true }), timeoutMs)
          })
        ])
      } finally {
        clearTimeout(timeout)
      }
      if (outcome.timedOut) {
        void recovery.catch(() => undefined)
        deferredCount += 1
        timedOutCount += 1
        // Count timeouts toward the abandonment budget: an obligation whose
        // recovery hangs on every claim (for example an event stream that
        // never yields) would otherwise keep the sweep loop spinning forever,
        // racing every live render in the process.
        failureCounts.set(threadId, (failureCounts.get(threadId) ?? 0) + 1)
        recordRecoveryThreadEvent('timeout')
        traceLog(
          options,
          'slackbotv2_render_recovery_thread_timeout',
          undefined,
          {
            ...renderObligationFields(obligation),
            failure_count: failureCounts.get(threadId),
            thread_id: threadId,
            timeout_ms: timeoutMs
          },
          'warn'
        )
        continue
      }
      if (outcome.deferred) {
        deferredCount += 1
        retryableDeferredCount += 1
        recordRecoveryThreadEvent('deferred')
      } else {
        resolvedCount += 1
        recordRecoveryThreadEvent('complete')
      }
    } catch (error) {
      // One thread's corrupt state or failed render must not abort the scan:
      // log it, count it as deferred so a later pass retries it (up to the
      // failure budget above), and keep recovering the remaining threads.
      failureCounts.set(threadId, (failureCounts.get(threadId) ?? 0) + 1)
      deferredCount += 1
      failedCount += 1
      recordRecoveryThreadEvent('failed')
      traceLog(
        options,
        'slackbotv2_render_recovery_thread_failed',
        undefined,
        {
          error: errorMessage(error),
          failure_count: failureCounts.get(threadId),
          thread_id: threadId
        },
        'warn'
      )
    }
  }
  recordRenderRecoveryScan(options, {
    abandonedCount,
    activeObligationCount,
    deferredCount,
    failedCount,
    indexedThreadCount: threadIds.length,
    leaseSkippedCount,
    phaseMs: elapsedMs(startedAtMs),
    resolvedCount,
    retryableDeferredCount,
    staleSkippedCount,
    timedOutCount
  })
  recordRecoveryScan(deferredCount > 0 ? 'deferred' : 'complete', startedAtMs, {
    deferred: deferredCount,
    indexedThreads: threadIds.length,
    pending: activeObligationCount
  })
  return deferredCount
}

async function recoverRenderObligation(
  chat: Chat<Record<string, Adapter>, SlackbotV2ThreadState>,
  runner: PendingTurnRunner,
  threadId: string,
  obligation: SlackbotV2RenderObligation
): Promise<boolean> {
  const { options } = runner
  const trace: SlackbotV2Trace = {
    includeContext: false,
    messageId: obligation.message.id,
    mode: 'execute',
    openStream: true,
    startedAtMs: nowMs(),
    threadId
  }
  const thread = chat.thread(threadId)
  // Replay from the obligation's starting position, not the thread's
  // lastEventId: the failed render may have consumed events (including the
  // terminal result) past which a resumed stream would never see the final
  // answer again. Session events are durable, so a full replay is safe.
  let lastEventId = obligation.afterEventId
  const input: ForwardSessionInput = {
    afterEventId: obligation.afterEventId,
    executionId: obligation.executionId,
    messages: [],
    onEventId: eventId => {
      lastEventId = Math.max(lastEventId, eventId)
    },
    openStream: false,
    threadId,
    trace
  }
  const renderStartedAtMs = nowMs()
  let renderOutcome = 'failure'

  let openedStream: AsyncIterable<SlackbotV2RendererSource>
  try {
    openedStream = await openSessionEventStream(options, input)
  } catch (error) {
    const retryable = isRetryableSessionApiError(error)
    traceLog(options, 'slackbotv2_render_recovery_deferred', trace, {
      error: errorMessage(error),
      last_event_id: lastEventId,
      retryable
    })
    if (retryable) {
      renderOutcome = 'deferred'
      recordRenderAttempt('recovery', renderOutcome, renderStartedAtMs)
      return true
    }
    await renderRecoveredExecutionStream(thread, streamError(error), obligation.message, options, trace)
    if (ownsThreadExecution((await thread.state) ?? {}, {
      executionId: obligation.executionId,
      messageId: obligation.message.id
    })) {
      await thread.setState({
        activeExecution: false,
        lastEventId,
        renderObligation: null
      })
      schedulePendingTurns(thread, runner, trace)
    }
    renderOutcome = 'stream_error_rendered'
    recordRenderAttempt('recovery', renderOutcome, renderStartedAtMs)
    return false
  }

  let rendered = false
  const generativeUi = newGenerativeUiCapture(options)
  try {
    await thread.setState({
      activeExecution: true,
      activeTurnMessageId: obligation.message.id,
      lastEventId
    })
    const streamResult = await renderRecoveredExecutionStream(
      thread,
      streamOpenedSession(input, openedStream),
      obligation.message,
      options,
      trace,
      generativeUi
    )
    rendered = true
    renderOutcome = 'complete'
    let divergenceReconciled = false
    if (streamResult.diverged && streamResult.messageId) {
      // Same divergence reconcile as the live path: the answer stream was
      // frozen at the last clean prefix, so swap the streamed message for the
      // durable, de-duplicated final answer instead of leaving it truncated.
      const reconciled = await renderFallbackFinalAnswer(
        thread,
        options,
        {
          afterEventId: obligation.afterEventId,
          executionId: obligation.executionId,
          plainTextOnly: isPlainTextOnlyRequest(slackMessagePromptText(obligation.message)),
          threadId
        },
        trace,
        { replaceMessageId: streamResult.messageId }
      )
      if (reconciled) {
        divergenceReconciled = true
        lastEventId = Math.max(lastEventId, reconciled.lastEventId)
      }
    }
    // Same as the live path: a reconcile already delivered the card.
    if (!divergenceReconciled) await deliverGenerativeUiCard(thread, generativeUi, options, trace)
    traceLog(options, 'slackbotv2_render_recovery_complete', trace, {
      answer_diverged: streamResult.diverged,
      divergence_reconciled: divergenceReconciled
    })
  } catch (error) {
    const answerLost = slackAnswerLost(error)
    if (answerLost === false) {
      // The recovered stream broke only after the final answer became
      // visible; reposting would duplicate it.
      rendered = true
      renderOutcome = 'answer_visible'
      await deliverGenerativeUiCard(thread, generativeUi, options, trace)
      traceLog(options, 'slackbotv2_render_recovery_failed_answer_visible', trace, {
        error: errorMessage(error)
      })
    } else {
      traceLog(
        options,
        'slackbotv2_render_recovery_render_failed',
        trace,
        {
          error: errorMessage(error),
          slack_answer_lost: answerLost ?? 'unknown'
        },
        'warn'
      )
      const replaceMessageId = isSlackStreamSizeLimitError(error)
        ? slackStreamMessageId(error)
        : undefined
      if (isSlackStreamSizeLimitError(error) && !replaceMessageId) {
        // Size-limit failures should be prevented by stream segmentation. If
        // Slack still rejects a stream as too large but does not expose the
        // failed stream message id, do not post a separate duplicate fallback.
        rendered = true
        renderOutcome = 'size_limit_no_replacement'
        await deliverGenerativeUiCard(thread, generativeUi, options, trace)
        traceLog(
          options,
          'slackbotv2_render_recovery_failed_size_limit_no_replacement',
          trace,
          {
            error: errorMessage(error),
            slack_answer_lost: answerLost ?? 'unknown'
          },
          'warn'
        )
        return false
      }
      const fallback = await renderFallbackFinalAnswer(
        thread,
        options,
        {
          afterEventId: obligation.afterEventId,
          executionId: obligation.executionId,
          plainTextOnly: isPlainTextOnlyRequest(slackMessagePromptText(obligation.message)),
          threadId
        },
        trace,
        replaceMessageId ? { replaceMessageId } : undefined
      )
      if (!fallback) throw error
      rendered = true
      renderOutcome = 'fallback'
      lastEventId = Math.max(lastEventId, fallback.lastEventId)
    }
  } finally {
    const latest = (await thread.state) ?? {}
    const owned = ownsThreadExecution(latest, {
      executionId: obligation.executionId,
      messageId: obligation.message.id
    })
    const finalized = rendered && owned
    await thread.setState({
      ...(owned ? { activeExecution: false } : {}),
      lastEventId: Math.max(latest.lastEventId ?? 0, lastEventId),
      ...(finalized ? { renderObligation: null } : {})
    })
    if (finalized) schedulePendingTurns(thread, runner, trace)
    traceLog(options, 'slackbotv2_render_recovery_finalized', trace, {
      execution_owned: owned,
      obligation_cleared: finalized,
      last_event_id: lastEventId
    })
    recordRenderAttempt('recovery', renderOutcome, renderStartedAtMs)
  }
  return false
}

// The index only aids the recovery sweep; a failed append must not fail an execution that
// api-rs already started.
async function indexRenderObligation(
  state: StateAdapter,
  input: {
    options: SlackbotV2Options
    threadId: string
    trace?: SlackbotV2Trace
  }
): Promise<void> {
  for (let attempt = 1; ; attempt++) {
    try {
      await state.appendToList(RENDER_OBLIGATION_INDEX_KEY, input.threadId, {
        maxLength: RENDER_OBLIGATION_INDEX_MAX_LENGTH,
        ttlMs: RENDER_INDEX_TTL_MS
      })
      break
    } catch (error) {
      if (isRetryablePostgresConflict(error) && attempt < RENDER_INDEX_APPEND_MAX_ATTEMPTS) {
        await sleep(RENDER_INDEX_APPEND_BACKOFF_MS * attempt * (0.5 + Math.random()))
        continue
      }
      traceWarn(input.options, 'slackbotv2_render_obligation_index_failed', input.trace, {
        attempts: attempt,
        error: errorMessage(error),
        thread_id: input.threadId
      })
      return
    }
  }
  slackbotMetrics.renderObligationsIndexed.inc()
  traceLog(input.options, 'slackbotv2_render_obligation_indexed', input.trace)
}

function isRetryablePostgresConflict(error: unknown): boolean {
  const code = (error as { code?: unknown } | null)?.code
  return code === '40P01' || code === '40001'
}

async function* streamOpenedSession(
  _input: Pick<ForwardSessionInput, 'threadId' | 'trace'>,
  stream: AsyncIterable<SlackbotV2RendererSource>
): AsyncIterable<SlackbotV2RendererSource> {
  for await (const event of stream) yield event
}

function renderRecoveryLeaseKey(threadId: string): string {
  return `slackbotv2:render:lease:${threadId}`
}

function recordRenderRecoveryRetry(
  options: SlackbotV2Options,
  observation: { attempt: number; deferredCount: number; delayMs: number }
): void {
  const fields = {
    deferred_count: observation.deferredCount,
    retry_delay_ms: observation.delayMs,
    retry_attempt: observation.attempt
  }
  traceLog(options, 'slackbotv2_render_recovery_retry_scheduled', undefined, fields)
}

function recordRenderRecoveryScan(
  options: SlackbotV2Options,
  observation: {
    abandonedCount: number
    activeObligationCount: number
    deferredCount: number
    failedCount: number
    indexedThreadCount: number
    leaseSkippedCount: number
    phaseMs: number
    resolvedCount: number
    retryableDeferredCount: number
    staleSkippedCount: number
    timedOutCount: number
  }
): void {
  const fields = {
    abandoned_count: observation.abandonedCount,
    active_obligation_count: observation.activeObligationCount,
    deferred_count: observation.deferredCount,
    failed_count: observation.failedCount,
    indexed_thread_count: observation.indexedThreadCount,
    lease_skipped_count: observation.leaseSkippedCount,
    phase_ms: observation.phaseMs,
    resolved_count: observation.resolvedCount,
    retryable_deferred_count: observation.retryableDeferredCount,
    stale_skipped_count: observation.staleSkippedCount,
    timed_out_count: observation.timedOutCount
  }
  traceLog(options, 'slackbotv2_render_recovery_scan_complete', undefined, fields)
}

function renderObligationAgeMs(obligation: SlackbotV2RenderObligation): number | undefined {
  const messageTimestampMs = Date.parse(obligation.message.timestamp)
  return Number.isFinite(messageTimestampMs)
    ? Math.max(0, Date.now() - messageTimestampMs)
    : undefined
}

function renderObligationFields(obligation: SlackbotV2RenderObligation): JsonObject {
  const obligationAgeMs = renderObligationAgeMs(obligation)
  return {
    after_event_id: obligation.afterEventId,
    execution_id: obligation.executionId,
    message_id: obligation.message.id,
    message_timestamp: obligation.message.timestamp,
    ...(obligationAgeMs !== undefined ? { obligation_age_ms: obligationAgeMs } : {})
  }
}

/**
 * Holds the per-thread render lease for the duration of a live render so the
 * recovery sweep cannot claim the just-indexed obligation and post a
 * duplicate answer (it lease-skips instead). The TTL keeps this crash-safe:
 * if the pod dies mid-render the lease expires and recovery takes over. The
 * lease is refreshed while the render runs because agent turns routinely
 * outlive a single TTL window.
 */
async function acquireRenderLease(
  state: StateAdapter,
  threadId: string
): Promise<() => Promise<void>> {
  const key = renderRecoveryLeaseKey(threadId)
  const token = randomUUID()
  await state.set(key, token, RENDER_RECOVERY_LEASE_TTL_MS)
  return renewRenderLease(state, threadId, token)
}

/** Renew an owned lease until the render settles, including after a sweep timeout. */
function renewRenderLease(
  state: StateAdapter,
  threadId: string,
  token: string
): () => Promise<void> {
  const key = renderRecoveryLeaseKey(threadId)
  const refresh = setInterval(() => {
    void state
      .get<string>(key)
      .then(current =>
        current === token ? state.set(key, token, RENDER_RECOVERY_LEASE_TTL_MS) : undefined
      )
      .catch(() => undefined)
  }, RENDER_LEASE_REFRESH_INTERVAL_MS)
  return async () => {
    clearInterval(refresh)
    try {
      const current = await state.get<string>(key)
      if (current === token) await state.delete(key)
    } catch {
      // Best effort: TTL expiry is the backstop.
    }
  }
}

async function renderExecutionStream(
  thread: Thread,
  stream: AsyncIterable<SlackbotV2RendererSource>,
  message: SlackbotV2ApiMessage,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace,
  assistantStatusVisible = false,
  stopBlocks: SlackStopBlock[] = [],
  /**
   * Collects the json-render block stripped from the streamed markdown. The
   * caller delivers it once it knows how the render ended, so a divergence
   * reconcile or a failed stream neither duplicates nor drops the card.
   */
  generativeUi?: GenerativeUiCapture
): Promise<{ diverged: boolean; messageId?: string }> {
  const promptText = slackMessagePromptText(message)
  if (isPlainTextOnlyRequest(promptText)) {
    await renderPlainTextExecutionStream(
      thread,
      stream,
      message,
      options,
      trace,
      assistantStatusVisible
    )
    return { diverged: false }
  }
  const titleStartedAtMs = nowMs()
  await setAssistantTitle(thread, titleFromMessage(promptText, options.userName), options, trace)
  const statusTracker = newAssistantStatusTracker(thread, options)
  if (!assistantStatusVisible) {
    await setTrackedAssistantStatus(thread, statusTracker, statusTracker.current, options, trace)
  }
  traceLog(options, 'slackbotv2_render_slack_metadata_set', trace, {
    assistant_status_already_visible: assistantStatusVisible,
    phase_ms: elapsedMs(titleStartedAtMs)
  })
  const capture = { diverged: false }
  let visibleStream: FirstChunkStream | null = null
  try {
    const taskDisplayMode = slackStreamTaskDisplayMode(options)
    visibleStream = await streamAfterFirstChunk(
      conflateChatSdkStream(
        withGenerativeUiCapture(
          slackSafeChatSdkStream(
            slackVisibleChatSdkStream(
              harnessToChatSdkStream(
                restoreAssistantStatusAfterSteering(
                  thread,
                  stream,
                  statusTracker,
                  options,
                  trace
                ),
                rendererOptions(thread, options, capture, trace, statusTracker)
              ),
              taskDisplayMode
            )
          ),
          generativeUi
        )
      )
    )
    // An answer that was only a json-render block leaves nothing to stream;
    // the caller still delivers the captured card.
    if (!visibleStream) return { diverged: false }
    // Stream via the adapter (as renderRecoveredExecutionStream does) so the
    // posted message id is available for divergence reconciliation. For Slack
    // this matches thread.post(StreamingPlan): updateIntervalMs is a no-op
    // (Slack streams server-side) and the recipient context is the message
    // author.
    const sent = await thread.adapter.stream!(thread.id, visibleStream, {
      recipientTeamId: message.teamId,
      recipientUserId: await slackStreamRecipientUserId(message.author, options, options.logger ?? noopLogger),
      ...(taskDisplayMode === 'none' ? {} : { taskDisplayMode }),
      // stopBlocks append optional response metadata and the proactive mute
      // button to the finalized Slack message via chat.stopStream.
      ...(stopBlocks.length > 0 ? { stopBlocks } : {})
    }) ?? await thread.post(visibleStream)
    return { diverged: capture.diverged, messageId: sent?.id }
  } finally {
    // Stop the conflation pump and SSE even if the adapter abandoned the
    // stream without draining it, then clear the status this render owns.
    visibleStream?.close()
    await closeAssistantStatus(thread, statusTracker, options, trace)
  }
}

async function renderRecoveredExecutionStream(
  thread: Thread,
  stream: AsyncIterable<SlackbotV2RendererSource>,
  message: SlackbotV2ApiMessage,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace,
  /** See renderExecutionStream: the caller delivers the captured card. */
  generativeUi?: GenerativeUiCapture
): Promise<{ diverged: boolean; messageId?: string }> {
  const promptText = slackMessagePromptText(message)
  if (isPlainTextOnlyRequest(promptText)) {
    await renderPlainTextExecutionStream(thread, stream, message, options, trace)
    return { diverged: false }
  }
  const titleStartedAtMs = nowMs()
  await setAssistantTitle(thread, titleFromMessage(promptText, options.userName), options, trace)
  const statusTracker = newAssistantStatusTracker(thread, options)
  await setTrackedAssistantStatus(thread, statusTracker, statusTracker.current, options, trace)
  traceLog(options, 'slackbotv2_render_slack_metadata_set', trace, {
    phase_ms: elapsedMs(titleStartedAtMs)
  })
  const capture = { diverged: false }
  let visibleStream: FirstChunkStream | null = null
  try {
    const taskDisplayMode = slackStreamTaskDisplayMode(options)
    visibleStream = await streamAfterFirstChunk(
      conflateChatSdkStream(
        withGenerativeUiCapture(
          slackSafeChatSdkStream(
            slackVisibleChatSdkStream(
              harnessToChatSdkStream(
                restoreAssistantStatusAfterSteering(
                  thread,
                  stream,
                  statusTracker,
                  options,
                  trace
                ),
                rendererOptions(thread, options, capture, trace, statusTracker)
              ),
              taskDisplayMode
            )
          ),
          generativeUi
        )
      )
    )
    if (!visibleStream) return { diverged: false }
    const sent = await thread.adapter.stream!(
      thread.id,
      visibleStream,
      {
        recipientTeamId: message.teamId,
        recipientUserId: await slackStreamRecipientUserId(message.author, options, options.logger ?? noopLogger),
        ...(taskDisplayMode === 'none' ? {} : { taskDisplayMode })
      }
    ) ?? await thread.post(visibleStream)
    return { diverged: capture.diverged, messageId: sent?.id }
  } finally {
    // Stop the conflation pump and SSE even if the adapter abandoned the
    // stream without draining it, then clear the status this render owns.
    visibleStream?.close()
    await closeAssistantStatus(thread, statusTracker, options, trace)
  }
}

function generativeUiEnabled(options: SlackbotV2Options): boolean {
  return options.generativeUi?.enabled === true
}

/**
 * The generative UI note for an execute turn, when the deployment renders
 * cards and the user did not opt out of rich output. Only Slack execute turns
 * carry it, so the instruction never reaches another chat surface.
 */
function generativeUiNoteForTurn(
  options: SlackbotV2Options,
  message: SlackbotV2ApiMessage
): string | undefined {
  if (!generativeUiEnabled(options)) return undefined
  if (isPlainTextOnlyRequest(slackMessagePromptText(message))) return undefined
  return generativeUiTurnNote(options.generativeUi?.limits)
}

/** A capture for the json-render blocks of one answer, or undefined when the flag is off. */
function newGenerativeUiCapture(options: SlackbotV2Options): GenerativeUiCapture | undefined {
  return generativeUiEnabled(options) ? { blocks: [] } : undefined
}

/** With the flag off the stream is returned as is, so rendering is unchanged. */
function withGenerativeUiCapture(
  stream: AsyncIterable<ChatSDKStreamChunk>,
  capture: GenerativeUiCapture | undefined
): AsyncIterable<ChatSDKStreamChunk> {
  return capture ? stripGenerativeUiBlocks(stream, capture) : stream
}

type GenerativeUiFailure = { issues: string[]; reason: GenerativeUiFailureReason }

function generativeUiFailure(error: unknown): GenerativeUiFailure {
  return error instanceof GenerativeUiSpecError
    ? { issues: error.issues, reason: error.reason }
    : { issues: [errorMessage(error)], reason: 'invalid_spec' }
}

/**
 * Posts the card for the json-render block captured while the answer
 * streamed. A block that cannot become a card is dropped; only an answer with
 * no prose gets a short note instead. The prose is already in Slack by now,
 * so nothing here fails the render.
 */
async function deliverGenerativeUiCard(
  thread: Thread,
  capture: GenerativeUiCapture | undefined,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace
): Promise<void> {
  if (!capture || capture.blocks.length === 0) return
  // Take the blocks so a second call for the same render posts nothing.
  const blocks = capture.blocks.splice(0)
  const block = blocks[0]!
  const proseEmitted = capture.proseEmitted === true
  if (blocks.length > 1) {
    await rejectGenerativeUiCard(
      thread,
      block,
      proseEmitted,
      { reason: 'multiple_blocks', issues: [`${blocks.length} json-render blocks in one answer`] },
      options,
      trace
    )
    return
  }
  let card: CardElement
  try {
    card = buildGenerativeUiCard(block, options.generativeUi?.limits)
  } catch (error) {
    await rejectGenerativeUiCard(thread, block, proseEmitted, generativeUiFailure(error), options, trace)
    return
  }
  await postGenerativeUiCard(thread, card, block, options, trace, proseEmitted)
}

/**
 * Posts a validated card. A Slack rejection drops it, with a short note only
 * when the answer has no prose (`proseEmitted` false).
 */
async function postGenerativeUiCard(
  thread: Thread,
  card: CardElement,
  block: string,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace,
  proseEmitted = true
): Promise<string | undefined> {
  try {
    const sent = await withSlackApiTimeout(options, 'post generative ui card', () => thread.post(card))
    slackbotMetrics.generativeUiCards.inc({ outcome: 'rendered' })
    traceLog(options, 'slackbotv2_generative_ui_card_posted', trace, {
      elements: card.children.length,
      message_id: sent?.id
    })
    return sent?.id
  } catch (error) {
    await rejectGenerativeUiCard(
      thread,
      block,
      proseEmitted,
      { reason: 'post_failed', issues: [errorMessage(error)] },
      options,
      trace
    )
    return undefined
  }
}

function recordGenerativeUiRejection(
  failure: GenerativeUiFailure,
  block: string,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace
): void {
  slackbotMetrics.generativeUiCards.inc({ outcome: failure.reason })
  // Issues describe the spec's shape, not the conversation; cap them anyway.
  traceLog(
    options,
    'slackbotv2_generative_ui_card_rejected',
    trace,
    {
      block_chars: block.length,
      issues: failure.issues.slice(0, 10).map(issue => issue.slice(0, 200)),
      reason: failure.reason
    },
    'warn'
  )
}

async function rejectGenerativeUiCard(
  thread: Thread,
  block: string,
  proseEmitted: boolean,
  failure: GenerativeUiFailure,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace
): Promise<void> {
  recordGenerativeUiRejection(failure, block, options, trace)
  if (proseEmitted) return
  try {
    await withSlackApiTimeout(options, 'post generative ui fallback', () =>
      thread.post({ markdown: GENERATIVE_UI_FAILED_NOTE })
    )
  } catch (error) {
    traceLog(
      options,
      'slackbotv2_generative_ui_fallback_failed',
      trace,
      { error: errorMessage(error) },
      'error'
    )
  }
}

async function renderPlainTextExecutionStream(
  thread: Thread,
  stream: AsyncIterable<SlackbotV2RendererSource>,
  message: SlackbotV2ApiMessage,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace,
  assistantStatusVisible = false
): Promise<void> {
  const fallback = new SlackRenderFallback()
  const titleStartedAtMs = nowMs()
  await setAssistantTitle(
    thread,
    titleFromMessage(slackMessagePromptText(message), options.userName),
    options,
    trace
  )
  const statusTracker = newAssistantStatusTracker(thread, options)
  if (!assistantStatusVisible) {
    await setTrackedAssistantStatus(thread, statusTracker, statusTracker.current, options, trace)
  }
  traceLog(options, 'slackbotv2_render_plain_text_metadata_set', trace, {
    assistant_status_already_visible: assistantStatusVisible,
    phase_ms: elapsedMs(titleStartedAtMs)
  })
  try {
    const chatStream = fallback.collectChatSdk(
      slackSafeChatSdkStream(
        harnessToChatSdkStream(
          fallback.collectSource(
            restoreAssistantStatusAfterSteering(thread, stream, statusTracker, options, trace)
          ),
          fallback.withRendererOptions(
            rendererOptions(thread, options, undefined, trace, statusTracker)
          )
        )
      )
    )
    for await (const _chunk of chatStream) {
      void _chunk
    }
    const text = truncateSlackText(
      fallback.textOrDefault(),
      SLACK_FALLBACK_TEXT_MAX_CHARS,
      'Slack final answer'
    )
    traceLog(options, 'slackbotv2_render_plain_text_final', trace, {
      chars: text.length
    })
    // A stop that ended the turn before any answer posts nothing.
    if (text) await thread.post(text)
  } finally {
    await closeAssistantStatus(thread, statusTracker, options, trace)
  }
}

class SlackRenderFallback {
  private markdownText = ''
  private terminalText = ''
  private interrupted = false

  async *collectSource(
    stream: AsyncIterable<SlackbotV2RendererSource>
  ): AsyncIterable<SlackbotV2RendererSource> {
    for await (const event of stream) {
      this.captureTerminalText(event)
      yield event
    }
  }

  async *collectChatSdk(
    stream: AsyncIterable<ChatSDKStreamChunk>
  ): AsyncIterable<ChatSDKStreamChunk> {
    for await (const chunk of stream) {
      if (chunk.type === 'markdown_text') this.markdownText += chunk.text
      yield chunk
    }
  }

  text(): string {
    const terminalText = stripUnresolvedCitations(this.terminalText).trim()
    const markdownText = this.markdownText.trim()
    if (this.interrupted && !terminalText && markdownText === EMPTY_FINAL_ANSWER_TEXT) return ''
    return terminalText || markdownText
  }

  /** The text to post; empty when a stop ended the turn before any answer. */
  textOrDefault(): string {
    return this.text() || (this.interrupted ? '' : EMPTY_FINAL_ANSWER_TEXT)
  }

  isInterrupted(): boolean {
    return this.interrupted
  }

  /**
   * Observes the renderer's terminal event as well. The renderer can finish on
   * a native interrupted turn before the cancellation envelope is consumed.
   */
  withRendererOptions(
    rendererOptions: CodexAppServerToChatStreamOptions
  ): CodexAppServerToChatStreamOptions {
    return {
      ...rendererOptions,
      onRendererEvent: async (event: RendererEvent) => {
        if (event.type === 'renderer.done' && event.interrupted) this.interrupted = true
        await rendererOptions.onRendererEvent?.(event)
      }
    }
  }

  private captureTerminalText(event: SlackbotV2RendererSource): void {
    if (!event || typeof event !== 'object') return
    const eventKind = String(
      'eventKind' in event ? event.eventKind : 'event' in event ? event.event : ''
    )
    if (eventKind === 'session.execution_cancelled') {
      this.interrupted = true
    }
    if (
      eventKind !== 'session.execution_completed' &&
      eventKind !== 'session.execution_cancelled' &&
      !isTerminalCodexAppServerEvent(event)
    ) {
      return
    }
    const data = 'data' in event && event.data && typeof event.data === 'object'
      ? event.data
      : event
    const text = terminalResultText(data)
    if (text) this.terminalText = text
  }
}

async function* slackSafeChatSdkStream(
  stream: AsyncIterable<ChatSDKStreamChunk>
): AsyncIterable<ChatSDKStreamChunk> {
  const citations = new CitationTextFilter()
  for await (const chunk of stream) {
    if (chunk.type === 'markdown_text') {
      const text = citations.append(chunk.text)
      if (text) yield { ...chunk, text }
      continue
    }
    yield slackSafeChatSdkChunk(chunk)
  }
  const text = citations.finish()
  if (text) yield { type: 'markdown_text', text }
}

type SlackStreamTaskDisplayMode = NonNullable<SlackbotV2Options['streamTaskDisplayMode']>

function slackStreamTaskDisplayMode(options: SlackbotV2Options): SlackStreamTaskDisplayMode {
  return options.streamTaskDisplayMode ?? (options.activitySummaryStatusEnabled ? 'timeline' : 'plan')
}

async function* slackVisibleChatSdkStream(
  stream: AsyncIterable<ChatSDKStreamChunk>,
  taskDisplayMode: SlackStreamTaskDisplayMode
): AsyncIterable<ChatSDKStreamChunk> {
  for await (const chunk of stream) {
    if (taskDisplayMode === 'none' && chunk.type !== 'markdown_text') continue
    yield chunk
  }
}

function slackSafeChatSdkChunk(chunk: ChatSDKStreamChunk): ChatSDKStreamChunk {
  if (chunk.type !== 'task_update') return chunk
  const { output: _output, details, ...safeChunk } = chunk
  void _output
  const safeTitle = stripSlackTaskMentions(safeChunk.title, false) || safeChunk.title
  const sanitizedDetails = details
    ? stripSlackTaskMentions(details, safeTitle === 'Thinking')
    : undefined
  return {
    ...safeChunk,
    title: safeTitle,
    ...(sanitizedDetails ? { details: truncateSlackTaskField(sanitizedDetails) } : {})
  }
}

function stripSlackTaskMentions(value: string, stripBareHandles: boolean): string {
  let out = value.replace(/<[@!#][^>]*>/g, '')
  if (stripBareHandles) {
    out = out.replace(/(^|[^A-Za-z0-9])@(?=[A-Za-z0-9_.-])/g, '$1')
  }
  return out.replace(/[ \t]{2,}/g, ' ').trim()
}

function truncateSlackTaskField(value: string): string {
  return truncateSlackText(value, SLACK_TASK_DETAILS_MAX_CHARS, 'Slack task details')
}

function truncateSlackText(value: string, maxChars: number, label: string): string {
  if (value.length <= maxChars) return value
  let omitted = value.length - maxChars
  while (true) {
    const suffix = `\n[truncated ${omitted} chars from ${label}]`
    let keep = Math.max(0, maxChars - suffix.length)
    // Keep a Unicode surrogate pair together at the truncation boundary.
    const lastCode = value.charCodeAt(keep - 1)
    if (lastCode >= 0xd800 && lastCode <= 0xdbff) keep -= 1
    const actualOmitted = value.length - keep
    if (actualOmitted === omitted) return `${value.slice(0, keep).trimEnd()}${suffix}`
    omitted = actualOmitted
  }
}

/** A render stream whose source can be released even if no consumer drains it. */
type FirstChunkStream = AsyncIterable<ChatSDKStreamChunk> & { close(): void }

async function streamAfterFirstChunk(
  stream: AsyncIterable<ChatSDKStreamChunk>
): Promise<FirstChunkStream | null> {
  const iterator = stream[Symbol.asyncIterator]()
  const first = await iterator.next()
  if (first.done) return null

  let finished = false
  const close = (): void => {
    if (finished) return
    finished = true
    // Do not await: a source blocked on a silent SSE can keep return() pending.
    void Promise.resolve(iterator.return?.()).catch(() => undefined)
  }
  return {
    close,
    async *[Symbol.asyncIterator](): AsyncIterator<ChatSDKStreamChunk> {
      try {
        yield first.value
        for (;;) {
          const next = await iterator.next()
          if (next.done) {
            finished = true
            return
          }
          yield next.value
        }
      } finally {
        // A consumer that stops early (e.g. a Slack streaming error) must
        // release the source so its pump stops consuming session events.
        close()
      }
    }
  }
}

function isTerminalCodexAppServerEvent(event: unknown): boolean {
  if (!event || typeof event !== 'object') return false
  const type = (event as { type?: unknown }).type
  return type === 'result' || type === 'turn.done' || type === 'turn.completed'
}

function terminalResultText(event: unknown): string {
  if (!event || typeof event !== 'object') return ''
  for (const key of ['result', 'result_text', 'text', 'final_text']) {
    const value = (event as Record<string, unknown>)[key]
    if (typeof value !== 'string') continue
    const resultText = value.trim()
    if (resultText) return resultText
  }
  return ''
}

async function* streamSessionAfterHandoff(
  options: SlackbotV2Options,
  input: ForwardSessionInput
): AsyncIterable<SlackbotV2RendererSource> {
  let stream: AsyncIterable<SlackbotV2RendererSource>
  try {
    stream = await openSessionEventStream(options, input)
  } catch (error) {
    traceLog(options, 'slackbotv2_forward_failed', input.trace, {
      error: errorMessage(error)
    })
    if (isRetryableSessionApiError(error)) throw error
    yield sessionStreamError(error)
    return
  }

  for await (const event of stream) yield event
}

async function* streamError(error: unknown): AsyncIterable<SlackbotV2RendererSource> {
  yield sessionStreamError(error)
}

/**
 * Work started by Slack webhooks: handoffs and the live renders and retries
 * they schedule (via requestContext). Drained on shutdown.
 */
function createBackgroundWork() {
  const pending = new Set<Promise<unknown>>()
  return {
    track(promise: Promise<unknown>): void {
      if (pending.has(promise)) return
      pending.add(promise)
      const settle = () => pending.delete(promise)
      promise.then(settle, settle)
    },
    /**
     * Waits for tracked work, including work started while waiting, until the
     * deadline. Returns how much is still running.
     */
    async drain(timeoutMs: number): Promise<number> {
      const deadline = Date.now() + timeoutMs
      while (pending.size > 0 && Date.now() < deadline) {
        let timer: ReturnType<typeof setTimeout> | undefined
        await Promise.race([
          Promise.allSettled(pending),
          new Promise(resolve => {
            timer = setTimeout(resolve, deadline - Date.now())
          })
        ])
        clearTimeout(timer)
      }
      return pending.size
    }
  }
}

function backgroundWaitUntil(promise: Promise<unknown>): void {
  const context = requestContext.getStore()
  if (context) {
    context.waitUntil(promise)
    return
  }
  void promise.catch(() => undefined)
}

function createLateSlackFileRepair(
  options: SlackbotV2Options,
  state: StateAdapter,
  steeringReactions: SteeringReactionController
) {
  const pending = new Map<string, PendingLateSlackFileMention[]>()
  const consumed = new Map<string, number>()

  const cleanup = () => {
    const cutoff = Date.now() - LATE_SLACK_FILE_PENDING_TTL_MS
    for (const [key, entries] of pending) {
      const fresh = entries.filter(entry => slackTsToMs(entry.mentionTs) >= cutoff)
      if (fresh.length > 0) pending.set(key, fresh)
      else pending.delete(key)
    }
    const consumedCutoff = Date.now() - LATE_SLACK_FILE_CONSUMED_TTL_MS
    for (const [key, timestamp] of consumed) {
      if (timestamp < consumedCutoff) consumed.delete(key)
    }
  }

  return {
    rememberFilelessMention(thread: Thread<SlackbotV2ThreadState>, message: ChatMessage): void {
      if (message.isMention !== true) return
      const raw = slackRawRecord(message)
      if (slackFiles(raw).length > 0 || message.attachments.length > 0) return
      const teamId = stringField(raw.team) || stringField(raw.team_id)
      const channel = stringField(raw.channel)
      const user = stringField(raw.user)
      const mentionTs = stringField(raw.ts) || message.id
      if (!teamId || !channel || !user || !mentionTs) return

      cleanup()
      const key = lateSlackFilePendingKey(teamId, channel, user)
      const entry: PendingLateSlackFileMention = {
        channel,
        message,
        mentionTs,
        teamId,
        thread,
        user
      }
      const entries = [entry, ...(pending.get(key) ?? [])]
        .filter(item => slackTsToMs(item.mentionTs) >= Date.now() - LATE_SLACK_FILE_PENDING_TTL_MS)
        .slice(0, 20)
      pending.set(key, entries)
      traceLog(options, 'slackbotv2_late_file_pending_mention_recorded', undefined, {
        slack_channel: channel,
        slack_message_ts: mentionTs,
        slack_team_id: teamId,
        slack_user_id: user,
        thread_id: thread.id
      })
    },

    repairFromWebhook(rawBody: string): Promise<void> | null {
      return this.repairFromPayload(slackWebhookPayload(rawBody))
    },

    repairFromPayload(payload: Record<string, unknown> | null): Promise<void> | null {
      if (!payload) return null
      const event = slackWebhookEvent(payload)
      if (!event || !isLateSlackFileEvent(event, options)) return null
      cleanup()

      const dedupeKey = lateSlackFileDedupeKey(payload, event)
      if (consumed.has(dedupeKey)) {
        traceLog(options, 'slackbotv2_late_file_duplicate_skipped', undefined, {
          dedupe_key: dedupeKey
        })
        return null
      }

      const match = matchLateSlackFileMention(pending, payload, event)
      if (!match) {
        traceLog(options, 'slackbotv2_late_file_no_match', undefined, {
          slack_channel: stringField(event.channel),
          slack_event_id: stringField(payload.event_id),
          slack_message_ts: stringField(event.ts),
          slack_team_id: slackEventTeamId(payload, event),
          slack_thread_ts: stringField(event.thread_ts),
          slack_user_id: stringField(event.user)
        })
        return null
      }

      consumed.set(dedupeKey, Date.now())
      return repairLateSlackFileMessage(
        options,
        state,
        steeringReactions,
        match,
        event
      ).catch(error => {
        traceWarn(options, 'slackbotv2_late_file_repair_failed', undefined, {
          dedupe_key: dedupeKey,
          error: errorMessage(error),
          slack_channel: stringField(event.channel),
          slack_message_ts: stringField(event.ts),
          thread_id: match.thread.id
        })
      })
    }
  }
}

async function repairLateSlackFileMessage(
  options: SlackbotV2Options,
  state: StateAdapter,
  steeringReactions: SteeringReactionController,
  pending: PendingLateSlackFileMention,
  event: Record<string, unknown>
): Promise<void> {
  const startedAtMs = nowMs()
  const eventTs = stringField(event.ts)
  const hydratedEvent = await hydrateLateSlackFileEvent(options, event)
  const ready = await waitForThreadIdle(pending.thread, options, {
    includeContext: true,
    messageId: eventTs,
    mode: 'execute',
    openStream: true,
    startedAtMs: nowMs(),
    threadId: pending.thread.id
  })
  if (!ready) {
    traceWarn(options, 'slackbotv2_late_file_repair_idle_timeout', undefined, {
      slack_channel: pending.channel,
      slack_message_ts: eventTs,
      thread_id: pending.thread.id
    })
    return
  }

  const message = lateSlackFileSyntheticMessage(pending, hydratedEvent)
  await handleSlackMessageHandoff(pending.thread, message, {
    assistantStatusRequested: true,
    mode: 'execute',
    options,
    state,
    steeringReactions,
    trigger: 'late_file_message'
  })
  traceLog(options, 'slackbotv2_late_file_repair_complete', undefined, {
    phase_ms: elapsedMs(startedAtMs),
    slack_channel: pending.channel,
    slack_message_ts: eventTs,
    thread_id: pending.thread.id
  })
}

async function waitForThreadIdle(
  thread: Thread<SlackbotV2ThreadState>,
  options: SlackbotV2Options,
  trace: SlackbotV2Trace
): Promise<boolean> {
  const startedAtMs = nowMs()
  while (elapsedMs(startedAtMs) < LATE_SLACK_FILE_IDLE_WAIT_MS) {
    const latest = (await thread.state) ?? {}
    if (latest.activeExecution !== true) return true
    traceLog(options, 'slackbotv2_late_file_repair_waiting_for_idle', trace, {
      waited_ms: elapsedMs(startedAtMs)
    })
    await sleep(LATE_SLACK_FILE_IDLE_POLL_MS)
  }
  return false
}

function lateSlackFileSyntheticMessage(
  pending: PendingLateSlackFileMention,
  event: Record<string, unknown>
): ChatMessage {
  const eventTs = stringField(event.ts) || randomUUID()
  const raw: Record<string, unknown> = {
    ...event,
    channel: pending.channel,
    team: stringField(event.team) || pending.teamId,
    team_id: stringField(event.team_id) || pending.teamId,
    text: stringField(event.text) || LATE_SLACK_FILE_MESSAGE_TEXT,
    thread_ts: stringField(event.thread_ts) || pending.mentionTs,
    ts: eventTs
  }
  return new ChatSdkMessage({
    attachments: [],
    author: {
      ...pending.message.author,
      userId: stringField(event.user) || pending.user,
      userName: stringField(event.user) || pending.user,
      fullName: stringField(event.user) || pending.user,
      isBot: Boolean(event.bot_id),
      isMe: false
    },
    formatted: parseMarkdown(LATE_SLACK_FILE_MESSAGE_TEXT),
    id: eventTs,
    isMention: true,
    links: [],
    metadata: {
      dateSent: new Date(slackTsToMs(eventTs)),
      edited: false
    },
    raw,
    text: LATE_SLACK_FILE_MESSAGE_TEXT,
    threadId: pending.thread.id
  })
}

async function hydrateLateSlackFileEvent(
  options: SlackbotV2Options,
  event: Record<string, unknown>
): Promise<Record<string, unknown>> {
  const files = slackFiles(event)
  if (!files.some(file => stringField(file.file_access) === 'check_file_info')) return event
  const hydratedFiles: Record<string, unknown>[] = []
  for (const file of files) {
    if (stringField(file.file_access) !== 'check_file_info') {
      hydratedFiles.push(file)
      continue
    }
    const id = stringField(file.id)
    if (!id) {
      hydratedFiles.push(file)
      continue
    }
    const hydrated = await slackFilesInfo(options, id)
    hydratedFiles.push(hydrated ?? file)
  }
  return { ...event, files: hydratedFiles }
}

async function slackFilesInfo(
  options: SlackbotV2Options,
  fileId: string
): Promise<Record<string, unknown> | null> {
  const fetchFn = options.fetch ?? fetch
  const url = new URL('files.info', options.slackApiUrl ?? 'https://slack.com/api/')
  url.searchParams.set('file', fileId)
  const response = await withSlackApiTimeout(options, 'Slack files.info', () =>
    fetchFn(url, {
      headers: { authorization: `Bearer ${options.botToken}` }
    })
  )
  if (!response.ok) {
    throw new Error(`Slack files.info failed: ${response.status} ${response.statusText}`)
  }
  const payload = (await response.json()) as unknown
  if (!isJsonObject(payload) || payload.ok !== true || !isJsonObject(payload.file)) return null
  traceLog(options, 'slackbotv2_late_file_hydrated_file_info', undefined, {
    slack_file_id: fileId
  })
  return payload.file as Record<string, unknown>
}

function matchLateSlackFileMention(
  pending: Map<string, PendingLateSlackFileMention[]>,
  payload: Record<string, unknown>,
  event: Record<string, unknown>
): PendingLateSlackFileMention | null {
  const teamId = slackEventTeamId(payload, event)
  const channel = stringField(event.channel)
  const user = stringField(event.user)
  const eventTs = stringField(event.ts)
  if (!teamId || !channel || !user || !eventTs) return null

  const entries = pending.get(lateSlackFilePendingKey(teamId, channel, user)) ?? []
  const threadTs = stringField(event.thread_ts)
  const eventMs = slackTsToMs(eventTs)
  return (
    entries.find(entry => {
      if (threadTs && threadTs !== slackThreadTsForPendingMention(entry)) return false
      const mentionMs = slackTsToMs(entry.mentionTs)
      return eventMs > mentionMs && eventMs - mentionMs <= LATE_SLACK_FILE_MATCH_WINDOW_MS
    }) ?? null
  )
}

function isLateSlackFileEvent(
  event: Record<string, unknown>,
  options: SlackbotV2Options
): boolean {
  if (stringField(event.type) !== 'message') return false
  if (stringField(event.subtype) && stringField(event.subtype) !== 'file_share') return false
  if (slackFiles(event).length === 0) return false
  if (stringField(event.user) === options.botUserId) return false
  const text = stringField(event.text)
  if (options.botUserId && text.includes(`<@${options.botUserId}>`)) return false
  return true
}

function slackWebhookPayload(rawBody: string): Record<string, unknown> | null {
  return parseSlackWebhookPayload(rawBody)
}

function slackWebhookEvent(payload: Record<string, unknown>): Record<string, unknown> | null {
  return isJsonObject(payload.event) ? (payload.event as Record<string, unknown>) : null
}

function lateSlackFilePendingKey(teamId: string, channel: string, user: string): string {
  return `${teamId}:${channel}:${user}`
}

function lateSlackFileDedupeKey(
  payload: Record<string, unknown>,
  event: Record<string, unknown>
): string {
  const eventId = stringField(payload.event_id)
  if (eventId) return `event:${eventId}`
  const fileIds = slackFiles(event).map(file => stringField(file.id)).filter(Boolean).join(',')
  return [
    'file',
    slackEventTeamId(payload, event),
    stringField(event.channel),
    stringField(event.ts),
    fileIds
  ].join(':')
}

function slackEventTeamId(
  payload: Record<string, unknown>,
  event: Record<string, unknown>
): string {
  return stringField(event.team) || stringField(event.team_id) || stringField(payload.team_id)
}

function slackThreadTsForPendingMention(entry: PendingLateSlackFileMention): string {
  const raw = slackRawRecord(entry.message)
  return stringField(raw.thread_ts) || entry.mentionTs
}

function slackTsToMs(ts: string): number {
  const seconds = Number(ts)
  return Number.isFinite(seconds) ? seconds * 1000 : 0
}

function isWorkflowBlockActionPayload(payload: Record<string, unknown> | null): boolean {
  return payload?.type === 'block_actions'
    && Array.isArray(payload.actions)
    && payload.actions.some(
      action =>
        isJsonObject(action)
        && typeof action.action_id === 'string'
        && action.action_id.startsWith(WORKFLOW_ACTION_PREFIX)
    )
}

function shouldAwaitSlackPayloadHandoff(payload: Record<string, unknown> | null): boolean {
  const event = payload && isJsonObject(payload.event) ? payload.event : undefined
  const eventType = stringValue(event?.type)
  return payload?.type === 'event_callback' && (eventType === 'message' || eventType === 'app_mention')
}

function slackPayloadLogFields(payload: Record<string, unknown> | null): JsonObject {
  if (!payload) return { slack_payload_parse_error: true }
  const event = isJsonObject(payload.event) ? payload.event : {}
  const eventChannel = isJsonObject(event.channel) ? event.channel : {}
  const team = isJsonObject(payload.team) ? payload.team : {}
  const channel = isJsonObject(payload.channel) ? payload.channel : {}
  const message = isJsonObject(payload.message) ? payload.message : {}
  const container = isJsonObject(payload.container) ? payload.container : {}
  const action = Array.isArray(payload.actions) ? payload.actions.find(isJsonObject) : undefined
  const fields: JsonObject = {}
  setStringField(fields, 'slack_event_id', payload.event_id)
  setStringField(fields, 'slack_event_type', event.type ?? payload.type)
  setStringField(fields, 'slack_action_id', action?.action_id)
  setStringField(
    fields,
    'slack_channel',
    stringValue(event.channel) ?? eventChannel.id ?? channel.id ?? container.channel_id
  )
  setStringField(fields, 'slack_message_ts', event.ts ?? message.ts ?? container.message_ts)
  setStringField(
    fields,
    'slack_thread_ts',
    event.thread_ts ?? message.thread_ts ?? container.thread_ts
  )
  setStringField(fields, 'slack_team_id', payload.team_id ?? event.team ?? team.id)
  return fields
}

function setStringField(fields: JsonObject, key: string, value: unknown): void {
  const text = stringField(value)
  if (text) fields[key] = text
}

function isSlackThreadReply(message: ChatMessage): boolean {
  const raw = message.raw
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return false
  const item = raw as Record<string, unknown>
  const threadTs = typeof item.thread_ts === 'string' ? item.thread_ts : ''
  const ts = typeof item.ts === 'string' ? item.ts : message.id
  return Boolean(threadTs && ts && threadTs !== ts)
}

async function collectSlackThreadContext(
  options: SlackbotV2Options,
  currentMessage: ChatMessage
): Promise<SlackbotV2ApiMessage[]> {
  const raw = slackRawRecord(currentMessage)
  const channel = stringField(raw.channel)
  const threadTs = stringField(raw.thread_ts)
  const currentTs = stringField(raw.ts) || currentMessage.id
  if (!channel || !threadTs) return [await serializeMessage(currentMessage, options)]

  const messages: SlackbotV2ApiMessage[] = []
  let cursor: string | undefined
  do {
    const response = await withSlackApiTimeout(options, 'fetch Slack thread replies', () =>
      fetchSlackThreadReplies({
        apiUrl: options.slackApiUrl,
        channel,
        cursor,
        limit: 200,
        token: options.botToken,
        ts: threadTs
      })
    )
    const slackMessages = Array.isArray(response.messages) ? response.messages : []
    for (const rawMessage of slackMessages) {
      const message = rawMessage as Record<string, unknown>
      const messageTs = stringField(message.ts)
      if (!messageTs || compareSlackTs(messageTs, currentTs) > 0) continue
      if (isSelfSlackBotMessage(options, message)) continue
      messages.push(await slackApiMessageFromSlack(options, message, currentMessage))
    }
    cursor = response.nextCursor
  } while (cursor)

  const currentIndex = messages.findIndex(message => message.id === currentMessage.id)
  const serializedCurrent = await serializeMessage(currentMessage, options)
  if (currentIndex >= 0) {
    messages[currentIndex] = serializedCurrent
  } else {
    messages.push(serializedCurrent)
  }
  return messages
}

async function slackApiMessageFromSlack(
  options: SlackbotV2Options,
  message: Record<string, unknown>,
  currentMessage: ChatMessage
): Promise<SlackbotV2ApiMessage> {
  const rawCurrent = slackRawRecord(currentMessage)
  const id = stringField(message.ts) || randomUUID()
  const actorId = slackActorId(message)
  const isBot = Boolean(message.bot_id || message.bot_profile)
  const text = normalizeSlackText(stringField(message.text))
  const displayText = renderSlackDisplayText({ raw: message, text })
  return {
    attachments: await slackApiAttachmentsFromFiles(options, message, rawCurrent),
    author: {
      fullName: actorId,
      isBot,
      isMe: Boolean(actorId && options.botUserId && actorId === options.botUserId),
      userId: actorId,
      userName: actorId
    },
    displayText: displayText.text,
    displayTextSource: displayText.source,
    id,
    isMention: id === currentMessage.id ? currentMessage.isMention === true : false,
    links: serializeMessageLinks(undefined, message),
    raw: message,
    rawSlackAttachmentCount: displayText.rawAttachmentCount,
    rawSlackBlockCount: displayText.rawBlockCount,
    teamId:
      stringField(message.team)
      || stringField(message.team_id)
      || stringField(rawCurrent.team)
      || stringField(rawCurrent.team_id),
    text,
    threadId: currentMessage.threadId,
    timestamp: slackTimestampToIso(id)
  }
}

async function slackApiAttachmentsFromFiles(
  options: SlackbotV2Options,
  message: Record<string, unknown>,
  rawCurrent: Record<string, unknown>
): Promise<SlackbotV2ApiAttachment[]> {
  const files = slackFiles(message)
  if (files.length === 0) return []
  const teamId =
    stringField(message.team)
    || stringField(message.team_id)
    || stringField(rawCurrent.team)
    || stringField(rawCurrent.team_id)
  const attachments: SlackbotV2ApiAttachment[] = []
  for (const file of files.slice(0, MAX_SLACK_MESSAGE_ATTACHMENTS)) {
    attachments.push(await serializeAttachment(slackFileAttachment(options, file, teamId), options))
  }
  if (files.length > MAX_SLACK_MESSAGE_ATTACHMENTS) {
    attachments.push({
      fetchError:
        `only the first ${MAX_SLACK_MESSAGE_ATTACHMENTS} Slack message attachments were fetched`,
      name: 'additional Slack thread attachments',
      type: 'file'
    })
  }
  return attachments
}

function slackFiles(message: Record<string, unknown>): Record<string, unknown>[] {
  return Array.isArray(message.files)
    ? (message.files.filter(file =>
        file && typeof file === 'object' && !Array.isArray(file)
      ) as Record<string, unknown>[])
    : []
}

function slackFileAttachment(
  options: SlackbotV2Options,
  file: Record<string, unknown>,
  teamId: string
): Attachment {
  const url = stringField(file.url_private_download) || stringField(file.url_private)
  const fileId = stringField(file.id)
  const mimeType = stringField(file.mimetype)
  const fetchMetadata: Record<string, string> = {}
  if (url) fetchMetadata.url = url
  if (teamId) fetchMetadata.teamId = teamId
  if (fileId) fetchMetadata.fileId = fileId
  return {
    fetchData: url ? () => fetchSlackFile(options, url) : undefined,
    fetchMetadata: Object.keys(fetchMetadata).length > 0 ? fetchMetadata : undefined,
    height: numberField(file.original_h),
    mimeType,
    name: stringField(file.name) || stringField(file.title) || stringField(file.id),
    size: numberField(file.size),
    type: slackFileAttachmentType(mimeType),
    url,
    width: numberField(file.original_w)
  }
}

async function fetchSlackFile(options: SlackbotV2Options, url: string): Promise<Buffer> {
  if (!isSlackFileUrl(url)) throw new Error(NON_SLACK_FILE_URL_ERROR)
  const fetchFn = options.fetch ?? fetch
  const controller = new AbortController()
  try {
    const response = await withSlackApiTimeout(options, 'fetch Slack file', () =>
      fetchFn(url, {
        headers: { authorization: `Bearer ${options.botToken}` },
        signal: controller.signal
      })
    )
    if (!response.ok) {
      throw new Error(`failed to fetch Slack file: ${response.status} ${response.statusText}`)
    }
    const body = await withSlackApiTimeout(options, 'read Slack file', () =>
      response.arrayBuffer()
    )
    return Buffer.from(body)
  } catch (error) {
    controller.abort()
    throw error
  }
}

function slackFileAttachmentType(mimeType: string): Attachment['type'] {
  if (mimeType.startsWith('image/')) return 'image'
  if (mimeType.startsWith('video/')) return 'video'
  if (mimeType.startsWith('audio/')) return 'audio'
  return 'file'
}

function slackRawRecord(message: ChatMessage): Record<string, unknown> {
  return message.raw && typeof message.raw === 'object' && !Array.isArray(message.raw)
    ? (message.raw as Record<string, unknown>)
    : {}
}

function slackActorId(message: Record<string, unknown>): string {
  const profile = message.bot_profile
  if (profile && typeof profile === 'object' && !Array.isArray(profile)) {
    const userId = stringField((profile as Record<string, unknown>).user_id)
    if (userId) return userId
  }
  return stringField(message.user) || stringField(message.bot_id)
}

function isSelfSlackBotMessage(
  options: SlackbotV2Options,
  message: Record<string, unknown>
): boolean {
  const botUserId = options.botUserId
  if (!botUserId) return false
  if (stringField(message.user) === botUserId) return true
  const profile = message.bot_profile
  if (profile && typeof profile === 'object' && !Array.isArray(profile)) {
    return stringField((profile as Record<string, unknown>).user_id) === botUserId
  }
  return false
}

function stringField(value: unknown): string {
  return typeof value === 'string' ? value : ''
}

function numberField(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined
}

function compareSlackTs(a: string, b: string): number {
  const left = Number(a)
  const right = Number(b)
  if (Number.isFinite(left) && Number.isFinite(right)) return left - right
  return a.localeCompare(b)
}

function slackTimestampToIso(ts: string): string {
  const seconds = Number(ts)
  return Number.isFinite(seconds)
    ? new Date(seconds * 1000).toISOString()
    : new Date().toISOString()
}

export function normalizeSlackText(input: string): string {
  return input
    .replace(/<([a-z]+:\/\/[^>|]+)\|([^>]+)>/gi, '$2 ($1)')
    .replace(/<([a-z]+:\/\/[^>]+)>/gi, '$1')
    .replace(/<#([A-Z0-9]+)\|([^>]+)>/g, '#$2 ($1)')
    .replace(/<#([A-Z0-9]+)>/g, '#$1')
    .replace(/<@([A-Z0-9]+)>/g, '@$1')
    .replace(/<!subteam\^([A-Z0-9]+)\|([^>]+)>/g, '@$2')
    .replace(/<!(channel|here|everyone)>/g, '@$1')
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    // Last, so an escaped entity such as &amp;lt; decodes to &lt;, not <.
    .replace(/&amp;/g, '&')
    .trim()
}

// Surfaces the renderer's structured diagnostics (otherwise a no-op: nothing
// wires logInfo), turns the answer-divergence guard into a Prometheus signal so
// the real rate is measurable, and flips the per-render `capture.diverged` flag
// so the caller can reconcile the message with the durable final answer.
function rendererLogInfo(
  options: SlackbotV2Options,
  capture?: { diverged: boolean }
): (event: string, fields: Record<string, unknown>) => void {
  return (event, fields) => {
    options.mapper?.logInfo?.(event, fields)
    options.logger?.info(event, fields)
    if (event === 'codex_renderer_stream_divergence_suppressed') {
      slackbotMetrics.renderAnswerDivergence.inc()
      if (capture) capture.diverged = true
    }
  }
}

/** The status a live render currently owns, so it can be restored after Slack hides it. */
type AssistantStatusTracker = { closed: boolean; current: string }

/**
 * Open render status trackers in this process, by thread id. A late status
 * write from a finished render hands the thread back to the newer render
 * that owns it instead of clearing that render's status.
 */
const openAssistantStatusTrackers = new Map<string, AssistantStatusTracker>()

function newAssistantStatusTracker(
  thread: Thread,
  options: SlackbotV2Options
): AssistantStatusTracker {
  const tracker = { closed: false, current: options.assistantStatus ?? 'Thinking...' }
  openAssistantStatusTrackers.set(thread.id, tracker)
  return tracker
}

/**
 * Sets a status owned by a live render. Once the render has cleared its
 * status, late writers (an abandoned stream pump, or a Slack request that
 * outlived its timeout and lands after the clear) must not leave a stale
 * indicator behind. The timeout does not cancel the Slack request, so the
 * compensating write is ordered after the request itself settles.
 */
async function setTrackedAssistantStatus(
  thread: Thread,
  tracker: AssistantStatusTracker,
  status: string,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace
): Promise<void> {
  if (tracker.closed) return
  let applied: Promise<boolean> | undefined
  await setAssistantStatus(thread, status, options, trace, request => {
    applied = request
  })
  if (!applied) return
  backgroundWaitUntil(
    applied
      .then(async wasApplied => {
        if (!wasApplied || !tracker.closed) return
        const owner = openAssistantStatusTrackers.get(thread.id)
        traceLog(options, 'slackbotv2_assistant_status_late_write_reverted', trace, {
          restored_newer_render_status: Boolean(owner)
        })
        if (owner) {
          await setTrackedAssistantStatus(thread, owner, owner.current, options, trace)
        } else {
          await setAssistantStatus(thread, '', options, trace)
        }
      })
      .catch(() => undefined)
  )
}

async function closeAssistantStatus(
  thread: Thread,
  tracker: AssistantStatusTracker,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace
): Promise<void> {
  tracker.closed = true
  if (openAssistantStatusTrackers.get(thread.id) === tracker) {
    openAssistantStatusTrackers.delete(thread.id)
  }
  await setAssistantStatus(thread, '', options, trace)
}

/**
 * Slack hides the thread-wide assistant status when a new message is posted
 * in the thread, and the steering handoff deliberately leaves the status to
 * the active run. Once api-rs reports the follow-up delivered to (or failed
 * for) that still-running execution, restore the run's latest status instead
 * of leaving the thread without an indicator until the next activity summary
 * (which may never arrive).
 */
async function* restoreAssistantStatusAfterSteering(
  thread: Thread,
  stream: AsyncIterable<SlackbotV2RendererSource>,
  tracker: AssistantStatusTracker,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace
): AsyncIterable<SlackbotV2RendererSource> {
  for await (const event of stream) {
    const steeringEvent = steeringEventKind(event)
    if (steeringEvent) {
      traceLog(
        options,
        tracker.closed
          ? 'slackbotv2_assistant_status_restore_skipped_closed'
          : 'slackbotv2_assistant_status_restored_after_steering',
        trace,
        { steering_event: steeringEvent }
      )
      await setTrackedAssistantStatus(thread, tracker, tracker.current, options, trace)
      continue
    }
    yield event
  }
}

function steeringEventKind(event: SlackbotV2RendererSource): string | null {
  const eventKind = sessionEventKind(event)
  return eventKind === SESSION_STEERING_DELIVERED_EVENT || eventKind === SESSION_STEERING_FAILED_EVENT
    ? eventKind
    : null
}

function sessionEventKind(event: SlackbotV2RendererSource): unknown {
  if (!event || typeof event !== 'object') return null
  return 'eventKind' in event ? event.eventKind : 'event' in event ? event.event : ''
}

function rendererOptions(
  thread: Thread,
  options: SlackbotV2Options,
  capture?: { diverged: boolean },
  trace?: SlackbotV2Trace,
  statusTracker?: AssistantStatusTracker
): CodexAppServerToChatStreamOptions {
  const mapper = options.mapper
  return {
    ...mapper,
    logInfo: rendererLogInfo(options, capture),
    // A Slack stop ends the reply without an interruption notice.
    silentInterrupt: true,
    ...(options.activitySummaryStatusEnabled ? { summarizedTasks: true } : {}),
    async onRendererEvent(event: RendererEvent) {
      await mapper?.onRendererEvent?.(event)
      if (event.type === 'renderer.title.update') {
        await setAssistantTitle(thread, event.title, options)
      }
      if (event.type === 'renderer.status' && options.activitySummaryStatusEnabled) {
        if (statusTracker) {
          statusTracker.current = event.status
          await setTrackedAssistantStatus(thread, statusTracker, event.status, options, trace)
        } else {
          await setAssistantStatus(thread, event.status, options, trace)
        }
      }
    }
  }
}

/**
 * Renderer options for the final-answer fallback drain: no Slack side effects
 * (no assistant title updates) and renderer hooks must not be able to fail
 * the delivery.
 */
function fallbackRendererOptions(options: SlackbotV2Options): CodexAppServerToChatStreamOptions {
  const mapper = options.mapper
  return {
    ...mapper,
    logInfo: rendererLogInfo(options),
    silentInterrupt: true,
    async onRendererEvent(event: RendererEvent) {
      try {
        await mapper?.onRendererEvent?.(event)
      } catch {
        // Fallback delivery must not depend on renderer side-effect hooks.
      }
    }
  }
}

function renderRetryDelayMs(attempt: number): number {
  return Math.min(RENDER_RETRY_INITIAL_DELAY_MS * 2 ** attempt, RENDER_RETRY_MAX_DELAY_MS)
}

async function sleep(ms: number): Promise<void> {
  await new Promise(resolve => setTimeout(resolve, ms))
}

async function setInitialAssistantStatus(
  thread: Thread,
  options: SlackbotV2Options,
  trace?: SlackbotV2Trace
): Promise<boolean> {
  const startedAtMs = nowMs()
  const visible = await setAssistantStatus(
    thread,
    options.assistantStatus ?? 'Thinking...',
    options,
    trace
  )
  traceLog(options, 'slackbotv2_forward_initial_status_set', trace, {
    phase_ms: elapsedMs(startedAtMs),
    visible
  })
  return visible
}

async function setAssistantStatus(
  thread: Thread,
  status: string,
  options?: SlackbotV2Options,
  trace?: SlackbotV2Trace,
  /** Receives the Slack request itself, which may settle after the timeout. */
  onRequest?: (applied: Promise<boolean>) => void
): Promise<boolean> {
  const startedAtMs = nowMs()
  const normalizedStatus = normalizeAssistantStatus(status)
  const target = slackAssistantTarget(thread)
  const adapter = thread.adapter as SlackAssistantAdapter
  const nativeSessionStatus = options?.agentViewEnabled === true
  const hasStatusAdapter = nativeSessionStatus
    ? Boolean(adapter.setSessionStatus)
    : Boolean(adapter.setAssistantStatus)
  const fields = {
    has_adapter: hasStatusAdapter,
    has_target: Boolean(target),
    operation: normalizedStatus ? 'set' : 'clear',
    status_empty: !normalizedStatus
  }
  if (options) traceLog(options, 'slackbotv2_assistant_status_started', trace, fields)
  if (!target || !hasStatusAdapter) {
    if (options) {
      traceLog(options, 'slackbotv2_assistant_status_complete', trace, {
        ...fields,
        phase_ms: elapsedMs(startedAtMs),
        visible: false
      })
    }
    return false
  }
  const stopPendingLog = options
    ? startPendingOperationLog(
        options,
        'slackbotv2_assistant_status_pending',
        trace,
        fields,
        startedAtMs
      )
    : () => undefined
  try {
    const visible = await withSlackApiTimeout(options, 'set assistant status', () => {
      const request = ignoreAssistantError(() =>
        nativeSessionStatus
          ? adapter.setSessionStatus!(
              target.channel,
              target.threadTs,
              normalizedStatus ? 'processing' : 'active'
            )
          : adapter.setAssistantStatus!(
              target.channel,
              target.threadTs,
              normalizedStatus,
              normalizedStatus ? [normalizedStatus] : undefined
            )
      )
      onRequest?.(request)
      return request
    })
    if (options) {
      traceLog(options, 'slackbotv2_assistant_status_complete', trace, {
        ...fields,
        phase_ms: elapsedMs(startedAtMs),
        visible
      })
    }
    return visible
  } catch (error) {
    if (options) {
      traceWarn(options, 'slackbotv2_assistant_status_failed', trace, {
        ...fields,
        error: errorMessage(error),
        phase_ms: elapsedMs(startedAtMs)
      })
    }
    return false
  } finally {
    stopPendingLog()
  }
}

function normalizeAssistantStatus(status: string): string {
  const oneLine = status.replace(/\s+/g, ' ').trim()
  const chars = Array.from(oneLine)
  if (chars.length <= ASSISTANT_STATUS_MAX_CHARS) return oneLine
  return `${chars.slice(0, ASSISTANT_STATUS_MAX_CHARS - 3).join('').trimEnd()}...`
}

async function setAssistantTitle(
  thread: Thread,
  title: string | undefined,
  options?: SlackbotV2Options,
  trace?: SlackbotV2Trace
): Promise<void> {
  const normalized = title?.trim()
  if (!normalized) return
  const startedAtMs = nowMs()
  const target = slackAssistantTarget(thread)
  const adapter = thread.adapter as SlackAssistantAdapter
  if (!target || !adapter.setAssistantTitle) return
  try {
    await withSlackApiTimeout(options, 'set assistant title', () =>
      ignoreAssistantError(() =>
        adapter.setAssistantTitle!(target.channel, target.threadTs, clipOneLine(normalized, 80))
      )
    )
  } catch (error) {
    if (options) {
      traceWarn(options, 'slackbotv2_assistant_title_failed', trace, {
        error: errorMessage(error),
        phase_ms: elapsedMs(startedAtMs)
      })
    }
  }
}

async function ignoreAssistantError(fn: () => Promise<void>): Promise<boolean> {
  try {
    await fn()
    return true
  } catch {
    // Assistant status/title are Slack UI polish. Rendering should continue if unsupported.
    return false
  }
}

function slackAssistantTarget(thread: Thread): { channel: string; threadTs: string } | null {
  const parts = thread.id.split(':')
  if (parts[0] !== 'slack' || !parts[1] || !parts[2]) return null
  return { channel: parts[1], threadTs: parts[2] }
}

function titleFromMessage(text: string, userName = 'centaur'): string {
  const mentionless = text
    .replace(/<@[A-Z0-9]+(?:\|[^>]+)?>/g, '')
    .replace(new RegExp(`^\\s*@?${escapeRegExp(userName)}\\b[:,]?\\s*`, 'i'), '')
    .replace(/^@\S+\s+/, '')
    .trim()
  return clipOneLine(mentionless || 'Centaur task', 80)
}

function clipOneLine(value: string, max: number): string {
  const oneLine = value.replace(/\s+/g, ' ').trim()
  if (oneLine.length <= max) return oneLine
  return `${oneLine.slice(0, Math.max(0, max - 1)).trimEnd()}...`
}

function waitUntil(c: { executionCtx: WaitUntilContext }, promise: Promise<unknown>): void {
  try {
    c.executionCtx.waitUntil(promise)
  } catch {
    void promise.catch(() => undefined)
  }
}
