import type { GenerativeUiOptions } from './generative-ui'
import type { RustSessionStreamEvent } from '@centaur/harness-events'
import type { CodexAppServerToChatStreamOptions } from '@centaur/rendering'
import type { Attachment, Chat, Logger, SerializedMessage, StateAdapter } from 'chat'
import type { Hono } from 'hono'
import type pg from 'pg'
import type { ChannelDefaults } from './channel-defaults'
import type { ProactivityRule, ProactivityRules } from './proactivity-rules'
import type { HarnessOverrides } from './overrides'
import type { SlackDisplayTextSource } from './slack-display-text'

export type JsonPrimitive = string | number | boolean | null
export type JsonValue = JsonPrimitive | JsonObject | JsonValue[]
export type JsonObject = { [key: string]: JsonValue | undefined }

export type SlackbotV2ApiAuthor = {
  fullName: string
  isBot: boolean | 'unknown'
  isMe: boolean
  userId: string
  userName: string
}

export type SlackbotV2ApiAttachment = {
  dataBase64?: string
  dataBase64Omitted?: string
  fetchError?: string
  fetchMetadata?: Record<string, string>
  fileId?: string
  height?: number
  mimeType?: string
  name?: string
  size?: number
  type: Attachment['type']
  url?: string
  width?: number
}

export type SlackbotV2ApiMessageLink = {
  description?: string
  imageUrl?: string
  isSlackMessage?: boolean
  siteName?: string
  title?: string
  url: string
}

export type SlackbotV2ApiMessage = {
  attachments: SlackbotV2ApiAttachment[]
  author: SlackbotV2ApiAuthor
  displayText?: string
  displayTextSource?: SlackDisplayTextSource
  id: string
  isMention: boolean
  links?: SlackbotV2ApiMessageLink[]
  raw: unknown
  rawSlackAttachmentCount?: number
  rawSlackBlockCount?: number
  teamId: string
  text: string
  threadId: string
  timestamp: string
}

export type SlackbotV2SessionMessageRole = 'user' | 'assistant' | 'system' | 'tool'

export type SlackbotV2SessionMessage = {
  client_message_id?: string
  metadata: JsonObject
  parts: JsonValue[]
  role: SlackbotV2SessionMessageRole
}

export type SlackbotV2AppendMessagesRequest = {
  messages: SlackbotV2SessionMessage[]
}

/**
 * Whether api-rs delivered the appended user messages to an active execution.
 * Absent from older api-rs builds and from appends without a user message.
 * `no_active_execution` and `not_delivered` guarantee no harness saw them;
 * after `delivery_unknown` the harness may have.
 */
export type SlackbotV2AppendSteering = {
  status: 'delivered' | 'delivery_unknown' | 'no_active_execution' | 'not_delivered'
  execution_id?: string
}

export type SlackbotV2CreateSessionRequest = {
  /** Explicitly requested harness; omitted when falling back to existing/persona/default. */
  harness_type?: string
  /** Fallback harness for a new session when harness_type is omitted and the persona sets none. */
  default_harness_type?: string
  metadata: JsonObject
  /** 'restart': switch the thread to harness_type if it's pinned to another harness. */
  on_harness_conflict?: 'reject' | 'restart'
  /** Persona requested when the thread is created; the API pins the first persisted value. */
  persona_id?: string
}

export type SlackbotV2ExecuteSessionRequest = {
  idempotency_key?: string
  idle_timeout_ms?: number
  input_lines: string[]
  max_duration_ms?: number
  metadata: JsonObject
}

export type SlackbotV2ExecuteSessionResponse = {
  execution_id: string
  model?: string
  ok: boolean
  reasoning?: string
  status: string
  thread_key: string
}

export type SlackbotV2InterruptSessionResponse = {
  execution_id?: string
  interrupted: boolean
  ok: boolean
  thread_key: string
}

export type SlackbotV2Fetch = (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>

export type SlackbotV2BlockActionPayload = {
  workflow_message?: JsonObject
  action_id: string
  action_ts?: string
  block_id?: string
  channel_id?: string
  message_id: string
  message_ts?: string
  team_id?: string
  thread_id: string
  thread_ts?: string
  type: 'block_actions'
  user_id: string
  user_name: string
  value?: string
}

export type SlackbotV2Mode = 'webhook' | 'socket'

export type SlackbotV2Options = {
  allowedExternalTeamIds?: readonly string[]
  apiKey?: string
  apiUrl: string
  /** Enable Slack's Agent messaging experience. Must match the app manifest. */
  agentViewEnabled?: boolean
  assistantStatus?: string
  /**
   * When enabled, session.activity_summary events update Slack's assistant
   * status and a single compact task block in Slack's timeline instead of
   * raw reasoning or individual tool tasks.
   */
  activitySummaryStatusEnabled?: boolean
  /** Join public channels after Slack channel_created events. */
  autoJoinCreatedChannels?: boolean
  /** Named bot slug when this instance serves a Console-managed Slack bot. */
  botSlug?: string
  botToken: string
  botUserId?: string
  /** Controls whether response metadata renders on the first, every, or no live responses. */
  responseMetadataMode?: 'first' | 'always' | 'never'
  /** Include the Codex service tier in response metadata footers when they render. */
  responseServiceTierEnabled?: boolean
  /**
   * Per-channel default persona/harness/model/provider/reasoning, keyed by Slack
   * conversation id (SLACKBOTV2_CHANNEL_DEFAULTS). See channel-defaults.ts.
   */
  channelDefaults?: ChannelDefaults
  /**
   * Harness for new threads when no --claude/--amp/--codex/--hermes/--pi/--omp
   * flag is given (HarnessType wire value: codex | amp | claudecode | hermes |
   * pi | omp). Defaults to codex.
   */
  defaultHarnessType?: string
  enabledHarnesses?: readonly string[]
  fetch?: SlackbotV2Fetch
  /**
   * Render a json-render card from a fenced `json-render` block in the final
   * answer (see generative-ui.ts). Off when unset: the block stays a code block.
   */
  generativeUi?: GenerativeUiOptions
  /**
   * Deployment-configured default model per harness wire value (claudecode |
   * codex | pi | omp), from the CLAUDE_MODEL / CODEX_MODEL /
   * CENTAUR_PI_MODEL / CENTAUR_OMP_MODEL env vars the chart mirrors
   * out of sandbox.extraEnv. Display/metadata only — never forwarded to the
   * harness. Unset harnesses fall back to the models pinned in this repo's
   * harness config files (see response-context.ts).
   */
  harnessDefaultModels?: Record<string, string>
  /**
   * Deployment-configured default reasoning per Codex-compatible harness,
   * mirrored from CODEX_MODEL_REASONING_EFFORT. Display only; explicit and
   * channel reasoning selections are forwarded separately on each turn.
   */
  harnessDefaultReasoning?: Record<string, string>
  /** Strategy for resolving message-level harness/model/provider/reasoning overrides. */
  messageOverridesStrategy?: MessageOverridesStrategy
  /**
   * Reply without a mention in threads where the bot was mentioned, and to
   * messages that match a prompt, when the classifier decides a message calls
   * for a response. Off when unset.
   */
  proactivity?: SlackbotV2ProactivityOptions
  /**
   * Backoff delays between in-process retries of a Slack handoff after a
   * retryable session API failure. Slack's own webhook redelivery cannot
   * drive these retries: Slack times deliveries out after ~3s, so its
   * redelivery races the still-running original attempt, is deduped, and is
   * acknowledged before the original attempt fails. The bot retries locally
   * instead and posts a visible error once the delays are exhausted.
   */
  handoffRetryDelaysMs?: readonly number[]
  /** Milliseconds before an idle execution pauses its sandbox. Defaults to up to 3h. */
  idleTimeoutMs?: number
  logger?: Logger
  maxDurationMs?: number
  postgresPool?: pg.Pool
  postgresUrl?: string
  recoverRenderObligationsOnStart?: boolean
  /** Maximum Slack message age eligible for startup render recovery. */
  renderRecoveryMaxObligationAgeMs?: number
  /** Per-thread deadline for one recovery attempt during the startup scan. */
  renderRecoveryThreadTimeoutMs?: number
  /** Deadline for Centaur session API HTTP calls made during Slack handoff. */
  sessionApiTimeoutMs?: number
  /** Connection mode: 'webhook' (default) or 'socket'. */
  mode?: SlackbotV2Mode
  /** Slack App-Level Token (xapp-..., connections:write). Required in socket mode. */
  appToken?: string
  /** Optional grace window before a disconnected socket marks /health 503. */
  socketModeDisconnectStaleMs?: number
  /** Retry transient initial Socket Mode start failures in the background (used for named bots). */
  socketModeRetryInitialStart?: boolean
  /** Invoked when Socket Mode hits an unrecoverable auth error after starting. */
  onSocketModeFatal?: (error: unknown) => void
  signingSecret?: string
  slackApiUrl?: string
  /** Bot workspace team ID resolved once from Slack's auth.test response. */
  slackHomeTeamId?: string
  /** Deadline for optional Slack Web API metadata lookups. */
  slackApiTimeoutMs?: number
  state?: StateAdapter
  stateKeyPrefix?: string
  /** React to mentioned messages that start an execution until the response is posted. */
  ackReactionEnabled?: boolean
  /** Slack emoji name used for turn-start acknowledgements. */
  ackReactionName?: string
  /** React to mentioned messages that are forwarded into an active execution. */
  steeringReactionEnabled?: boolean
  /** Slack emoji name used for active-execution acknowledgements. */
  steeringReactionName?: string
  streamTaskDisplayMode?: 'none' | 'plan' | 'timeline'
  triggerBotAllowlist?: readonly string[]
  userName?: string
  mapper?: CodexAppServerToChatStreamOptions
}

export type MessageOverridesStrategyInput = { text: string }

export type MessageOverridesStrategyResult = {
  cleanedText?: string
  overrides: HarnessOverrides
}

export type MessageOverridesStrategy = (
  input: MessageOverridesStrategyInput
) => Promise<MessageOverridesStrategyResult>

export type ProactivityPolicy = 'when_mentioned' | 'always' | 'single_player'

export type SlackbotV2ProactivityOptions = {
  classifier: ProactiveClassifier
  /**
   * Quiet period an idle thread waits for before classifying, so a message
   * sent in parts gets one decision and one turn. 0 or unset classifies each
   * message at once.
   */
  debounceMs?: number
  /**
   * Which threads may receive proactive replies:
   * - `single_player`: only threads with at most one non-bot participant (default).
   * - `always`: any eligible thread, including multiplayer threads.
   */
  policy?: Exclude<ProactivityPolicy, 'when_mentioned'>
  /** Rules that remove the need for a mention. See proactivity-rules.ts. */
  rules?: ProactivityRules
  /** Deadline for one classifier decision; a late decision declines. Defaults to 2s. */
  timeoutMs?: number
}

export type ProactiveThreadMessage = {
  author: string
  /** Whether this bot wrote the message. */
  fromBot: boolean
  text: string
}

export type ProactiveClassifierInput = {
  botName: string
  /**
   * The channel's operator rules, in order. When set, decide which rule, if
   * any, the message meets first; otherwise apply the built-in
   * mentioned-thread rules.
   */
  rules?: ProactivityRule[]
  /** Earlier thread messages, oldest first. */
  history: ProactiveThreadMessage[]
  /**
   * Messages sent in quick succession just before `message`, oldest first,
   * judged together with it as the newest message.
   */
  burst?: ProactiveThreadMessage[]
  message: ProactiveThreadMessage
}

export type ProactiveDecision = {
  respond: boolean
  /**
   * The backend's probability that the bot should reply, when it reports one.
   * With rules, the matched rule's probability, else the highest.
   */
  probability?: number
  /** With rules, the name of the first rule the message meets. */
  rule?: string
}

/**
 * Decides whether an unmentioned message in an eligible thread should get a
 * reply. Implementations wrap one model backend; a thrown error or an aborted
 * signal declines.
 */
export type ProactiveClassifier = (
  input: ProactiveClassifierInput,
  signal: AbortSignal
) => Promise<ProactiveDecision>

export type SlackbotV2 = {
  app: Hono
  chat: Chat
  /** Starts Socket Mode when configured; no-op in webhook mode. */
  start?(): Promise<void>
  /**
   * Stops Socket Mode (if active) and waits up to `timeoutMs` for in-flight
   * handoffs and replies. Resolves to how many are still running.
   */
  drain(timeoutMs: number): Promise<number>
}

export type SlackbotV2ThreadState = {
  activeExecution?: boolean
  /**
   * The message whose turn set activeExecution, so an older render's cleanup
   * leaves a newer turn's state alone. Null clears persisted state.
   */
  activeTurnMessageId?: string | null
  executedMessageIds?: string[]
  forwardedMessageIds?: string[]
  /** Last thread-level harness selected by Slack flags. Null clears persisted state. */
  harnessType?: string | null
  historyForwarded?: boolean
  lastEventId?: number
  /** Last thread-level model selected by Slack flags. Null clears persisted state. */
  model?: string | null
  /** Persona pinned by the session API. Null means the thread is pinned without a persona. */
  personaId?: string | null
  /**
   * Set when the bot joins the thread (a mention or a proactive reply) and
   * false after a stop, which silences proactive replies until a mention.
   */
  proactiveEligible?: boolean
  /**
   * When someone pressed the mute button on a proactive reply. While set, no
   * proactive message may start or steer a turn, even one accepted before the
   * click; the next mention clears it. Null clears persisted state.
   */
  proactiveMutedAt?: number | null
  /** Proactivity rules whose context a turn in this thread already carried. */
  proactiveRulesSent?: string[]
  /**
   * Fingerprint of the generative UI note a turn in this thread already
   * carried. The note rides only on the first execute turn (and again after
   * a harness restart or a note change); later turns have it in context.
   * Null clears persisted state.
   */
  generativeUiNoteSent?: string | null
  /** Last thread-level model provider selected by Slack flags. Null clears persisted state. */
  provider?: string | null
  renderObligation?: SlackbotV2RenderObligation | null
  /**
   * When a user last stopped this thread (ms). An execution still being
   * handed off for a message sent before then must not run.
   */
  stopRequestedAt?: number
}

/** A message that missed the turn it was sent to steer and waits for its own. */
export type SlackbotV2PendingTurn = {
  message: SerializedMessage
  proactive?: boolean
  /** The proactivity rule the message matched, resolved again when it runs. */
  proactiveRuleName?: string
  queuedAt: number
}

export type SlackbotV2RenderObligation = {
  afterEventId: number
  executionId: string
  message: SlackbotV2ApiMessage
}

export type SlackbotV2MessageMode = 'append' | 'execute'

export type SlackbotV2RendererSource = RustSessionStreamEvent | JsonObject

export type SlackbotV2Trace = {
  includeContext: boolean
  messageId: string
  mode: SlackbotV2MessageMode
  openStream: boolean
  slackUserId?: string
  startedAtMs: number
  threadId: string
}

export type ForwardSessionInput = {
  afterEventId: number
  executeContextMessages?: SlackbotV2ApiMessage[]
  /**
   * Prepended to the execute message content as a text part. Set when a
   * harness restart discards the previous harness's conversation state so the
   * new harness still sees the thread history.
   */
  contextPreamble?: string
  /**
   * Added before the execute message's text. Set when an operator proactivity
   * rule's match starts the turn, to say why and how to respond.
   */
  proactiveContext?: string
  /**
   * Added before the execute message's text. Set on the first Slack execute
   * turn of a thread (and after a harness restart) when generative UI cards
   * are enabled, to tell the agent how to attach one.
   */
  generativeUiNote?: string
  executionId?: string
  executeMessage?: SlackbotV2ApiMessage
  /** Explicit harness selected by sticky thread flags or classifier. */
  harnessType?: string
  /** Fallback harness (channel default, else deployment default) when harnessType is unset. */
  defaultHarnessType?: string
  /** Harness persisted by api-rs. */
  metadataHarnessType?: string
  messages: SlackbotV2ApiMessage[]
  /** Effective model selected by sticky thread flags (--model/--opus/...). */
  model?: string
  /**
   * Model recorded in execute metadata for downstream readers: the
   * explicit override when one is set, else the configured/baked harness
   * default. Metadata only — never forwarded to the harness (that is `model`).
   */
  metadataModel?: string
  /** Effective persona selected by a sticky --persona=<id> flag. */
  personaId?: string
  /** Effective model provider selected by sticky thread flags (--bedrock); codex only. */
  provider?: string
  /** Per-turn reasoning effort parsed from the `-rsn` flag (Codex/Claude Code). */
  reasoning?: string
  onEventId(eventId: number): void
  openStream: boolean
  threadId: string
  trace?: SlackbotV2Trace
}
