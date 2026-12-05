import rawCatalog from '../../../harness/catalog.json'

export interface ReasoningLevelSpec {
  readonly id: string
  readonly displayName: string
  readonly aliases: readonly string[]
  readonly classifierDescription?: string
}

export interface HarnessSpec {
  readonly id: string
  readonly displayName: string
  readonly flagAliases: readonly string[]
  readonly runtime: string
  readonly warmPoolSupported: boolean
  readonly multiProvider: boolean
  readonly strategyChoice: boolean
  readonly strategyReasoning: boolean
  readonly reasoningLevels: readonly string[]
  readonly reasoningWireMap?: Readonly<Record<string, string>>
}

export interface ProviderSpec {
  readonly id: string
  readonly flagAliases: readonly string[]
  readonly impliedHarness: string
  readonly strategyChoice: boolean
}

export interface PiExternalSpec {
  readonly api: string
  readonly baseUrl: string
  readonly input: readonly string[]
  readonly contextWindow: number
  readonly maxTokens: number
}

export interface ModelSpec {
  readonly id: string
  readonly provider: string
  readonly displayName: string
  readonly primaryHarness: string
  readonly aliases?: readonly string[]
  readonly flagShortcut?: boolean
  readonly botRecommended?: boolean
  readonly piSupported: boolean
  readonly strategyChoice: boolean
  readonly classifierDescription?: string
  readonly reasoningEfforts: readonly string[]
  readonly piExternal?: PiExternalSpec
}

export interface ModelCatalog {
  readonly reasoningLevels: readonly ReasoningLevelSpec[]
  readonly harnesses: readonly HarnessSpec[]
  readonly providers: readonly ProviderSpec[]
  readonly models: readonly ModelSpec[]
}

export interface Choice {
  readonly value: string
  readonly description?: string
}

export type ProviderMapping = {
  provider: string
  harnessType: string
  model?: string
}

/** Operator-owned model metadata, carried alongside existing Codex provider config. */
export type CatalogModel = {
  id: string
  provider: string
  providerName: string
  displayName: string
  aliases: string[]
  description?: string
  reasoningEfforts: string[]
  defaultReasoning?: string
  reasoningAliases: Record<string, string>
}

export const CATALOG: ModelCatalog = rawCatalog as ModelCatalog

export const HARNESS_IDS: readonly string[] = CATALOG.harnesses.map(h => h.id)

export const HARNESS_DISPLAY_NAMES: Readonly<Record<string, string>> = Object.fromEntries(
  CATALOG.harnesses.map(h => [h.id, h.displayName])
)

/** Flag name (without `--`) -> HarnessType wire value. */
export const HARNESS_FLAGS: Readonly<Record<string, string>> = Object.fromEntries(
  CATALOG.harnesses.flatMap(h => h.flagAliases.map(alias => [alias, h.id]))
)

export const STRATEGY_HARNESSES: ReadonlySet<string> = new Set(HARNESS_IDS)

export const MULTI_PROVIDER_HARNESSES: ReadonlySet<string> = new Set(
  CATALOG.harnesses.filter(h => h.multiProvider).map(h => h.id)
)

export const STRATEGY_REASONING_HARNESSES: ReadonlySet<string> = new Set(
  CATALOG.harnesses.filter(h => h.strategyReasoning).map(h => h.id)
)

export const HARNESS_CHOICES: readonly Choice[] = CATALOG.harnesses
  .filter(h => h.strategyChoice)
  .map(h => ({ value: h.id }))

export const REASONING_LEVEL_IDS: readonly string[] = CATALOG.reasoningLevels.map(r => r.id)

export const REASONING_DISPLAY_NAMES: Readonly<Record<string, string>> = Object.fromEntries(
  CATALOG.reasoningLevels.map(r => [r.id, r.displayName])
)

export const STRATEGY_REASONING_EFFORTS: ReadonlySet<string> = new Set(REASONING_LEVEL_IDS)

/** Canonical reasoning levels + CLI aliases (`min`, `med`, `hi`, `xhi`, `x-high`). */
export const REASONING_EFFORTS: Readonly<Record<string, string>> = Object.fromEntries(
  CATALOG.reasoningLevels.flatMap(r => [
    [r.id, r.id],
    ...r.aliases.map(alias => [alias, r.id] as const)
  ])
)

export const REASONING_CHOICES: readonly Choice[] = CATALOG.reasoningLevels.map(r => ({
  value: r.id,
  ...(r.classifierDescription ? { description: r.classifierDescription } : {})
}))

export const PROVIDER_FLAGS: Readonly<Record<string, ProviderMapping>> = Object.fromEntries(
  CATALOG.providers.flatMap(p =>
    p.flagAliases.map(alias => [alias, { provider: p.id, harnessType: p.impliedHarness }])
  )
)

export const STRATEGY_PROVIDERS: ReadonlySet<string> = new Set(
  CATALOG.providers.filter(p => p.strategyChoice).map(p => p.id)
)

export const PROVIDER_CHOICES: readonly Choice[] = CATALOG.providers
  .filter(p => p.strategyChoice)
  .map(p => ({ value: p.id }))

/** Claude model aliases usable as `--opus` or `--model opus`. */
export const CLAUDE_MODEL_ALIASES: Readonly<Record<string, string>> = Object.fromEntries(
  CATALOG.models
    .filter(m => m.primaryHarness === 'claudecode' && m.flagShortcut && m.aliases?.length)
    .flatMap(m => m.aliases!.map(alias => [alias, m.id]))
)

export const MODEL_SHORTCUTS: Readonly<Record<string, { harnessType: string; model: string }>> =
  Object.fromEntries(
    CATALOG.models
      .filter(m => m.flagShortcut && m.aliases?.length)
      .flatMap(m =>
        m.aliases!.map(alias => [alias, { harnessType: m.primaryHarness, model: m.id }])
      )
  )

export const STRATEGY_MODEL_HARNESSES: Readonly<Record<string, string>> = Object.fromEntries(
  CATALOG.models.filter(m => m.strategyChoice).map(m => [m.id, m.primaryHarness])
)

export const MODEL_CHOICES: readonly Choice[] = CATALOG.models
  .filter(m => m.strategyChoice)
  .map(m => ({
    value: m.id,
    ...(m.classifierDescription ? { description: m.classifierDescription } : {})
  }))

/** Default GPT family alias by model id (e.g. `gpt-6.2-sol` -> `sol`). */
export const GPT_FAMILY_DEFAULT_ALIASES: Readonly<Record<string, string>> = Object.fromEntries(
  CATALOG.models
    .filter(m => m.provider === 'openai' && m.aliases?.length)
    .map(m => [m.id, m.aliases![0]!])
)

const HARNESS_BY_ID: ReadonlyMap<string, HarnessSpec> = new Map(
  CATALOG.harnesses.map(h => [h.id, h])
)

const MODEL_BY_ID: ReadonlyMap<string, ModelSpec> = new Map(
  CATALOG.models.map(m => [m.id.toLowerCase(), m])
)

const CLAUDE_MODELS: readonly ModelSpec[] = CATALOG.models.filter(
  m => m.primaryHarness === 'claudecode'
)
const CODEX_MODELS: readonly ModelSpec[] = CATALOG.models.filter(
  m => m.primaryHarness === 'codex'
)

/** Normalize a reasoning effort string (canonical or alias), or undefined if unknown. */
export function normalizeReasoningEffort(value?: string | null): string | undefined {
  const key = value?.trim().toLowerCase()
  if (!key) return undefined
  return REASONING_EFFORTS[key]
}

/**
 * Returns the requested reasoning effort if the built-in (harness, model) pair
 * supports it, otherwise undefined.
 */
export function reasoningForBuiltInModel(
  harnessType: string | null | undefined,
  model: string | null | undefined,
  reasoning: string | null | undefined
): string | undefined {
  const harness = harnessType?.trim().toLowerCase()
  const selectedModel = model?.trim().toLowerCase()
  const effort = reasoning?.trim().toLowerCase()
  if (!harness || !effort) return undefined

  const harnessSpec = HARNESS_BY_ID.get(harness)
  if (!harnessSpec || harnessSpec.reasoningLevels.length === 0) return undefined

  if (harness === 'claudecode') {
    const matched = selectedModel
      ? CLAUDE_MODELS.find(
          m => selectedModel === m.id || selectedModel.startsWith(`${m.id}-20`)
        )
      : undefined
    const supported = matched ? matched.reasoningEfforts : harnessSpec.reasoningLevels
    return supported.includes(effort) ? effort : undefined
  }

  if (harness === 'pi' || harness === 'omp') {
    return harnessSpec.reasoningLevels.includes(effort) ? effort : undefined
  }

  if (!selectedModel) return undefined
  if (harness !== 'codex' && harness !== 'nanocode') return undefined

  if (selectedModel === 'gpt-5.6') {
    return MODEL_BY_ID.get('gpt-5.6-sol')?.reasoningEfforts.includes(effort)
      ? effort
      : undefined
  }

  const matched = CODEX_MODELS.find(
    m => selectedModel === m.id || selectedModel.startsWith(`${m.id}-20`)
  )
  return matched?.reasoningEfforts.includes(effort) ? effort : undefined
}

export function configuredModels(): CatalogModel[] {
  const raw = process.env.CODEX_CUSTOM_PROVIDERS
  if (!raw) return []
  try {
    const providers = JSON.parse(raw)
    if (!isObject(providers)) return []
    return Object.entries(providers).flatMap(([provider, config]) => {
      if (!isObject(config) || !isObject(config.models)) return []
      return Object.entries(config.models).flatMap(([id, model]) => {
        if (!isObject(model)) return []
        const efforts = strings(model.reasoningEfforts)
        const aliases = isObject(model.reasoningAliases)
          ? Object.fromEntries(
              Object.entries(model.reasoningAliases).filter(
                (entry): entry is [string, string] =>
                  typeof entry[1] === 'string' && efforts.includes(entry[1])
              )
            )
          : {}
        return [
          {
            id,
            provider,
            providerName: typeof config.name === 'string' ? config.name : provider,
            displayName: typeof model.displayName === 'string' ? model.displayName : id,
            aliases: strings(model.aliases),
            description: typeof model.description === 'string' ? model.description : undefined,
            reasoningEfforts: efforts,
            defaultReasoning:
              typeof model.defaultReasoning === 'string' &&
              efforts.includes(model.defaultReasoning)
                ? model.defaultReasoning
                : undefined,
            reasoningAliases: aliases
          }
        ]
      })
    })
  } catch {
    return []
  }
}

export function findConfiguredModel(
  value: string | null | undefined,
  provider?: string | null
): CatalogModel | undefined {
  if (!value) return undefined
  const key = value.trim().toLowerCase()
  const matches = configuredModels().filter(
    model =>
      (!provider || model.provider === provider) &&
      [model.id, `${model.provider}/${model.id}`, ...model.aliases].some(
        name => name.toLowerCase() === key
      )
  )
  return matches.length === 1 ? matches[0] : undefined
}

export function configuredModelReasoning(
  model: CatalogModel,
  requested?: string | null
): string | undefined {
  const value = requested?.trim().toLowerCase() || model.defaultReasoning
  if (!value) return undefined
  const effective = model.reasoningAliases[value] ?? value
  return model.reasoningEfforts.includes(effective) ? effective : model.defaultReasoning
}

export function mentionsSelectionName(text: string, names: string[]): boolean {
  // Quoted/pasted selections are context, not authorization to replace a pinned model.
  const prose = text
    .replace(/```[\s\S]*?```/g, '')
    .replace(/`([^`]+)`/g, '$1')
    .replace(/^\s*>.*$/gm, '')
    .replace(/"[^"\n]*"|“[^”\n]*”/g, '')
  return names.some(
    name =>
      name.length > 0 &&
      new RegExp(
        `(?<![a-z0-9])${name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}(?![a-z0-9]|[.-][0-9])`,
        'i'
      ).test(prose)
  )
}

function strings(value: unknown): string[] {
  return Array.isArray(value)
    ? value.filter((item): item is string => typeof item === 'string' && item.length > 0)
    : []
}

function isObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}
