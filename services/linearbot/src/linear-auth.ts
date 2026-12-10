// Linear app tokens from the OAuth `client_credentials` grant.
//
// An actor=app Linear app gets its token from client_credentials: about 30
// days long, with no refresh token. Linear's guidance is to mint a new token
// when a request returns 401. Linear allows several valid tokens at once, so
// each pod mints and caches its own.
//
// One LinearAppTokenSource per process is the only place a token comes from.
// installLinearTokenRefresh points the adapter's single LinearClient at it, so
// every Linear call (adapter internals and linearbot's raw GraphQL) sends the
// current token and recovers from a 401 the same way.
import type { Logger } from "chat";

import type { LinearbotFetch } from "./types";
import { errorMessage, noopLogger } from "./utils";

export const LINEAR_OAUTH_TOKEN_URL = "https://api.linear.app/oauth/token";

/**
 * Scopes for the comment-thread bot: `write` covers comments, reactions and
 * status updates; the `app:` scopes let the app be mentioned and delegated.
 * Override with LINEAR_CLIENT_SCOPES.
 */
export const DEFAULT_LINEAR_APP_SCOPES = [
  "read",
  "write",
  "app:assignable",
  "app:mentionable",
];

// Renew early so a token never expires mid-request.
const RENEW_MARGIN_MS = 60 * 60 * 1000;
// A stalled token endpoint must not hold every Linear caller past Linear's
// webhook deadline.
const DEFAULT_MINT_TIMEOUT_MS = 10_000;
// After a failed mint, callers reuse that failure for this long instead of
// calling Linear's token endpoint again, so a bad secret or an outage cannot
// turn every webhook into a token request.
const DEFAULT_MINT_RETRY_INTERVAL_MS = 30_000;

export type LinearClientCredentials = {
  clientId: string;
  clientSecret: string;
  scopes?: string[];
};

export type LinearAppTokenSourceOptions = LinearClientCredentials & {
  fetch?: LinearbotFetch;
  logger?: Logger;
  mintRetryIntervalMs?: number;
  mintTimeoutMs?: number;
  now?: () => number;
  tokenUrl?: string;
};

/** A token mint failed. The message names the cause and never the secret. */
export class LinearTokenMintError extends Error {
  readonly status: number | undefined;

  constructor(message: string, status?: number) {
    super(message);
    this.name = "LinearTokenMintError";
    this.status = status;
  }
}

type CachedToken = {
  value: string;
  /** When to start renewing; null when Linear sent no expiry. */
  renewAt: number | null;
  /** When Linear stops accepting the token; null when unknown. */
  expiresAt: number | null;
};

export class LinearAppTokenSource {
  private readonly clientId: string;
  private readonly clientSecret: string;
  private readonly scopes: string[];
  private readonly fetchImpl: LinearbotFetch;
  private readonly logger: Logger;
  private readonly mintRetryIntervalMs: number;
  private readonly mintTimeoutMs: number;
  private readonly now: () => number;
  private readonly tokenUrl: string;

  private token: CachedToken | null = null;
  private inFlight: Promise<string> | null = null;
  private lastFailure: { at: number; error: LinearTokenMintError } | null =
    null;
  private mintCount = 0;

  constructor(options: LinearAppTokenSourceOptions) {
    if (!(options.clientId && options.clientSecret)) {
      throw new Error(
        "LINEAR_CLIENT_ID and LINEAR_CLIENT_SECRET are required together",
      );
    }
    this.clientId = options.clientId;
    this.clientSecret = options.clientSecret;
    this.scopes = options.scopes?.length
      ? options.scopes
      : DEFAULT_LINEAR_APP_SCOPES;
    this.fetchImpl = options.fetch ?? fetch;
    this.logger = options.logger ?? noopLogger;
    this.mintRetryIntervalMs =
      options.mintRetryIntervalMs ?? DEFAULT_MINT_RETRY_INTERVAL_MS;
    this.mintTimeoutMs = options.mintTimeoutMs ?? DEFAULT_MINT_TIMEOUT_MS;
    this.now = options.now ?? Date.now;
    this.tokenUrl = options.tokenUrl ?? LINEAR_OAUTH_TOKEN_URL;
  }

  /** Number of tokens minted so far (for logs and tests). */
  get mints(): number {
    return this.mintCount;
  }

  /** The cached token, minting one if none is cached or it is near expiry. */
  async getToken(): Promise<string> {
    const token = this.token;
    if (token && (token.renewAt === null || this.now() < token.renewAt)) {
      return token.value;
    }
    try {
      return await this.mint();
    } catch (error) {
      // A failed early renewal: the cached token still works until it
      // expires, so keep using it. refresh() drops a token Linear rejected,
      // so this never hands out a revoked token.
      if (
        token &&
        this.token === token &&
        token.expiresAt !== null &&
        this.now() < token.expiresAt
      ) {
        return token.value;
      }
      throw error;
    }
  }

  /**
   * Replace a token Linear rejected. If another caller already replaced
   * `rejected`, return that newer token instead of minting again.
   */
  async refresh(rejected: string): Promise<string> {
    if (this.token && this.token.value !== rejected) {
      return this.token.value;
    }
    this.token = null;
    return this.mint();
  }

  private mint(): Promise<string> {
    if (this.inFlight) return this.inFlight;
    const failure = this.lastFailure;
    if (failure && this.now() - failure.at < this.mintRetryIntervalMs) {
      return Promise.reject(failure.error);
    }
    const attempt = this.requestToken().then(
      (token) => {
        this.token = token;
        this.lastFailure = null;
        this.mintCount += 1;
        this.logger.info("linearbot_linear_token_minted", {
          mints: this.mintCount,
          expires_in_days:
            token.expiresAt === null
              ? null
              : Math.round((token.expiresAt - this.now()) / 86_400_000),
        });
        return token.value;
      },
      (error: unknown) => {
        const mintError =
          error instanceof LinearTokenMintError
            ? error
            : new LinearTokenMintError(
                `Linear client_credentials token request failed: ${errorMessage(error)}`,
              );
        this.lastFailure = { at: this.now(), error: mintError };
        this.logger.error("linearbot_linear_token_mint_failed", {
          error: mintError.message,
          status: mintError.status,
          retry_after_ms: this.mintRetryIntervalMs,
        });
        throw mintError;
      },
    );
    this.inFlight = attempt.finally(() => {
      this.inFlight = null;
    });
    return this.inFlight;
  }

  private async requestToken(): Promise<CachedToken> {
    // The signal also bounds reading the body.
    const signal = AbortSignal.timeout(this.mintTimeoutMs);
    const response = await this.fetchImpl(this.tokenUrl, {
      method: "POST",
      signal,
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "client_credentials",
        client_id: this.clientId,
        client_secret: this.clientSecret,
        scope: this.scopes.join(","),
      }).toString(),
    });
    const text = await response.text();
    let body: Record<string, unknown> = {};
    try {
      body = JSON.parse(text) as Record<string, unknown>;
    } catch {
      // Not JSON: fall through with the status as the cause.
    }
    if (!response.ok) {
      // OAuth errors carry `error` / `error_description`; never echo the
      // request, which holds the client secret.
      const detail = [body.error, body.error_description]
        .filter((part) => typeof part === "string" && part)
        .join(": ");
      throw new LinearTokenMintError(
        `Linear client_credentials token request failed with HTTP ${response.status}${detail ? ` (${detail})` : ""}`,
        response.status,
      );
    }
    const accessToken = body.access_token;
    if (typeof accessToken !== "string" || !accessToken) {
      throw new LinearTokenMintError(
        "Linear client_credentials token response had no access_token",
        response.status,
      );
    }
    const expiresIn = body.expires_in;
    if (typeof expiresIn !== "number" || expiresIn <= 0) {
      return { value: accessToken, renewAt: null, expiresAt: null };
    }
    const expiresAt = this.now() + expiresIn * 1000;
    return {
      value: accessToken,
      // Short-lived tokens renew halfway instead of immediately.
      renewAt: expiresAt - Math.min(RENEW_MARGIN_MS, (expiresIn * 1000) / 2),
      expiresAt,
    };
  }
}

type GraphQLRequestFn = (...args: never[]) => Promise<unknown>;

/** The parts of the SDK's LinearGraphQLClient this module drives. */
export type RefreshableGraphQLClient = {
  request: GraphQLRequestFn;
  rawRequest: GraphQLRequestFn;
  setHeader(key: string, value: string): unknown;
};

const INSTALLED = Symbol.for("centaur.linearbot.tokenRefresh");

/**
 * Route every request on `client` through `source`: send the current token,
 * and on a 401 mint a new one and retry once. `request` and `rawRequest` are
 * both wrapped because the SDK's model methods call `request` directly.
 */
export function installLinearTokenRefresh(
  client: RefreshableGraphQLClient,
  source: LinearAppTokenSource,
  logger: Logger = noopLogger,
): void {
  const marked = client as RefreshableGraphQLClient & {
    [INSTALLED]?: boolean;
  };
  if (marked[INSTALLED]) return;
  marked[INSTALLED] = true;

  const wrap = <F extends GraphQLRequestFn>(original: F): F =>
    (async (...args: Parameters<F>) => {
      const token = await source.getToken();
      client.setHeader("Authorization", `Bearer ${token}`);
      try {
        return await original.apply(client, args);
      } catch (error) {
        if (!isLinearAuthError(error)) throw error;
        logger.warn("linearbot_linear_token_rejected", {
          status: (error as { status?: unknown }).status,
        });
        const fresh = await source.refresh(token);
        client.setHeader("Authorization", `Bearer ${fresh}`);
        return await original.apply(client, args);
      }
    }) as unknown as F;

  client.request = wrap(client.request);
  client.rawRequest = wrap(client.rawRequest);
}

/**
 * True when Linear rejected the credentials: HTTP 401, or a GraphQL error of
 * type "authentication error". Other 4xx responses are not retried.
 *
 * Two error shapes reach the wrapper. `rawRequest` throws a parsed LinearError
 * (`status`, `errors[].type` = "AuthenticationError"). `request` throws the
 * raw GraphQLClientError (`response.status`, `response.errors[].extensions`);
 * the SDK only parses it after the wrapper has seen it.
 */
export function isLinearAuthError(error: unknown): boolean {
  if (!error || typeof error !== "object") return false;
  const { status, errors, response } = error as {
    status?: unknown;
    errors?: unknown;
    response?: { status?: unknown; errors?: unknown };
  };
  if (status === 401 || response?.status === 401) return true;
  return hasAuthGraphQLError(errors) || hasAuthGraphQLError(response?.errors);
}

function hasAuthGraphQLError(errors: unknown): boolean {
  if (!Array.isArray(errors)) return false;
  return errors.some((entry) => {
    const { type, extensions } = (entry ?? {}) as {
      type?: unknown;
      extensions?: { type?: unknown; code?: unknown };
    };
    return (
      type === "AuthenticationError" ||
      extensions?.code === "AUTHENTICATION_ERROR" ||
      (typeof extensions?.type === "string" &&
        extensions.type.toLowerCase() === "authentication error")
    );
  });
}
