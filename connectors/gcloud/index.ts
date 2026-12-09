import type { BodyPart, Ctx } from "../centaur";
import { downloadTo, outputPath, requireFiles } from "../_lib/files";
import { query } from "../_lib/http";

// Google Cloud REST APIs (*.googleapis.com). Responses are passed through as
// Google sends them (`camelCase` field names, RFC 3339 timestamps, decimal
// strings for 64-bit integers). Authentication is injected on the wire by
// iron-proxy (via a gcp_auth service account or personal Google OAuth);
// `GCP_ACCESS_TOKEN` is a local-testing fallback only.

const HOST_CRM = "cloudresourcemanager.googleapis.com";
const HOST_SERVICE_USAGE = "serviceusage.googleapis.com";
const HOST_IAM = "iam.googleapis.com";
const HOST_STORAGE = "storage.googleapis.com";
const HOST_RUN = "run.googleapis.com";
const HOST_LOGGING = "logging.googleapis.com";
const HOST_MONITORING = "monitoring.googleapis.com";
const HOST_BIGQUERY = "bigquery.googleapis.com";
const HOST_CLOUDBUILD = "cloudbuild.googleapis.com";
const HOST_ARTIFACT_REGISTRY = "artifactregistry.googleapis.com";
const HOST_COMPUTE = "compute.googleapis.com";
const HOST_CONTAINER = "container.googleapis.com";
const HOST_SQL = "sqladmin.googleapis.com";
const HOST_PUBSUB = "pubsub.googleapis.com";
const HOST_SECRET_MANAGER = "secretmanager.googleapis.com";

const GOOGLE_API_HOST_RE = /^[a-z0-9-]+(\.[a-z0-9-]+)*\.googleapis\.com$/i;
const IAM_MAX_CONFLICT_RETRIES = 3;

// --- Shared types ---

/** Generic Google Cloud API response object. */
export interface GcpResource {
  name?: string;
  id?: string;
  [field: string]: unknown;
}

/** A Google Cloud Long-Running Operation (`done: true` when terminal). */
export interface Operation {
  name: string;
  done?: boolean;
  metadata?: Record<string, unknown>;
  error?: { code?: number; message?: string; details?: unknown[]; [field: string]: unknown };
  response?: Record<string, unknown>;
  [field: string]: unknown;
}

/** A file saved under the workspace files root. */
export interface SavedFile {
  /** Absolute path in the sandbox. */
  path: string;
  bytes: number;
  mime_type?: string;
}

// --- Projects & Services types ---

export interface Project {
  projectId: string;
  projectNumber?: string;
  name?: string;
  lifecycleState?: string;
  createTime?: string;
  labels?: Record<string, string>;
  [field: string]: unknown;
}

export interface ProjectList {
  projects?: Project[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface ServiceState {
  name?: string;
  state?: string;
  config?: { name?: string; title?: string; [field: string]: unknown };
  [field: string]: unknown;
}

export interface ServiceList {
  services?: ServiceState[];
  nextPageToken?: string;
  [field: string]: unknown;
}

// --- IAM types ---

/** An IAM Condition attached to a binding (policy version 3). */
export interface IamCondition {
  title: string;
  expression: string;
  description?: string;
}

/** One role-to-members binding in an IAM policy. */
export interface IamBinding {
  role: string;
  members: string[];
  condition?: IamCondition;
  [field: string]: unknown;
}

/** A Google Cloud IAM policy. */
export interface IamPolicy {
  version?: number;
  etag?: string;
  bindings?: IamBinding[];
  auditConfigs?: unknown[];
  [field: string]: unknown;
}

/** Target resource for IAM policy reads and binding updates. */
export type IamTarget =
  | { type: "project"; project: string }
  | { type: "service_account"; project: string; email: string }
  | { type: "run_service"; project: string; region: string; service: string }
  | { type: "bucket"; bucket: string }
  | { type: "secret"; project: string; secret: string }
  | { type: "artifact_repo"; project: string; region: string; repository: string }
  | { type: "pubsub_topic"; project: string; name: string }
  | { type: "pubsub_subscription"; project: string; name: string };

/** Result of `add_iam_policy_binding` or `remove_iam_policy_binding`. */
export interface IamBindingChangeResult {
  policy: IamPolicy;
  /** `false` when the binding was already present (add) or absent (remove). */
  changed: boolean;
}

export interface TestIamPermissionsResult {
  permissions?: string[];
  [field: string]: unknown;
}

export interface ServiceAccount {
  name?: string;
  projectId?: string;
  uniqueId?: string;
  email: string;
  displayName?: string;
  description?: string;
  disabled?: boolean;
  [field: string]: unknown;
}

export interface ServiceAccountList {
  accounts?: ServiceAccount[];
  nextPageToken?: string;
  [field: string]: unknown;
}

// --- Cloud Storage types ---

export interface Bucket {
  id?: string;
  name: string;
  location?: string;
  storageClass?: string;
  timeCreated?: string;
  updated?: string;
  [field: string]: unknown;
}

export interface BucketList {
  items?: Bucket[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface StorageObject {
  id?: string;
  name: string;
  bucket: string;
  generation?: string;
  contentType?: string;
  size?: string;
  timeCreated?: string;
  updated?: string;
  md5Hash?: string;
  [field: string]: unknown;
}

export interface StorageObjectList {
  items?: StorageObject[];
  /** Folder-like prefixes when `delimiter` (for example `"/"`) is passed. */
  prefixes?: string[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface StorageObjectText {
  bucket: string;
  object: string;
  content_type?: string;
  text: string;
}

// --- Cloud Run types ---

export interface RunService {
  name: string;
  uri?: string;
  generation?: string;
  latestReadyRevision?: string;
  latestCreatedRevision?: string;
  conditions?: unknown[];
  traffic?: unknown[];
  template?: Record<string, unknown>;
  [field: string]: unknown;
}

export interface RunServiceList {
  services?: RunService[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface RunRevisionList {
  revisions?: GcpResource[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface RunJobList {
  jobs?: GcpResource[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface RunExecutionList {
  executions?: GcpResource[];
  nextPageToken?: string;
  [field: string]: unknown;
}

// --- Cloud Logging & Monitoring types ---

export interface LogEntryList {
  entries?: Record<string, unknown>[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface LogNameList {
  logNames?: string[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface TimeSeriesList {
  timeSeries?: Record<string, unknown>[];
  nextPageToken?: string;
  executionErrors?: unknown[];
  [field: string]: unknown;
}

export interface MetricDescriptorList {
  metricDescriptors?: Record<string, unknown>[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface AlertPolicyList {
  alertPolicies?: Record<string, unknown>[];
  nextPageToken?: string;
  [field: string]: unknown;
}

// --- BigQuery types ---

export interface BigQueryDatasetList {
  datasets?: Record<string, unknown>[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface BigQueryTableList {
  tables?: Record<string, unknown>[];
  totalItems?: number;
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface BigQueryQueryResponse {
  jobReference?: { projectId?: string; jobId?: string; location?: string };
  schema?: { fields?: Record<string, unknown>[] };
  rows?: { f?: { v?: unknown }[] }[];
  totalRows?: string;
  pageToken?: string;
  totalBytesProcessed?: string;
  jobComplete?: boolean;
  cacheHit?: boolean;
  errors?: unknown[];
  [field: string]: unknown;
}

// --- Cloud Build & Artifact Registry types ---

export interface BuildList {
  builds?: GcpResource[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface ArtifactRepoList {
  repositories?: GcpResource[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface ArtifactImageList {
  dockerImages?: GcpResource[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface ArtifactVersionList {
  versions?: GcpResource[];
  nextPageToken?: string;
  [field: string]: unknown;
}

// --- Compute Engine & GKE types ---

export interface ComputeInstanceList {
  items?: GcpResource[] | Record<string, { instances?: GcpResource[]; warning?: unknown }>;
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface GkeClusterList {
  clusters?: GcpResource[];
  missingZones?: string[];
  [field: string]: unknown;
}

export interface GkeNodePoolList {
  nodePools?: GcpResource[];
  [field: string]: unknown;
}

// --- Cloud SQL, Pub/Sub, Secret Manager types ---

export interface SqlInstanceList {
  items?: GcpResource[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface SqlDatabaseList {
  items?: GcpResource[];
  [field: string]: unknown;
}

export interface PubSubTopicList {
  topics?: GcpResource[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface PubSubSubscriptionList {
  subscriptions?: GcpResource[];
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface PubSubPublishResponse {
  messageIds?: string[];
  [field: string]: unknown;
}

export interface SecretList {
  secrets?: GcpResource[];
  totalSize?: number;
  nextPageToken?: string;
  [field: string]: unknown;
}

export interface SecretVersionList {
  versions?: GcpResource[];
  totalSize?: number;
  nextPageToken?: string;
  [field: string]: unknown;
}

// --- Internal helpers ---

class GcpHttpError extends Error {
  readonly status: number;
  constructor(host: string, status: number, body: string) {
    super(`GCP (${host}) returned HTTP ${status}: ${body.slice(0, 1000)}`);
    this.status = status;
  }
}

function validateGoogleHost(host: string): string {
  const trimmed = host.trim().toLowerCase();
  if (!GOOGLE_API_HOST_RE.test(trimmed)) {
    throw new Error(`Invalid Google API host "${host}": must be a *.googleapis.com hostname`);
  }
  return trimmed;
}

function normalizePath(path: string): string {
  if (!path.startsWith("/")) return `/${path}`;
  return path;
}

function buildHeaders(
  ctx: Ctx,
  opts?: {
    billing_project?: string;
    content_type?: string;
    accept?: string;
    extra?: Record<string, string>;
  },
): Record<string, string> {
  const headers: Record<string, string> = {};
  if (opts?.accept !== undefined) headers.accept = opts.accept;
  else headers.accept = "application/json";
  if (opts?.content_type) headers["content-type"] = opts.content_type;
  // Behind iron-proxy, Authorization is injected on the wire; GCP_ACCESS_TOKEN is for local dev.
  if (ctx.env.GCP_ACCESS_TOKEN) {
    headers.authorization = `Bearer ${ctx.env.GCP_ACCESS_TOKEN}`;
  }
  const quotaProject = opts?.billing_project ?? ctx.env.GCP_QUOTA_PROJECT;
  if (quotaProject) {
    headers["x-goog-user-project"] = quotaProject;
  }
  if (opts?.extra) {
    for (const [k, v] of Object.entries(opts.extra)) {
      headers[k] = v;
    }
  }
  return headers;
}

function encodeQueryWithRepeats(
  params?: Record<string, string | number | boolean | string[] | undefined | null>,
): string {
  if (!params) return "";
  const parts: string[] = [];
  for (const [key, value] of Object.entries(params)) {
    if (value === undefined || value === null || value === "") continue;
    if (Array.isArray(value)) {
      for (const item of value) {
        if (item !== undefined && item !== null && item !== "") {
          parts.push(`${encodeURIComponent(key)}=${encodeURIComponent(item)}`);
        }
      }
    } else {
      parts.push(`${encodeURIComponent(key)}=${encodeURIComponent(String(value))}`);
    }
  }
  return parts.length > 0 ? `?${parts.join("&")}` : "";
}

async function gcpRequest(
  ctx: Ctx,
  host: string,
  path: string,
  init?: {
    method?: string;
    params?: Record<string, string | number | boolean | string[] | undefined | null>;
    body?: unknown;
    billing_project?: string;
    timeout_ms?: number;
  },
): Promise<any> {
  const validHost = validateGoogleHost(host);
  const url = `https://${validHost}${normalizePath(path)}${encodeQueryWithRepeats(init?.params)}`;
  const hasBody = init?.body !== undefined;
  const res = await ctx.fetch(url, {
    method: init?.method ?? "GET",
    headers: buildHeaders(ctx, {
      billing_project: init?.billing_project,
      content_type: hasBody ? "application/json" : undefined,
    }),
    body: hasBody ? JSON.stringify(init?.body) : undefined,
    timeout_ms: init?.timeout_ms,
  });
  const text = await res.text();
  if (!res.ok) {
    throw new GcpHttpError(validHost, res.status, text);
  }
  if (!text.trim()) return {};
  return JSON.parse(text);
}

function enc(segment: string): string {
  return encodeURIComponent(segment);
}

function basename(path: string): string {
  const idx = path.lastIndexOf("/");
  return idx >= 0 ? path.slice(idx + 1) : path;
}

function conditionsEqual(a?: IamCondition, b?: IamCondition): boolean {
  if (!a && !b) return true;
  if (!a || !b) return false;
  return (
    a.title === b.title &&
    a.expression === b.expression &&
    (a.description ?? "") === (b.description ?? "")
  );
}

interface IamEndpoint {
  host: string;
  isBucket: boolean;
  getPath: string;
  setPath: string;
  defaultBillingProject?: string;
}

function resolveIamEndpoint(target: IamTarget): IamEndpoint {
  switch (target.type) {
    case "project": {
      const base = `/v1/projects/${enc(target.project)}`;
      return {
        host: HOST_CRM,
        isBucket: false,
        getPath: `${base}:getIamPolicy`,
        setPath: `${base}:setIamPolicy`,
        defaultBillingProject: target.project,
      };
    }
    case "service_account": {
      const base = `/v1/projects/${enc(target.project)}/serviceAccounts/${enc(target.email)}`;
      return {
        host: HOST_IAM,
        isBucket: false,
        getPath: `${base}:getIamPolicy`,
        setPath: `${base}:setIamPolicy`,
        defaultBillingProject: target.project,
      };
    }
    case "run_service": {
      const base = `/v2/projects/${enc(target.project)}/locations/${enc(target.region)}/services/${enc(target.service)}`;
      return {
        host: HOST_RUN,
        isBucket: false,
        getPath: `${base}:getIamPolicy`,
        setPath: `${base}:setIamPolicy`,
        defaultBillingProject: target.project,
      };
    }
    case "bucket": {
      const path = `/storage/v1/b/${enc(target.bucket)}/iam`;
      return {
        host: HOST_STORAGE,
        isBucket: true,
        getPath: path,
        setPath: path,
      };
    }
    case "secret": {
      const base = `/v1/projects/${enc(target.project)}/secrets/${enc(target.secret)}`;
      return {
        host: HOST_SECRET_MANAGER,
        isBucket: false,
        getPath: `${base}:getIamPolicy`,
        setPath: `${base}:setIamPolicy`,
        defaultBillingProject: target.project,
      };
    }
    case "artifact_repo": {
      const base = `/v1/projects/${enc(target.project)}/locations/${enc(target.region)}/repositories/${enc(target.repository)}`;
      return {
        host: HOST_ARTIFACT_REGISTRY,
        isBucket: false,
        getPath: `${base}:getIamPolicy`,
        setPath: `${base}:setIamPolicy`,
        defaultBillingProject: target.project,
      };
    }
    case "pubsub_topic": {
      const base = `/v1/projects/${enc(target.project)}/topics/${enc(target.name)}`;
      return {
        host: HOST_PUBSUB,
        isBucket: false,
        getPath: `${base}:getIamPolicy`,
        setPath: `${base}:setIamPolicy`,
        defaultBillingProject: target.project,
      };
    }
    case "pubsub_subscription": {
      const base = `/v1/projects/${enc(target.project)}/subscriptions/${enc(target.name)}`;
      return {
        host: HOST_PUBSUB,
        isBucket: false,
        getPath: `${base}:getIamPolicy`,
        setPath: `${base}:setIamPolicy`,
        defaultBillingProject: target.project,
      };
    }
  }
}

async function fetchIamPolicy(
  ctx: Ctx,
  ep: IamEndpoint,
  billing_project?: string,
): Promise<IamPolicy> {
  const bp = billing_project ?? ep.defaultBillingProject;
  if (ep.isBucket) {
    return gcpRequest(ctx, ep.host, ep.getPath, {
      method: "GET",
      params: { optionsRequestedPolicyVersion: 3 },
      billing_project: bp,
    });
  }
  // Most GCP services take POST :getIamPolicy with `{ options: { requestedPolicyVersion: 3 } }`,
  // except some v1/v2 services (Cloud Run v2, Secret Manager, Artifact Registry, Pub/Sub) which
  // use GET with `options.requestedPolicyVersion=3`.
  if (
    ep.host === HOST_RUN ||
    ep.host === HOST_SECRET_MANAGER ||
    ep.host === HOST_ARTIFACT_REGISTRY ||
    ep.host === HOST_PUBSUB
  ) {
    return gcpRequest(ctx, ep.host, ep.getPath, {
      method: "GET",
      params: { "options.requestedPolicyVersion": 3 },
      billing_project: bp,
    });
  }
  return gcpRequest(ctx, ep.host, ep.getPath, {
    method: "POST",
    body: { options: { requestedPolicyVersion: 3 } },
    billing_project: bp,
  });
}

async function writeIamPolicy(
  ctx: Ctx,
  ep: IamEndpoint,
  policy: IamPolicy,
  billing_project?: string,
): Promise<IamPolicy> {
  const bp = billing_project ?? ep.defaultBillingProject;
  if (ep.isBucket) {
    return gcpRequest(ctx, ep.host, ep.setPath, {
      method: "PUT",
      body: policy,
      billing_project: bp,
    });
  }
  return gcpRequest(ctx, ep.host, ep.setPath, {
    method: "POST",
    body: { policy },
    billing_project: bp,
  });
}

async function mutateIamPolicy(
  ctx: Ctx,
  target: IamTarget,
  billing_project: string | undefined,
  mutate: (policy: IamPolicy) => boolean,
): Promise<IamBindingChangeResult> {
  const ep = resolveIamEndpoint(target);
  for (let attempt = 0; attempt <= IAM_MAX_CONFLICT_RETRIES; attempt++) {
    const policy = await fetchIamPolicy(ctx, ep, billing_project);
    const changed = mutate(policy);
    if (!changed) {
      return { policy, changed: false };
    }
    if ((policy.version ?? 1) < 3) {
      policy.version = 3;
    }
    try {
      const updated = await writeIamPolicy(ctx, ep, policy, billing_project);
      return { policy: updated, changed: true };
    } catch (err) {
      if (err instanceof GcpHttpError && err.status === 409 && attempt < IAM_MAX_CONFLICT_RETRIES) {
        await ctx.sleep(300 * (attempt + 1));
        continue;
      }
      throw err;
    }
  }
  throw new Error("IAM policy update failed after concurrent modification retries");
}

// ============================================================================
// Projects & Services
// ============================================================================

/**
 * List Google Cloud projects visible to the caller (`gcloud projects list`).
 * `filter` uses Cloud Resource Manager filter syntax, e.g. `"lifecycleState:ACTIVE"` or `"id:my-proj*"`.
 */
export async function list_projects(
  args: { filter?: string; page_size?: number; page_token?: string; billing_project?: string },
  ctx: Ctx,
): Promise<ProjectList> {
  return gcpRequest(ctx, HOST_CRM, "/v1/projects", {
    params: {
      filter: args.filter,
      pageSize: args.page_size,
      pageToken: args.page_token,
    },
    billing_project: args.billing_project,
  });
}

/** Describe one Google Cloud project by project ID (`gcloud projects describe`). */
export async function get_project(
  args: { project: string; billing_project?: string },
  ctx: Ctx,
): Promise<Project> {
  return gcpRequest(ctx, HOST_CRM, `/v1/projects/${enc(args.project)}`, {
    billing_project: args.billing_project ?? args.project,
  });
}

/**
 * List APIs/services on a project (`gcloud services list`). Defaults `filter` to `"state:ENABLED"`;
 * pass `filter: ""` to list available services as well.
 */
export async function list_services(
  args: {
    project: string;
    filter?: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<ServiceList> {
  return gcpRequest(ctx, HOST_SERVICE_USAGE, `/v1/projects/${enc(args.project)}/services`, {
    params: {
      filter: args.filter === undefined ? "state:ENABLED" : args.filter,
      pageSize: args.page_size,
      pageToken: args.page_token,
    },
    billing_project: args.billing_project ?? args.project,
  });
}

/**
 * Enable an API service on a project (`gcloud services enable`), e.g. `service: "run.googleapis.com"`.
 * Returns a Long-Running Operation; poll with `wait_operation` using host `"serviceusage.googleapis.com"`.
 */
export async function enable_service(
  args: { project: string; service: string; billing_project?: string },
  ctx: Ctx,
): Promise<Operation> {
  return gcpRequest(
    ctx,
    HOST_SERVICE_USAGE,
    `/v1/projects/${enc(args.project)}/services/${enc(args.service)}:enable`,
    {
      method: "POST",
      body: {},
      billing_project: args.billing_project ?? args.project,
    },
  );
}

// ============================================================================
// IAM & Service Accounts
// ============================================================================

/**
 * Fetch the IAM policy (version 3, including any IAM Conditions) for a project, service account,
 * Cloud Run service, GCS bucket, secret, Artifact Registry repo, or Pub/Sub topic/subscription.
 */
export async function get_iam_policy(
  args: { target: IamTarget; billing_project?: string },
  ctx: Ctx,
): Promise<IamPolicy> {
  return fetchIamPolicy(ctx, resolveIamEndpoint(args.target), args.billing_project);
}

/**
 * Add an IAM policy binding (`gcloud ... add-iam-policy-binding`) via an idempotent
 * read-modify-write at policy version 3 with automatic `etag` conflict retries (HTTP 409).
 * `member` uses GCP principal syntax such as `"user:alice@example.com"`,
 * `"serviceAccount:sa@proj.iam.gserviceaccount.com"`, `"group:eng@example.com"`, or `"allUsers"`.
 * `role` is a role name such as `"roles/run.invoker"` or `"roles/storage.objectViewer"`.
 * Inspect with `get_iam_policy` first and confirm before modifying IAM unless explicitly requested.
 */
export async function add_iam_policy_binding(
  args: {
    target: IamTarget;
    member: string;
    role: string;
    condition?: IamCondition;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<IamBindingChangeResult> {
  return mutateIamPolicy(ctx, args.target, args.billing_project, (policy) => {
    const bindings = policy.bindings ?? [];
    policy.bindings = bindings;
    const existing = bindings.find(
      (b) => b.role === args.role && conditionsEqual(b.condition, args.condition),
    );
    if (existing) {
      if (existing.members.includes(args.member)) return false;
      existing.members.push(args.member);
      return true;
    }
    const next: IamBinding = { role: args.role, members: [args.member] };
    if (args.condition) next.condition = args.condition;
    bindings.push(next);
    return true;
  });
}

/**
 * Remove an IAM policy binding (`gcloud ... remove-iam-policy-binding`) via an idempotent
 * read-modify-write at policy version 3 with automatic `etag` conflict retries (HTTP 409).
 * Drops the binding entry if its `members` list becomes empty.
 */
export async function remove_iam_policy_binding(
  args: {
    target: IamTarget;
    member: string;
    role: string;
    condition?: IamCondition;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<IamBindingChangeResult> {
  return mutateIamPolicy(ctx, args.target, args.billing_project, (policy) => {
    const bindings = policy.bindings ?? [];
    const idx = bindings.findIndex(
      (b) => b.role === args.role && conditionsEqual(b.condition, args.condition),
    );
    if (idx < 0) return false;
    const binding = bindings[idx];
    const memberIdx = binding.members.indexOf(args.member);
    if (memberIdx < 0) return false;
    binding.members.splice(memberIdx, 1);
    if (binding.members.length === 0) {
      bindings.splice(idx, 1);
    }
    return true;
  });
}

/**
 * Test which of `permissions` the current caller holds on `project`
 * (`gcloud projects test-iam-permissions`). Useful for pre-flight access checks.
 */
export async function test_iam_permissions(
  args: { project: string; permissions: string[]; billing_project?: string },
  ctx: Ctx,
): Promise<TestIamPermissionsResult> {
  return gcpRequest(ctx, HOST_CRM, `/v1/projects/${enc(args.project)}:testIamPermissions`, {
    method: "POST",
    body: { permissions: args.permissions },
    billing_project: args.billing_project ?? args.project,
  });
}

/** List IAM service accounts in `project` (`gcloud iam service-accounts list`). */
export async function list_service_accounts(
  args: { project: string; page_size?: number; page_token?: string; billing_project?: string },
  ctx: Ctx,
): Promise<ServiceAccountList> {
  return gcpRequest(ctx, HOST_IAM, `/v1/projects/${enc(args.project)}/serviceAccounts`, {
    params: { pageSize: args.page_size, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

/** Describe one IAM service account by email (`gcloud iam service-accounts describe`). */
export async function get_service_account(
  args: { project: string; email: string; billing_project?: string },
  ctx: Ctx,
): Promise<ServiceAccount> {
  return gcpRequest(
    ctx,
    HOST_IAM,
    `/v1/projects/${enc(args.project)}/serviceAccounts/${enc(args.email)}`,
    { billing_project: args.billing_project ?? args.project },
  );
}

// ============================================================================
// Cloud Storage
// ============================================================================

/** List Cloud Storage buckets in `project` (`gcloud storage buckets list`). */
export async function list_buckets(
  args: {
    project: string;
    prefix?: string;
    max_results?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<BucketList> {
  return gcpRequest(ctx, HOST_STORAGE, "/storage/v1/b", {
    params: {
      project: args.project,
      prefix: args.prefix,
      maxResults: args.max_results,
      pageToken: args.page_token,
    },
    billing_project: args.billing_project ?? args.project,
  });
}

/** Describe a Cloud Storage bucket (`gcloud storage buckets describe`). */
export async function get_bucket(
  args: { bucket: string; billing_project?: string },
  ctx: Ctx,
): Promise<Bucket> {
  return gcpRequest(ctx, HOST_STORAGE, `/storage/v1/b/${enc(args.bucket)}`, {
    billing_project: args.billing_project,
  });
}

/**
 * List objects in a Cloud Storage bucket (`gcloud storage ls`). Pass `delimiter: "/"` to group
 * folder-like prefixes into `prefixes`.
 */
export async function list_objects(
  args: {
    bucket: string;
    prefix?: string;
    delimiter?: string;
    max_results?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<StorageObjectList> {
  return gcpRequest(ctx, HOST_STORAGE, `/storage/v1/b/${enc(args.bucket)}/o`, {
    params: {
      prefix: args.prefix,
      delimiter: args.delimiter,
      maxResults: args.max_results,
      pageToken: args.page_token,
    },
    billing_project: args.billing_project,
  });
}

/** Fetch metadata for a Cloud Storage object (`gcloud storage objects describe` / `stat`). */
export async function get_object_metadata(
  args: { bucket: string; object: string; generation?: string; billing_project?: string },
  ctx: Ctx,
): Promise<StorageObject> {
  return gcpRequest(ctx, HOST_STORAGE, `/storage/v1/b/${enc(args.bucket)}/o/${enc(args.object)}`, {
    params: { generation: args.generation },
    billing_project: args.billing_project,
  });
}

/**
 * Read a small UTF-8 text or JSON object from Cloud Storage (`gcloud storage cat`).
 * Capped at 10 MiB; use `download_object` for binary or larger files.
 */
export async function read_object(
  args: { bucket: string; object: string; generation?: string; billing_project?: string },
  ctx: Ctx,
): Promise<StorageObjectText> {
  const url = `https://${HOST_STORAGE}/storage/v1/b/${enc(args.bucket)}/o/${enc(args.object)}${query({
    alt: "media",
    generation: args.generation,
  })}`;
  const res = await ctx.fetch(url, {
    headers: buildHeaders(ctx, { billing_project: args.billing_project, accept: "*/*" }),
  });
  const text = await res.text();
  if (!res.ok) {
    throw new GcpHttpError(HOST_STORAGE, res.status, text);
  }
  return {
    bucket: args.bucket,
    object: args.object,
    content_type: res.headers["content-type"],
    text,
  };
}

/**
 * Download a Cloud Storage object to the sandbox workspace (`gcloud storage cp gs://... local`).
 * Streams directly to disk (up to 100 MiB). Defaults `path` to `downloads/gcloud/<filename>`.
 *
 * @requires files
 */
export async function download_object(
  args: {
    bucket: string;
    object: string;
    path?: string;
    generation?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<SavedFile> {
  const dest = outputPath(args.path, "gcloud", basename(args.object));
  const url = `https://${HOST_STORAGE}/storage/v1/b/${enc(args.bucket)}/o/${enc(args.object)}${query({
    alt: "media",
    generation: args.generation,
  })}`;
  return downloadTo(ctx, url, dest, "GCS", {
    headers: buildHeaders(ctx, { billing_project: args.billing_project, accept: "*/*" }),
  });
}

/**
 * Upload an object to Cloud Storage (`gcloud storage cp`). Provide either `file_path` (a path in
 * the sandbox workspace, streamed up to 100 MiB) or `content` (an inline UTF-8 string).
 */
export async function upload_object(
  args: {
    bucket: string;
    object: string;
    file_path?: string;
    content?: string;
    content_type?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<StorageObject> {
  if (args.file_path === undefined && args.content === undefined) {
    throw new Error("gcloud.upload_object: provide either `file_path` or `content`");
  }
  if (args.file_path !== undefined && args.content !== undefined) {
    throw new Error("gcloud.upload_object: provide only one of `file_path` or `content`");
  }
  let body: BodyPart;
  let timeout_ms: number | undefined;
  if (args.file_path !== undefined) {
    const files = requireFiles(ctx, "gcloud.upload_object");
    if (!(await files.stat(args.file_path))) {
      throw new Error(`gcloud.upload_object: no such file: ${args.file_path}`);
    }
    body = { file: args.file_path };
    timeout_ms = 5 * 60 * 1000;
  } else {
    body = args.content as string;
  }
  const url = `https://${HOST_STORAGE}/upload/storage/v1/b/${enc(args.bucket)}/o${query({
    uploadType: "media",
    name: args.object,
  })}`;
  const res = await ctx.fetch(url, {
    method: "POST",
    headers: buildHeaders(ctx, {
      billing_project: args.billing_project,
      content_type: args.content_type ?? "application/octet-stream",
    }),
    body,
    timeout_ms,
  });
  const text = await res.text();
  if (!res.ok) {
    throw new GcpHttpError(HOST_STORAGE, res.status, text);
  }
  return JSON.parse(text);
}

/** Copy an object between Cloud Storage locations (`gcloud storage cp gs://src gs://dst`). */
export async function copy_object(
  args: {
    source_bucket: string;
    source_object: string;
    destination_bucket: string;
    destination_object: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<StorageObject> {
  return gcpRequest(
    ctx,
    HOST_STORAGE,
    `/storage/v1/b/${enc(args.source_bucket)}/o/${enc(args.source_object)}/copyTo/b/${enc(args.destination_bucket)}/o/${enc(args.destination_object)}`,
    {
      method: "POST",
      body: {},
      billing_project: args.billing_project,
    },
  );
}

/** Delete an object from Cloud Storage (`gcloud storage rm`). */
export async function delete_object(
  args: { bucket: string; object: string; generation?: string; billing_project?: string },
  ctx: Ctx,
): Promise<{ deleted: true; bucket: string; object: string }> {
  await gcpRequest(ctx, HOST_STORAGE, `/storage/v1/b/${enc(args.bucket)}/o/${enc(args.object)}`, {
    method: "DELETE",
    params: { generation: args.generation },
    billing_project: args.billing_project,
  });
  return { deleted: true, bucket: args.bucket, object: args.object };
}

// ============================================================================
// Cloud Run (v2)
// ============================================================================

/**
 * List Cloud Run services (`gcloud run services list`). Defaults `region` to `"-"` (all regions).
 */
export async function list_run_services(
  args: {
    project: string;
    region?: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<RunServiceList> {
  const region = args.region ?? "-";
  return gcpRequest(
    ctx,
    HOST_RUN,
    `/v2/projects/${enc(args.project)}/locations/${enc(region)}/services`,
    {
      params: { pageSize: args.page_size, pageToken: args.page_token },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

/** Describe a Cloud Run service (`gcloud run services describe`). */
export async function get_run_service(
  args: { project: string; region: string; service: string; billing_project?: string },
  ctx: Ctx,
): Promise<RunService> {
  return gcpRequest(
    ctx,
    HOST_RUN,
    `/v2/projects/${enc(args.project)}/locations/${enc(args.region)}/services/${enc(args.service)}`,
    { billing_project: args.billing_project ?? args.project },
  );
}

/**
 * Update a Cloud Run v2 service (`gcloud run services update` / deploy image, env vars, traffic).
 * `body` is a partial or full Cloud Run v2 Service object; pass `update_mask` (comma-separated
 * field paths) to patch specific fields. Returns a Long-Running Operation; poll with
 * `wait_operation` using host `"run.googleapis.com"`.
 */
export async function update_run_service(
  args: {
    project: string;
    region: string;
    service: string;
    body: Record<string, unknown>;
    update_mask?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<Operation> {
  return gcpRequest(
    ctx,
    HOST_RUN,
    `/v2/projects/${enc(args.project)}/locations/${enc(args.region)}/services/${enc(args.service)}`,
    {
      method: "PATCH",
      params: { updateMask: args.update_mask },
      body: args.body,
      billing_project: args.billing_project ?? args.project,
    },
  );
}

/**
 * List Cloud Run revisions (`gcloud run revisions list`). Defaults `service` to `"-"` (all
 * services in the region).
 */
export async function list_run_revisions(
  args: {
    project: string;
    region: string;
    service?: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<RunRevisionList> {
  const service = args.service ?? "-";
  return gcpRequest(
    ctx,
    HOST_RUN,
    `/v2/projects/${enc(args.project)}/locations/${enc(args.region)}/services/${enc(service)}/revisions`,
    {
      params: { pageSize: args.page_size, pageToken: args.page_token },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

/** List Cloud Run jobs (`gcloud run jobs list`). Defaults `region` to `"-"` (all regions). */
export async function list_run_jobs(
  args: {
    project: string;
    region?: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<RunJobList> {
  const region = args.region ?? "-";
  return gcpRequest(
    ctx,
    HOST_RUN,
    `/v2/projects/${enc(args.project)}/locations/${enc(region)}/jobs`,
    {
      params: { pageSize: args.page_size, pageToken: args.page_token },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

/**
 * Execute a Cloud Run job (`gcloud run jobs execute`). Returns a Long-Running Operation; poll
 * with `wait_operation` using host `"run.googleapis.com"`.
 */
export async function run_job(
  args: {
    project: string;
    region: string;
    job: string;
    overrides?: Record<string, unknown>;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<Operation> {
  return gcpRequest(
    ctx,
    HOST_RUN,
    `/v2/projects/${enc(args.project)}/locations/${enc(args.region)}/jobs/${enc(args.job)}:run`,
    {
      method: "POST",
      body: args.overrides ? { overrides: args.overrides } : {},
      billing_project: args.billing_project ?? args.project,
    },
  );
}

/** List executions of a Cloud Run job (`gcloud run jobs executions list`). */
export async function list_run_job_executions(
  args: {
    project: string;
    region: string;
    job: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<RunExecutionList> {
  return gcpRequest(
    ctx,
    HOST_RUN,
    `/v2/projects/${enc(args.project)}/locations/${enc(args.region)}/jobs/${enc(args.job)}/executions`,
    {
      params: { pageSize: args.page_size, pageToken: args.page_token },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

// ============================================================================
// Cloud Logging & Cloud Monitoring
// ============================================================================

/**
 * Query Cloud Logging entries (`gcloud logging read`). `filter` uses Cloud Logging filter syntax
 * (e.g. `resource.type="cloud_run_revision" AND severity>=ERROR`). `order_by` defaults to
 * `"timestamp desc"`. `page_size` defaults to 50.
 */
export async function read_logs(
  args: {
    project: string;
    filter?: string;
    order_by?: string;
    page_size?: number;
    page_token?: string;
    resource_names?: string[];
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<LogEntryList> {
  return gcpRequest(ctx, HOST_LOGGING, "/v2/entries:list", {
    method: "POST",
    body: {
      resourceNames: args.resource_names ?? [`projects/${args.project}`],
      filter: args.filter,
      orderBy: args.order_by ?? "timestamp desc",
      pageSize: args.page_size ?? 50,
      pageToken: args.page_token,
    },
    billing_project: args.billing_project ?? args.project,
  });
}

/** List log names in `project` (`gcloud logging logs list`). */
export async function list_logs(
  args: { project: string; page_size?: number; page_token?: string; billing_project?: string },
  ctx: Ctx,
): Promise<LogNameList> {
  return gcpRequest(ctx, HOST_LOGGING, `/v2/projects/${enc(args.project)}/logs`, {
    params: { pageSize: args.page_size, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

/**
 * Query Cloud Monitoring time series (`monitoring.googleapis.com` v3). `start_time` and `end_time`
 * are RFC 3339 timestamps (e.g. `"2026-01-01T00:00:00Z"`). `filter` is a monitoring filter
 * (e.g. `metric.type="run.googleapis.com/request_count"`). `alignment_period` is a protobuf
 * duration such as `"60s"`.
 */
export async function list_time_series(
  args: {
    project: string;
    filter: string;
    start_time: string;
    end_time: string;
    alignment_period?: string;
    per_series_aligner?: string;
    cross_series_reducer?: string;
    group_by_fields?: string[];
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<TimeSeriesList> {
  return gcpRequest(ctx, HOST_MONITORING, `/v3/projects/${enc(args.project)}/timeSeries`, {
    params: {
      filter: args.filter,
      "interval.startTime": args.start_time,
      "interval.endTime": args.end_time,
      "aggregation.alignmentPeriod": args.alignment_period,
      "aggregation.perSeriesAligner": args.per_series_aligner,
      "aggregation.crossSeriesReducer": args.cross_series_reducer,
      "aggregation.groupByFields": args.group_by_fields,
      pageSize: args.page_size,
      pageToken: args.page_token,
    },
    billing_project: args.billing_project ?? args.project,
  });
}

/** List Cloud Monitoring metric descriptors in `project`. */
export async function list_metric_descriptors(
  args: {
    project: string;
    filter?: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<MetricDescriptorList> {
  return gcpRequest(ctx, HOST_MONITORING, `/v3/projects/${enc(args.project)}/metricDescriptors`, {
    params: { filter: args.filter, pageSize: args.page_size, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

/** List Cloud Monitoring alert policies in `project`. */
export async function list_alert_policies(
  args: {
    project: string;
    filter?: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<AlertPolicyList> {
  return gcpRequest(ctx, HOST_MONITORING, `/v3/projects/${enc(args.project)}/alertPolicies`, {
    params: { filter: args.filter, pageSize: args.page_size, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

// ============================================================================
// BigQuery
// ============================================================================

/** List BigQuery datasets in `project` (`bq ls`). */
export async function list_bq_datasets(
  args: {
    project: string;
    all?: boolean;
    max_results?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<BigQueryDatasetList> {
  return gcpRequest(ctx, HOST_BIGQUERY, `/bigquery/v2/projects/${enc(args.project)}/datasets`, {
    params: { all: args.all, maxResults: args.max_results, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

/** List BigQuery tables in `dataset` (`bq ls <dataset>`). */
export async function list_bq_tables(
  args: {
    project: string;
    dataset: string;
    max_results?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<BigQueryTableList> {
  return gcpRequest(
    ctx,
    HOST_BIGQUERY,
    `/bigquery/v2/projects/${enc(args.project)}/datasets/${enc(args.dataset)}/tables`,
    {
      params: { maxResults: args.max_results, pageToken: args.page_token },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

/** Describe a BigQuery table including its schema and row count (`bq show <dataset>.<table>`). */
export async function get_bq_table(
  args: { project: string; dataset: string; table: string; billing_project?: string },
  ctx: Ctx,
): Promise<GcpResource> {
  return gcpRequest(
    ctx,
    HOST_BIGQUERY,
    `/bigquery/v2/projects/${enc(args.project)}/datasets/${enc(args.dataset)}/tables/${enc(args.table)}`,
    { billing_project: args.billing_project ?? args.project },
  );
}

/**
 * Run a BigQuery SQL query (`bq query`). Defaults to Standard SQL (`use_legacy_sql: false`),
 * `max_results: 1000`, and `timeout_ms: 30000`. If `jobComplete` is `false` or `pageToken` is
 * returned, follow up with `get_bq_query_results`. Pass `dry_run: true` to estimate bytes scanned
 * without executing.
 */
export async function bq_query(
  args: {
    project: string;
    query: string;
    use_legacy_sql?: boolean;
    max_results?: number;
    timeout_ms?: number;
    dry_run?: boolean;
    location?: string;
    default_dataset?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<BigQueryQueryResponse> {
  const timeoutMs = args.timeout_ms ?? 30000;
  const body: Record<string, unknown> = {
    query: args.query,
    useLegacySql: args.use_legacy_sql ?? false,
    maxResults: args.max_results ?? 1000,
    timeoutMs,
  };
  if (args.dry_run !== undefined) body.dryRun = args.dry_run;
  if (args.location) body.location = args.location;
  if (args.default_dataset) {
    body.defaultDataset = { projectId: args.project, datasetId: args.default_dataset };
  }
  return gcpRequest(ctx, HOST_BIGQUERY, `/bigquery/v2/projects/${enc(args.project)}/queries`, {
    method: "POST",
    body,
    billing_project: args.billing_project ?? args.project,
    timeout_ms: Math.min(timeoutMs + 15000, 10 * 60 * 1000),
  });
}

/** Fetch additional pages or poll completion of a BigQuery query job started by `bq_query`. */
export async function get_bq_query_results(
  args: {
    project: string;
    job_id: string;
    location?: string;
    max_results?: number;
    page_token?: string;
    start_index?: string;
    timeout_ms?: number;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<BigQueryQueryResponse> {
  return gcpRequest(
    ctx,
    HOST_BIGQUERY,
    `/bigquery/v2/projects/${enc(args.project)}/queries/${enc(args.job_id)}`,
    {
      params: {
        location: args.location,
        maxResults: args.max_results,
        pageToken: args.page_token,
        startIndex: args.start_index,
        timeoutMs: args.timeout_ms,
      },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

/** Describe a BigQuery job (`bq show -j <job_id>`). */
export async function get_bq_job(
  args: { project: string; job_id: string; location?: string; billing_project?: string },
  ctx: Ctx,
): Promise<GcpResource> {
  return gcpRequest(
    ctx,
    HOST_BIGQUERY,
    `/bigquery/v2/projects/${enc(args.project)}/jobs/${enc(args.job_id)}`,
    {
      params: { location: args.location },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

// ============================================================================
// Cloud Build & Artifact Registry
// ============================================================================

/**
 * List Cloud Build builds (`gcloud builds list`). Omit `region` for global builds, or pass a
 * region such as `"us-central1"`.
 */
export async function list_builds(
  args: {
    project: string;
    region?: string;
    filter?: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<BuildList> {
  const path = args.region
    ? `/v1/projects/${enc(args.project)}/locations/${enc(args.region)}/builds`
    : `/v1/projects/${enc(args.project)}/builds`;
  return gcpRequest(ctx, HOST_CLOUDBUILD, path, {
    params: { filter: args.filter, pageSize: args.page_size, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

/** Describe a Cloud Build build (`gcloud builds describe`). */
export async function get_build(
  args: { project: string; build_id: string; region?: string; billing_project?: string },
  ctx: Ctx,
): Promise<GcpResource> {
  const path = args.region
    ? `/v1/projects/${enc(args.project)}/locations/${enc(args.region)}/builds/${enc(args.build_id)}`
    : `/v1/projects/${enc(args.project)}/builds/${enc(args.build_id)}`;
  return gcpRequest(ctx, HOST_CLOUDBUILD, path, {
    billing_project: args.billing_project ?? args.project,
  });
}

/**
 * Trigger a Cloud Build build (`gcloud builds submit` with a build spec or GCS/repo source).
 * `build` is a Cloud Build `Build` resource (steps, source, images, substitutions, etc.).
 * Returns a Long-Running Operation.
 */
export async function create_build(
  args: {
    project: string;
    build: Record<string, unknown>;
    region?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<Operation> {
  const path = args.region
    ? `/v1/projects/${enc(args.project)}/locations/${enc(args.region)}/builds`
    : `/v1/projects/${enc(args.project)}/builds`;
  return gcpRequest(ctx, HOST_CLOUDBUILD, path, {
    method: "POST",
    body: args.build,
    billing_project: args.billing_project ?? args.project,
  });
}

/** Cancel a running Cloud Build build (`gcloud builds cancel`). */
export async function cancel_build(
  args: { project: string; build_id: string; region?: string; billing_project?: string },
  ctx: Ctx,
): Promise<GcpResource> {
  const path = args.region
    ? `/v1/projects/${enc(args.project)}/locations/${enc(args.region)}/builds/${enc(args.build_id)}:cancel`
    : `/v1/projects/${enc(args.project)}/builds/${enc(args.build_id)}:cancel`;
  return gcpRequest(ctx, HOST_CLOUDBUILD, path, {
    method: "POST",
    body: {},
    billing_project: args.billing_project ?? args.project,
  });
}

/**
 * List Artifact Registry repositories (`gcloud artifacts repositories list`). Defaults `region`
 * to `"-"` (all locations).
 */
export async function list_artifact_repos(
  args: {
    project: string;
    region?: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<ArtifactRepoList> {
  const region = args.region ?? "-";
  return gcpRequest(
    ctx,
    HOST_ARTIFACT_REGISTRY,
    `/v1/projects/${enc(args.project)}/locations/${enc(region)}/repositories`,
    {
      params: { pageSize: args.page_size, pageToken: args.page_token },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

/** List Docker images in an Artifact Registry repository (`gcloud artifacts docker images list`). */
export async function list_artifact_images(
  args: {
    project: string;
    region: string;
    repository: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<ArtifactImageList> {
  return gcpRequest(
    ctx,
    HOST_ARTIFACT_REGISTRY,
    `/v1/projects/${enc(args.project)}/locations/${enc(args.region)}/repositories/${enc(args.repository)}/dockerImages`,
    {
      params: { pageSize: args.page_size, pageToken: args.page_token },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

/** List versions of a package in an Artifact Registry repository (`gcloud artifacts versions list`). */
export async function list_artifact_versions(
  args: {
    project: string;
    region: string;
    repository: string;
    package_name: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<ArtifactVersionList> {
  return gcpRequest(
    ctx,
    HOST_ARTIFACT_REGISTRY,
    `/v1/projects/${enc(args.project)}/locations/${enc(args.region)}/repositories/${enc(args.repository)}/packages/${enc(args.package_name)}/versions`,
    {
      params: { pageSize: args.page_size, pageToken: args.page_token },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

// ============================================================================
// Compute Engine & GKE
// ============================================================================

/**
 * List Compute Engine VM instances (`gcloud compute instances list`). When `zone` is omitted,
 * queries `aggregated/instances` across all zones (response `items` is a map of zone to
 * `{ instances }`).
 */
export async function list_instances(
  args: {
    project: string;
    zone?: string;
    filter?: string;
    max_results?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<ComputeInstanceList> {
  const path = args.zone
    ? `/compute/v1/projects/${enc(args.project)}/zones/${enc(args.zone)}/instances`
    : `/compute/v1/projects/${enc(args.project)}/aggregated/instances`;
  return gcpRequest(ctx, HOST_COMPUTE, path, {
    params: { filter: args.filter, maxResults: args.max_results, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

/** Describe a Compute Engine VM instance (`gcloud compute instances describe`). */
export async function get_instance(
  args: { project: string; zone: string; instance: string; billing_project?: string },
  ctx: Ctx,
): Promise<GcpResource> {
  return gcpRequest(
    ctx,
    HOST_COMPUTE,
    `/compute/v1/projects/${enc(args.project)}/zones/${enc(args.zone)}/instances/${enc(args.instance)}`,
    { billing_project: args.billing_project ?? args.project },
  );
}

/** Start a stopped Compute Engine VM instance (`gcloud compute instances start`). */
export async function start_instance(
  args: { project: string; zone: string; instance: string; billing_project?: string },
  ctx: Ctx,
): Promise<Operation> {
  return gcpRequest(
    ctx,
    HOST_COMPUTE,
    `/compute/v1/projects/${enc(args.project)}/zones/${enc(args.zone)}/instances/${enc(args.instance)}/start`,
    { method: "POST", body: {}, billing_project: args.billing_project ?? args.project },
  );
}

/** Stop a running Compute Engine VM instance (`gcloud compute instances stop`). */
export async function stop_instance(
  args: { project: string; zone: string; instance: string; billing_project?: string },
  ctx: Ctx,
): Promise<Operation> {
  return gcpRequest(
    ctx,
    HOST_COMPUTE,
    `/compute/v1/projects/${enc(args.project)}/zones/${enc(args.zone)}/instances/${enc(args.instance)}/stop`,
    { method: "POST", body: {}, billing_project: args.billing_project ?? args.project },
  );
}

/**
 * List GKE clusters (`gcloud container clusters list`). Defaults `location` to `"-"` (all
 * regions and zones).
 */
export async function list_gke_clusters(
  args: { project: string; location?: string; billing_project?: string },
  ctx: Ctx,
): Promise<GkeClusterList> {
  const location = args.location ?? "-";
  return gcpRequest(
    ctx,
    HOST_CONTAINER,
    `/v1/projects/${enc(args.project)}/locations/${enc(location)}/clusters`,
    { billing_project: args.billing_project ?? args.project },
  );
}

/** Describe a GKE cluster (`gcloud container clusters describe`). */
export async function get_gke_cluster(
  args: { project: string; location: string; cluster: string; billing_project?: string },
  ctx: Ctx,
): Promise<GcpResource> {
  return gcpRequest(
    ctx,
    HOST_CONTAINER,
    `/v1/projects/${enc(args.project)}/locations/${enc(args.location)}/clusters/${enc(args.cluster)}`,
    { billing_project: args.billing_project ?? args.project },
  );
}

/** List node pools in a GKE cluster (`gcloud container node-pools list`). */
export async function list_gke_node_pools(
  args: { project: string; location: string; cluster: string; billing_project?: string },
  ctx: Ctx,
): Promise<GkeNodePoolList> {
  return gcpRequest(
    ctx,
    HOST_CONTAINER,
    `/v1/projects/${enc(args.project)}/locations/${enc(args.location)}/clusters/${enc(args.cluster)}/nodePools`,
    { billing_project: args.billing_project ?? args.project },
  );
}

// ============================================================================
// Cloud SQL, Pub/Sub & Secret Manager (metadata only)
// ============================================================================

/** List Cloud SQL instances in `project` (`gcloud sql instances list`). */
export async function list_sql_instances(
  args: {
    project: string;
    filter?: string;
    max_results?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<SqlInstanceList> {
  return gcpRequest(ctx, HOST_SQL, `/v1/projects/${enc(args.project)}/instances`, {
    params: { filter: args.filter, maxResults: args.max_results, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

/** Describe a Cloud SQL instance (`gcloud sql instances describe`). */
export async function get_sql_instance(
  args: { project: string; instance: string; billing_project?: string },
  ctx: Ctx,
): Promise<GcpResource> {
  return gcpRequest(
    ctx,
    HOST_SQL,
    `/v1/projects/${enc(args.project)}/instances/${enc(args.instance)}`,
    { billing_project: args.billing_project ?? args.project },
  );
}

/** List databases in a Cloud SQL instance (`gcloud sql databases list`). */
export async function list_sql_databases(
  args: { project: string; instance: string; billing_project?: string },
  ctx: Ctx,
): Promise<SqlDatabaseList> {
  return gcpRequest(
    ctx,
    HOST_SQL,
    `/v1/projects/${enc(args.project)}/instances/${enc(args.instance)}/databases`,
    { billing_project: args.billing_project ?? args.project },
  );
}

/** List Pub/Sub topics in `project` (`gcloud pubsub topics list`). */
export async function list_pubsub_topics(
  args: { project: string; page_size?: number; page_token?: string; billing_project?: string },
  ctx: Ctx,
): Promise<PubSubTopicList> {
  return gcpRequest(ctx, HOST_PUBSUB, `/v1/projects/${enc(args.project)}/topics`, {
    params: { pageSize: args.page_size, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

/** List Pub/Sub subscriptions in `project` (`gcloud pubsub subscriptions list`). */
export async function list_pubsub_subscriptions(
  args: { project: string; page_size?: number; page_token?: string; billing_project?: string },
  ctx: Ctx,
): Promise<PubSubSubscriptionList> {
  return gcpRequest(ctx, HOST_PUBSUB, `/v1/projects/${enc(args.project)}/subscriptions`, {
    params: { pageSize: args.page_size, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

/**
 * Publish a UTF-8 message to a Pub/Sub topic (`gcloud pubsub topics publish`). `data` is
 * base64-encoded automatically.
 */
export async function publish_pubsub_message(
  args: {
    project: string;
    topic: string;
    data: string;
    attributes?: Record<string, string>;
    ordering_key?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<PubSubPublishResponse> {
  const message: Record<string, unknown> = { data: ctx.base64.encode(args.data) };
  if (args.attributes) message.attributes = args.attributes;
  if (args.ordering_key) message.orderingKey = args.ordering_key;
  return gcpRequest(
    ctx,
    HOST_PUBSUB,
    `/v1/projects/${enc(args.project)}/topics/${enc(args.topic)}:publish`,
    {
      method: "POST",
      body: { messages: [message] },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

/** List Secret Manager secret metadata in `project` (`gcloud secrets list`). Never returns secret payloads. */
export async function list_secrets(
  args: {
    project: string;
    filter?: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<SecretList> {
  return gcpRequest(ctx, HOST_SECRET_MANAGER, `/v1/projects/${enc(args.project)}/secrets`, {
    params: { filter: args.filter, pageSize: args.page_size, pageToken: args.page_token },
    billing_project: args.billing_project ?? args.project,
  });
}

/** List version metadata for a Secret Manager secret (`gcloud secrets versions list`). Never returns secret payloads. */
export async function list_secret_versions(
  args: {
    project: string;
    secret: string;
    filter?: string;
    page_size?: number;
    page_token?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<SecretVersionList> {
  return gcpRequest(
    ctx,
    HOST_SECRET_MANAGER,
    `/v1/projects/${enc(args.project)}/secrets/${enc(args.secret)}/versions`,
    {
      params: { filter: args.filter, pageSize: args.page_size, pageToken: args.page_token },
      billing_project: args.billing_project ?? args.project,
    },
  );
}

// ============================================================================
// Operations & Generic Escape Hatch
// ============================================================================

/**
 * Fetch the current state of a Google Cloud Long-Running Operation. Pass the `host` that returned
 * the operation (e.g. `"run.googleapis.com"`, `"serviceusage.googleapis.com"`,
 * `"cloudbuild.googleapis.com"`) and the operation's `name` (with API version prefix if needed,
 * e.g. `"/v2/projects/.../operations/..."`, or bare `"projects/..."` with `api_version` like `"v2"`).
 */
export async function get_operation(
  args: {
    host: string;
    operation_name: string;
    api_version?: string;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<Operation> {
  const raw = args.operation_name.replace(/^\/+/, "");
  const path = args.api_version ? `/${args.api_version.replace(/^\/+|\/+$/g, "")}/${raw}` : `/${raw}`;
  return gcpRequest(ctx, args.host, path, { billing_project: args.billing_project });
}

/**
 * Poll a Google Cloud Long-Running Operation until `done === true` (or `status === "DONE"` for
 * Compute Engine operations) or `timeout_ms` elapses (default 120000 ms, poll interval 2000 ms).
 */
export async function wait_operation(
  args: {
    host: string;
    operation_name: string;
    api_version?: string;
    timeout_ms?: number;
    poll_interval_ms?: number;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<Operation> {
  const timeoutMs = Math.min(args.timeout_ms ?? 120_000, 4 * 60 * 1000);
  const intervalMs = Math.max(args.poll_interval_ms ?? 2_000, 500);
  const deadline = Date.now() + timeoutMs;
  while (true) {
    const op = await get_operation(
      {
        host: args.host,
        operation_name: args.operation_name,
        api_version: args.api_version,
        billing_project: args.billing_project,
      },
      ctx,
    );
    if (op.done === true || op.status === "DONE") {
      return op;
    }
    if (Date.now() >= deadline) {
      throw new Error(
        `Timed out after ${timeoutMs}ms waiting for operation ${args.operation_name} on ${args.host}`,
      );
    }
    await ctx.sleep(intervalMs);
  }
}

/**
 * Generic Google Cloud REST escape hatch for any `*.googleapis.com` endpoint not covered by a
 * dedicated function. `host` must be a `*.googleapis.com` hostname (e.g.
 * `"cloudscheduler.googleapis.com"`). `path` is the request path starting with `"/"`.
 */
export async function request(
  args: {
    host: string;
    path: string;
    method?: "GET" | "POST" | "PUT" | "PATCH" | "DELETE";
    params?: Record<string, string | number | boolean | string[]>;
    body?: Record<string, unknown>;
    billing_project?: string;
  },
  ctx: Ctx,
): Promise<{ response: Record<string, unknown> }> {
  const payload = await gcpRequest(ctx, args.host, args.path, {
    method: args.method ?? "GET",
    params: args.params,
    body: args.body,
    billing_project: args.billing_project,
  });
  return { response: payload };
}
