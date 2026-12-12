import { isJsonObject, stringValue } from "./utils";

/** Conservative CardKit 2.0 JSON byte limit below Lark's 30 KiB interactive card ceiling. */
export const DEFAULT_LARK_CARD_MAX_BYTES = 28 * 1024;

const ALLOWED_CARD_TAGS = new Set([
  "action",
  "button",
  "chart",
  "collapsible_panel",
  "column",
  "column_set",
  "div",
  "hr",
  "img",
  "lark_md",
  "markdown",
  "note",
  "plain_text",
  "table",
  "text",
  "text_tag",
]);

const LARK_CARD_FENCE_RE = /```lark-card[ \t]*\r?\n([\s\S]*?)```/g;

export type ExtractedLarkCard = {
  card: Record<string, unknown> | null;
  error?: string;
  fallbackMarkdown: string;
  rawJson: string;
};

export type ExtractedLarkAnswer = {
  cards: ExtractedLarkCard[];
  /** Prose outside ```` ```lark-card ```` blocks, trimmed. */
  prose: string;
};

/**
 * Extract fenced ```` ```lark-card ```` JSON blocks from an assistant reply,
 * validate Card 2.0 schema/components/size, and build deterministic Markdown
 * fallbacks for any malformed, oversized, or API-rejected cards.
 */
export function extractLarkCards(
  markdown: string,
  maxBytes = DEFAULT_LARK_CARD_MAX_BYTES,
): ExtractedLarkAnswer {
  const cards: ExtractedLarkCard[] = [];
  let prose = "";
  let lastIndex = 0;

  LARK_CARD_FENCE_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = LARK_CARD_FENCE_RE.exec(markdown)) !== null) {
    prose += markdown.slice(lastIndex, match.index);
    lastIndex = match.index + match[0].length;
    const rawJson = (match[1] ?? "").trim();
    cards.push(parseAndValidateLarkCard(rawJson, maxBytes));
  }
  prose += markdown.slice(lastIndex);

  return {
    cards,
    prose: prose.replace(/\n{3,}/g, "\n\n").trim(),
  };
}

/** True when a buffered prefix clearly begins a fenced ```` ```lark-card ```` block. */
export function startsWithLarkCardFence(prefix: string): boolean {
  const trimmed = prefix.trimStart();
  if (!trimmed) return false;
  return (
    trimmed.startsWith("```lark-card") ||
    "```lark-card".startsWith(trimmed)
  );
}

/** True when any complete or in-progress ```` ```lark-card ```` fence appears in text. */
export function containsLarkCardFence(text: string): boolean {
  return text.includes("```lark-card");
}

export function parseAndValidateLarkCard(
  rawJson: string,
  maxBytes = DEFAULT_LARK_CARD_MAX_BYTES,
): ExtractedLarkCard {
  if (!rawJson) {
    return {
      card: null,
      error: "empty lark-card block",
      fallbackMarkdown: "",
      rawJson,
    };
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawJson);
  } catch (error) {
    return {
      card: null,
      error: `invalid JSON: ${error instanceof Error ? error.message : String(error)}`,
      fallbackMarkdown: "",
      rawJson,
    };
  }

  // Unwrap `{ msg_type: "interactive", card: { ... } }` if a skill emitted the full envelope.
  if (
    isJsonObject(parsed) &&
    parsed.msg_type === "interactive" &&
    isJsonObject(parsed.card)
  ) {
    parsed = parsed.card;
  }

  if (!isJsonObject(parsed)) {
    return {
      card: null,
      error: "lark-card payload must be a JSON object",
      fallbackMarkdown: "",
      rawJson,
    };
  }

  const fallbackMarkdown = larkCardToFallbackMarkdown(parsed);
  const validationError = validateLarkCardObject(parsed, maxBytes);
  if (validationError) {
    return {
      card: null,
      error: validationError,
      fallbackMarkdown,
      rawJson,
    };
  }

  return {
    card: parsed,
    fallbackMarkdown,
    rawJson,
  };
}

export function validateLarkCardObject(
  card: Record<string, unknown>,
  maxBytes = DEFAULT_LARK_CARD_MAX_BYTES,
): string | null {
  if (card.schema !== "2.0") {
    return `unsupported card schema ${JSON.stringify(card.schema)} (expected "2.0")`;
  }
  if (!isJsonObject(card.body) || !Array.isArray(card.body.elements)) {
    return "card.body.elements must be an array";
  }
  if (card.body.elements.length === 0) {
    return "card.body.elements must not be empty";
  }

  const invalidTag = findDisallowedTag(card.body.elements, 0);
  if (invalidTag) {
    return `disallowed card element tag "${invalidTag}"`;
  }

  const bytes = Buffer.byteLength(JSON.stringify(card), "utf8");
  if (bytes > maxBytes) {
    return `card payload too large (${bytes} bytes > ${maxBytes} byte limit)`;
  }

  return null;
}

function findDisallowedTag(node: unknown, depth: number): string | null {
  if (depth > 20 || node == null || typeof node !== "object") return null;
  if (Array.isArray(node)) {
    for (const item of node) {
      const bad = findDisallowedTag(item, depth + 1);
      if (bad) return bad;
    }
    return null;
  }
  const obj = node as Record<string, unknown>;
  if (typeof obj.tag === "string" && !ALLOWED_CARD_TAGS.has(obj.tag)) {
    return obj.tag;
  }
  for (const key of ["elements", "columns", "actions", "fields", "header"]) {
    const child = obj[key];
    if (child && typeof child === "object") {
      const bad = findDisallowedTag(child, depth + 1);
      if (bad) return bad;
    }
  }
  return null;
}

/**
 * Convert a CardKit 2.0 JSON object into clean human-readable Markdown so
 * delivery never exposes raw JSON when card rendering fails or exceeds limits.
 */
export function larkCardToFallbackMarkdown(
  card: Record<string, unknown>,
): string {
  const parts: string[] = [];
  if (isJsonObject(card.header)) {
    const title = extractTextNode(card.header.title);
    const subtitle = extractTextNode(card.header.subtitle);
    if (title) parts.push(`### ${title}`);
    if (subtitle) parts.push(`_${subtitle}_`);
  }

  const elements =
    isJsonObject(card.body) && Array.isArray(card.body.elements)
      ? card.body.elements
      : [];
  for (const element of elements) {
    collectFallbackElement(element, parts);
  }
  return parts
    .map((part) => part.trim())
    .filter(Boolean)
    .join("\n\n");
}

function collectFallbackElement(node: unknown, parts: string[]): void {
  if (!isJsonObject(node)) return;
  const tag = stringValue(node.tag);
  if (tag === "markdown" || tag === "lark_md" || tag === "plain_text") {
    const content = extractTextNode(node);
    if (content) parts.push(content);
    return;
  }
  if (tag === "hr") {
    parts.push("---");
    return;
  }
  if (tag === "div") {
    const text = extractTextNode(node.text);
    if (text) parts.push(text);
    if (Array.isArray(node.fields)) {
      const fieldLines = node.fields
        .map((field) =>
          isJsonObject(field) ? extractTextNode(field.text) : "",
        )
        .filter(Boolean);
      if (fieldLines.length > 0) parts.push(fieldLines.join("\n"));
    }
    return;
  }
  if (tag === "note" && Array.isArray(node.elements)) {
    const notes = node.elements
      .map((el) => extractTextNode(el))
      .filter(Boolean);
    if (notes.length > 0) parts.push(notes.join(" · "));
    return;
  }
  if (tag === "column_set" && Array.isArray(node.columns)) {
    for (const column of node.columns) {
      if (isJsonObject(column) && Array.isArray(column.elements)) {
        for (const el of column.elements) collectFallbackElement(el, parts);
      }
    }
    return;
  }
  if (tag === "collapsible_panel") {
    const heading =
      isJsonObject(node.header) ? extractTextNode(node.header.title) : "";
    if (heading) parts.push(`**${heading}**`);
    if (Array.isArray(node.elements)) {
      for (const el of node.elements) collectFallbackElement(el, parts);
    }
    return;
  }
  if (tag === "table") {
    const mdTable = formatCardTableAsMarkdown(node);
    if (mdTable) parts.push(mdTable);
    return;
  }
  if (tag === "chart") {
    const spec = isJsonObject(node.chart_spec) ? node.chart_spec : undefined;
    const titleObj = spec && isJsonObject(spec.title) ? spec.title : undefined;
    const chartTitle =
      stringValue(titleObj?.text) ?? stringValue(spec?.title) ?? "Chart";
    const dataObj = spec && isJsonObject(spec.data) ? spec.data : undefined;
    const count = Array.isArray(dataObj?.values) ? dataObj.values.length : 0;
    parts.push(
      count > 0
        ? `**[Chart: ${chartTitle}]** (${count} data points)`
        : `**[Chart: ${chartTitle}]**`,
    );
  }
}

export function formatCardTableAsMarkdown(
  table: Record<string, unknown>,
): string {
  const columns = Array.isArray(table.columns) ? table.columns : [];
  const rows = Array.isArray(table.rows) ? table.rows : [];
  if (columns.length === 0 || rows.length === 0) return "";

  const colDefs = columns
    .filter(isJsonObject)
    .map((col) => ({
      name: stringValue(col.name) ?? "",
      label: stringValue(col.display_name) ?? stringValue(col.name) ?? "",
    }))
    .filter((col) => col.name);
  if (colDefs.length === 0) return "";

  const escapeCell = (value: unknown): string => {
    if (value == null) return "";
    if (typeof value === "string") return value.replace(/\|/g, "\\|").replace(/\n/g, " ");
    if (typeof value === "number" || typeof value === "boolean") return String(value);
    if (isJsonObject(value)) return escapeCell(extractTextNode(value));
    return String(value).replace(/\|/g, "\\|");
  };

  const header = `| ${colDefs.map((c) => escapeCell(c.label)).join(" | ")} |`;
  const sep = `| ${colDefs.map(() => "---").join(" | ")} |`;
  const body = rows
    .filter(isJsonObject)
    .map(
      (row) =>
        `| ${colDefs.map((c) => escapeCell(row[c.name])).join(" | ")} |`,
    );
  return [header, sep, ...body].join("\n");
}

function extractTextNode(node: unknown): string {
  if (typeof node === "string") return node.trim();
  if (!isJsonObject(node)) return "";
  return (
    stringValue(node.content) ??
    stringValue(node.text) ??
    (isJsonObject(node.text) ? extractTextNode(node.text) : "") ??
    ""
  );
}
