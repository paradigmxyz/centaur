export const PRINCIPAL_KINDS = {
  user: "User",
  slack_channel: "Slack channel",
  external_slack_user: "External Slack user",
  bot: "Bot",
  workflow: "Workflow",
  github_user: "GitHub user",
  linear_issue: "Linear issue",
  discord_channel: "Discord channel",
  teams_user: "Teams user",
  teams_conversation: "Teams conversation",
  external_conversation: "External conversation",
  unknown: "Unknown",
} as const;

export type PrincipalKind = keyof typeof PRINCIPAL_KINDS;

export const PRINCIPAL_KIND_SLUGS = Object.keys(PRINCIPAL_KINDS) as PrincipalKind[];

export function principalKindLabel(kind: string): string {
  return (PRINCIPAL_KINDS as Record<string, string>)[kind] ?? kind;
}

/** Extracts valid, deduplicated principal kinds from URLSearchParams in canonical order. */
export function parseKindParams(params: URLSearchParams): PrincipalKind[] {
  const raw = new Set(params.getAll("kind"));
  return PRINCIPAL_KIND_SLUGS.filter((slug) => raw.has(slug));
}
