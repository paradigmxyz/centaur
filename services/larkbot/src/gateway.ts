import type { Chat, Logger } from "chat";
import type { LarkChannelLike } from "./types";
import { errorMessage } from "./utils";

const GATEWAY_DISCONNECT_STALE_MS = 60_000;

export type GatewayAdapterLike = {
  _getChannel?(): LarkChannelLike | null;
};

export type GatewayStartOptions = {
  /** Awaited before `chat.initialize()` so transient state-store startup errors retry cleanly. */
  beforeInitialize?: () => Promise<void>;
  /** Called immediately after `chat.initialize()` succeeds so channel hooks attach once connected. */
  afterInitialize?: () => void;
};

export type GatewayController = {
  /** True once initialized and the WebSocket connection has not gone stale. */
  isActive(): boolean;
  /** Mark the gateway unrecoverable (e.g. from keepalive watchdog) so `/health` fails liveness. */
  markUnrecoverable(error?: unknown): void;
  /** Initialize Chat SDK (opening the Lark WebSocket connection) and track liveness. */
  start(
    chat: Chat,
    adapter: GatewayAdapterLike,
    options?: GatewayStartOptions,
  ): Promise<void>;
  /** Shut down Chat SDK (disconnecting the Lark WebSocket and state adapter) cleanly. */
  shutdown(): Promise<void>;
};

type GatewayControllerDeps = {
  logger: Logger;
  /** Override for tests — defaults to `process.exit`. */
  onFatalEnd?: () => void;
  /** Optional counter hook invoked on WebSocket `reconnecting` events. */
  onReconnecting?: () => void;
  /** Override for tests — defaults to `Date.now`. */
  now?: () => number;
};

export function createGatewayController(
  deps: GatewayControllerDeps,
): GatewayController {
  const { logger } = deps;
  const onFatalEnd = deps.onFatalEnd ?? (() => process.exit(1));
  const now = deps.now ?? Date.now;
  let active = false;
  let unrecoverable = false;
  let shuttingDown = false;
  let disconnectedAtMs: number | null = null;
  let connectedChat: Chat | null = null;
  const unsubscribers: Array<() => void> = [];

  const markConnected = (connected: boolean): void => {
    if (connected) {
      disconnectedAtMs = null;
      return;
    }
    disconnectedAtMs ??= now();
  };

  const isConnectionFresh = (): boolean =>
    disconnectedAtMs === null ||
    now() - disconnectedAtMs <= GATEWAY_DISCONNECT_STALE_MS;

  return {
    isActive: () => active && !unrecoverable && isConnectionFresh(),

    markUnrecoverable(error?: unknown) {
      unrecoverable = true;
      active = false;
      logger.error("larkbot_gateway_unrecoverable", {
        error: error === undefined ? "keepalive watchdog triggered" : errorMessage(error),
      });
    },

    async start(chat, adapter, options) {
      connectedChat = chat;
      try {
        await options?.beforeInitialize?.();
        if (shuttingDown) return;
        await chat.initialize();
        options?.afterInitialize?.();
      } catch (error) {
        active = false;
        if (!shuttingDown) {
          logger.error("larkbot_gateway_start_failed", {
            error: errorMessage(error),
          });
          onFatalEnd();
        }
        return;
      }

      const channel = adapter._getChannel?.();
      if (channel?.on) {
        const unsubReconnecting = channel.on("reconnecting", () => {
          markConnected(false);
          deps.onReconnecting?.();
          logger.warn("larkbot_gateway_reconnecting");
        });
        if (typeof unsubReconnecting === "function") {
          unsubscribers.push(unsubReconnecting);
        }
        const unsubReconnected = channel.on("reconnected", () => {
          markConnected(true);
          logger.info("larkbot_gateway_reconnected");
        });
        if (typeof unsubReconnected === "function") {
          unsubscribers.push(unsubReconnected);
        }
        const unsubError = channel.on("error", (error) => {
          logger.warn("larkbot_gateway_channel_error", {
            error: errorMessage(error),
          });
        });
        if (typeof unsubError === "function") {
          unsubscribers.push(unsubError);
        }
      }

      active = true;
      markConnected(true);
      logger.info("larkbot_gateway_started");
    },

    async shutdown() {
      if (shuttingDown) return;
      shuttingDown = true;
      active = false;
      for (const unsub of unsubscribers.splice(0)) {
        try {
          unsub();
        } catch {
          // Best-effort cleanup.
        }
      }
      const chatToShutdown = connectedChat;
      connectedChat = null;
      if (chatToShutdown) {
        await chatToShutdown.shutdown().catch((error) => {
          logger.warn("larkbot_gateway_disconnect_failed", {
            error: errorMessage(error),
          });
        });
      }
      logger.info("larkbot_gateway_stopped");
    },
  };
}
