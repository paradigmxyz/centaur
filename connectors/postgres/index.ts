import type { Ctx } from "../centaur";

// Query granted PostgreSQL databases through the internal centaur-pg-gateway
// service (`CENTAUR_PG_GATEWAY_URL`). iron-proxy resolves each granted pg_dsn
// secret and injects the DSN + gateway auth headers per database path.

export interface ColumnMeta {
  name: string;
  type: string;
}

export interface QueryResult {
  columns: ColumnMeta[];
  rows: Record<string, unknown>[];
  row_count: number;
  truncated: boolean;
}

export interface DatabasesResult {
  databases: string[];
}

function baseUrl(ctx: Ctx): string {
  const url = (ctx.env.CENTAUR_PG_GATEWAY_URL ?? "").trim().replace(/\/+$/, "");
  if (!url) {
    throw new Error(
      "CENTAUR_PG_GATEWAY_URL is not set; enable pgGateway in the deployment or set CENTAUR_PG_GATEWAY_URL",
    );
  }
  return url;
}

function errorMessage(status: number, body: string): string {
  try {
    const parsed = JSON.parse(body);
    if (parsed && typeof parsed.error === "string" && parsed.error.trim()) {
      return `Postgres gateway returned HTTP ${status}: ${parsed.error.slice(0, 1000)}`;
    }
  } catch {
    // fall back to raw body
  }
  return `Postgres gateway returned HTTP ${status}: ${body.slice(0, 1000)}`;
}

/**
 * List the PostgreSQL database names granted to the current principal.
 */
export async function list_databases(_args: Record<string, never>, ctx: Ctx): Promise<DatabasesResult> {
  const res = await ctx.fetch(`${baseUrl(ctx)}/v1/databases`, {
    method: "GET",
  });
  const text = await res.text();
  if (!res.ok) {
    throw new Error(errorMessage(res.status, text));
  }
  return JSON.parse(text) as DatabasesResult;
}

/**
 * Execute a SQL query against a granted PostgreSQL database.
 *
 * Use `$1`, `$2`, ... placeholders with `params` for bound parameters.
 * Permissions (read-only vs write, schema access, timeouts) are enforced by
 * the PostgreSQL role configured on the database's `pg_dsn` secret.
 */
export async function query(
  args: {
    /** Logical database name from `list_databases()`. */
    database: string;
    /** SQL statement to execute. */
    sql: string;
    /** Optional positional bind parameters (`$1`, `$2`, ...). */
    params?: unknown[];
    /** Maximum rows to return (clamped by the gateway, default 1000). */
    max_rows?: number;
    /** Query timeout in milliseconds (clamped by the gateway, default 30000). */
    timeout_ms?: number;
  },
  ctx: Ctx,
): Promise<QueryResult> {
  const database = args.database.trim();
  if (!database) {
    throw new Error("database must not be empty");
  }
  const url = `${baseUrl(ctx)}/v1/databases/${encodeURIComponent(database)}/query`;
  const res = await ctx.fetch(url, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      sql: args.sql,
      params: args.params ?? [],
      ...(args.max_rows !== undefined ? { max_rows: args.max_rows } : {}),
      ...(args.timeout_ms !== undefined ? { timeout_ms: args.timeout_ms } : {}),
    }),
  });
  const text = await res.text();
  if (!res.ok) {
    throw new Error(errorMessage(res.status, text));
  }
  return JSON.parse(text) as QueryResult;
}

/**
 * List tables and views in a granted PostgreSQL database.
 *
 * Defaults to non-system schemas (`public` and any user schemas, excluding
 * `pg_catalog` and `information_schema`). Pass `schema` to filter to one schema.
 */
export async function list_tables(
  args: {
    /** Logical database name from `list_databases()`. */
    database: string;
    /** Optional schema name filter (e.g. `"public"`). */
    schema?: string;
  },
  ctx: Ctx,
): Promise<QueryResult> {
  if (args.schema) {
    return query(
      {
        database: args.database,
        sql: "SELECT table_schema, table_name, table_type FROM information_schema.tables WHERE table_schema = $1 ORDER BY table_schema, table_name",
        params: [args.schema],
      },
      ctx,
    );
  }
  return query(
    {
      database: args.database,
      sql: "SELECT table_schema, table_name, table_type FROM information_schema.tables WHERE table_schema NOT IN ('pg_catalog', 'information_schema') ORDER BY table_schema, table_name",
    },
    ctx,
  );
}

/**
 * Describe the columns of a table or view in a granted PostgreSQL database.
 */
export async function describe_table(
  args: {
    /** Logical database name from `list_databases()`. */
    database: string;
    /** Table or view name. */
    table: string;
    /** Schema name (defaults to `"public"`). */
    schema?: string;
  },
  ctx: Ctx,
): Promise<QueryResult> {
  return query(
    {
      database: args.database,
      sql: "SELECT column_name, data_type, is_nullable, column_default FROM information_schema.columns WHERE table_schema = $1 AND table_name = $2 ORDER BY ordinal_position",
      params: [args.schema ?? "public", args.table],
    },
    ctx,
  );
}
