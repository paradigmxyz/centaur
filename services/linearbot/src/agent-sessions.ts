/**
 * Linear agent sessions: when the setting is on, an agent session that opens on
 * an issue (an @-mention or a delegation) runs the turn in that session's view.
 * When it is off, the bot keeps the comment-thread model and settles the session
 * with a pointer to the comment thread.
 */

const ENABLED_VALUES = new Set(["true", "1", "yes", "on"]);
const DISABLED_VALUES = new Set(["false", "0", "no", "off"]);

/**
 * How a `LINEARBOT_AGENT_SESSIONS` value reads. Only `true`, `1`, `yes` and `on`
 * (any case) turn agent sessions on. Anything else is off; a value that is
 * neither a known on nor a known off value is reported as `unrecognized` so the
 * caller can warn about a likely typo.
 */
export function agentSessionsEnabled(value: string | undefined): {
  enabled: boolean;
  unrecognized: boolean;
} {
  const normalized = value?.trim().toLowerCase() ?? "";
  if (ENABLED_VALUES.has(normalized)) {
    return { enabled: true, unrecognized: false };
  }
  return {
    enabled: false,
    unrecognized: normalized !== "" && !DISABLED_VALUES.has(normalized),
  };
}
