import { createGatewayController } from "./gateway";
import { createLarkbot, type LarkbotOptions } from "./index";
import { parseLarkChatDefaults } from "./overrides";
import { parseLarkbotSchedules } from "./scheduler";

const LOG_LEVEL_RANK: Record<string, number> = {
  debug: 10,
  info: 20,
  warn: 30,
  error: 40,
};

const port = numberEnv("PORT", 3001);
const apiUrl = stringEnv("CENTAUR_API_URL", "http://127.0.0.1:8080");
const appId = requiredEnv("LARK_APP_ID");
const appSecret = requiredEnv("LARK_APP_SECRET");
const minLogRank =
  LOG_LEVEL_RANK[(optionalEnv("LARKBOT_LOG_LEVEL") ?? "info").toLowerCase()] ??
  LOG_LEVEL_RANK.info!;

const consoleLogger = {
  debug: (message: string, data?: unknown) => log("debug", message, data),
  info: (message: string, data?: unknown) => log("info", message, data),
  warn: (message: string, data?: unknown) => log("warn", message, data),
  error: (message: string, data?: unknown) => log("error", message, data),
  child: () => consoleLogger,
};

const gateway = createGatewayController({ logger: consoleLogger });

const postgresUrl =
  optionalEnv("LARKBOT_DATABASE_URL") ??
  optionalEnv("DATABASE_URL") ??
  optionalEnv("POSTGRES_URL");
if (!postgresUrl) {
  throw new Error(
    "LARKBOT_DATABASE_URL (or DATABASE_URL / POSTGRES_URL) is required",
  );
}

const dmSessionModeRaw = optionalEnv("LARKBOT_DM_SESSION_MODE")?.toLowerCase();
const dmSessionMode: "chat" | "thread" =
  dmSessionModeRaw === "chat" ? "chat" : "thread";

const options: LarkbotOptions = {
  activeExecutionTtlMs: optionalNumberEnv("LARKBOT_ACTIVE_EXECUTION_TTL_MS"),
  allowlistFile: optionalEnv("LARKBOT_ALLOWLIST_FILE"),
  apiUrl,
  apiKey: optionalEnv("LARKBOT_API_KEY"),
  appId,
  appSecret,
  chatAllowlist: optionalList("LARKBOT_CHAT_ALLOWLIST"),
  chatDefaults: parseLarkChatDefaults(optionalEnv("LARKBOT_CHAT_DEFAULTS")),
  defaultHarnessType: optionalEnv("LARKBOT_DEFAULT_HARNESS"),
  dmAllowlist: optionalList("LARKBOT_DM_ALLOWLIST"),
  dmSessionMode,
  domain: optionalEnv("LARK_DOMAIN") ?? "lark",
  downloadAttachments: optionalEnv("LARKBOT_DOWNLOAD_ATTACHMENTS") !== "false",
  httpTimeoutMs: optionalNumberEnv("LARKBOT_HTTP_TIMEOUT_MS"),
  idleTimeoutMs: optionalNumberEnv("SESSION_IDLE_TIMEOUT_MS"),
  internalTriggerToken: optionalEnv("LARKBOT_INTERNAL_TRIGGER_TOKEN"),
  isGatewayActive: () => gateway.isActive(),
  logger: consoleLogger,
  maxAttachmentBytes: optionalNumberEnv("LARKBOT_MAX_ATTACHMENT_BYTES"),
  maxConcurrentExecutionsPerChat: optionalNumberEnv(
    "LARKBOT_MAX_CONCURRENT_EXECUTIONS_PER_CHAT",
  ),
  maxDurationMs: optionalNumberEnv("SESSION_MAX_DURATION_MS"),
  onGatewayUnrecoverable: (error) => gateway.markUnrecoverable(error),
  postgresUrl,
  replyInThread: optionalEnv("LARKBOT_REPLY_IN_THREAD") === "true",
  resolveSenderNames: optionalEnv("LARKBOT_RESOLVE_SENDER_NAMES") !== "false",
  schedules: parseLarkbotSchedules(optionalEnv("LARKBOT_SCHEDULES")),
  sessionApiTimeoutMs: optionalNumberEnv("LARKBOT_SESSION_API_TIMEOUT_MS"),
  stateKeyPrefix: optionalEnv("LARKBOT_STATE_KEY_PREFIX"),
  streamAnswers: optionalEnv("LARKBOT_STREAM_ANSWERS") !== "false",
  triggerBotAllowlist: optionalList("LARKBOT_TRIGGER_BOT_ALLOWLIST"),
  userAllowlist: optionalList("LARKBOT_USER_ALLOWLIST"),
  userName: stringEnv("LARKBOT_USER_NAME", "centaur"),
  welcomeOnJoin: optionalEnv("LARKBOT_WELCOME_ON_JOIN") === "true",
};

const {
  app,
  chat,
  adapter,
  connectState,
  attachChannelHooks,
  startRenderObligationRecovery,
  startScheduler,
  drain,
  close,
} = createLarkbot({
  ...options,
  recoverRenderObligationsOnStart: false,
});
const server = Bun.serve({ port, fetch: app.fetch });

log("info", "larkbot_started", {
  port: server.port,
  api_url: apiUrl,
  domain: options.domain,
  default_harness: options.defaultHarnessType ?? "codex",
  dm_session_mode: dmSessionMode,
});

let shuttingDown = false;
const shutdown = async (signal: string): Promise<void> => {
  if (shuttingDown) return;
  shuttingDown = true;
  log("info", "larkbot_shutdown_started", { signal });
  await gateway.shutdown();
  await drain(20_000);
  server.stop();
  await close();
  log("info", "larkbot_shutdown_complete", { signal });
  process.exit(0);
};
process.on("SIGTERM", () => void shutdown("SIGTERM"));
process.on("SIGINT", () => void shutdown("SIGINT"));

await gateway.start(chat, adapter, {
  beforeInitialize: connectState,
  afterInitialize: attachChannelHooks,
});
if (gateway.isActive()) {
  startRenderObligationRecovery();
  startScheduler();
}

function optionalEnv(name: string): string | undefined {
  const value = process.env[name]?.trim();
  return value ? value : undefined;
}

function optionalList(name: string): string[] | undefined {
  const value = optionalEnv(name);
  if (!value) return undefined;
  return value
    .split(/[\s,]+/)
    .map((part) => part.trim())
    .filter(Boolean);
}

function requiredEnv(name: string): string {
  const value = optionalEnv(name);
  if (!value) {
    throw new Error(`${name} is required`);
  }
  return value;
}

function stringEnv(name: string, fallback: string): string {
  return optionalEnv(name) ?? fallback;
}

function numberEnv(name: string, fallback: number): number {
  return optionalNumberEnv(name) ?? fallback;
}

function optionalNumberEnv(name: string): number | undefined {
  const value = optionalEnv(name);
  if (!value) return undefined;
  const parsed = Number.parseInt(value, 10);
  if (!Number.isFinite(parsed) || parsed <= 0) {
    throw new Error(`${name} must be a positive integer`);
  }
  return parsed;
}

function log(level: string, message: string, data?: unknown): void {
  const rank = LOG_LEVEL_RANK[level] ?? LOG_LEVEL_RANK.info!;
  if (rank < minLogRank) return;
  console.log(
    JSON.stringify({
      level,
      service: "larkbot",
      timestamp: new Date().toISOString(),
      event: message,
      ...(data && typeof data === "object"
        ? (data as Record<string, unknown>)
        : {}),
    }),
  );
}
