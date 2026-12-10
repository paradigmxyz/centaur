import { describe, expect, it } from "bun:test";
import { createLinearAdapter } from "@chat-adapter/linear";

import {
  installLinearTokenRefresh,
  isLinearAuthError,
  LinearAppTokenSource,
  LinearTokenMintError,
  type RefreshableGraphQLClient,
} from "../src/linear-auth";
import type { LinearbotFetch } from "../src/types";

const SECRET = "super-secret-value";

type TokenServer = {
  fetch: LinearbotFetch;
  requests: URLSearchParams[];
  respond: (index: number) => Response;
};

function tokenServer(
  respond: TokenServer["respond"] = (index) =>
    Response.json({ access_token: `tok-${index + 1}`, expires_in: 2_592_000 }),
): TokenServer {
  const server: TokenServer = {
    requests: [],
    respond,
    fetch: async (_input, init) => {
      const index = server.requests.length;
      server.requests.push(new URLSearchParams(String(init?.body ?? "")));
      return server.respond(index);
    },
  };
  return server;
}

function source(
  server: TokenServer,
  overrides: Partial<
    ConstructorParameters<typeof LinearAppTokenSource>[0]
  > = {},
) {
  return new LinearAppTokenSource({
    clientId: "client-1",
    clientSecret: SECRET,
    fetch: server.fetch,
    ...overrides,
  });
}

/** A stand-in for the SDK's LinearGraphQLClient: 401s any unknown token. */
function fakeGraphQLClient(validTokens: Set<string>) {
  const seen: string[] = [];
  const headers: Record<string, string> = {};
  const call = async () => {
    const token = (headers.Authorization ?? "").replace(/^Bearer /, "");
    seen.push(token);
    if (!validTokens.has(token)) {
      throw Object.assign(new Error("Authentication required"), {
        status: 401,
      });
    }
    return { data: { ok: true } };
  };
  const client: RefreshableGraphQLClient = {
    request: call,
    rawRequest: call,
    setHeader(key, value) {
      headers[key] = value;
      return client;
    },
  };
  return { client, seen };
}

describe("LinearAppTokenSource", () => {
  it("mints with client_credentials and caches the token", async () => {
    const server = tokenServer();
    const tokens = source(server);

    const [a, b] = await Promise.all([tokens.getToken(), tokens.getToken()]);
    expect(a).toBe("tok-1");
    expect(b).toBe("tok-1");
    expect(await tokens.getToken()).toBe("tok-1");
    expect(server.requests).toHaveLength(1);
    const form = server.requests[0]!;
    expect(form.get("grant_type")).toBe("client_credentials");
    expect(form.get("client_id")).toBe("client-1");
    expect(form.get("client_secret")).toBe(SECRET);
    expect(form.get("scope")).toBe(
      "read,write,app:assignable,app:mentionable",
    );
  });

  it("mints again before the token expires", async () => {
    let now = 0;
    const server = tokenServer((index) =>
      Response.json({ access_token: `tok-${index + 1}`, expires_in: 7_200 }),
    );
    const tokens = source(server, { now: () => now });

    expect(await tokens.getToken()).toBe("tok-1");
    now = 59 * 60 * 1000; // inside the one-hour early-refresh margin
    expect(await tokens.getToken()).toBe("tok-1");
    now = 61 * 60 * 1000;
    expect(await tokens.getToken()).toBe("tok-2");
  });

  it("reports a failed mint clearly, without the secret, and does not retry in a loop", async () => {
    let now = 0;
    const server = tokenServer(() =>
      Response.json(
        { error: "invalid_client", error_description: "Client auth failed" },
        { status: 401 },
      ),
    );
    const tokens = source(server, {
      now: () => now,
      mintRetryIntervalMs: 30_000,
    });

    const first = await tokens.getToken().catch((error: unknown) => error);
    expect(first).toBeInstanceOf(LinearTokenMintError);
    const message = (first as Error).message;
    expect(message).toContain("HTTP 401");
    expect(message).toContain("invalid_client: Client auth failed");
    expect(message).not.toContain(SECRET);

    // Inside the retry interval, callers get the same error without a request.
    now = 10_000;
    await expect(tokens.getToken()).rejects.toBe(first as Error);
    await expect(tokens.refresh("anything")).rejects.toBe(first as Error);
    expect(server.requests).toHaveLength(1);

    // After it, one new attempt goes out, and recovery is immediate.
    now = 31_000;
    server.respond = () => Response.json({ access_token: "tok-ok" });
    expect(await tokens.getToken()).toBe("tok-ok");
    expect(server.requests).toHaveLength(2);
  });

  it("keeps using the cached token when an early renewal fails", async () => {
    let now = 0;
    const server = tokenServer(() =>
      Response.json({ access_token: "tok-1", expires_in: 7_200 }),
    );
    const tokens = source(server, { now: () => now });
    expect(await tokens.getToken()).toBe("tok-1");

    // Inside the renewal window, the token endpoint is down.
    now = 61 * 60 * 1000;
    server.respond = () => new Response("unavailable", { status: 503 });
    expect(await tokens.getToken()).toBe("tok-1");
    expect(server.requests).toHaveLength(2);

    // Once Linear rejects it, the cached token is not handed out again.
    await expect(tokens.refresh("tok-1")).rejects.toThrow("HTTP 503");
    await expect(tokens.getToken()).rejects.toThrow("HTTP 503");

    // Past real expiry, a failed renewal is an error too.
    const late = source(
      tokenServer(() =>
        Response.json({ access_token: "tok-1", expires_in: 7_200 }),
      ),
      { now: () => now },
    );
    now = 0;
    await late.getToken();
    now = 2 * 60 * 60 * 1000 + 1;
    (late as unknown as { fetchImpl: LinearbotFetch }).fetchImpl = async () =>
      new Response("unavailable", { status: 503 });
    await expect(late.getToken()).rejects.toThrow("HTTP 503");
  });

  it("times out a stalled token request", async () => {
    const stalled: LinearbotFetch = (_input, init) =>
      new Promise((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () =>
          reject(init.signal?.reason),
        );
      });
    const tokens = new LinearAppTokenSource({
      clientId: "client-1",
      clientSecret: SECRET,
      fetch: stalled,
      mintTimeoutMs: 20,
    });
    const error = await tokens.getToken().catch((e: unknown) => e);
    expect(error).toBeInstanceOf(LinearTokenMintError);
    expect((error as Error).message).toContain("token request failed");
  });

  it("rejects a response without an access token", async () => {
    const tokens = source(tokenServer(() => Response.json({})));
    await expect(tokens.getToken()).rejects.toThrow("no access_token");
  });
});

describe("installLinearTokenRefresh", () => {
  it("sends the current token and, on a 401, mints a new token and retries once", async () => {
    const server = tokenServer();
    const tokens = source(server);
    const valid = new Set(["tok-1"]);
    const { client, seen } = fakeGraphQLClient(valid);
    installLinearTokenRefresh(client, tokens);

    await client.rawRequest();
    expect(seen).toEqual(["tok-1"]);

    // tok-1 expires; both request paths recover with one new token.
    valid.clear();
    valid.add("tok-2");
    await Promise.all([client.request(), client.rawRequest()]);
    expect(server.requests).toHaveLength(2);
    expect(seen.slice(-2)).toEqual(["tok-2", "tok-2"]);
  });

  it("gives up after one retry when the new token is also rejected", async () => {
    const server = tokenServer();
    const tokens = source(server);
    const { client, seen } = fakeGraphQLClient(new Set());
    installLinearTokenRefresh(client, tokens);

    await expect(client.rawRequest()).rejects.toMatchObject({ status: 401 });
    expect(seen).toEqual(["tok-1", "tok-2"]);
    expect(server.requests).toHaveLength(2);
  });

  it("does not retry errors that are not auth failures", async () => {
    const server = tokenServer();
    const tokens = source(server);
    let calls = 0;
    const client: RefreshableGraphQLClient = {
      request: async () => undefined,
      rawRequest: async () => {
        calls += 1;
        throw Object.assign(new Error("bad input"), { status: 400 });
      },
      setHeader: () => client,
    };
    installLinearTokenRefresh(client, tokens);

    await expect(client.rawRequest()).rejects.toThrow("bad input");
    expect(calls).toBe(1);
    expect(server.requests).toHaveLength(1);
  });

  it("installs once per client", async () => {
    const server = tokenServer();
    const tokens = source(server);
    const { client, seen } = fakeGraphQLClient(new Set(["tok-1"]));
    installLinearTokenRefresh(client, tokens);
    const wrapped = client.rawRequest;
    installLinearTokenRefresh(client, tokens);
    expect(client.rawRequest).toBe(wrapped);
    await client.rawRequest();
    expect(seen).toEqual(["tok-1"]);
  });
});

describe("installLinearTokenRefresh on the adapter's Linear client", () => {
  // The adapter pins its own @linear/sdk. Its model methods (createComment,
  // createAgentActivity, ...) go through `request`, which throws the raw
  // GraphQLClientError rather than a parsed LinearError.
  it("retries an SDK model call after a 401", async () => {
    const valid = new Set(["tok-2"]);
    const seen: string[] = [];
    const linearServer = Bun.serve({
      port: 0,
      fetch: (request) => {
        const token = (request.headers.get("authorization") ?? "").replace(
          /^Bearer /,
          "",
        );
        seen.push(token);
        if (!valid.has(token)) {
          return Response.json(
            {
              errors: [
                {
                  message: "Authentication required, not authenticated",
                  extensions: { type: "authentication error" },
                },
              ],
            },
            { status: 401 },
          );
        }
        return Response.json({
          data: {
            agentActivityCreate: {
              success: true,
              lastSyncId: 1,
              agentActivity: { id: "activity-1" },
            },
          },
        });
      },
    });
    try {
      const server = tokenServer();
      const tokens = source(server);
      const adapter = createLinearAdapter({
        accessToken: "placeholder",
        apiUrl: `http://127.0.0.1:${linearServer.port}/graphql`,
        webhookSecret: "unused",
      });
      const client = (
        adapter as unknown as {
          linearClient: {
            client: RefreshableGraphQLClient;
            createAgentActivity(input: unknown): Promise<{ success: boolean }>;
          };
        }
      ).linearClient;
      installLinearTokenRefresh(client.client, tokens);

      const result = await client.createAgentActivity({
        agentSessionId: "session-1",
        content: { type: "thought", body: "working" },
      });
      expect(result.success).toBe(true);
      expect(seen).toEqual(["tok-1", "tok-2"]);
      expect(server.requests).toHaveLength(2);
    } finally {
      linearServer.stop(true);
    }
  });
});

describe("isLinearAuthError", () => {
  it("matches HTTP 401 and GraphQL authentication errors only", () => {
    expect(isLinearAuthError({ status: 401 })).toBe(true);
    expect(
      isLinearAuthError({
        status: 400,
        errors: [{ type: "AuthenticationError" }],
      }),
    ).toBe(true);
    expect(
      isLinearAuthError({ status: 400, errors: [{ type: "InvalidInput" }] }),
    ).toBe(false);
    // The raw GraphQLClientError thrown by the SDK's `request` path.
    expect(isLinearAuthError({ response: { status: 401 } })).toBe(true);
    expect(
      isLinearAuthError({
        response: {
          status: 400,
          errors: [{ extensions: { type: "authentication error" } }],
        },
      }),
    ).toBe(true);
    expect(
      isLinearAuthError({
        response: {
          status: 400,
          errors: [{ extensions: { type: "invalid input" } }],
        },
      }),
    ).toBe(false);
    expect(isLinearAuthError({ status: 403 })).toBe(false);
    expect(isLinearAuthError(new Error("network"))).toBe(false);
  });
});
