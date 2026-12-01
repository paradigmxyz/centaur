import { createGatewayController } from "./gateway";
import { createLarkbot, type LarkbotOptions } from "./index";

const port = numberEnv("PORT", 3001);
const apiUrl = stringEnv("CENTAUR_API_URL", "http://127.0.0.1:8080");
const appId = requiredEnv("LARK_APP_ID");
const appSecret = requiredEnv("LARK_APP_SECRET");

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

const options: LarkbotOptions = {
  activeExecutionTtlMs: optionalNumberEnv("LARKBOT_ACTIVE_EXECUTION_TTL_MS"),
  apiUrl,
  apiKey: optionalEnv("LARKBOT_API_KEY"),
  appId,
  appSecret,
  chatAllowlist: optionalList("LARKBOT_CHAT_ALLOWLIST"),
  dmAllowlist: optionalList("LARKBOT_DM_ALLOWLIST"),
  domain: optionalEnv("LARK_DOMAIN") ?? "lark",
  downloadAttachments: optionalEnv("LARKBOT_DOWNLOAD_ATTACHMENTS") !== "false",
  idleTimeoutMs: optionalNumberEnv("SESSION_IDLE_TIMEOUT_MS"),
  isGatewayActive: () => gateway.isActive(),
  logger: consoleLogger,
  maxAttachmentBytes: optionalNumberEnv("LARKBOT_MAX_ATTACHMENT_BYTES"),
  maxConcurrentExecutionsPerChat: optionalNumberEnv(
    "LARKBOT_MAX_CONCURRENT_EXECUTIONS_PER_CHAT",
  ),
  maxDurationMs: optionalNumberEnv("SESSION_MAX_DURATION_MS"),
  postgresUrl,
  stateKeyPrefix: optionalEnv("LARKBOT_STATE_KEY_PREFIX"),
  streamAnswers: optionalEnv("LARKBOT_STREAM_ANSWERS") !== "false",
  triggerBotAllowlist: optionalList("LARKBOT_TRIGGER_BOT_ALLOWLIST"),
  userAllowlist: optionalList("LARKBOT_USER_ALLOWLIST"),
  userName: stringEnv("LARKBOT_USER_NAME", "centaur"),
};

const { app, chat, adapter, connectState, startRenderObligationRecovery } =
  createLarkbot({
    ...options,
    recoverRenderObligationsOnStart: false,
  });
const server = Bun.serve({ port, fetch: app.fetch });

log("info", "larkbot_started", {
  port: server.port,
  api_url: apiUrl,
  domain: options.domain,
});

const shutdown = async (signal: string): Promise<void> => {
  log("info", "larkbot_shutdown_started", { signal });
  await gateway.shutdown();
  server.stop();
  log("info", "larkbot_shutdown_complete", { signal });
  process.exit(0);
};
process.on("SIGTERM", () => void shutdown("SIGTERM"));
process.on("SIGINT", () => void shutdown("SIGINT"));

await gateway.start(chat, adapter, { beforeInitialize: connectState });
if (gateway.isActive()) {
  startRenderObligationRecovery();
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
