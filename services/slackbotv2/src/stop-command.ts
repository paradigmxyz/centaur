const STOP_COMMAND_PATTERN = new RegExp(
  [
    String.raw`^`,
    String.raw`(?:(?:please|pls)\s+)?`,
    String.raw`(?:(?:can|could|would|will)\s+you\s+)?`,
    String.raw`(?:stop+|kill(?:ed|ing|s)?|end(?:ed|ing|s)?|cancell?(?:ed|ing|s)?)`,
    String.raw`(?:\s+(?:it|this|that|now|please|pls|the\s+(?:run|execution|request|job|thread|turn)))*`,
    String.raw`[.!?]*$`
  ].join(''),
  'i'
)

function rawSlackText(raw: unknown): string | undefined {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return undefined
  const record = raw as Record<string, unknown>
  if (typeof record.text === 'string' && record.text.trim()) return record.text
  if (record.message && typeof record.message === 'object' && !Array.isArray(record.message)) {
    const nested = (record.message as Record<string, unknown>).text
    if (typeof nested === 'string' && nested.trim()) return nested
  }
  return undefined
}

export function isSlackStopCommand(message: { text: string; raw?: unknown }): boolean {
  // Prefer raw Slack event text when available: the Chat SDK rewrites
  // `<@U123>` into `@<display name>` before handlers run, and a display name
  // can contain spaces (e.g. `@mybot (dev)`). Raw text still has `<@U123>`
  // tokens, so stripping them avoids both multi-word name parsing and any
  // state/API lookup. Fall back to `message.text` when raw text is absent.
  const text = (rawSlackText(message.raw) ?? message.text).trim()
  if (!text) return false
  const withoutMentions = text
    .replace(/<@[A-Z0-9]+(?:\|[^>]+)?>/g, ' ')
    .replace(/(^|\s)@[A-Za-z0-9._-]+/g, '$1')
    .replace(/\s+/g, ' ')
    .trim()
  return STOP_COMMAND_PATTERN.test(withoutMentions)
}
