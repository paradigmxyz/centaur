import type { Ctx } from "../centaur";
import { multipart, requireFiles, safeFilename } from "../_lib/files";
import { readJson } from "../_lib/http";

// Reducto document API (platform.reducto.ai). Responses are passed through as
// Reducto returns them.

const DEFAULT_BASE = "https://platform.reducto.ai";
const JOB_POLL_INTERVAL_SECONDS = 2;
// A tool call is capped at 60 s, so waiting inside one call is bounded.
const DEFAULT_WAIT_SECONDS = 50;
const MAX_WAIT_SECONDS = 55;

/** A document uploaded to Reducto. Pass `file_id` as `input` to `parse`, `extract`, or `split`. */
export interface UploadResponse {
  file_id: string;
  presigned_url?: string | null;
  [field: string]: unknown;
}

/** An accepted async job. Poll with `get_job` or `wait_for_job`. */
export interface JobSubmission {
  job_id: string;
  [field: string]: unknown;
}

/** A Reducto async job status document. */
export interface ReductoJob {
  job_id?: string;
  /** `Pending`, `Idle`, `Queued`, `Processing`, `Completed`, or `Failed`. */
  status: string;
  progress?: number | null;
  reason?: string | null;
  result?: Record<string, unknown> | null;
  [field: string]: unknown;
}

/** A category definition for `split`. */
export interface SplitCategory {
  name: string;
  description: string;
  partition_key?: string;
}

function base(ctx: Ctx): string {
  return (ctx.env.REDUCTO_API_URL || DEFAULT_BASE).replace(/\/+$/, "");
}

function headers(ctx: Ctx, extra: Record<string, string> = {}): Record<string, string> {
  const out: Record<string, string> = { accept: "application/json", ...extra };
  // Behind iron-proxy the bearer is injected on the wire; locally it comes from the env.
  if (ctx.env.REDUCTO_API_KEY) out.authorization = `Bearer ${ctx.env.REDUCTO_API_KEY}`;
  return out;
}

async function apiRequest(
  ctx: Ctx,
  path: string,
  init?: { method?: string; body?: unknown },
): Promise<any> {
  const extra: Record<string, string> = {};
  if (init?.body !== undefined) extra["content-type"] = "application/json";
  const url = `${base(ctx)}/${path.replace(/^\/+/, "")}`;
  const res = await ctx.fetch(url, {
    method: init?.method ?? "GET",
    headers: headers(ctx, extra),
    body: init?.body === undefined ? undefined : JSON.stringify(init.body),
  });
  return readJson(res, "Reducto");
}

function unfinishedError(jobId: string, job: ReductoJob): Error {
  const detail = job.reason ?? (job as Record<string, unknown>).error ?? null;
  const suffix =
    detail !== null && detail !== undefined
      ? `: ${typeof detail === "string" ? detail : JSON.stringify(detail).slice(0, 1000)}`
      : "";
  return new Error(`Reducto job ${jobId} is ${job.status}${suffix}`);
}

/**
 * Upload a local file (PDF, image, Word, PowerPoint, Excel, etc.) to Reducto.
 * `path` is a file in the sandbox (streamed as multipart without loading into
 * the JS realm). `filename` drives Reducto's type detection (default: basename
 * of `path`); `content_type` defaults to `application/octet-stream`. Returns
 * `{ file_id }` to pass as `input` to `parse`, `extract`, or `split`.
 *
 * @requires files
 */
export async function upload(
  args: { path: string; filename?: string; content_type?: string },
  ctx: Ctx,
): Promise<UploadResponse> {
  const files = requireFiles(ctx, "reducto.upload");
  const info = await files.stat(args.path);
  if (!info) throw new Error(`No such file: ${args.path}`);
  if (!info.bytes) throw new Error(`File is empty: ${args.path}`);
  const filename = safeFilename(
    args.filename ?? args.path.split(/[\\/]/).filter(Boolean).pop() ?? "file",
  );
  const form = multipart([
    {
      name: "file",
      filename,
      content_type: args.content_type ?? "application/octet-stream",
      body: { file: args.path },
    },
  ]);
  const res = await ctx.fetch(`${base(ctx)}/upload`, {
    method: "POST",
    headers: headers(ctx, { "content-type": form.content_type }),
    body: form.body,
  });
  return readJson(res, "Reducto");
}

/**
 * Start an async document parse job (`POST /parse_async`). `input` is a
 * `file_id` from `upload` or a public document URL. Optional `retrieval`,
 * `formatting`, `enhance`, and `settings` objects are forwarded directly to
 * Reducto. Poll with `wait_for_job` or `get_job`, then read with `get_result`.
 */
export async function parse(
  args: {
    input: string;
    retrieval?: Record<string, unknown>;
    formatting?: Record<string, unknown>;
    enhance?: Record<string, unknown>;
    settings?: Record<string, unknown>;
  },
  ctx: Ctx,
): Promise<JobSubmission> {
  const body: Record<string, unknown> = { input: args.input };
  if (args.retrieval !== undefined) body.retrieval = args.retrieval;
  if (args.formatting !== undefined) body.formatting = args.formatting;
  if (args.enhance !== undefined) body.enhance = args.enhance;
  if (args.settings !== undefined) body.settings = args.settings;
  return apiRequest(ctx, "/parse_async", { method: "POST", body });
}

/**
 * Start an async structured extraction job (`POST /extract_async`). `input` is
 * a `file_id` from `upload` or a public document URL; `schema` is the JSON
 * Schema to extract; `system_prompt` gives extraction instructions; optional
 * `parsing` and `settings` objects are forwarded directly to Reducto. Poll with
 * `wait_for_job` or `get_job`, then read with `get_result`.
 */
export async function extract(
  args: {
    input: string;
    schema: Record<string, unknown>;
    system_prompt?: string;
    parsing?: Record<string, unknown>;
    settings?: Record<string, unknown>;
  },
  ctx: Ctx,
): Promise<JobSubmission> {
  const instructions: Record<string, unknown> = { schema: args.schema };
  if (args.system_prompt !== undefined) instructions.system_prompt = args.system_prompt;
  const body: Record<string, unknown> = { input: args.input, instructions };
  if (args.parsing !== undefined) body.parsing = args.parsing;
  if (args.settings !== undefined) body.settings = args.settings;
  return apiRequest(ctx, "/extract_async", { method: "POST", body });
}

/**
 * Start an async document split job (`POST /split_async`). `input` is a
 * `file_id` from `upload` or a public document URL; `split_description` lists
 * the target categories (`{ name, description, partition_key? }`); optional
 * `split_rules`, `parsing`, and `settings` are forwarded directly to Reducto.
 * Poll with `wait_for_job` or `get_job`, then read with `get_result`.
 */
export async function split(
  args: {
    input: string;
    split_description: SplitCategory[];
    split_rules?: string;
    parsing?: Record<string, unknown>;
    settings?: Record<string, unknown>;
  },
  ctx: Ctx,
): Promise<JobSubmission> {
  const body: Record<string, unknown> = {
    input: args.input,
    split_description: args.split_description,
  };
  if (args.split_rules !== undefined) body.split_rules = args.split_rules;
  if (args.parsing !== undefined) body.parsing = args.parsing;
  if (args.settings !== undefined) body.settings = args.settings;
  return apiRequest(ctx, "/split_async", { method: "POST", body });
}

/**
 * Fetch the current state of an async job (`GET /job/{job_id}`). `status` is
 * terminal when it is `Completed` or `Failed`.
 */
export async function get_job(
  args: { job_id: string },
  ctx: Ctx,
): Promise<ReductoJob> {
  return apiRequest(ctx, `/job/${encodeURIComponent(args.job_id)}`);
}

/**
 * Poll an async job every 2 seconds until `status` is `Completed` or `Failed`,
 * or `timeout_seconds` (default 50, max 55) elapses. On timeout, call
 * `wait_for_job` again rather than resubmitting the job.
 */
export async function wait_for_job(
  args: { job_id: string; timeout_seconds?: number },
  ctx: Ctx,
): Promise<ReductoJob> {
  const timeout = Math.min(args.timeout_seconds ?? DEFAULT_WAIT_SECONDS, MAX_WAIT_SECONDS);
  const started = Date.now();
  for (;;) {
    const job = await get_job({ job_id: args.job_id }, ctx);
    if (job.status === "Completed" || job.status === "Failed") return job;
    if (Date.now() - started + JOB_POLL_INTERVAL_SECONDS * 1000 > timeout * 1000) return job;
    await ctx.sleep(JOB_POLL_INTERVAL_SECONDS * 1000);
  }
}

/**
 * Return the result payload of a completed job, dereferencing Reducto's
 * external `result.url` when large parse outputs are stored behind a URL.
 * Throws if the job is not `Completed`.
 */
export async function get_result(
  args: { job_id: string },
  ctx: Ctx,
): Promise<Record<string, unknown>> {
  const job = await get_job({ job_id: args.job_id }, ctx);
  if (job.status !== "Completed") throw unfinishedError(args.job_id, job);
  const outer = (job.result ?? {}) as Record<string, unknown>;
  const inner = outer.result as Record<string, unknown> | undefined;
  if (inner && inner.type === "url" && typeof inner.url === "string") {
    const isSameOrigin = inner.url.startsWith(`${base(ctx)}/`);
    const res = await ctx.fetch(inner.url, {
      headers: isSameOrigin ? headers(ctx) : { accept: "application/json" },
    });
    const fetched = await readJson(res, "Reducto result");
    return { ...outer, result: fetched };
  }
  return outer;
}

/**
 * Send a raw request to any Reducto API path (for example `/parse`, `/extract`,
 * `/edit_async`, or `/cancel/{job_id}`). `method` defaults to `GET` (or `POST`
 * when `body` is provided).
 */
export async function request(
  args: { path: string; method?: string; body?: unknown },
  ctx: Ctx,
): Promise<Record<string, unknown>> {
  const method = args.method ?? (args.body !== undefined ? "POST" : "GET");
  const data = await apiRequest(ctx, args.path, { method, body: args.body });
  return data && typeof data === "object" && !Array.isArray(data)
    ? (data as Record<string, unknown>)
    : { data };
}
