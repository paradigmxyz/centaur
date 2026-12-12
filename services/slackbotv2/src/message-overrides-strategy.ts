import type { Logger } from 'chat'
import {
  HARNESS_CHOICES,
  MODEL_CHOICES,
  PROVIDER_CHOICES,
  REASONING_CHOICES,
  configuredModels,
  mentionsSelectionName,
  type Choice
} from '@centaur/model-catalog'
import {
  extractMessageOverrides,
  modelSelectionNames,
  validateStrategyOverrides
} from './overrides'
import type { MessageOverridesStrategy } from './types'
import { errorMessage, isJsonObject } from './utils'

const DEFAULT_TIMEOUT_MS = 2_000
// Minimum probability that the message asks for a selection at all. Below it,
// every per-field answer is ignored.
const SELECTION_PROBABILITY_THRESHOLD = 0.5
const UNSPECIFIED = 'unspecified'

const INSTRUCTIONS = [
  'You evaluate a Slack message sent to an AI coding bot and decide whether it asks to choose the AI harness, model, provider, or reasoning effort used to answer it.',
  'A selection is an explicit instruction to the bot about how to run, such as "use X", "switch to X", "run this on X", "retry with X", "with high effort", or a leading "using X:" prefix.',
  'A selection counts wherever it appears: at the start, mid-sentence, or at the end of a long request, after quoted text, or alongside other setup such as "Using the reviewer persona and claude fable...". Only the quoted or pasted material itself is excluded.',
  'Asking to use a feature of a specific harness, such as Codex\'s /goal, selects that harness.',
  '"using claude:" or "use claude" with no other Claude model named selects the default Claude model, Opus 5.5.',
  'Only explicit requests count. Words in quoted text, pasted output, code, config values like reasoning=high, task requirements, questions about the bot, or ordinary discussion of model names are not selection requests.',
  'Words merely evoking speed or depth, such as "think deeply", "deep analysis", "quick question", or "a fast answer", select neither a model nor a reasoning effort. "Fast mode", "deep mode", "the fast model", and "the deep model" are explicit Amp model selections.',
  'Reasoning effort is selected only when the user explicitly sets reasoning, effort, or a thinking level, such as "high effort" or "xhigh thinking"; then map magnitude words to the nearest level. Asking the bot to think hard or use its best or strongest thinking does not select a reasoning effort.',
  'A version number always selects that exact model and overrides the default for a family name: "5.6 sol" is gpt-5.6-sol, not the default sol model, and "codex 5.5" or "gpt 5.5" is gpt-5.5. An effort word after a family name, such as "fable xhigh", is not a version.'
].join('\n')

// Only messages that mention a model name or selection term can ask for an
// override, so other messages skip the classifier and its latency. The letter
// lookarounds keep version suffixes ("gpt5", "opus-4.7") and plurals matching
// while ignoring longer words such as "solve" or "terraform".
const SELECTOR_TERM_PATTERN =
  /(?<![a-z])(?:claude|claudecode|codex|amp|nanocode|hermes|pi|omp|opus|sonnet|haiku|fable|gpt|astra|sol|luna|terra|model|harness|provider|reasoning|effort|mode|bedrock|openrouter|think|thinking)(?:s|es)?(?![a-z])/i

function choiceQuestion(name: string, instructions: string, choices: readonly Choice[]) {
  return {
    choices: [
      { value: UNSPECIFIED, description: 'The message does not explicitly request this.' },
      ...choices
    ],
    instructions,
    name,
    type: 'choice'
  }
}

const QUESTIONS = [
  {
    instructions:
      'Does the message explicitly ask to change the AI harness, model, provider, or reasoning effort used to answer it?',
    name: 'selection_request',
    type: 'predicate'
  },
  choiceQuestion('harness', 'Which AI harness does the message explicitly request?', HARNESS_CHOICES),
  choiceQuestion(
    'model',
    'Which AI model does the message explicitly request? Preserve the requested generation.',
    MODEL_CHOICES
  ),
  choiceQuestion(
    'provider',
    'Which inference provider does the message explicitly request?',
    PROVIDER_CHOICES
  ),
  choiceQuestion(
    'reasoning',
    'Which reasoning effort does the message explicitly request? Map magnitude words to the nearest level.',
    REASONING_CHOICES
  )
]

function configuredQuestions() {
  const models = configuredModels()
  const modelChoices = new Map(MODEL_CHOICES.map(choice => [choice.value, {
    ...choice,
    description: `${choice.description} Names: ${modelSelectionNames(choice.value).join('; ')}.`
  }]))
  for (const model of models) {
    // Qualify configured choices so equal model IDs at different providers
    // resolve to distinct routes.
    const value = `${model.provider}/${model.id}`
    modelChoices.set(value, {
      value,
      description: [model.displayName, `Provider: ${model.providerName}`, ...model.aliases, model.description]
        .filter(Boolean).join('; ')
    })
  }
  const providers = new Set([...PROVIDER_CHOICES.map(choice => choice.value), ...models.map(model => model.provider)])
  return QUESTIONS.map(question => {
    if (question.name === 'model') return choiceQuestion('model',
      'Which AI model does the message explicitly request? Preserve the requested generation.', [...modelChoices.values()])
    if (question.name === 'provider') return choiceQuestion('provider',
      'Which inference provider does the message explicitly request?', [...providers].map(value => ({ value })))
    return question
  })
}

export type OpenAiMessageOverridesStrategyOptions = {
  apiKey: string
  baseUrl?: string
  fetch?: typeof fetch
  logger?: Logger
  model: string
  timeoutMs?: number
}

export function createFlagMessageOverridesStrategy(): MessageOverridesStrategy {
  return async ({ text }) => {
    const parsed = extractMessageOverrides(text)
    const { cleanedText, ...overrides } = parsed
    return { cleanedText, overrides }
  }
}

/** Classifies natural-language model selection with the OpenAI Decisions API. */
export function createOpenAiMessageOverridesStrategy(
  options: OpenAiMessageOverridesStrategyOptions
): MessageOverridesStrategy {
  const decisionsUrl = `${(options.baseUrl ?? 'https://api.openai.com/v1').replace(/\/+$/, '')}/decisions`
  const timeoutMs = options.timeoutMs ?? DEFAULT_TIMEOUT_MS
  const fetchFn = options.fetch ?? fetch

  return async ({ text }) => {
    // Explicit model flags are deterministic user commands and bypass the
    // strategy entirely. The wrapper has already removed any persona flag.
    const { cleanedText, ...explicitOverrides } = extractMessageOverrides(text)
    if (Object.values(explicitOverrides).some(value => value !== undefined)) {
      return { cleanedText, overrides: explicitOverrides }
    }

    const strategyText = cleanedText
    if (!strategyText) {
      return { cleanedText, overrides: {} }
    }
    if (!SELECTOR_TERM_PATTERN.test(strategyText) && !mentionsSelectionName(strategyText,
      configuredModels().flatMap(model => [model.id, model.provider, model.displayName, ...model.aliases]))) {
      return { overrides: {} }
    }

    const startedAtMs = Date.now()
    const controller = new AbortController()
    const timeout = setTimeout(() => controller.abort(), timeoutMs)
    try {
      const response = await fetchFn(decisionsUrl, {
        body: JSON.stringify({
          input: [
            { content: INSTRUCTIONS, role: 'developer' },
            { content: strategyText, role: 'user' }
          ],
          model: options.model,
          questions: configuredQuestions()
        }),
        headers: {
          authorization: `Bearer ${options.apiKey}`,
          'content-type': 'application/json'
        },
        method: 'POST',
        signal: controller.signal
      })
      if (!response.ok) {
        throw new Error(
          `message overrides strategy request failed with HTTP ${response.status} ${response.statusText}`
        )
      }
      const answers = decisionAnswers(await response.json())
      const selectionProbability = answers.selection_request?.probability
      const selection = {
        harness: chosenValue(answers.harness),
        model: chosenValue(answers.model),
        provider: chosenValue(answers.provider),
        reasoning: chosenValue(answers.reasoning)
      }
      options.logger?.info('slackbotv2_message_overrides_strategy_response_received', {
        elapsed_ms: Date.now() - startedAtMs,
        model: options.model,
        selected_harness: selection.harness,
        selected_model: selection.model,
        selected_provider: selection.provider,
        selected_reasoning: selection.reasoning,
        selection_probability: selectionProbability
      })
      if (
        typeof selectionProbability !== 'number' ||
        selectionProbability < SELECTION_PROBABILITY_THRESHOLD
      ) {
        return { overrides: {} }
      }
      return { overrides: validateStrategyOverrides(selection) }
    } catch (error) {
      options.logger?.warn('slackbotv2_message_overrides_strategy_request_failed', {
        elapsed_ms: Date.now() - startedAtMs,
        error: errorMessage(error),
        model: options.model,
        timeout_ms: timeoutMs
      })
      return { overrides: {} }
    } finally {
      clearTimeout(timeout)
    }
  }
}

type DecisionAnswer = { choice?: unknown; probability?: unknown; type?: unknown }

function decisionAnswers(value: unknown): Record<string, DecisionAnswer> {
  const answers = isJsonObject(value) && Array.isArray(value.answers) ? value.answers : []
  return Object.fromEntries(
    answers.flatMap(answer =>
      isJsonObject(answer) && typeof answer.name === 'string' ? [[answer.name, answer]] : []
    )
  )
}

// Refusals and the unspecified sentinel both mean "no selection" for a field.
function chosenValue(answer: DecisionAnswer | undefined): string | null {
  return answer?.type === 'choice' &&
    typeof answer.choice === 'string' &&
    answer.choice !== UNSPECIFIED
    ? answer.choice
    : null
}
