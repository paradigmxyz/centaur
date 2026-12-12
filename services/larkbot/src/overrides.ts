import { isJsonObject, stringValue } from "./utils";

export type LarkHarnessOverrides = {
  harnessType?: string;
  model?: string;
  personaId?: string;
  provider?: string;
  reasoning?: string;
};

export type LarkMessageOverrides = LarkHarnessOverrides & {
  cleanedText: string;
};

export type LarkChatDefaultConfig = LarkHarnessOverrides;

export type LarkSlashCommand =
  | { kind: "help" }
  | { kind: "new" }
  | { kind: "status" };

const HARNESS_FLAGS: Record<string, string> = {
  amp: "amp",
  claude: "claudecode",
  "claude-code": "claudecode",
  claudecode: "claudecode",
  codex: "codex",
  hermes: "hermes",
  nanocode: "nanocode",
  omp: "omp",
  pi: "pi",
};

const CLAUDE_MODEL_ALIASES: Record<string, string> = {
  fable: "claude-fable-5-2",
  haiku: "claude-haiku-5-5",
  opus: "claude-opus-5-5",
  sonnet: "claude-sonnet-5-5",
};

const REASONING_EFFORTS: Record<string, string> = {
  none: "none",
  minimal: "minimal",
  min: "minimal",
  low: "low",
  medium: "medium",
  med: "medium",
  high: "high",
  hi: "high",
  xhigh: "xhigh",
  xhi: "xhigh",
  "x-high": "xhigh",
  max: "max",
  ultra: "ultra",
};

const FLAG_SEP = String.raw`(?:[^\S\r\n]*=[^\S\r\n]*|[^\S\r\n]+)`;
const FLAG_BOUNDARY = String.raw`(?=[^\S\r\n]|\r?\n|\r|$)`;

function valueFlagPattern(flag: string, valuePattern: string): RegExp {
  return new RegExp(
    String.raw`(?:^|[^\S\r\n])` +
      flag.replace(/[.*+?^${}()|[\]\\]/g, "\\$&") +
      FLAG_SEP +
      `(` +
      valuePattern +
      `)` +
      FLAG_BOUNDARY,
    "i",
  );
}

const MODEL_FLAG_RE = valueFlagPattern("--model", String.raw`[A-Za-z0-9][A-Za-z0-9._/-]*`);
const PROVIDER_FLAG_RE = valueFlagPattern("--provider", String.raw`[A-Za-z][A-Za-z0-9_-]*`);
const PERSONA_FLAG_RE = valueFlagPattern("--persona", String.raw`[A-Za-z0-9][A-Za-z0-9._-]*`);
const REASONING_FLAG_RE = valueFlagPattern("-rsn", String.raw`[A-Za-z-]+`);

const BARE_HARNESS_RE = new RegExp(
  String.raw`(?:^|[^\S\r\n])--(` +
    Object.keys(HARNESS_FLAGS)
      .sort((a, b) => b.length - a.length)
      .join("|") +
    `)` +
    FLAG_BOUNDARY,
  "i",
);

const BARE_MODEL_SHORTCUT_RE = new RegExp(
  String.raw`(?:^|[^\S\r\n])--(` +
    Object.keys(CLAUDE_MODEL_ALIASES).join("|") +
    `)` +
    FLAG_BOUNDARY,
  "i",
);

const BARE_BEDROCK_RE = new RegExp(
  String.raw`(?:^|[^\S\r\n])--(bedrock)` + FLAG_BOUNDARY,
  "i",
);

function stripMatch(text: string, match: RegExpExecArray): string {
  const before = text.slice(0, match.index);
  const after = text.slice(match.index + match[0].length);
  const joined = before && after ? `${before} ${after}` : `${before}${after}`;
  return joined.replace(/[^\S\r\n]{2,}/g, " ").trim();
}

/**
 * Extract inline harness/model/persona/reasoning overrides (`--claude`, `--codex`,
 * `--opus`, `--sonnet`, `--model <id>`, `-rsn <effort>`, `--persona <id>`,
 * `--provider <name>`, `--bedrock`) and strip them from the prompt text.
 */
export function extractLarkMessageOverrides(text: string): LarkMessageOverrides {
  let cleaned = text;
  let harnessType: string | undefined;
  let model: string | undefined;
  let personaId: string | undefined;
  let provider: string | undefined;
  let reasoning: string | undefined;

  const modelMatch = MODEL_FLAG_RE.exec(cleaned);
  if (modelMatch) {
    const raw = modelMatch[1]!;
    model = CLAUDE_MODEL_ALIASES[raw.toLowerCase()] ?? raw;
    cleaned = stripMatch(cleaned, modelMatch);
  }

  const reasoningMatch = REASONING_FLAG_RE.exec(cleaned);
  if (reasoningMatch) {
    const normalized = REASONING_EFFORTS[reasoningMatch[1]!.toLowerCase()];
    if (normalized) {
      reasoning = normalized;
      cleaned = stripMatch(cleaned, reasoningMatch);
    }
  }

  const personaMatch = PERSONA_FLAG_RE.exec(cleaned);
  if (personaMatch) {
    personaId = personaMatch[1]!;
    cleaned = stripMatch(cleaned, personaMatch);
  }

  const providerMatch = PROVIDER_FLAG_RE.exec(cleaned);
  if (providerMatch) {
    provider = providerMatch[1]!;
    cleaned = stripMatch(cleaned, providerMatch);
  }

  const bedrockMatch = BARE_BEDROCK_RE.exec(cleaned);
  if (bedrockMatch) {
    provider ??= "amazon-bedrock";
    harnessType ??= "codex";
    cleaned = stripMatch(cleaned, bedrockMatch);
  }

  const shortcutMatch = BARE_MODEL_SHORTCUT_RE.exec(cleaned);
  if (shortcutMatch) {
    const alias = shortcutMatch[1]!.toLowerCase();
    model ??= CLAUDE_MODEL_ALIASES[alias];
    harnessType ??= "claudecode";
    cleaned = stripMatch(cleaned, shortcutMatch);
  }

  const harnessMatch = BARE_HARNESS_RE.exec(cleaned);
  if (harnessMatch) {
    harnessType = HARNESS_FLAGS[harnessMatch[1]!.toLowerCase()];
    cleaned = stripMatch(cleaned, harnessMatch);
  }

  return {
    cleanedText: cleaned,
    ...(harnessType ? { harnessType } : {}),
    ...(model ? { model } : {}),
    ...(personaId ? { personaId } : {}),
    ...(provider ? { provider } : {}),
    ...(reasoning ? { reasoning } : {}),
  };
}

/**
 * Parse `LARKBOT_CHAT_DEFAULTS` JSON mapping `chatId` (or `"*"`) to default
 * harness/model/persona/reasoning settings.
 */
export function parseLarkChatDefaults(
  raw: string | undefined,
): Record<string, LarkChatDefaultConfig> | undefined {
  const trimmed = raw?.trim();
  if (!trimmed) return undefined;
  try {
    const parsed = JSON.parse(trimmed);
    if (!isJsonObject(parsed)) return undefined;
    const out: Record<string, LarkChatDefaultConfig> = {};
    for (const [chatId, value] of Object.entries(parsed)) {
      if (!isJsonObject(value)) continue;
      const rawHarness =
        stringValue(value.harnessType) ?? stringValue(value.harness);
      const harnessType = rawHarness
        ? HARNESS_FLAGS[rawHarness.toLowerCase()] ?? rawHarness
        : undefined;
      const rawModel = stringValue(value.model);
      const model = rawModel
        ? CLAUDE_MODEL_ALIASES[rawModel.toLowerCase()] ?? rawModel
        : undefined;
      const personaId =
        stringValue(value.personaId) ?? stringValue(value.persona);
      const provider = stringValue(value.provider);
      const rawRsn =
        stringValue(value.reasoning) ?? stringValue(value.reasoningEffort);
      const reasoning = rawRsn
        ? REASONING_EFFORTS[rawRsn.toLowerCase()] ?? rawRsn
        : undefined;
      out[chatId] = {
        ...(harnessType ? { harnessType } : {}),
        ...(model ? { model } : {}),
        ...(personaId ? { personaId } : {}),
        ...(provider ? { provider } : {}),
        ...(reasoning ? { reasoning } : {}),
      };
    }
    return Object.keys(out).length > 0 ? out : undefined;
  } catch {
    return undefined;
  }
}

/** Merge per-chat defaults, sticky thread state, and per-message inline overrides. */
export function resolveEffectiveOverrides(input: {
  chatDefaults?: LarkChatDefaultConfig;
  inline: LarkHarnessOverrides;
  sticky?: LarkHarnessOverrides;
}): LarkHarnessOverrides {
  return {
    harnessType:
      input.inline.harnessType ??
      input.sticky?.harnessType ??
      input.chatDefaults?.harnessType,
    model:
      input.inline.model ?? input.sticky?.model ?? input.chatDefaults?.model,
    personaId:
      input.inline.personaId ??
      input.sticky?.personaId ??
      input.chatDefaults?.personaId,
    provider:
      input.inline.provider ??
      input.sticky?.provider ??
      input.chatDefaults?.provider,
    reasoning:
      input.inline.reasoning ??
      input.sticky?.reasoning ??
      input.chatDefaults?.reasoning,
  };
}

/** Recognize lightweight bot slash commands (`/new`, `/reset`, `/status`, `/help`). */
export function parseLarkSlashCommand(text: string): LarkSlashCommand | null {
  const withoutMentions = text
    .trim()
    .replace(/(^|\s)@[^\s]+/g, "$1")
    .replace(/\s+/g, " ")
    .trim();
  if (!withoutMentions) return null;
  const lower = withoutMentions.toLowerCase();
  if (lower === "/new" || lower === "/reset" || lower === "新会话") {
    return { kind: "new" };
  }
  if (lower === "/status") {
    return { kind: "status" };
  }
  if (lower === "/help" || lower === "帮助") {
    return { kind: "help" };
  }
  return null;
}
