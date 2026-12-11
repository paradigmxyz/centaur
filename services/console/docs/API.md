# iron-control API

`iron-control` exposes a JSON API under `/api/v1` in three namespaces. The console namespace accepts a session cookie or a sandbox-delegated user credential, never an API key; the other two accept exactly one credential type.

| Namespace | Credential | Callers |
|---|---|---|
| `/api/v1/*` (this document's resource sections) | Bearer API key | Machine callers: CLIs, api-rs, provisioning scripts |
| [`/api/v1/console/*`](#console-api) | Console session cookie (writes need an exact same-origin `Origin`), or a sandbox entitlement JWT from an active admin's Slack DM; never an API key | The operator console SPA, and admin Slack DM sandboxes |
| `/api/v1/sandbox/*` | Sandbox entitlement JWT injected by `iron-proxy` | Agents inside sandboxes |

The [Console API](#console-api) is documented separately at the end. It reuses several bearer resources with console-only additions; the bearer contract never changes for it.

### Contract notes

api-rs serves this API (`crates/centaur-api-server/src/console/README.md`):

- Unsafe cookie-authenticated requests need an exact Console `Origin`; there is
  no CSRF token.
- A server-rendered redirect error is `GET /login?error=<code>`.
- Console updates use `PATCH`; `me/ssh_key` uses `PUT`; bearer resources use
  `PUT`; proxies and sandbox resources use `PATCH`; Slack permission
  replacements use `PUT`.
- Skill detail returns raw `instructions`; the SPA renders and sanitizes the
  markdown.
- Health is api-rs `/healthz`. Foreign-id lookup is `/lookup/:foreign_id`.
  Admin Slack DM sandboxes use the sandbox-delegated console credential.

- [Authentication](#authentication)
- [Conventions](#conventions)
- [Errors](#errors)
- [Shared building blocks](#shared-building-blocks)
  - [Secret sources](#secret-sources)
  - [Request rules](#request-rules)
- [Static secrets](#static-secrets)
- [GCP auth secrets](#gcp-auth-secrets)
- [GCP ID token secrets](#gcp-id-token-secrets)
- [AWS auth secrets](#aws-auth-secrets)
- [OAuth token secrets](#oauth-token-secrets)
- [PG DSN secrets](#pg-dsn-secrets)
- [HMAC secrets](#hmac-secrets)
- [SSH key secrets](#ssh-key-secrets)
- [Broker credentials](#broker-credentials)
- [OAuth apps](#oauth-apps)
- [OAuth consent flow](#oauth-consent-flow)
- [Principals](#principals)
- [Roles](#roles)
- [Grants](#grants)
- [API keys](#api-keys)
- [Skills](#skills)
- [Proxies](#proxies)
- [Proxy sync](#proxy-sync)
- [Console API](#console-api)
  - [Credentials and authorization](#credentials-and-authorization)
  - [Session endpoints](#session-endpoints)
  - [Console sign-in and OAuth pages](#console-sign-in-and-oauth-pages)
  - [Console views of bearer resources](#console-views-of-bearer-resources)
  - [Secrets (all kinds)](#secrets-all-kinds)
  - [Slack channels](#slack-channels)
  - [Users](#users)
  - [API clients](#api-clients)
  - [System settings](#system-settings)
  - [Console scheduled tasks](#console-scheduled-tasks)
  - [Workflows](#workflows)
  - [Console skills](#console-skills)
  - [Personal SSH key](#personal-ssh-key)

## Authentication

Send your API key as a bearer token:

```
Authorization: Bearer iak_<64 lowercase hex chars>
```

API keys have the form `iak_` followed by 64 lowercase hex characters (a 32-byte hex string). The plaintext token is shown only once: when the key is created (or, for the bootstrap key, logged once at startup). Tokens are stored as SHA-256 hashes and cannot be recovered.

A missing or invalid token returns `401`:

```json
{ "error": { "message": "invalid or missing API key" } }
```

A key whose owner is disabled or pending gets `401` (`"invalid or missing API key"`); an active owner who is not an admin gets `403` (`"API key owner is not an admin"`). A demoted or disabled user's keys stop working until they are an active admin again.

The bearer API never accepts the console session cookie: a request with only the cookie is unauthenticated (`401`, as without a key). The browser SPA uses the [Console API](#console-api). This keeps a browser session from minting API keys or proxy tokens that outlive it.

`iron-proxy` instances authenticate to [proxy sync](#proxy-sync), served by the separate `proxy-sync` service, with their own token (`iprx_` followed by 64 lowercase hex characters), issued once when the proxy is created. An invalid proxy token returns `401` with `"invalid or missing proxy token"`.

Sandbox skill catalog endpoints use the existing sandbox entitlement JWT injected by `iron-proxy`.

## Conventions

### Namespace Compatibility

Resources are global and `foreign_id` values are globally unique within each resource type. The removed `namespace` and `credential_namespace` fields are not part of requests or responses.

Canonical foreign-id lookups use `/lookup/:foreign_id`. `/lookup/default/:foreign_id` remains as a temporary compatibility alias. Other formerly namespaced lookup paths return `404`.

- **Request bodies** wrap attributes in a top-level `data` object. A missing `data` key returns `400`.
- **Single-resource responses** wrap the resource in `data`.
- **List responses** include `data` (an array) and `meta` (pagination):

  ```json
  {
    "data": [ /* ... */ ],
    "meta": { "page": 1, "limit": 50, "total": 100, "total_pages": 2 }
  }
  ```

- **Pagination** uses the `page` (default `1`) and `limit` (default `50`, max `200`) query parameters. Values are clamped into range; a non-integer value returns `400`.
- **List filtering** accepts an optional `labels[key]=value` filter that matches by JSONB containment (all supplied pairs must be present). Label values must be scalars.
- **Object IDs** are prefixed by type: `ssr_` (static secret), `gas_` (GCP auth secret), `gid_` (GCP ID token secret), `ots_` (OAuth token secret), `prn_` (principal), `role_` (role), `grant_` (grant), `ak_` (API key), `prx_` (proxy).
- **`foreign_id`** must be URL-safe: only `A-Z a-z 0-9 - . _ ~`. It is optional for most resources and globally unique within its resource type. A `foreign_id` may not start with the resource's opaque-id prefix (e.g. `ssr_`), so it can never be mistaken for an OID.

### Upsert (`PUT` / `PATCH`)

For the resources with a `foreign_id` (static secrets, GCP auth secrets, GCP ID token secrets, OAuth token secrets, principals, roles), `PUT`/`PATCH /api/v1/<resource>/:id` is an **upsert**, and `:id` may be either an OID or a `foreign_id`:

- **`:id` is an OID** (it starts with the resource's prefix, e.g. `ssr_…`): updates that record. `404` if it does not exist — an OID is server-assigned, so it can't be created at a chosen value.
- **`:id` is anything else**: it is treated as a globally unique `foreign_id`. The record is **updated if it exists, created if it does not**. Creation responds `201`; update responds `200`.

This makes provisioning idempotent: `PUT /api/v1/roles/infra` converges the `infra` role whether or not it already exists, in one call. Omitting `foreign_id` from the body does not clear it.
- **`labels`** is an arbitrary string-keyed object (defaults to `{}`).
- **Timestamps** are ISO 8601 UTC.

## Errors

Errors return an `error` object with a `message` and, for validation failures, a `details` map of field name to messages:

```json
{
  "error": {
    "message": "validation failed",
    "details": {
      "base": ["must define one of inject_config or replace_config"],
      "name": ["can't be blank"]
    }
  }
}
```

| Status | Meaning                                                  |
| ------ | -------------------------------------------------------- |
| `200`  | OK                                                       |
| `201`  | Created                                                  |
| `204`  | No Content (successful `DELETE`)                         |
| `400`  | Bad Request (missing `data`, bad pagination/label query) |
| `401`  | Unauthorized (missing or invalid token)                 |
| `404`  | Not Found                                               |
| `422`  | Unprocessable Entity (validation failed)                |

## Shared building blocks

### Secret sources

A secret source describes where a credential value is resolved from. It appears as the `source` of a static secret, the `keyfile` of a GCP auth or GCP ID token secret, and each entry in an OAuth token secret's `credentials` and `token_endpoint_headers` maps.

Shape:

```json
{
  "source_type": "env",
  "config": { "var": "GITHUB_TOKEN" }
}
```

`source_type` is required and immutable. `config` is an object whose allowed keys depend on the type. Unknown keys are rejected. Every type additionally accepts the optional keys `json_key` (extract one field from a JSON value) and `ttl` (cache lifetime).

| `source_type`         | Required `config` keys | Type-specific optional keys | Notes |
| --------------------- | ---------------------- | --------------------------- | ----- |
| `env`                 | `var`                  | —                           | Reads a process environment variable. |
| `aws_sm`              | `secret_id`            | `region`                    | AWS Secrets Manager. |
| `aws_ssm`             | `name`                 | `region`, `with_decryption` | AWS SSM Parameter Store. |
| `1password`           | `secret_ref`           | `token_env`                 | 1Password CLI / service account. |
| `1password_connect`   | `secret_ref`           | `host_env`, `token_env`     | 1Password Connect server. |
| `control_plane`       | — (no config keys)     | —                           | Value is supplied inline; see below. |
| `token_broker`        | `credential_id`        | —                           | A managed [broker credential](#broker-credentials); see below. |

`control_plane` is special: the value is stored in iron-control itself. Supply it as a top-level `secret` field on the source (not inside `config`), and leave `config` empty:

```json
{
  "source_type": "control_plane",
  "secret": "the-actual-secret-value",
  "config": {}
}
```

The `secret` field is encrypted at rest, is write-only, and is never returned in any response. It is only permitted for `control_plane` sources; supplying it for any other type is a validation error, and omitting it for `control_plane` is also an error.

For static, PG DSN, GCP auth, and GCP ID token secrets, nested sources and rules are validated before anything is written, inside a transaction that row-locks an existing secret: an invalid nested source or rule is a `422` and nothing is dropped or half-written. Static secrets report the first invalid nested record's own keys (source first, then rules in order), e.g. `{ "cidr": [...] }`, unless the secret itself is invalid. PG DSN, GCP auth, and GCP ID token secrets report `"rules": ["is invalid"]` for an invalid rule and `"dsn_source"` / `"keyfile_source"`: `["is invalid"]` for an invalid source; a create also reports the secret's own validation errors.

`token_broker` is also resolved by iron-control rather than by the proxy. `credential_id` names a [broker credential](#broker-credentials), and at sync time iron-control substitutes that credential's current access token, delivered inline exactly like a `control_plane` value. The reference never reaches the proxy. If the credential has no current token (it is still bootstrapping, or it is dead), the owning secret is omitted from the proxy's config until the credential recovers.

`credential_id` is either the credential's opaque id (`bcr_...`) or globally unique `foreign_id`. The reference is validated on write: it must resolve to an existing broker credential.

```json
{ "source_type": "token_broker", "config": { "credential_id": "bcr_abc123" } }
```

```json
{ "source_type": "token_broker", "config": { "credential_id": "gmail" } }
```

### Request rules

A rule scopes a credential to matching outbound requests. Rules appear as the `rules` array of static, GCP auth, GCP ID token, and OAuth secrets.

```json
{
  "host": "api.github.com",
  "http_methods": ["GET", "POST"],
  "paths": ["/repos/*"]
}
```

| Field          | Type             | Notes |
| -------------- | ---------------- | ----- |
| `host`         | string           | Hostname to match. Exactly one of `host` or `cidr` is required. |
| `cidr`         | string           | CIDR block to match (e.g. `10.0.0.0/8`). Must be a valid CIDR. |
| `http_methods` | array of strings | Each must be one of `GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS`, `CONNECT`, or `*`. |
| `paths`        | array of strings | Each must start with `/`. Glob patterns such as `/repos/*` are allowed. |

Rules are positional: a `position` (0-based, assigned from array order) is returned in responses but is not part of the request. On update, the supplied `rules` array fully replaces the existing rules.

## Static secrets

A static secret injects or replaces a fixed credential value on matching requests. It has a single secret [source](#secret-sources) and a list of [rules](#request-rules), and defines exactly one of `inject_config` or `replace_config`.

### Attributes

| Field            | In requests | Notes |
| ---------------- | ----------- | ----- |
| `foreign_id`     | optional    | Globally unique. Immutable after create. |
| `name`           | optional    | |
| `description`    | optional    | |
| `labels`         | optional    | Object; defaults to `{}`. |
| `inject_config`  | conditional | Define exactly one of `inject_config` / `replace_config`. |
| `replace_config` | conditional | |
| `source`         | optional    | A [secret source](#secret-sources). Replaced wholesale on update. |
| `rules`          | optional    | Array of [rules](#request-rules). Replaced wholesale on update. |

`inject_config` — inject the value into a request header or query parameter:

```json
{
  "header": "Authorization",       // exactly one of header / query_param
  "query_param": "api_key",
  "formatter": "Bearer {{ .Value }}"  // optional template
}
```

`replace_config` — replace an occurrence of a known placeholder in proxied traffic:

```json
{
  "proxy_value": "__GITHUB_TOKEN__",   // required, non-empty
  "match_headers": ["X-Token"],         // optional array of strings
  "match_body": true,                    // optional booleans
  "match_path": false,
  "match_query": false,
  "require": true
}
```

Both config objects reject unknown keys.

### Create

`POST /api/v1/static_secrets`

```json
{
  "data": {
    "foreign_id": "github-token",
    "name": "GitHub Token",
    "description": "Repo access",
    "labels": { "team": "platform" },
    "inject_config": { "header": "Authorization", "formatter": "Bearer {{ .Value }}" },
    "source": { "source_type": "env", "config": { "var": "GITHUB_TOKEN" } },
    "rules": [
      { "host": "api.github.com", "http_methods": ["GET", "POST"], "paths": ["/repos/*"] }
    ]
  }
}
```

Returns `201` with the created resource. Response shape:

```json
{
  "data": {
    "id": "ssr_...",
    "foreign_id": "github-token",
    "name": "GitHub Token",
    "description": "Repo access",
    "labels": { "team": "platform" },
    "inject_config": { "header": "Authorization", "formatter": "Bearer {{ .Value }}" },
    "replace_config": null,
    "source": { "source_type": "env", "config": { "var": "GITHUB_TOKEN" } },
    "rules": [
      { "host": "api.github.com", "cidr": null, "position": 0, "http_methods": ["GET", "POST"], "paths": ["/repos/*"] }
    ],
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

The `source` in responses never includes a `control_plane` `secret` value.

### Other operations

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/static_secrets` | List. `labels[k]=v` and pagination are optional. |
| `GET`  | `/api/v1/static_secrets/:id` | Fetch one. `404` if missing. |
| `GET`  | `/api/v1/static_secrets/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `PUT`/`PATCH` | `/api/v1/static_secrets/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`; same body as create. `source` and `rules` are replaced wholesale. |
| `DELETE` | `/api/v1/static_secrets/:id` | Delete. Returns `204`; `404` if missing. Cascades: the secret's source, rules, and any grants that reference it are removed. The granted roles and principals are not deleted. |

## GCP auth secrets

A GCP auth secret mints short-lived GCP OAuth2 access tokens and injects them as `Authorization: Bearer`. It defines exactly one credential mechanism: either a `keyfile` [secret source](#secret-sources) (the service account JSON) or a `credentials_provider` (Application Default Credentials).

### Attributes

| Field                  | In requests | Notes |
| ---------------------- | ----------- | ----- |
| `foreign_id`           | optional    | Globally unique. Immutable. |
| `name`, `description`  | optional    | |
| `labels`               | optional    | |
| `scopes`               | required    | Non-empty array of non-empty strings (GCP OAuth scopes). |
| `keyfile`              | conditional | A [secret source](#secret-sources). Define exactly one of `keyfile` / `credentials_provider`. |
| `credentials_provider` | conditional | Object `{ "type": "workload_identity" }`. Only `workload_identity` is accepted. |
| `subject`              | optional    | Email for domain-wide delegation. Only allowed with `keyfile`, not `credentials_provider`. |
| `rules`               | optional    | Array of [rules](#request-rules). |

### Create

`POST /api/v1/gcp_auth_secrets`

```json
{
  "data": {
    "foreign_id": "sa-prod",
    "name": "Production Service Account",
    "scopes": ["https://www.googleapis.com/auth/cloud-platform"],
    "subject": "user@example.com",
    "keyfile": {
      "source_type": "aws_sm",
      "config": { "secret_id": "gcp-sa-keyfile", "region": "us-west-2" }
    },
    "rules": [ { "host": "googleapis.com", "http_methods": ["*"], "paths": ["/v1/*"] } ]
  }
}
```

Or with workload identity instead of a keyfile:

```json
{
  "data": {
    "scopes": ["https://www.googleapis.com/auth/cloud-platform"],
    "credentials_provider": { "type": "workload_identity" },
    "rules": [ { "host": "googleapis.com", "http_methods": ["*"], "paths": ["/v1/*"] } ]
  }
}
```

Returns `201`. Response shape:

```json
{
  "data": {
    "id": "gas_...",
    "foreign_id": "sa-prod",
    "name": "Production Service Account",
    "description": null,
    "labels": {},
    "credentials_provider": null,
    "subject": "user@example.com",
    "scopes": ["https://www.googleapis.com/auth/cloud-platform"],
    "keyfile": { "source_type": "aws_sm", "config": { "secret_id": "gcp-sa-keyfile", "region": "us-west-2" } },
    "rules": [ { "host": "googleapis.com", "cidr": null, "position": 0, "http_methods": ["*"], "paths": ["/v1/*"] } ],
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

### Other operations

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/gcp_auth_secrets` | List. |
| `GET`  | `/api/v1/gcp_auth_secrets/:id` | Fetch one. |
| `GET`  | `/api/v1/gcp_auth_secrets/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `PUT`/`PATCH` | `/api/v1/gcp_auth_secrets/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`; same body as create. |
| `DELETE` | `/api/v1/gcp_auth_secrets/:id` | Delete. Returns `204`; `404` if missing. Cascades: the secret's sources, rules, and any grants that reference it are removed. The granted roles and principals are not deleted. |

## GCP ID token secrets

A GCP ID token secret mints Google-signed OIDC ID tokens for an audience and injects them as a bearer header. It is used for private Cloud Run services, Cloud Run functions, IAP, API Gateway, and other Google audience-authenticated targets. It requires a service-account `keyfile` [secret source](#secret-sources) and at least one [rule](#request-rules).

### Attributes

| Field                 | In requests | Notes |
| --------------------- | ----------- | ----- |
| `foreign_id`          | optional    | Globally unique. Immutable. |
| `name`, `description` | optional    | |
| `labels`              | optional    | Object; defaults to `{}`. |
| `audience`            | required    | ID token `aud` claim. For Cloud Run, use the service URL or configured custom audience. |
| `header`              | optional    | Omit or use `authorization` for `Authorization`; use `x-serverless-authorization` when the upstream app owns `Authorization`. |
| `keyfile`             | required    | A [secret source](#secret-sources) resolving the service account JSON. |
| `rules`               | required    | At least one [rule](#request-rules). |

### Create

`POST /api/v1/gcp_id_token_secrets`

```json
{
  "data": {
    "foreign_id": "cloud-run-caller",
    "name": "Cloud Run Caller",
    "audience": "https://my-service-abc123-uc.a.run.app",
    "header": "x-serverless-authorization",
    "keyfile": {
      "source_type": "1password_connect",
      "config": { "secret_ref": "op://Engineering/Cloud-Run-Caller/credential" }
    },
    "rules": [ { "host": "my-service-abc123-uc.a.run.app" } ]
  }
}
```

Returns `201`. Response shape:

```json
{
  "data": {
    "id": "gid_...",
    "foreign_id": "cloud-run-caller",
    "name": "Cloud Run Caller",
    "description": null,
    "labels": {},
    "audience": "https://my-service-abc123-uc.a.run.app",
    "header": "x-serverless-authorization",
    "keyfile": { "source_type": "1password_connect", "config": { "secret_ref": "op://Engineering/Cloud-Run-Caller/credential" } },
    "rules": [ { "host": "my-service-abc123-uc.a.run.app", "cidr": null, "position": 0, "http_methods": [], "paths": [] } ],
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

The `keyfile` in responses never includes a `control_plane` `secret` value.

### Other operations

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/gcp_id_token_secrets` | List. |
| `GET`  | `/api/v1/gcp_id_token_secrets/:id` | Fetch one. |
| `GET`  | `/api/v1/gcp_id_token_secrets/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `PUT`/`PATCH` | `/api/v1/gcp_id_token_secrets/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`; same body as create. |
| `DELETE` | `/api/v1/gcp_id_token_secrets/:id` | Delete. Returns `204`; `404` if missing. Cascades: the secret's source, rules, and any grants that reference it are removed. The granted roles and principals are not deleted. |

## AWS auth secrets

An AWS auth secret re-signs matching outbound requests with AWS SigV4. The workload's AWS SDK signs each request with throwaway placeholder credentials; `iron-proxy` strips that signature and re-signs with the real credentials, so the real keys never reach the workload. Each AWS credential is its own [secret source](#secret-sources): `access_key_id` and `secret_access_key` are required, and `session_token` is optional for temporary/STS credentials. `allowed_regions` and `allowed_services` scope what the proxy will sign for. At least one [rule](#request-rules) is required.

Each granted AWS auth secret is delivered to `iron-proxy` as its own `aws_auth` transform with its own rules (like a [GCP auth secret](#gcp-auth-secrets), and unlike OAuth token secrets, which are bundled).

### Attributes

| Field               | In requests | Notes |
| ------------------- | ----------- | ----- |
| `foreign_id`        | optional    | Globally unique. Immutable. |
| `name`, `description` | optional  | |
| `labels`            | optional    | Object; defaults to `{}`. |
| `allowed_regions`   | optional    | Array of non-empty strings; defaults to `[]` (no region scoping). |
| `allowed_services`  | optional    | Array of non-empty strings; defaults to `[]` (no service scoping). |
| `access_key_id`     | required    | A [secret source](#secret-sources) resolving the AWS access key id. |
| `secret_access_key` | required    | A [secret source](#secret-sources) resolving the AWS secret access key. |
| `session_token`     | optional    | A [secret source](#secret-sources) resolving an STS session token, for temporary credentials. |
| `rules`             | required    | At least one [rule](#request-rules). |

### Create

`POST /api/v1/aws_auth_secrets`

```json
{
  "data": {
    "foreign_id": "cloudwatch-reader",
    "name": "CloudWatch Reader",
    "allowed_regions": ["us-west-2"],
    "allowed_services": ["logs", "monitoring"],
    "access_key_id": { "source_type": "aws_sm", "config": { "secret_id": "aws-access-key-id", "region": "us-west-2" } },
    "secret_access_key": { "source_type": "aws_sm", "config": { "secret_id": "aws-secret-access-key", "region": "us-west-2" } },
    "rules": [ { "host": "logs.us-west-2.amazonaws.com", "http_methods": ["POST"] } ]
  }
}
```

For temporary/STS credentials, include a `session_token` source as well:

```json
{
  "data": {
    "foreign_id": "cloudwatch-reader-sts",
    "access_key_id": { "source_type": "env", "config": { "var": "AWS_ACCESS_KEY_ID" } },
    "secret_access_key": { "source_type": "env", "config": { "var": "AWS_SECRET_ACCESS_KEY" } },
    "session_token": { "source_type": "env", "config": { "var": "AWS_SESSION_TOKEN" } },
    "rules": [ { "host": "logs.us-west-2.amazonaws.com", "http_methods": ["POST"] } ]
  }
}
```

Returns `201`. Response shape (each credential echoes its source as `{ source_type, config }`, never the underlying value; `session_token` is `null` when unset):

```json
{
  "data": {
    "id": "aas_...",
    "foreign_id": "cloudwatch-reader",
    "name": "CloudWatch Reader",
    "description": null,
    "labels": {},
    "allowed_regions": ["us-west-2"],
    "allowed_services": ["logs", "monitoring"],
    "access_key_id": { "source_type": "aws_sm", "config": { "secret_id": "aws-access-key-id", "region": "us-west-2" } },
    "secret_access_key": { "source_type": "aws_sm", "config": { "secret_id": "aws-secret-access-key", "region": "us-west-2" } },
    "session_token": null,
    "rules": [ { "host": "logs.us-west-2.amazonaws.com", "cidr": null, "position": 0, "http_methods": ["POST"], "paths": [] } ],
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

### Other operations

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/aws_auth_secrets` | List. |
| `GET`  | `/api/v1/aws_auth_secrets/:id` | Fetch one. |
| `GET`  | `/api/v1/aws_auth_secrets/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `PUT`/`PATCH` | `/api/v1/aws_auth_secrets/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`; same body as create. Replaces the credential sources wholesale, so a `PUT` must resend `access_key_id` and `secret_access_key` (and `session_token`, to keep it). |
| `DELETE` | `/api/v1/aws_auth_secrets/:id` | Delete. Returns `204`; `404` if missing. Cascades: the secret's sources, rules, and any grants that reference it are removed. The granted roles and principals are not deleted. |

## OAuth token secrets

An OAuth token secret mints OAuth2 access tokens for a single grant and injects them as a bearer header. Each credential field and each token-endpoint header is its own [secret source](#secret-sources). At least one [rule](#request-rules) is required.

### Attributes

| Field                    | In requests | Notes |
| ------------------------ | ----------- | ----- |
| `foreign_id`             | optional    | Globally unique. Immutable. |
| `name`, `description`    | optional    | |
| `labels`                 | optional    | |
| `grant`                  | required    | One of `refresh_token`, `client_credentials`, `password`, `jwt_bearer`. |
| `token_endpoint`         | required    | Token endpoint URL. |
| `audience`               | conditional | Required when `grant` is `jwt_bearer`; otherwise optional. |
| `scopes`                 | optional    | Array of strings. |
| `header`                 | optional    | Header to inject the token into. |
| `value_prefix`           | optional    | Prefix for the injected value (e.g. `Bearer`). |
| `credentials`            | required    | Object mapping credential field → [secret source](#secret-sources). Required/allowed fields depend on `grant` (see below). |
| `token_endpoint_headers` | optional    | Object mapping header name → [secret source](#secret-sources). |
| `rules`                  | required    | At least one [rule](#request-rules). |

Credential fields per grant:

| `grant`              | Required credential fields           | Optional credential fields |
| -------------------- | ------------------------------------ | -------------------------- |
| `refresh_token`      | `refresh_token`, `client_id`         | `client_secret`            |
| `client_credentials` | `client_id`, `client_secret`         | —                          |
| `password`           | `username`, `password`, `client_id`  | `client_secret`            |
| `jwt_bearer`         | `issuer`, `subject`, `private_key`   | `private_key_id`           |

Supplying a credential field that the chosen grant does not use, or omitting a required one, is a validation error.

### Create

`POST /api/v1/oauth_token_secrets`

```json
{
  "data": {
    "foreign_id": "slack-app",
    "name": "Slack App OAuth",
    "grant": "refresh_token",
    "token_endpoint": "https://slack.com/api/oauth.v2.access",
    "scopes": ["chat:write"],
    "header": "Authorization",
    "value_prefix": "Bearer",
    "credentials": {
      "client_id": { "source_type": "aws_ssm", "config": { "name": "/slack/client_id" } },
      "client_secret": { "source_type": "aws_ssm", "config": { "name": "/slack/client_secret", "with_decryption": true } },
      "refresh_token": { "source_type": "control_plane", "secret": "xoxe-1-...", "config": {} }
    },
    "token_endpoint_headers": {
      "X-Auth": { "source_type": "env", "config": { "var": "SLACK_AUTH_HEADER" } }
    },
    "rules": [ { "host": "slack.com", "http_methods": ["POST"], "paths": ["/api/*"] } ]
  }
}
```

Returns `201`. Response shape (note that `credentials` and `token_endpoint_headers` echo each source as `{ source_type, config }`, never the underlying `secret`):

```json
{
  "data": {
    "id": "ots_...",
    "foreign_id": "slack-app",
    "name": "Slack App OAuth",
    "description": null,
    "labels": {},
    "grant": "refresh_token",
    "token_endpoint": "https://slack.com/api/oauth.v2.access",
    "audience": null,
    "scopes": ["chat:write"],
    "header": "Authorization",
    "value_prefix": "Bearer",
    "credentials": {
      "client_id": { "source_type": "aws_ssm", "config": { "name": "/slack/client_id" } },
      "client_secret": { "source_type": "aws_ssm", "config": { "name": "/slack/client_secret", "with_decryption": true } },
      "refresh_token": { "source_type": "control_plane", "config": {} }
    },
    "token_endpoint_headers": {
      "X-Auth": { "source_type": "env", "config": { "var": "SLACK_AUTH_HEADER" } }
    },
    "rules": [ { "host": "slack.com", "cidr": null, "position": 0, "http_methods": ["POST"], "paths": ["/api/*"] } ],
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

### Other operations

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/oauth_token_secrets` | List. |
| `GET`  | `/api/v1/oauth_token_secrets/:id` | Fetch one. |
| `GET`  | `/api/v1/oauth_token_secrets/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `PUT`/`PATCH` | `/api/v1/oauth_token_secrets/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`; same body as create. |
| `DELETE` | `/api/v1/oauth_token_secrets/:id` | Delete. Returns `204`; `404` if missing. Cascades: the secret's sources, rules, and any grants that reference it are removed. The granted roles and principals are not deleted. |

## PG DSN secrets

A PG DSN secret is a Postgres upstream credential: a connection string (DSN) resolved from a single secret [source](#secret-sources), plus an optional `SET ROLE` for the upstream session. It is delivered to `iron-proxy` with a required `foreign_id` and a required `database` for routing. The proxy multiplexes upstreams through one listener and routes by the Postgres database name the client sends. Multiple secrets may use the same `database` so different principals can route that database through different upstream roles. A principal's effective proxy config emits only one route per database, with higher-priority grants winning.

Listener and client knobs (bind address, client auth) are deliberately not modeled: they are proxy-host deployment concerns. There are no [request rules](#request-rules) either: a Postgres listener matches by port, not by request.

### Attributes

| Field         | In requests | Notes |
| ------------- | ----------- | ----- |
| `foreign_id`  | required    | Globally unique. Immutable after create. |
| `name`        | optional    | |
| `description` | optional    | |
| `labels`      | optional    | Object; defaults to `{}`. |
| `database`    | required    | Database name clients connect to through the proxy. Must match the upstream DSN's database. If several granted secrets use the same database, grant priority selects the effective route. |
| `role`        | optional    | Upstream `SET ROLE` applied to the session. |
| `settings`    | optional    | Ordered array of session variables (GUCs) the proxy SETs at session start, before the `SET ROLE`, and pins so clients cannot override them. Each entry is `{ "name", "value" }` for a literal value, or `{ "name", "value_from" }` to resolve the value from the assigned proxy principal or proxy labels at sync time (see [derived setting values](#derived-setting-values)). Names must be a bare or dotted identifier; `role` and `session_authorization` are reserved. Replaced wholesale on update. |
| `dsn`         | required    | A [secret source](#secret-sources) resolving to the connection string. Replaced wholesale on update. |

### Create

`POST /api/v1/pg_dsn_secrets`

```json
{
  "data": {
    "foreign_id": "analytics-pg",
    "name": "Analytics DB",
    "description": "Read-only reporting",
    "labels": { "team": "data" },
    "database": "analytics",
    "role": "readonly",
    "settings": [ { "name": "app.tenant", "value": "centaur" } ],
    "dsn": { "source_type": "env", "config": { "var": "PG_ANALYTICS_DSN" } }
  }
}
```

Returns `201` with the created resource. Response shape:

```json
{
  "data": {
    "id": "pgs_...",
    "foreign_id": "analytics-pg",
    "name": "Analytics DB",
    "description": "Read-only reporting",
    "labels": { "team": "data" },
    "database": "analytics",
    "role": "readonly",
    "settings": [ { "name": "app.tenant", "value": "centaur" } ],
    "dsn": { "source_type": "env", "config": { "var": "PG_ANALYTICS_DSN" } },
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

The `dsn` in responses never includes a `control_plane` `secret` value.

### Derived setting values

A setting may take its value from the proxy's assigned principal or proxy
labels instead of storing a literal, by replacing `value` with `value_from`:

```json
{ "name": "centaur.slack_channel_id", "value_from": { "principal_field": "slack_channel_id" } }
```

`value_from` contains exactly one of:

| Key               | Resolves to |
| ----------------- | ----------- |
| `principal_label` | The named label on the assigned principal. A label the principal does not carry resolves to an empty string, so RLS-style policies fail closed. |
| `principal_field` | One of the principal's fields: `id` (the opaque `prn_...` id), `foreign_id`, `name`, `kind`, `slack_user_id`, `slack_channel_id`, `slack_team_id`, `slack_email`, `console_user_id`, `console_user_email` (the associated Console user's current email), or `slack_history_channel_ids` (JSON array of Slack channel IDs with history permission). |
| `proxy_label`     | The named label on the proxy. A label the proxy does not carry resolves to an empty string, so RLS-style policies fail closed. |

A setting has either `value` or `value_from`, never both; unknown
`principal_field` names and blank label keys are rejected at create
and update time. References are resolved only in the proxy sync and
effective-config payloads; create, update, show, and list responses echo the
stored reference.

### Other operations

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/pg_dsn_secrets` | List. `labels[k]=v` and pagination are optional. |
| `GET`  | `/api/v1/pg_dsn_secrets/:id` | Fetch one. `404` if missing. |
| `GET`  | `/api/v1/pg_dsn_secrets/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `PUT`/`PATCH` | `/api/v1/pg_dsn_secrets/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`; same body as create. `dsn` is replaced wholesale. |
| `DELETE` | `/api/v1/pg_dsn_secrets/:id` | Delete. Returns `204`; `404` if missing. Cascades: the secret's source and any grants that reference it are removed. The granted roles and principals are not deleted. |

## HMAC secrets

An HMAC secret signs matching outbound requests with an HMAC over a templated message and injects the signature (and any companion values) as request headers. The HMAC key is one [secret source](#secret-sources) under the required `secret` credential; additional named credentials are optional and available to the message and header templates as `.Credentials.<name>`. At least one [rule](#request-rules) is required.

Each granted HMAC secret is delivered to `iron-proxy` as its own `hmac_sign` transform with its own rules (like a [GCP auth secret](#gcp-auth-secrets), and unlike OAuth token secrets, which are bundled).

### Attributes

| Field                       | In requests | Notes |
| --------------------------- | ----------- | ----- |
| `foreign_id`                | optional    | Globally unique. Immutable. |
| `name`, `description`       | optional    | |
| `labels`                    | optional    | Object; defaults to `{}`. |
| `timestamp_format`          | required    | One of `unix_seconds`, `unix_millis`, `unix_nanos`, `rfc3339`. |
| `signature_algorithm`       | required    | One of `sha256`, `sha512`, `sha1`. |
| `signature_key_encoding`    | required    | How the key bytes are encoded: one of `raw`, `base64`, `hex`. |
| `signature_output_encoding` | required    | How the signature is encoded: one of `base64`, `hex`. |
| `signature_message`         | required    | Template for the signed message. Has access to `.Timestamp`, `.Body`, `.Credentials.<name>`, etc. |
| `allow_chunked_body`        | optional    | Defaults to `false`. Allow signing requests with a chunked body. |
| `headers`                   | required    | Non-empty array of `{ "name", "value" }` injected headers; values are templates (e.g. `{{ .Signature }}`). |
| `credentials`               | required    | Object mapping credential name → [secret source](#secret-sources). Must include `secret` (the HMAC key); other names are optional. |
| `rules`                     | required    | At least one [rule](#request-rules). |

### Create

`POST /api/v1/hmac_secrets`

```json
{
  "data": {
    "foreign_id": "webhook-hmac",
    "name": "Webhook Signing",
    "timestamp_format": "unix_seconds",
    "signature_algorithm": "sha256",
    "signature_key_encoding": "hex",
    "signature_output_encoding": "base64",
    "signature_message": "{{ .Timestamp }}.{{ .Body }}",
    "headers": [
      { "name": "X-Signature", "value": "{{ .Signature }}" },
      { "name": "X-Timestamp", "value": "{{ .Timestamp }}" }
    ],
    "credentials": {
      "secret": { "source_type": "aws_sm", "config": { "secret_id": "webhook-hmac-key", "region": "us-west-2" } }
    },
    "rules": [ { "host": "hooks.example.com", "http_methods": ["POST"], "paths": ["/webhooks/*"] } ]
  }
}
```

Returns `201`. Response shape (note that `credentials` echoes each source as `{ source_type, config }`, never the underlying `secret`):

```json
{
  "data": {
    "id": "hms_...",
    "foreign_id": "webhook-hmac",
    "name": "Webhook Signing",
    "description": null,
    "labels": {},
    "timestamp_format": "unix_seconds",
    "signature_algorithm": "sha256",
    "signature_key_encoding": "hex",
    "signature_output_encoding": "base64",
    "signature_message": "{{ .Timestamp }}.{{ .Body }}",
    "allow_chunked_body": false,
    "headers": [
      { "name": "X-Signature", "value": "{{ .Signature }}" },
      { "name": "X-Timestamp", "value": "{{ .Timestamp }}" }
    ],
    "credentials": {
      "secret": { "source_type": "aws_sm", "config": { "secret_id": "webhook-hmac-key", "region": "us-west-2" } }
    },
    "rules": [ { "host": "hooks.example.com", "cidr": null, "position": 0, "http_methods": ["POST"], "paths": ["/webhooks/*"] } ],
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

### Other operations

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/hmac_secrets` | List. |
| `GET`  | `/api/v1/hmac_secrets/:id` | Fetch one. |
| `GET`  | `/api/v1/hmac_secrets/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `PUT`/`PATCH` | `/api/v1/hmac_secrets/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`; same body as create. |
| `DELETE` | `/api/v1/hmac_secrets/:id` | Delete. Returns `204`; `404` if missing. Cascades: the secret's sources, rules, and any grants that reference it are removed. The granted roles and principals are not deleted. |

## SSH key secrets

An SSH key secret is a private key that `iron-proxy` presents to a deployment-allowed SSH gateway on a sandbox's behalf. It is granted like any other secret, but it is never part of [proxy sync](#proxy-sync): proxy-sync's `POST /api/v1/proxy/ssh/authorize` releases the strongest granted key for the proxy's assigned principal, one connection at a time, only for a destination allowed by the deployment's SSH target policy. Two keys granted at the same top priority are ambiguous and deny access.

The private key is one [secret source](#secret-sources). A `control_plane` key must be an unencrypted Ed25519, RSA, or ECDSA private key; its public key is derived on save. Other source types resolve on the proxy host, so `public_key` is required for them.

A personal key (`personal: true`) belongs to a Console user, who manages it from **Integrations → SSH key**. Saving it grants it to that user's `console_user` principal and to the `slack_dm` principal of their single verified Slack identity. It reaches any other principal or role only through an explicit grant. The API can read and delete personal keys but cannot update them (`403`).

### Attributes

| Field                   | In requests | Notes |
| ----------------------- | ----------- | ----- |
| `foreign_id`            | optional    | Globally unique. Immutable. |
| `name`                  | required    | At most 100 characters. |
| `description`           | optional    | |
| `labels`                | optional    | Object; defaults to `{}`. |
| `private_key`           | required    | [Secret source](#secret-sources). Echoed as `{ source_type, config }`, never its value. |
| `public_key`            | conditional | OpenSSH public key. Derived for `control_plane` sources; required otherwise. |
| `personal`              | read-only   | Whether a Console user owns the key. |

### Create

`POST /api/v1/ssh_key_secrets`

```json
{
  "data": {
    "foreign_id": "team-dev-ssh",
    "name": "Team development key",
    "public_key": "ssh-ed25519 AAAA...",
    "private_key": { "source_type": "env", "config": { "var": "TEAM_DEV_SSH_KEY" } }
  }
}
```

Returns `201` with the document, then grant it with [`POST /api/v1/grants`](#grants) and `ssh_key_secret_id`.

### Other operations

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/ssh_key_secrets` | List. `labels[k]=v` and pagination are optional. |
| `GET`  | `/api/v1/ssh_key_secrets/:id` | Fetch one. |
| `GET`  | `/api/v1/ssh_key_secrets/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `PUT`/`PATCH` | `/api/v1/ssh_key_secrets/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`; same body as create. `403` for a personal key. |
| `DELETE` | `/api/v1/ssh_key_secrets/:id` | Delete. Returns `204`. Cascades to the key's source and every grant of it; active connections close at the next authorization check. |

## Broker credentials

A broker credential is an OAuth credential whose token lifecycle iron-control manages itself. iron-control runs the refresh loop, mints fresh access tokens before they expire, and delivers the current access token to `iron-proxy` inline through [proxy sync](#proxy-sync) wherever a [`token_broker` secret source](#secret-sources) references the credential by its `id`.

Unlike the secret types above, a broker credential is not granted directly and is not injected on its own. It is referenced by a `token_broker` source on a grantable secret (typically a [static secret](#static-secrets)), which carries the rules and injection config. Refresh tokens, usernames, passwords, and API keys never leave iron-control.

The token credentials it refreshes with are fields on the credential, resolved by iron-control itself. `client_id` is not secret and is returned in responses; `client_secret`, password-grant fields, Preqin API keys, and the `token_endpoint_headers` values are encrypted at rest and never returned.

### Attributes

| Field                          | In requests | Notes |
| ------------------------------ | ----------- | ----- |
| `foreign_id`                   | optional    | Globally unique. Immutable. |
| `name`, `description`          | optional    | |
| `labels`                       | optional    | |
| `grant`                        | optional    | One of `refresh_token`, `client_credentials`, `password`, or `preqin`. Defaults to `refresh_token`. |
| `token_endpoint`               | conditional | Token endpoint the refresh request is sent to. Required except `preqin`, which uses the fixed `https://api.preqin.com/connect/token` endpoint. |
| `scopes`                       | optional    | Array of strings. |
| `client_id`                    | conditional | OAuth client id. Required for standalone `refresh_token`, `client_credentials`, and `password` credentials. Returned in responses. Not used for `preqin`. |
| `client_secret`                | conditional | OAuth client secret. Required for `client_credentials`, optional for `refresh_token` and `password`, and not used for `preqin`. Write-only and encrypted at rest; omit for public clients. Never returned. |
| `token_endpoint_headers`       | optional    | Object mapping header name to a string value, sent on the refresh request. Values are write-only and encrypted; only the header names are returned (as `token_endpoint_header_names`). |
| `refresh_token`                | optional    | Write-only initial value for `refresh_token` credentials. Also used by `password` credentials when the provider returns one. Not used by `client_credentials` credentials. Supplying a value schedules the credential immediately and clears dead state. Never returned. |
| `username`                     | conditional | Required for `password` credentials. Write-only and encrypted at rest. Never returned. |
| `password`                     | conditional | Required for `password` credentials. Write-only and encrypted at rest. Never returned. |
| `api_key`                      | conditional | Required for `preqin` credentials. Write-only and encrypted at rest. Never returned. |
| `early_refresh_slack_seconds`  | optional    | Refresh this many seconds before expiry. Defaults to `300`. |
| `early_refresh_fraction`       | optional    | Refresh once this fraction of the token's lifetime remains, when that is larger than the slack. In `[0, 1)`. Defaults to `0.2`. |
| `max_refresh_interval_seconds` | optional    | Refresh at least this often, even for long-lived tokens. Defaults to `86400`. |
| `refresh_timeout_seconds`      | optional    | Per-attempt timeout for the token endpoint request. Defaults to `30`. |

Read-only fields are returned but never accepted in requests:

| Field                         | Notes |
| ----------------------------- | ----- |
| `status`                      | `bootstrapping` (no token minted yet), `live`, or `dead` (an unrecoverable refresh failure; needs fresh initial values). |
| `token_endpoint_header_names` | The configured header names (values are not returned). |
| `expires_at`                  | When the current access token expires. |
| `last_refresh`                | When the last successful refresh completed. |
| `next_attempt_at`             | When the next refresh is scheduled. |
| `dead`                        | Whether the credential is dead. |
| `dead_reason`                 | Why it is dead (e.g. `invalid_grant`). |
| `failure_count`               | Consecutive retryable failures since the last success. |
| `oauth_app_id`                | The [OAuth app](#oauth-apps) that minted this credential through the consent flow, or `null` for a standalone credential. |
| `provider_subject`            | The IdP-stable account id (Google `sub`) for a flow-minted credential. |
| `provider_email`              | The account email captured at consent time. |
| `external_user_key`           | An opaque key generated for the credential when it is minted by the consent flow. |

The minted `access_token`, the `refresh_token`, `username`, `password`, `api_key`, the `client_secret`, and the `token_endpoint_headers` values are never returned in any response.

Password-grant credentials first use the stored initial values with `grant_type=password`. If the token endpoint returns a `refresh_token`, iron-control stores it and uses `grant_type=refresh_token` on later scheduled refreshes. If that stored refresh token is rejected with an unrecoverable OAuth error, iron-control retries once with `grant_type=password`; retryable network, 5xx, rate-limit, and parse failures keep the existing backoff behavior and do not fall back to password.

Client-credentials credentials use the stored `client_id` and encrypted `client_secret` with `grant_type=client_credentials` every time they mint an access token. Providers that return only `access_token`, `token_type`, and `expires_in` are supported; no `refresh_token` is required or stored.

Credentials minted by the [OAuth consent flow](#oauth-consent-flow) are linked to an OAuth app and delegate their `client_id` and `client_secret` to it: rotating the app's secret applies to every credential it minted. Such a credential needs no `client_id`/`client_secret` of its own, and its `scopes` reflect exactly what the IdP granted.

### Create

`POST /api/v1/broker_credentials`

```json
{
  "data": {
    "foreign_id": "gmail",
    "name": "Gmail",
    "grant": "refresh_token",
    "token_endpoint": "https://oauth2.googleapis.com/token",
    "scopes": ["https://www.googleapis.com/auth/gmail.readonly"],
    "client_id": "1234.apps.googleusercontent.com",
    "client_secret": "GOCSPX-...",
    "refresh_token": "1//0g..."
  }
}
```

Returns `201`. The token blob, the `refresh_token` seed, and the `client_secret` are never echoed back:

```json
{
  "data": {
    "id": "bcr_...",
    "foreign_id": "gmail",
    "name": "Gmail",
    "description": null,
    "labels": {},
    "grant": "refresh_token",
    "token_endpoint": "https://oauth2.googleapis.com/token",
    "scopes": ["https://www.googleapis.com/auth/gmail.readonly"],
    "client_id": "1234.apps.googleusercontent.com",
    "token_endpoint_header_names": [],
    "early_refresh_slack_seconds": 300,
    "early_refresh_fraction": 0.2,
    "max_refresh_interval_seconds": 86400,
    "refresh_timeout_seconds": 30,
    "status": "bootstrapping",
    "expires_at": null,
    "last_refresh": null,
    "next_attempt_at": "2026-06-01T10:00:00Z",
    "dead": false,
    "dead_reason": null,
    "failure_count": 0,
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

Password-grant providers use the same endpoint with `grant: "password"`:

```json
{
  "data": {
    "foreign_id": "password-provider",
    "name": "Password Provider",
    "grant": "password",
    "token_endpoint": "https://auth.example.com/token",
    "client_id": "client-id",
    "client_secret": "client-secret",
    "username": "user@example.com",
    "password": "account-password",
    "token_endpoint_headers": { "x-api-key": "api-key" }
  }
}
```

Client-credentials providers use the same endpoint with `grant: "client_credentials"`:

```json
{
  "data": {
    "foreign_id": "bloomberg-dl",
    "name": "Bloomberg DL",
    "grant": "client_credentials",
    "token_endpoint": "https://bsso.blpprofessional.com/ext/api/as/token.oauth2",
    "client_id": "client-id",
    "client_secret": "client-secret"
  }
}
```

For API calls that require static headers alongside the broker token, grant static secrets with the broker credential so the proxy also injects headers such as `x-api-key` and `clientid`. The broker credential itself only supplies the current bearer token through a `token_broker` source.

Preqin Operational API credentials use the provider-specific `preqin` grant. iron-control submits Preqin's multipart `username` and `apikey` form, stores any returned `refresh_token`, and later uses Preqin's refresh endpoint when possible:

```json
{
  "data": {
    "foreign_id": "preqin-operational",
    "name": "Preqin Operational",
    "grant": "preqin",
    "username": "preqinapiuser@example.com",
    "api_key": "preqin-api-key"
  }
}
```

The token is still consumed like any other broker token:

```json
{
  "data": {
    "foreign_id": "preqin-operational-auth",
    "inject_config": { "header": "Authorization", "formatter": "Bearer {{ .Value }}" },
    "source": {
      "source_type": "token_broker",
      "config": { "credential_id": "preqin-operational" }
    },
    "rules": [ { "host": "api.preqin.com" } ]
  }
}
```

To put the credential to use, reference it from a grantable secret's `token_broker` source, then grant that secret to a principal:

```json
{
  "data": {
    "foreign_id": "gmail-auth",
    "inject_config": { "header": "Authorization", "formatter": "Bearer {{ .Value }}" },
    "source": { "source_type": "token_broker", "config": { "credential_id": "bcr_..." } },
    "rules": [ { "host": "gmail.googleapis.com" } ]
  }
}
```

### Re-authenticating a dead credential

When a refresh fails unrecoverably (for example the IdP returns `invalid_grant` because the refresh token was revoked), the credential's `status` becomes `dead` and it stops minting tokens. Supply a fresh `refresh_token` for a `refresh_token` credential, fresh `username` / `password` fields for a `password` credential, or fresh `username` / `api_key` fields for a `preqin` credential, via `PUT` / `PATCH` to clear the dead state and reschedule it:

```json
{ "data": { "refresh_token": "1//0gNEW..." } }
```

### Other operations

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/broker_credentials` | List. `labels[k]=v` and pagination are optional. |
| `GET`  | `/api/v1/broker_credentials/:id` | Fetch one. `404` if missing. |
| `GET`  | `/api/v1/broker_credentials/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `PUT`/`PATCH` | `/api/v1/broker_credentials/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`. Fresh initial values reseed and clear dead state. Omitted fields are preserved; write-only fields are only changed when supplied. |
| `DELETE` | `/api/v1/broker_credentials/:id` | Delete. Returns `204`; `404` if missing. Returns `409` if any `token_broker` secret source still references the credential (remove those references first). |

## OAuth apps

An OAuth app registers an OAuth client (provider, client id, and client secret) and the scopes its [consent flow](#oauth-consent-flow) requests. The app's whole identity is a globally-unique `slug`: a team member who knows the integration (for example `google`) opens `/oauth/<slug>/start`, consents, and each completed consent mints (or updates) a [broker credential](#broker-credentials) linked back to the app. The minted credential is refreshed by the normal broker loop and delegates its `client_id` / `client_secret` to the app.

Only managing the app's configuration requires API key auth. The consent flow endpoints themselves are unauthenticated and live on iron-control's own domain (see [OAuth consent flow](#oauth-consent-flow)).

The `provider` field is validated against the [supported providers](#supported-providers), so an unknown provider returns `422`.

### Attributes

| Field                  | In requests | Notes |
| ---------------------- | ----------- | ----- |
| `slug`                 | required    | The app's identity: globally-unique, URL-safe, and the name in the well-known consent links (`/oauth/<slug>/start`). Must not start with the opaque-id prefix. |
| `description`          | optional    | |
| `labels`               | optional    | |
| `provider`             | required    | The provider strategy. See [supported providers](#supported-providers). |
| `provider_config`      | conditional | Required for `"custom"` and must be empty (`{}`) otherwise. An object with `authorization_endpoint`, `token_endpoint`, `resource`, and optionally `userinfo_endpoint` and `revocation_endpoint` (RFC 7009, used by Disconnect), each an `https` URL. |
| `client_id`            | required    | OAuth client id. Not secret; returned in responses. |
| `client_secret`        | conditional | OAuth client secret. Optional for public clients using PKCE (`token_endpoint_auth_method: none`); required for providers using `client_secret_basic` (such as `zoom`). Write-only and encrypted at rest; omitted or blank values preserve the stored secret on update, and `null` clears it. Never returned. |
| `allowed_scopes`       | required    | Non-empty array of scope strings the start endpoint requests. A flow's optional `scopes` param must be a subset; omitting it requests all of these. |
| `enabled`              | optional    | Defaults to `true`. A disabled app rejects new consent flows; existing credentials keep refreshing. |
| `shared`               | optional    | Defaults to `false`. One admin-connected account with role-granted access. Create-only; changes return `422`. Incompatible with `always_available`. |
| `always_available`     | optional    | Defaults to `false`. Use the connecting user's credential automatically whenever they ask the bot, not only in their DMs. |
| `owner_only`           | optional    | Defaults to `false`. Each Console user's connection is keyed by that user (no provider identity is resolved) and its token is delivered only to that user's own principals through a direct grant -- never roles, other principals, or email matching -- and only while live, the app enabled, and the user active. Create-only; changes return `422`. Incompatible with `shared`. |

The `client_secret` is write-only: it is accepted on writes but never returned in any response. Omit it when registering a public client with PKCE (`S256`).

### Create

`POST /api/v1/oauth_apps`

```json
{
  "data": {
    "slug": "google",
    "description": "Gmail",
    "provider": "google",
    "client_id": "1234.apps.googleusercontent.com",
    "client_secret": "GOCSPX-...",
    "allowed_scopes": ["https://www.googleapis.com/auth/gmail.readonly"]
  }
}
```

Returns `201`. The `client_secret` is never echoed back:

```json
{
  "data": {
    "id": "oap_...",
    "slug": "google",
    "description": "Gmail",
    "labels": {},
    "provider": "google",
    "client_id": "1234.apps.googleusercontent.com",
    "allowed_scopes": ["https://www.googleapis.com/auth/gmail.readonly"],
    "enabled": true,
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

### Other operations

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/oauth_apps` | List all apps. `labels[k]=v` and pagination optional. |
| `GET`  | `/api/v1/oauth_apps/:id` | Fetch one by OID. `404` if missing. |
| `GET`  | `/api/v1/oauth_apps/lookup/:slug` | Fetch by slug. `404` if missing. |
| `PUT`/`PATCH` | `/api/v1/oauth_apps/:id` | [Upsert](#upsert-put--patch) by OID or slug. Omitted fields are preserved; `client_secret` is only changed when supplied. |
| `DELETE` | `/api/v1/oauth_apps/:id` | Delete. Returns `204`; `404` if missing. Returns `409` while the app still has minted credentials (delete or unlink them first). |

### Sandbox Start URLs

`GET /api/v1/sandbox/oauth_apps`

Returns enabled non-shared OAuth apps and the console URLs a sandbox user can open to start consent. `resource` is the app's protected resource URL (for example an MCP URL) when it has one. Authenticate with the same sandbox entitlement JWT as `GET /api/v1/sandbox/permissions`. The token signature, issuer, audience, and expiry are verified. Proxy and principal claims are not checked because these URLs are not sensitive.

```json
{
  "data": [
    {
      "id": "oap_...",
      "slug": "google",
      "description": "Gmail",
      "labels": {},
      "provider": "google",
      "allowed_scopes": ["https://www.googleapis.com/auth/gmail.readonly"],
      "owner_only": false,
      "resource": null,
      "start_url": "https://<iron-control>/oauth/google/start"
    }
  ]
}
```

### Sandbox OAuth Credential Metadata

`GET /api/v1/sandbox/permissions`

The sandbox permissions response includes an `oauth_credentials` array with non-secret metadata for OAuth-flow credentials currently granted to the sandbox principal. Use it to confirm that a user completed consent for the expected app and personal email. It also includes a sorted `connected_tools` array derived from the `centaur-tool` labels on credentials granted directly or through roles.

```json
{
  "data": {
    "connected_tools": ["gsuite"],
    "oauth_credentials": [
      {
        "id": "bcr_...",
        "oauth_app_id": "oap_...",
        "slug": "google",
        "provider": "google",
        "provider_email": "person@example.com",
        "provider_subject": "google-subject",
        "status": "live",
        "scopes": ["https://www.googleapis.com/auth/gmail.readonly"]
      }
    ]
  }
}
```

### Sandbox-delegated console access

An active admin Console user's Slack DM sandbox may call the [Console API](#console-api) with its sandbox entitlement JWT instead of a session cookie. The sandbox principal must be a `slack_dm` principal linked to that admin whose Slack team is the bot's workspace, as recorded by the Slack channel catalog. It acts as that Console user with the same admin/active/pending rules as a session: a request without a cookie has no `Origin` requirement, and every other `Authorization` value (including an API key) is still `403 session_required`.

The plain sandbox resources above (`permissions`, `oauth_apps`, `scheduled_tasks`, and `skills`) keep their entitlement-only behavior. There is no `/api/v1/sandbox/admin/*` namespace.

## OAuth consent flow

The consent flow turns a team member's OAuth consent into a managed broker credential. It runs on iron-control's own domain and is deliberately unauthenticated: the member reaches it with a single well-known link keyed by the app's `slug`. There is no external app to integrate with, so the start endpoint takes no `user` or `return_to`: after consent the member lands on an iron-control result page, and the credential's `external_user_key` is generated automatically. Safety comes from the consent itself (a credential is only created after a successful code exchange) and upsert-on-reconsent (re-consenting for the same provider account updates the existing credential instead of creating a new one).

One redirect URI is registered with the IdP per app, keyed by its slug:

```
https://<iron-control>/oauth/<slug>/callback
```

By default the redirect URI and the flow's own origin are derived from the request. Set `CENTAUR_CONSOLE_PUBLIC_URL` to override the origin for deployments behind a proxy whose `Host` header does not match the public origin.

### Start

```
GET https://<iron-control>/oauth/<slug>/start
```

`<slug>` names the app (for example `google`). The provider is derived from the app.

| Param    | Notes |
| -------- | ----- |
| `scopes` | Optional, space- or comma-separated. Must be a subset of the app's `allowed_scopes`; defaults to all of them. |

On success the endpoint redirects the browser to the provider's consent screen. An unknown slug returns `404`; a disabled app or a scope outside the allowlist renders a `4xx` result page.

### Callback and result page

After consent the provider redirects back to `/oauth/<slug>/callback`, which exchanges the code, mints or updates the credential, and either redirects into the console or renders a server-rendered result page in the same response (not an SPA route), with a "Try again" link to `/oauth/<slug>/start` while the app is enabled:

| Outcome  | Page | Status |
| -------- | ---- | ------ |
| Success  | Redirects to the console Integrations page (or the shared app's page) with a "connected" notice. | `302` |
| Denied   | The user declined (or another IdP-side error). | `422` |
| Error    | The code exchange or identity check failed (e.g. `invalid_grant`). | `422` |

A tampered, expired, or missing flow state or cookie renders an error page with `400`.

### Supported providers

| Provider  | `provider` value |
| --------- | ---------------- |
| Attio     | `attio`          |
| Custom    | `custom`         |
| GitHub    | `github`         |
| Google    | `google`         |
| Granola   | `granola`        |
| Linear    | `linear`         |
| Mercator  | `mercator`       |
| Microsoft | `microsoft`      |
| Slack     | `slack`          |
| Zoom      | `zoom`           |

The `custom` provider connects an authorization server that needs no provider-specific code, such as a remote MCP server whose client was registered in advance. It runs the authorization-code flow with PKCE (`S256`), authenticates to the token endpoint with `client_secret_post` (or `none` when no `client_secret` is set), and sends `resource` as the RFC 8707 resource indicator on the authorization, token, and refresh requests. The account identity is the `sub` (plus `email` and `name`, when present) returned by `userinfo_endpoint`. Without a `userinfo_endpoint`, the access token must be a JWT, and the identity comes from its claims. The minted token is injected only for requests to the host and path of `resource`, and refreshes keep the granted scopes.

Slack OAuth apps may use token rotation or long-lived tokens. When token rotation is enabled, the callback stores the returned refresh token and the broker refresh loop keeps the access token fresh. When Slack returns a long-lived token without a refresh token or expiry, the credential is stored without scheduling broker refresh.
Slack OAuth apps should use normal Slack API scopes such as `channels:history`, not Sign in with Slack scopes such as `openid`, `email`, or `profile`.

## Principals

A principal is an identity (an application, service, or proxy owner) that can be granted secrets.

When a principal is created with no preassigned roles, the console assigns the
system default roles. Defaults apply
only during initial creation. Updating an existing roleless principal does not
restore roles that an operator removed. The default configuration assigns the
system-managed `infra` role.

### Attributes

| Field        | In requests | Notes |
| ------------ | ----------- | ----- |
| `foreign_id` | optional    | Globally unique. Immutable. |
| `name`       | optional    | |
| `kind`       | optional    | Defaults to `unknown`. See the known values below. |
| `slack_user_id` | optional | First-class Slack user identity. |
| `slack_channel_id` | optional | First-class Slack conversation identity. |
| `slack_team_id` | optional | First-class Slack team or enterprise scope. |
| `slack_email` | optional | First-class Slack email identity. |
| `console_user_id` | optional | Database ID of the associated Console user. For `slack_dm`, the association comes from a current, unambiguous Slack identity in a bot home workspace. An authenticated Slack turn can establish this link when Slack attests the actor’s email and it uniquely matches a verified SSO identity on an active Console account. |
| `labels`     | optional    | Extensible metadata. Identity is read from the first-class fields, not from labels with matching names. |
| `slack_channel_permissions` | optional | Direct permissions owned by the principal. Full replacement when present on create or update. |
| `effective_slack_channel_permissions` | response only | Direct permissions merged with permissions inherited from assigned roles. |

Known kinds are `unknown`, `user`, `console_user`, `workflow`,
`slack_channel`, `slack_dm`, `discord_channel`, `linear_issue`, `teams_user`,
and `teams_conversation`. Use one of these values for the `kind` field.

### Operations

`POST /api/v1/principals`

```json
{ "data": { "foreign_id": "api-service", "name": "API Service", "labels": { "tier": "backend" } } }
```

Returns `201`:

```json
{
  "data": {
    "id": "prn_...",
    "foreign_id": "api-service",
    "name": "API Service",
    "labels": { "tier": "backend" },
    "slack_channel_permissions": [],
    "effective_slack_channel_permissions": [],
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/principals` | List. Accepts exact-match label filters. |
| `GET`  | `/api/v1/principals/:id` | Fetch one by OID. To fetch by `foreign_id`, use the lookup route below. |
| `GET`  | `/api/v1/principals/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `GET`  | `/api/v1/principals/:id/effective_config` | [Effective config](#effective-config) the principal resolves to. `:id` is an OID. |
| `GET`  | `/api/v1/principals/lookup/:foreign_id/effective_config` | [Effective config](#effective-config) by foreign id. `404` if missing. |
| `GET`  | `/api/v1/principals/:principal_id/grants` | [List the grants](#list-by-grantee) granted directly to the principal. |
| `POST` | `/api/v1/principals/:id/slack_channel_permissions` | Idempotently create or update one direct Slack channel permission. Omitted flags default to enabled on create and remain unchanged on update. |
| `PUT`/`PATCH` | `/api/v1/principals/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`. `name`, first-class identity fields, `labels`, and direct `slack_channel_permissions` are mutable on an existing record. `foreign_id` applies only when creating. |

Identity values must be sent through the first-class fields. Labels with the
same names are ordinary metadata and do not change or mirror identity fields.
A null or blank `kind` is rejected, as are unknown kind values and new or
changed malformed nonblank Slack identities. Unchanged migrated values remain
round-trip safe.

See [Role assignments](#role-assignments) for attaching roles to a principal.

### Effective config

`GET /api/v1/principals/:id/effective_config`
`GET /api/v1/principals/lookup/:foreign_id/effective_config`

The config a principal resolves to, in the same shape `iron-proxy` receives on [proxy sync](#proxy-sync), for operator inspection. The principal is addressed by OID (`:id`) or by `foreign_id` via the lookup route.

Unlike proxy sync, this endpoint never reveals live secrets and does no config-hash negotiation:

- Inline `control_plane` source values are redacted to `"[redacted]"`. Every other source type carries only a reference (an env var name, a `secret_id`, ...), so it passes through unchanged.
- There is no `config_hash`, `status`, or `principal_id` field, and no hash request param.
- The response carries a content-derived `ETag` for change detection and `Cache-Control: no-store`, so it is never served from a cache.

Returns `200`:

```json
{
  "data": {
    "id": "prn_...",
    "secrets": [
      {
        "source": { "type": "env", "var": "GITHUB_TOKEN" },
        "inject": { "header": "Authorization", "formatter": "Bearer {{ .Value }}" },
        "rules": [ { "host": "api.github.com", "methods": ["GET", "POST"], "paths": ["/repos/*"] } ]
      },
      {
        "source": { "type": "control_plane", "value": "[redacted]" },
        "replace": { "proxy_value": "__DB_PASSWORD__" },
        "rules": [ { "host": "db.internal", "methods": ["*"] } ]
      }
    ],
    "transforms": [],
    "postgres": []
  }
}
```

The `secrets`, `transforms`, and `postgres` arrays are assembled exactly as in [proxy sync](#proxy-sync), covering the principal's effective grants (direct plus any held via a [role](#roles)). See that section for the per-field details.

## Roles

A role is a reusable bundle of [grants](#grants) and Slack channel permissions. Principals are assigned roles, and a principal's effective access is the union of its own direct grants and Slack permissions plus those of every role it holds.

### Attributes

| Field        | In requests | Notes |
| ------------ | ----------- | ----- |
| `foreign_id` | optional    | Globally unique. Immutable. Handy for idempotent provisioning. |
| `name`       | optional    | |
| `labels`     | optional    | |
| `slack_channel_permissions` | optional | Full replacement when present on create or update. Each row accepts `channel_id` and the `upload_enabled`, `download_enabled`, and `history_enabled` flags. |

### Operations

`POST /api/v1/roles`

```json
{ "data": { "foreign_id": "infra", "name": "Infra", "labels": { "kind": "shared" } } }
```

Returns `201`:

```json
{
  "data": {
    "id": "role_...",
    "foreign_id": "infra",
    "name": "Infra",
    "labels": { "kind": "shared" },
    "slack_channel_permissions": [],
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

| Method   | Path | Notes |
| -------- | ---- | ----- |
| `GET`    | `/api/v1/roles` | List. `labels[k]=v` and pagination are optional. |
| `GET`    | `/api/v1/roles/:id` | Fetch one. |
| `GET`    | `/api/v1/roles/lookup/:foreign_id` | Fetch by foreign id. `404` if missing. |
| `GET`    | `/api/v1/roles/:role_id/grants` | [List the grants](#list-by-grantee) attached to the role. |
| `POST`   | `/api/v1/roles/:id/slack_channel_permissions` | Idempotently create or update one role-owned Slack channel permission without replacing other rows. Omitted flags default to enabled on create and remain unchanged on update. |
| `PUT`/`PATCH` | `/api/v1/roles/:id` | [Upsert](#upsert-put--patch) by OID or `foreign_id`. `name`, `labels`, and `slack_channel_permissions` are mutable on an existing record; `foreign_id` applies only when creating. |
| `DELETE` | `/api/v1/roles/:id` | Delete. Returns `204`. Cascades: the role's grants and its assignments are removed. |

### Role assignments

Assign and unassign roles on a principal. The assignment endpoints are nested under the principal; the role is identified by its OID.

`POST /api/v1/principals/:principal_id/roles`

```json
{ "data": { "role_id": "role_..." } }
```

Returns `201` with the assigned role's representation. Assignment is idempotent: assigning a role the principal already holds returns `200` and changes nothing; of concurrent identical requests exactly one returns `201` and the rest `200`, never a uniqueness error. An unknown principal or role returns `404`.

| Method   | Path | Notes |
| -------- | ---- | ----- |
| `GET`    | `/api/v1/principals/:principal_id/roles` | List the roles assigned to the principal. |
| `POST`   | `/api/v1/principals/:principal_id/roles` | Assign a role (`data: { role_id }`). |
| `DELETE` | `/api/v1/principals/:principal_id/roles/:id` | Unassign the role with OID `:id`. Returns `204`; `404` if not assigned. |

## Grants

A grant attaches exactly one secret to a **grantee** — either a principal or a [role](#roles). A principal receives a secret if it is granted directly or through any role the principal holds; its proxies then receive that secret through [proxy sync](#proxy-sync).

### Create

`POST /api/v1/grants` — supply exactly one grantee (`principal_id` **or** `role_id`) plus exactly one of `static_secret_id`, `gcp_auth_secret_id`, `aws_auth_secret_id`, `oauth_token_secret_id`, `pg_dsn_secret_id`, `hmac_secret_id`, or `ssh_key_secret_id`:

```json
{ "data": { "principal_id": "prn_...", "static_secret_id": "ssr_..." } }
```

Or grant to a role:

```json
{ "data": { "role_id": "role_...", "static_secret_id": "ssr_..." } }
```

Returns `201`. The response includes the one grantee key and the one secret-type key that were set:

```json
{
  "data": {
    "id": "grant_...",
    "principal_id": "prn_...",
    "static_secret_id": "ssr_...",
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

Referencing a missing grantee or secret returns `404`. Supplying no grantee returns `422` with `"must reference one of principal_id, role_id"`; supplying no secret returns `422` with `"must reference one of static_secret_id, gcp_auth_secret_id, aws_auth_secret_id, oauth_token_secret_id, pg_dsn_secret_id, hmac_secret_id, ssh_key_secret_id"`.

### List by grantee

List the grants attached to a single grantee. The endpoints are nested under the grantee, which is identified by its OID. The grantee is resolved first, so an unknown principal or role returns `404` rather than an empty list; a grantee with no grants returns `200` with an empty `data` array.

`GET /api/v1/principals/:principal_id/grants`

Returns `200`. Results use the standard [paginated](#conventions) envelope, and each entry has the same shape as `GET /api/v1/grants/:id`:

```json
{
  "data": [
    {
      "id": "grant_...",
      "principal_id": "prn_...",
      "static_secret_id": "ssr_...",
      "created_at": "2026-06-01T10:00:00Z",
      "updated_at": "2026-06-01T10:00:00Z"
    }
  ],
  "meta": { "page": 1, "limit": 50, "total": 1, "total_pages": 1 }
}
```

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/principals/:principal_id/grants` | List the grants granted directly to the principal. Paginated; `404` if the principal is unknown. |
| `GET`  | `/api/v1/roles/:role_id/grants` | List the grants attached to the role. Paginated; `404` if the role is unknown. |

The principal endpoint lists only the principal's **direct** grants, not those it resolves through roles. For everything a principal resolves to, see [effective config](#effective-config).

### Other operations

| Method   | Path | Notes |
| -------- | ---- | ----- |
| `GET`    | `/api/v1/grants/:id` | Fetch one. Response carries `principal_id` or `role_id` depending on the grantee. |
| `DELETE` | `/api/v1/grants/:id` | Revoke. Returns `204`. |

## API keys

API keys belong to the authenticated user and authenticate API requests. They are scoped to the current user: listing and fetching only ever return your own keys. There is no console equivalent, so a browser session cannot mint a key that outlives it.

### Create

`POST /api/v1/api_keys`

```json
{ "data": { "name": "CI Runner" } }
```

Returns `201`. The plaintext `token` is included **only** in this create response: save it immediately.

```json
{
  "data": {
    "id": "ak_...",
    "name": "CI Runner",
    "token": "iak_0a1b2c3d...",
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

`name` is required; omitting it returns `422`.

### Other operations

| Method   | Path | Notes |
| -------- | ---- | ----- |
| `GET`    | `/api/v1/api_keys` | List your keys (paginated). Tokens are never returned. |
| `GET`    | `/api/v1/api_keys/:id` | Fetch one (no token). |
| `DELETE` | `/api/v1/api_keys/:id` | Revoke (soft delete). Returns `204`. Revoking the key used for the current request returns `422` with `"cannot revoke the API key used for this request"`. |

## Scheduled Tasks

Tasks run one agent prompt and deliver the result to Slack. api-rs runs them, on schedule and on demand. A task may have a five-field cron schedule, read in the task's IANA `timezone` (Pacific Time by default): each field takes numbers, `*`, ranges (`1-5`), steps on `*` or a range (`*/15`, `9-17/2`), and comma-separated lists, and the month and weekday fields also take three-letter names (`jan`, `mon-fri`). Sunday is `0` or `7`. When both day fields are restricted, a day matching either runs. Seconds, `@daily`-style shortcuts, `L`, `#`, `?`, and wrapping ranges such as `fri-mon` are rejected with `422` on `cron_expression`. Omitting `cron_expression` or sending `null` or an empty string makes it manual-only. A write that sets or changes a schedule is refused with `422` on `cron_expression` when any two of its next 50 runs are less than an hour apart, or when it would give the owner (a user or a channel) more than 10 tasks with a schedule; manual tasks do not count. A task without a schedule may instead carry `run_at`, an ISO 8601 time with an offset at most 7 days ahead: the scheduler starts it once at that time, and it is manual-only afterwards. A `run_at` in the past, more than 7 days ahead, or on a task with a schedule returns `422` on `run_at`; `null` or an empty string cancels it. Task IDs use the `tsk_` prefix. The `delivery_channel` can be a Slack channel ID available to the task author, or the special value `dm`, which resolves to the linked user's Slack direct message when the task is created or updated.

A task may also set `harness`, `model`, and `reasoning` for its agent turn. `harness` is one of the lowercase `HarnessType` values (`codex`, `amp`, `claudecode`, `nanocode`, `hermes`, `pi`, or `omp`), stored lowercased; when omitted, the task runs on the deployment's default harness. `model` must be a model ID that the selected harness serves, in the shape Slack's `--model` flag accepts: letters, digits, `.`, `_`, `/` and `-`, starting with a letter or digit (for example `provider/modelId` on OMP and Pi). `reasoning` is one of Slack's canonical `-rsn` levels: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, or `ultra`, and is stored lowercased. Claude Code, Pi, and OMP run a level they do not support at their default; Codex and Hermes pass the level to the model, which may reject it and fail the run; Amp and Nanocode ignore it. A new task without them runs the deployment defaults. On update, an omitted field keeps its stored value, and `null` or an empty string clears it back to the default. Console checks only the known harness names and the shape of `model`: an unconfigured harness or a model the harness rejects fails the run. The failure is not posted to Slack or recorded in `last_error`; admins can see it on the Workflows page. A persona that pins a harness or model overrides the task's; when the task asked for a different model, its `reasoning` is dropped too, while a task that sets only `reasoning` keeps it.

These endpoints use the sandbox entitlement JWT injected by `iron-proxy`. For most sandboxes, every operation requires an active Console user linked to the sandbox principal and is scoped to tasks owned by that user. A task owned by another user returns `404`.

When the sandbox principal is a Slack channel, the endpoints manage that channel's tasks instead. Any Slack user from a workspace the bot is installed in who requests the current turn may list, create, update, delete, or run them; no Console account is required. A turn without such a requester, such as a scheduled run, receives `403`. Channel tasks run with the channel principal's permissions and always deliver to the channel; omit `data.delivery_channel` or pass the channel's ID, since any other value returns `422`.

To create a task for the requester instead, a Slack channel session sends `data.owner: "me"` on `POST`. The task is authored by the Console user linked to the Slack user who requested the current turn, runs with that user's permissions, and always delivers to their Slack DM: omit `data.delivery_channel` or pass `dm` or their Slack user ID, since any other value returns `422`. The owner comes only from the turn's requester, so no request can create a task for someone else. The requester must be from a workspace the bot is installed in and linked to an active Console user whose Slack DM is that requester, else `403`. Personal tasks are not visible from the channel; list and manage them from the user's DM. In other sessions `owner: "me"` keeps the linked user as owner and likewise restricts delivery to their DM. Any other `owner` value, or `owner` on any request other than `POST`, returns `422`.

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET` | `/api/v1/sandbox/scheduled_tasks` | List the linked user's tasks. |
| `GET` | `/api/v1/sandbox/scheduled_tasks/:id` | Read one owned task by `tsk_...` OID. |
| `POST` | `/api/v1/sandbox/scheduled_tasks` | Create a task from `data.name`, `data.prompt`, and optional `data.delivery_channel` (default `dm`), `data.cron_expression`, `data.timezone`, `data.run_at`, `data.enabled`, `data.harness`, `data.model`, `data.reasoning`, and `data.owner` (`me`). |
| `PUT`/`PATCH` | `/api/v1/sandbox/scheduled_tasks/:id` | Update any supplied task fields, `data.timezone` and `data.run_at` included. Set `data.cron_expression` to `null` or an empty string to make the task manual-only, and `data.harness`, `data.model`, or `data.reasoning` to `null` or an empty string to use the default. |
| `DELETE` | `/api/v1/sandbox/scheduled_tasks/:id` | Delete an owned task. Returns `204`. |
| `POST` | `/api/v1/sandbox/scheduled_tasks/:id/run` | Start an immediate run. Returns `202` with the task, `queued: true`, and the workflow `run_id`. Disabled tasks, and tasks whose owner can no longer deliver to the destination, return `422`; `503` means the run could not be started. |

The admin API also exposes `GET /api/v1/scheduled_tasks/:id` for scheduled workflows to read the task's current ID, enabled state, and delivery channel. It requires an active admin API key, returns `404` for deleted tasks, and sets `Cache-Control: no-store`.

Responses include the task's optional cron expression, timezone, human-readable schedule, enabled state, `harness`, `model`, and `reasoning` (`null` for the default), next run time, `run_at`, `upcoming_runs` (the schedule's next three runs in UTC, listed even while the task is disabled, so a task created with `enabled: false` can be reviewed before it is turned on), and latest run metadata. The `centaur_console` Code Mode connector exposes the same operations through `scheduled_tasks`, `scheduled_task`, `create_scheduled_task`, `update_scheduled_task`, `delete_scheduled_task`, and `run_scheduled_task`. Omit `cron_expression` when creating a manual-only task, or pass `cron_expression: ""` to `update_scheduled_task` to remove an existing recurring schedule.

## Skills

Skills are mutable `SKILL.md` documents authored by signed-in users in Console. There is no revision or draft resource: updating a public skill changes the document returned to agents immediately. Skill IDs use the `skl_` prefix.

Console stores and validates `name`, `description`, and Markdown `instructions` as separate fields, then generates `SKILL.md`. `listed_in_prompt` (default `false`) controls whether agents see the skill's name and description in their system prompt; unlisted skills stay readable and searchable. Owners and editors set it with any create or update. Descriptions are limited to 1024 characters. Active skill names are globally unique, use lowercase letters, numbers, and hyphens, and are limited to 64 characters. The name `search` is reserved for the catalog search route. Because names cannot contain underscores, they cannot conflict with `skl_` OIDs. Archived names may be reused. Generated documents are limited to 64 KiB.

### Sandbox Operations

These endpoints use the existing sandbox entitlement JWT injected by `iron-proxy`. Principals linked to an active Console user can see that user's private skills, private skills they have been added to as a reader or editor, and every public skill. Other principals can see public skills only. Mutations require an active Console user linked to the sandbox principal. Owners can perform every mutation on their skills, while editors can update skill content but cannot share, unshare, archive, or manage access. Readers can list, search, and read the skill only.

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET` | `/api/v1/sandbox/skills` | List visible skills. Optional `scope=private|shared` and `limit` up to 20. |
| `GET` | `/api/v1/sandbox/skills/search?q=...` | Full-text search visible skills. |
| `GET` | `/api/v1/sandbox/skills/:id` | Read a visible skill by its exact name or `skl_...` OID. |
| `POST` | `/api/v1/sandbox/skills` | Create a skill from `data.name`, `data.description`, and `data.instructions`. Optional `data.visibility` (`private` or `shared`) defaults to `shared`; optional `data.listed_in_prompt` defaults to `false`. |
| `PUT`/`PATCH` | `/api/v1/sandbox/skills/:id` | Update an owned or editable skill using name, description, instructions, and `listed_in_prompt` (not visibility); optional `data.lock_version` detects concurrent edits. |
| `DELETE` | `/api/v1/sandbox/skills/:id` | Archive an owned skill. |
| `POST` | `/api/v1/sandbox/skills/:id/share` | Make an owned skill public. |
| `POST` | `/api/v1/sandbox/skills/:id/unshare` | Make an owned skill private. |
| `GET` | `/api/v1/sandbox/skills/:id/editors` | List editors for any visible skill by exact name or OID. |
| `POST` | `/api/v1/sandbox/skills/:id/editors` | Add an editor to an owned skill OID using an exact email or `usr_...` OID in `data.user`. |
| `DELETE` | `/api/v1/sandbox/skills/:id/editors` | Remove an editor from an owned skill OID using an exact email or `usr_...` OID in `data.user`. |
| `GET` | `/api/v1/sandbox/skills/:id/readers` | List the read grants on an owned skill OID. Owner only. |
| `POST` | `/api/v1/sandbox/skills/:id/readers` | Grant an active user read access to an owned skill OID using an exact email or `usr_...` OID in `data.user`. Idempotent; naming the owner returns `422`. |
| `DELETE` | `/api/v1/sandbox/skills/:id/readers` | Revoke a read grant on an owned skill OID using `data.user`. Idempotent, and works for disabled users. |

Editor responses include each editor's OID, email, name, and account status, plus the skill's current `lock_version`. The editor list follows skill visibility: every principal that can read a shared skill can also read its editor list, while a private skill's list remains visible only to its owner, readers, and editors. Adding an editor is idempotent. Reader responses (`id`, `visibility`, `readers`, `lock_version`) use the same user shape and are visible only to the owner. Read grants take effect on the next catalog request. Catalog responses include the skill ID and a checksum over the generated document. Read responses set `Cache-Control: no-store`.

## Proxies

A proxy represents an `iron-proxy` instance. It may be assigned a principal, in which case it receives config for the secrets granted to that principal. A proxy can also boot **unassigned**: it authenticates and syncs normally but receives an empty config until a principal is assigned. The principal can be assigned, swapped, or cleared at any time without reissuing the token.

A proxy's `status` is `assigned` when it currently holds a principal and `unassigned` otherwise. `principal_assigned_at` records when the current assignment was made (`null` while unassigned).

### Create

`POST /api/v1/proxies`

```json
{
  "data": {
    "name": "Edge Proxy - US",
    "principal_id": "prn_...",
    "labels": {
      "centaur.slack_user_id": "U0123456789",
      "centaur.slack_team_id": "T0123456789",
      "centaur.slack_channel_id": "C0123456789"
    }
  }
}
```

Returns `201`. The plaintext proxy `token` (`iprx_...`) is included **only** in this create response: save it immediately. The proxy uses it to authenticate to [proxy sync](#proxy-sync).

```json
{
  "data": {
    "id": "prx_...",
    "name": "Edge Proxy - US",
    "principal_id": "prn_...",
    "status": "assigned",
    "labels": {
      "centaur.slack_user_id": "U0123456789",
      "centaur.slack_team_id": "T0123456789",
      "centaur.slack_channel_id": "C0123456789"
    },
    "principal_assigned_at": "2026-06-01T10:00:00Z",
    "created_at": "2026-06-01T10:00:00Z",
    "updated_at": "2026-06-01T10:00:00Z"
  }
}
```

`name` is required. `principal_id` is optional: omit it to create an unassigned proxy (`status` is then `unassigned`, `principal_id` and `principal_assigned_at` are `null`). `labels` is optional and defaults to `{}`; keys and values must be strings. Labels initialized by Agent K's Slack API path use the `centaur.` prefix. When supplied, a missing principal returns `404`.

### Assign, swap, or clear the principal

`PATCH /api/v1/proxies/:id` (or `PUT`)

```json
{ "data": { "principal_id": "prn_..." } }
```

Assigns the principal when the proxy is unassigned, or swaps it when already assigned. The token is unchanged; the proxy picks up the new config on its next [sync](#proxy-sync). Send `"principal_id": null` to unassign. Omitting `principal_id` leaves the assignment unchanged; `name` and `labels` may also be updated. Omitting `labels` leaves labels unchanged, `"labels": null` clears labels, and an object replaces labels. A missing principal returns `404`. Returns `200` with the updated proxy.

### Other operations

| Method   | Path | Notes |
| -------- | ---- | ----- |
| `GET`    | `/api/v1/proxies` | List. Optional `principal_id` and `labels[k]=v` filters; paginated. Tokens are never returned. |
| `GET`    | `/api/v1/proxies/:id` | Fetch one (no token). |
| `DELETE` | `/api/v1/proxies/:id` | Deregister. Returns `204`. |

Deleting a principal does not delete its proxies: they become unassigned and can be reassigned.

## Proxy sync

`POST /api/v1/proxy/sync`

This endpoint is served by the separate `proxy-sync` service (`services/proxy-sync`), which reads iron-control's database directly; iron-control itself does not route it. The payload is documented here because it is assembled from the resources above.

Called by `iron-proxy` instances to fetch their configuration. **Authentication is the proxy bearer token** (`Authorization: Bearer iprx_...`), not an API key.

The proxy sends the config hash it currently holds. If it matches the freshly computed hash, the server returns only the hash so the proxy skips re-applying. Otherwise the full payload is returned.

Request:

```json
{ "config_hash": "sha256:0a1b2c3d..." }
```

`config_hash` is optional. It is an opaque, deterministic fingerprint of the config (the literal string `sha256:` followed by a hex digest); the proxy treats it as an ETag.

Response when the hash matches (no payload):

```json
{ "config_hash": "sha256:..." }
```

Response when the hash differs (full payload):

```json
{
  "config_hash": "sha256:...",
  "status": "assigned",
  "principal_id": "prn_...",
  "secrets": [
    {
      "source": { "type": "env", "var": "GITHUB_TOKEN" },
      "inject": { "header": "Authorization", "formatter": "Bearer {{ .Value }}" },
      "rules": [ { "host": "api.github.com", "methods": ["GET", "POST"], "paths": ["/repos/*"] } ]
    },
    {
      "source": { "type": "control_plane", "value": "s3cr3t" },
      "replace": { "proxy_value": "__DB_PASSWORD__" },
      "rules": [ { "host": "db.internal", "methods": ["*"] } ]
    }
  ],
  "transforms": [
    {
      "name": "gcp_auth",
      "config": {
        "keyfile": { "type": "aws_sm", "secret_id": "gcp-sa-keyfile", "region": "us-west-2" },
        "subject": "user@example.com",
        "scopes": ["https://www.googleapis.com/auth/cloud-platform"],
        "rules": [ { "host": "googleapis.com", "methods": ["*"], "paths": ["/v1/*"] } ]
      }
    },
    {
      "name": "hmac_sign",
      "config": {
        "credentials": { "secret": { "type": "aws_sm", "secret_id": "webhook-hmac-key", "region": "us-west-2" } },
        "timestamp": { "format": "unix_seconds" },
        "signature": {
          "algorithm": "sha256",
          "key_encoding": "hex",
          "output_encoding": "base64",
          "message": "{{ .Timestamp }}.{{ .Body }}"
        },
        "headers": [
          { "name": "X-Signature", "value": "{{ .Signature }}" },
          { "name": "X-Timestamp", "value": "{{ .Timestamp }}" }
        ],
        "rules": [ { "host": "hooks.example.com", "methods": ["POST"], "paths": ["/webhooks/*"] } ]
      }
    },
    {
      "name": "oauth_token",
      "config": {
        "tokens": [
          {
            "grant": "refresh_token",
            "token_endpoint": "https://slack.com/api/oauth.v2.access",
            "client_id": { "type": "env", "var": "SLACK_CLIENT_ID" },
            "refresh_token": { "type": "control_plane", "value": "xoxe-1-..." },
            "scopes": ["chat:write"],
            "header": "Authorization",
            "value_prefix": "Bearer",
            "rules": [ { "host": "slack.com", "methods": ["POST"], "paths": ["/api/*"] } ]
          }
        ]
      }
    }
  ],
  "postgres": [
    {
      "id": "pgs_...",
      "foreign_id": "analytics-pg",
      "dsn": { "type": "env", "var": "PG_ANALYTICS_DSN" },
      "database": "analytics",
      "role": "readonly",
      "settings": [ { "name": "app.tenant", "value": "centaur" } ]
    }
  ]
}
```

Notes on the proxy-sync payload, which differs from the REST representation:

- `status` is `assigned` or `unassigned`, and `principal_id` is the assigned principal (or `null`). An unassigned proxy gets a valid response with `status: "unassigned"` and empty `secrets`/`transforms`, which is distinct from an assigned proxy whose config is genuinely empty. These fields appear only in the full payload (not the hash-only response).
- The config hash incorporates the principal assignment, so assigning, swapping, or clearing the principal always changes the hash and the proxy refetches. A swap is a full replacement: the proxy should drop the previously delivered config rather than merge.
- The delivered config covers the proxy's principal's **effective grants**: secrets granted to the principal directly plus those granted to any [role](#roles) it holds. A secret reachable through more than one path appears once.
- `secrets` carries one entry per granted static secret that has a source (sourceless static secrets are skipped). `transforms` carries one `gcp_auth` transform per granted GCP auth secret, one `aws_auth` transform per granted AWS auth secret, one `hmac_sign` transform per granted HMAC secret, and a single bundled `oauth_token` transform whose `config.tokens` lists every granted OAuth token secret. An `hmac_sign` transform omits `allow_chunked_body` when it is `false`.
- `postgres` carries one entry per granted PG DSN secret, with the opaque `id` and `foreign_id` alongside it for sandbox env-var derivation and operator lookup. The proxy routes Postgres sessions by `database`; `role` is omitted when blank, as is `settings` when no session variables are configured.
- Each source is flattened: its `config` keys are merged up and tagged with `type` (the `source_type`). A `control_plane` source delivers its decrypted value inline as `value`.
- Rules use `methods` here, versus `http_methods` in the REST API. Blank rule fields are omitted.
- The top-level `rules`, `mcp`, and `ingest_token` fields the proxy also understands are intentionally omitted; iron-control has no models for them. Rules are carried per secret instead.

## Console API

Everything the operator console SPA calls lives under `/api/v1/console`. These endpoints take the console session
cookie, or a sandbox-delegated user credential, and never an API key: use the
bearer resources above for machine callers, which the console API never
changes. Responses use the same [conventions](#conventions) and
[error envelope](#errors).

### Credentials and authorization

- **No API keys.** A request with an `Authorization` header gets
  `403` with `details.reason = "session_required"`, unless it is the
  sandbox-delegated credential described below; it never falls back to the
  cookie. No session gets `401` with `details.reason = "session_required"`.
- **Sandbox delegation.** A sandbox entitlement JWT from an active admin's
  Slack DM with the bot (see [Sandbox-delegated console access](#sandbox-delegated-console-access)) acts as that admin.
  It has no cookie, so it needs no `Origin`.
- **Origin.** Cookie-authenticated requests other than `GET`/`HEAD` must send
  an `Origin` exactly equal to the Console public origin. A missing, `null`, or
  cross-site `Origin` returns `403` with `details.reason = "csrf"`.
- **Account status.** A disabled account's session is cleared: `401` with
  `details.reason = "account_disabled"`, and the next `/login` page shows
  "Your account is disabled." A pending account gets `403` with
  `details.reason = "account_pending"`, except on `GET /api/v1/console/me` and
  `DELETE /api/v1/console/session`.
- **Authorization.** Endpoints are admin-only unless documented otherwise; a
  non-admin gets `403` with `details.reason = "admin_required"` (`"admin access
  required"`). Endpoints open to active users scope records to the caller
  unless the caller is an admin, and answer `404` (not `403`) for records the
  caller may not see.

### Session endpoints

| Method | Path | Access | Description |
|---|---|---|---|
| `GET` | `/api/v1/console/me` | session, including pending sessions | Caller identity and SPA navigation flags |
| `DELETE` | `/api/v1/console/session` | session, including pending sessions | Sign the console session out (`204`) |

`GET /api/v1/console/me` response (sent with `Cache-Control: no-store`):

```json
{
  "data": {
    "user": { "id": "usr_…", "email": "ops@example.com", "name": null, "status": "active", "admin": true },
    "auth_method": "session",
    "acting_admin": true,
    "features": { "api_clients": false, "password_login": true },
    "nav": {
      "control": true, "principals": true, "bots": true, "roles": true, "teams": true, "secrets": true,
      "credentials": true, "oauth_apps": true, "users": true, "api_clients": false,
      "settings": true, "workflows": true, "integrations": true, "skills": true,
      "scheduled_tasks": true
    }
  }
}
```

`auth_method` is `"session"` for a session cookie and `"sandbox"` for a sandbox-delegated caller; both name the same Console account. `nav.teams` enables the Teams and Roles navigation for Console admins and active team members.

### Console sign-in and OAuth pages

The login and pending pages, the [MCP OAuth consent](#mcp-oauth-consent) page,
and the broker OAuth result page ([consent flow](#oauth-consent-flow)) are
server-rendered with plain CSS and no JavaScript, because sign-in is a step of
the MCP OAuth flow. They are not API endpoints or SPA routes. Keep their URLs
and form contract stable for installed MCP clients and bookmarked links.

Every form post must send an `Origin` exactly equal to the Console public
origin; a missing, `null`, or cross-site `Origin` gets a `422` error page.
There is no CSRF token.

| Method | Path | Access | Description |
|---|---|---|---|
| `GET` | `/login` | public | Login page: SSO buttons, the password form, and the message for `?error=<code>` |
| `POST` | `/login` | public | Password sign-in (form post) |
| `POST` | `/logout` | session | Sign out (form post) |
| `GET` | `/pending` | pending session | Holding page for an account awaiting approval |

- `GET /login` shows a "Continue with <Provider>" link to
  `/auth/<provider>/start` per configured SSO provider and, unless
  `CENTAUR_CONSOLE_PASSWORD_LOGIN_ENABLED=false`, a form posting `email` and
  `password` to `/login`. An active session is redirected to `?return_to=`
  (when valid) or its landing page.
- `?return_to=` (the SPA sends the current page on a `401`) is remembered for
  the post-login redirect only when it is a same-origin path, query kept, with
  no scheme, host, `//`, backslashes, whitespace, or control characters; dot
  segments are resolved. Other values are ignored. Session-gated GET endpoints
  that bounce a signed-out browser to `/login` remember their path the same
  way.
- `POST /login` trims the email and matches it case-insensitively. Success
  issues a new session and redirects (`302`) to the remembered path or the
  landing page (`/console/principals` for admins, `/console/integrations`
  otherwise). A pending account is signed in and redirected to `/pending`.
  Failures re-render the page: `404` "Email and password sign in is
  disabled.", `422` "Invalid email or password.", `422` "Your account is
  disabled.".
- `POST /logout` (and `DELETE /api/v1/console/session`) clears the session; the
  former redirects to `/login`.
- `GET /pending` shows the signed-in email and a sign-out button. Active
  sessions are redirected to their landing page, signed-out browsers to
  `/login`.
- SSO failures (`/auth/<provider>/*`) and disabled accounts redirect to
  `/login?error=<code>`, which renders the matching message.

#### MCP OAuth consent

Server-rendered so installed MCP clients see exactly the protocol behaviour
they were built against.

Dynamic client registration (`POST /mcp/oauth/register`) accepts `https`
redirect URIs, loopback `http`, and native private-use schemes (`cursor://`,
`vscode://`, `chrome-extension://`, `com.example.app:/…`), and rejects
fragments, wildcards, and non-loopback `http`.

`GET /mcp/oauth/authorize` sends a signed-out browser to `/login` (which
returns here after sign-in), a pending account to `/pending`, and a disabled
one to `/login` with `"Your account is disabled."`. It then validates, in
order: the client, `response_type=code`, the registered `redirect_uri`, S256
PKCE (`code_challenge_method`, then `code_challenge`), scopes, and the
resource. Invalid requests redirect to the registered `redirect_uri` with
`error`, `error_description`, and `state`, or get a plain-text `400` when the
client or `redirect_uri` is not trusted. A valid request renders the consent
page.

The consent page posts a form to `POST /mcp/oauth/authorize` with the original
`response_type`, `client_id`,
`redirect_uri`, `scope`, `state`, `resource`, `code_challenge`,
`code_challenge_method`, and `decision`. It needs an active console session and
the Console `Origin`, and is validated again. `decision=approve` issues a
single-use code and redirects (`302`) to the `redirect_uri` with `code` and
`state`; any other decision redirects with `error=access_denied`.

### Console views of bearer resources

The console edits several bearer resources through console endpoints with the
same request bodies, validation, and responses as the bearer endpoint, plus
the additions listed here. The additions exist only under `/api/v1/console`.

| Console endpoints | Bearer resource | Console additions |
|---|---|---|
| `GET`/`POST`/`PUT`/`PATCH`/`DELETE` `/api/v1/console/{static,pg_dsn,gcp_auth,gcp_id_token}_secrets[/:id]` (show, create, update, destroy) | [Static](#static-secrets), [PG DSN](#pg-dsn-secrets), [GCP auth](#gcp-auth-secrets), [GCP ID token](#gcp-id-token-secrets) secrets | [Secret write semantics](#console-secret-writes) |
| `DELETE` `/api/v1/console/oauth_token_secrets/:id` (destroy) | [OAuth token secrets](#oauth-token-secrets) | Console destroy only (refused for sandbox-delegated callers) |
| `/api/v1/console/broker_credentials[/:id]` (index, show, create, update, destroy) | [Broker credentials](#broker-credentials) | [Broker credential fields](#console-broker-credentials) |
| `/api/v1/console/oauth_apps[/:id]` (index, show, create, update, destroy), plus `credentials`, `provider_details`, `presets/:provider` | [OAuth apps](#oauth-apps) | [OAuth app fields and actions](#console-oauth-apps) |
| `/api/v1/console/principals[/:id]` (index, show, create, update, destroy), `…/roles`, `…/grants`, `…/effective_grants`, `…/slack_channel_permissions` | [Principals](#principals), [role assignments](#role-assignments) | [Principal views and actions](#console-principals) |
| `/api/v1/console/roles[/:id]` (index, show, create, update, destroy), `…/grants`, `…/slack_channel_permissions`, `…/skills`, `…/bindings`, `…/history` | [Roles](#roles) | [Console roles](#console-roles) |
| `/api/v1/console/teams[/:id]` | — | [Teams](#teams) |
| `GET`/`POST`/`DELETE` `/api/v1/console/grants[/:id]`, `GET /api/v1/console/{principals,roles}/:id/grants` | [Grants](#grants) | Every grant payload adds `grantable` (below) |

Grant payloads in the console API add a summary of the secret, never its
sources or values:

```json
"grantable": { "kind": "static", "kind_label": "Static", "id": "ssr_...", "foreign_id": "github-token", "name": "GitHub token" }
```

#### Console secret writes

- A `PATCH` whose `control_plane` source omits `secret` (or sends it blank)
  keeps the stored value when the stored source is also `control_plane`, so
  the SPA saves other edits without reading the plaintext. `PUT` (full
  replace) and a write that switches a source to `control_plane` still
  require `secret`.
- A `422` for an invalid nested source or rule adds a path-style key for every
  nested error (`source.config`, `dsn.secret`, `keyfile.source_type`,
  `rules[0].cidr`, 0-based) next to the bearer API's keys:

  ```json
  { "error": { "message": "validation failed", "details": {
    "rules": ["is invalid"],
    "rules[0].base": ["host and cidr are mutually exclusive"]
  } } }
  ```

- An OID-addressed write clears an optional `foreign_id` on an explicit JSON
  `"foreign_id": null`; omitting it or sending a blank string keeps it, and a
  `foreign_id`-addressed write always keeps it. PG DSN secrets (where
  `foreign_id` is required) return `422` instead.

#### Console broker credentials

Responses add these read-only fields:

| Field | Notes |
|---|---|
| `oauth_app` | `{ id, slug, provider }` for the minting [OAuth app](#oauth-apps), or `null`. |
| `effective_client_id` | The client id the refresh loop uses: the OAuth app's for a flow-minted credential, otherwise `client_id`. |
| `has_client_secret`, `has_refresh_token`, `has_username`, `has_password`, `has_api_key` | Whether the credential stores that write-only value. The values themselves are never returned. |
| `static_secret` | `{ id, foreign_id, name }` for the grantable [static secret](#static-secrets) that wraps this credential, or `null`. |

On update, `token_endpoint_headers` still replaces the stored headers, but a
`null` value for an already stored header name keeps that header's stored
value (`422` for a new name), so the editor can keep, drop, or add headers
without re-entering values. `null` for the whole field clears the headers.

#### Console OAuth apps

Responses add these read-only fields:

| Field | Notes |
|---|---|
| `client_secret_set` | `true` when a client secret is stored. The secret itself is never returned. |
| `redirect_uri` | The callback URI to register with the provider: `<public URL>/oauth/<slug>/callback`. The public URL is `CENTAUR_CONSOLE_PUBLIC_URL` when set, otherwise the request's base URL. |
| `start_url` | The well-known consent link: `<public URL>/oauth/<slug>/start`. |
| `credentials_count` | How many broker credentials the app has minted. |

Console-only actions:

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET`  | `/api/v1/console/oauth_apps/:id/credentials` | The broker credentials the app minted, oldest first. `labels[k]=v` and pagination optional. Each row has `id`, `foreign_id`, `name`, `status`, `provider_email`, `external_user_key`, and `created_at`; token material is never included. `404` if the app is missing. |
| `GET`  | `/api/v1/console/oauth_apps/:id/provider_details` | Provider-specific details for a shared app's connected account (its oldest credential). Returns `data: { provider, credential, details }`, where `credential` is `null` for personal apps or when nothing is connected, else `{ id, provider_subject, static_secret_id }` (`static_secret_id` is the wrapping static secret, or `null`). `details` is fetched live from the provider (2-second timeouts) only while the credential is live with an unexpired access token, which is never refreshed for this. Only `mercator` returns details (`{ claimed, ... }`); any provider failure yields `{}`. |
| `POST` | `/api/v1/console/oauth_apps/presets/:provider` | Set up a preset (a provider preset such as `mercator`, or the standalone `runlayer` preset). If no app has the preset's slug, registers an OAuth client with the provider (RFC 7591) and creates the app. A preset with `inputs` (see [Integrations](#integrations)) reads them from `data`; `runlayer` takes `data: { resource_url }`, the tenant's exact `https://…/mcp` URL, and creates an owner-only, always-available `custom` app with the tenant's `/api/v1/oauth/{authorize,token,revoke}` endpoints. Returns `200` with `data: { id, slug, start_url }`; send the admin to `start_url` to connect the account. `404` for an unknown preset, `422` when a required input is missing or invalid, `409` when an existing app with the preset's slug has a different provider, shared or owner-only mode, or is disabled, and `502` when registration fails (no app is created). |

#### OAuth providers

`GET /api/v1/console/oauth_providers` (admin) lists the [supported providers](#supported-providers) in registry order; the first is the console form's default.

```json
{
  "data": [
    { "key": "google", "display_name": "Google", "presettable": false, "client_secret_required": false, "config_keys": [], "optional_config_keys": [] },
    { "key": "custom", "display_name": "Custom", "presettable": false, "client_secret_required": false,
      "config_keys": ["authorization_endpoint", "token_endpoint", "userinfo_endpoint", "revocation_endpoint", "resource"],
      "optional_config_keys": ["userinfo_endpoint", "revocation_endpoint"] }
  ]
}
```

`config_keys` lists the `provider_config` keys the provider takes. `presettable` is `true` when the provider can be set up with `POST /api/v1/console/oauth_apps/presets/:provider`. `client_secret_required` is `true` for providers that require a client secret (such as `zoom` with `client_secret_basic`).

#### Integrations

`GET /api/v1/console/integrations` (any active user) returns the OAuth apps the caller can connect and their connection state:

```json
{
  "data": {
    "apps": [
      {
        "id": "oap_...", "slug": "google", "provider": "google", "description": "Gmail",
        "shared": false, "always_available": false, "owner_only": false, "usage": "direct_messages",
        "start_url": "https://<iron-control>/oauth/google/start",
        "connection": { "id": "bcr_...", "status": "connected", "can_disconnect": true }
      }
    ],
    "presets": [
      { "provider": "mercator", "display_name": "Mercator", "description": "Shared with your agents.", "inputs": [] },
      { "provider": "runlayer", "display_name": "Runlayer", "description": "Your Runlayer tools and permissions.",
        "inputs": [{ "name": "resource_url", "label": "MCP URL", "type": "url", "placeholder": "https://<tenant>/mcp" }] }
    ],
    "ssh_key": { "configured": false }
  }
}
```

- `apps` lists enabled apps ordered by slug. Shared apps appear only for admins. The client id, client secret, scopes, and labels are never included.
- `usage` is `shared`, `always_available`, or `direct_messages` (the app is used only in the user's DMs with the bot).
- `connection` is `null` when the caller has no credential for the app, otherwise `status` is `connected` or `needs_reconnect` (dead, or missing a scope the app requires). The caller's credentials are those they minted while signed in plus any whose provider email matches their console email; for a shared app, any credential counts. A credential the caller disconnected does not count. The most recently updated match wins. `can_disconnect` is `true` only for a live connection to a personal app that the caller made while signed in.
- `owner_only` apps give each user their own connection, which serves only that user (see the `owner_only` field of [OAuth apps](#oauth-apps)).
- `presets` lists presets whose app does not exist yet (a provider preset is also hidden once any app uses its provider); empty for non-admins. `inputs` lists the values the admin enters to set one up.

`DELETE /api/v1/console/integrations/connections/:id` (any active user) disconnects one of the caller's own connections to a personal app, by credential OID. The tokens are cleared and the credential marked dead first, so proxy sync and token-broker stop using it; then, when the provider has a revocation endpoint (a `custom` app's `revocation_endpoint`), both tokens are revoked there (RFC 7009). Returns `200` with `data: { id, outcome }`, where `outcome` is `revoked`, `local_only` (no revocation endpoint), or `failed` (revocation failed; access in Agent K is still removed). `404` for a credential the caller did not make or of a shared app. Connecting again revives it.
- `ssh_key.configured` reports whether the caller saved a personal SSH key.

#### Console principals

| Method | Path | Notes |
|---|---|---|
| `GET` | `/api/v1/console/principals` | Paginated list of console principal payloads (below). `q` matches `name` or `foreign_id` case-insensitively; `sort=name` orders by `name` (unnamed last), then creation time (any other `sort` returns `400`). `labels[k]=v` optional. |
| `GET` | `/api/v1/console/principals/:id` | One console principal payload by OID. |
| `POST` | `/api/v1/console/principals` | Create, as the bearer `POST`. |
| `PUT`/`PATCH` | `/api/v1/console/principals/:id` | [Upsert](#upsert-put--patch), as the bearer endpoint (the SPA sends only the changed fields, e.g. sandbox access). |
| `DELETE` | `/api/v1/console/principals/:id` | Delete by OID. Removes direct grants, role assignments, Slack channel permissions, scheduled tasks, MCP OAuth codes and refresh tokens, and sync snapshots; assigned proxies are unassigned. Returns `204`. |
| `GET` | `/api/v1/console/principals/:id/effective_grants` | Paginated secrets the principal resolves to, directly or through roles (below). `q` matches secret `name` or `foreign_id` case-insensitively. |
| `GET`/`POST`/`DELETE` | `/api/v1/console/principals/:principal_id/roles[/:id]` | [Role assignments](#role-assignments). |
| `GET` | `/api/v1/console/principals/:principal_id/grants` | [Direct grants](#list-by-grantee), with `grantable`. |
| `PUT` | `/api/v1/console/principals/:id/slack_channel_permissions` | Replace the direct Slack channel permissions with `data.slack_channel_permissions`. DM rows (`D…`) are API-managed: stored DM rows are kept and submitted DM rows ignored. An unchanged submission writes nothing. Returns the stored rows. |
| `DELETE` | `/api/v1/console/principals/:id/slack_channel_permissions/:channel_id` | Delete one direct Slack channel permission. `204`; `404` if absent. |

The console principal payload is the bearer payload plus `kind`,
`slack_user_id`, `roles` (`[{ id, foreign_id, name }]`), and
`inherited_slack_channel_permissions` (merged from assigned roles).

`GET /api/v1/console/principals/:id/effective_grants` returns:

```json
{
  "data": [
    {
      "id": "ssr_...",
      "grant_key": "static_secret_id",
      "foreign_id": "github-token",
      "name": "GitHub token",
      "direct": true,
      "roles": [{ "id": "role_...", "foreign_id": "infra", "name": "Infra" }],
      "kind": "static"
    }
  ],
  "meta": { "page": 1, "limit": 50, "total": 1, "total_pages": 1 }
}
```

#### Console roles

Console role payloads include profile settings (`assign_by_default`, `description`, `harness`, `model`, `reasoning_effort`, `repos`) and an owning `team` summary (`id`, `slug`, `name`) or `null`; single-role responses also include linked `skills` and surface `bindings`. Active team members can read roles owned by their teams (out-of-scope reads return `404`); Console admins can read all roles and perform all writes (non-admin writes return `403` with `admin_required`).

| Method | Path | Access | Notes |
|---|---|---|---|
| `GET` | `/api/v1/console/roles` | Active user | List visible roles. Besides `labels[k]=v` and pagination: `q` matches `name` or `foreign_id` (case-insensitive substring), and `exclude_principal=<principal oid>` (admin) omits roles already assigned to that principal. |
| `GET` | `/api/v1/console/roles/:id` | Active user | Role details, settings, linked skills, surface bindings, and Slack channel permissions. |
| `POST` | `/api/v1/console/roles` | Admin | Create with optional `foreign_id`, `name`, `labels`, `team_id`, and settings (`description`, `harness`, `model`, `reasoning_effort`, `repos`). Returns `201`. |
| `PATCH` | `/api/v1/console/roles/:id` | Admin | Update supplied identity, labels, `team_id` (`null` clears ownership), or profile settings. A team-owned role cannot be assigned by default (`422`). |
| `DELETE` | `/api/v1/console/roles/:id` | Admin | Delete the role and its assignments and grants. Role-owned skills return to their authors. Deletion is recorded in retained role history. Returns `204`. |
| `GET` | `/api/v1/console/roles/:role_id/grants` | Active user | [Grants](#list-by-grantee) attached to the role, with `grantable`. |
| `PUT` | `/api/v1/console/roles/:id/slack_channel_permissions` | Admin | Replace the role's Slack channel permissions with `data.slack_channel_permissions`. Returns the stored rows. `422` if a row has no permission enabled. |
| `DELETE` | `/api/v1/console/roles/:id/slack_channel_permissions/:channel_id` | Admin | Delete one role Slack channel permission. `204`; `404` if absent. |
| `GET` | `/api/v1/console/roles/:id/skills/:skill_id` | Active user | Role-owned skill with its instructions. |
| `POST` | `/api/v1/console/roles/:id/skills` | Admin | Create and link a role-owned skill (`name`, `description`, `instructions`). Returns `201`. |
| `POST` | `/api/v1/console/roles/:id/skills/link` | Admin | Link an active `shared` catalog skill by `skill_id`. Returns the role with `201`. |
| `PATCH` | `/api/v1/console/roles/:id/skills/:skill_id` | Admin | Edit a role-owned skill. Pass `lock_version` to detect concurrent edits. |
| `DELETE` | `/api/v1/console/roles/:id/skills/:skill_id` | Admin | Unlink a catalog skill, or archive and remove a role-owned skill. Returns `204`. |
| `POST` | `/api/v1/console/roles/:id/bindings` | Admin | Bind a runtime surface by exactly one of `slack_channel_id` (binds the canonical `slack-channel-<channel_id>` principal, creating it if needed) or `principal_id` (`slack_channel`, `discord_channel`, `teams_conversation`, `linear_issue`). Returns the role with `201`. |
| `DELETE` | `/api/v1/console/roles/:id/bindings/:principal_id` | Admin | Remove the surface binding by principal OID. Returns `204`. |
| `GET` | `/api/v1/console/roles/:id/history` | Active user | Role revisions, newest first. |

### Teams

A team groups Console accounts for ownership and read access. Runtime role
assignments belong to principals independently of team membership. Active team
members can read their teams; Console admins can read every team and perform
all writes. Out-of-scope reads return `404`.

| Method | Path | Access | Response or request |
|---|---|---|---|
| `GET` | `/api/v1/console/teams` | Active user | List of visible teams. |
| `GET` | `/api/v1/console/teams/:id` | Active user | Team with member roster and role summaries. |
| `POST` | `/api/v1/console/teams` | Admin | Create from `name`, optional `slug`, and optional `description`. Returns `201`. |
| `PATCH` | `/api/v1/console/teams/:id` | Admin | Update `name`, `slug`, or `description`. Send `description: null` to clear it. |
| `DELETE` | `/api/v1/console/teams/:id` | Admin | Returns `204`. Returns `422` if roles still belong to the team. |
| `POST` | `/api/v1/console/teams/:id/members` | Admin | Add an active Console user by `email`. Repeating the request returns the existing membership with `201`. |
| `DELETE` | `/api/v1/console/teams/:id/members/:user_id` | Admin | Remove the team membership by Console user OID. Returns `204`. |

Teams have a `team_…` OID, `slug`, `name`, `description`, `member_count`,
`role_count`, `created_at`, and `updated_at`. Names are unique after trimming
and case folding. Slugs are unique and match `^[a-z0-9][a-z0-9-]{0,62}$`.
Creation derives an omitted slug from the name. Member entries include
`user_id`, `email`, `name`, and `added_at`. Each owned-role summary includes
`id`, `name`, `description`, `harness`, `model`, `reasoning_effort`,
`skill_count`, and `binding_count`.

### Secrets (all kinds)

Admin-only. `GET /api/v1/console/secrets`
lists grantable secrets of every kind in one paginated list, ordered by name
(case-insensitive) then creation time. It returns identifying metadata, source
backend labels, and the managing integration, never source references or values.

| Param | Notes |
|---|---|
| `q` | Matches `name` or `foreign_id` case-insensitively. |
| `kind` | One of `static`, `gcp_auth`, `gcp_id_token`, `aws_auth`, `oauth_token`, `pg_dsn`, `hmac`, `ssh_key`; anything else returns `400`. |
| `exclude_grantee` | `principal:<oid>` or `role:<oid>`; omits secrets granted directly to that grantee (a principal's role-inherited secrets stay listed). `404` for an unknown grantee; other values return `400`. |
| `page`, `limit` | Standard pagination. |

```json
{
  "data": [
    {
      "kind": "static", "kind_label": "Static", "id": "ssr_...", "foreign_id": "github-token",
      "name": "GitHub token", "grant_key": "static_secret_id", "description": null,
      "labels": {}, "source_types": ["Env"], "managed_by": null,
      "created_at": "...", "updated_at": "..."
    }
  ],
  "meta": { "page": 1, "limit": 50, "total": 1, "total_pages": 1 }
}
```

- `source_types`: distinct source backend labels (`Env`, `AWS-SM`, `AWS-SSM`,
  `1Password`, `1Password-Connect`, `Inline`, `Token-Broker`,
  `Workload-Identity`), never references.
- `managed_by`: for a static secret wrapping a broker credential minted by an
  OAuth flow, `{ "broker_credential_id": "bcr_...", "oauth_app_id": "oap_...", "oauth_app_slug": "google" }`;
  otherwise `null`.
- `grant_key`: the secret field to use when creating a [grant](#grants).

#### Secret detail (console view)

`GET /api/v1/console/secrets/:kind/:id` (`:kind` from the table above, `:id` the opaque
id) returns every list field plus:

| Field | Notes |
|---|---|
| `editable` | `true` for the kinds the console creates and edits (`static`, `gcp_auth`, `gcp_id_token`, `pg_dsn`). |
| `injection` | Where the resolved value goes, e.g. `"Authorization"`, `"?api_key"`, `"x-serverless-authorization: Bearer"`; `null` for PG DSN secrets. |
| `source_segments` | `[{ role, type, type_label, ref }]`: where the value is resolved from. `ref` is the reference within the backend (env var, secret id, 1Password ref, ...); an inline (`control_plane`) value is the literal `"inline"`, never the value. `role` names the credential field for OAuth token, HMAC, and AWS secrets. |
| `configuration` | `[{ label, value }]` display rows ("Injects into", "Credential profile", "Mode", "Scopes", "Session settings", ...); multi-value fields are newline-joined. |
| `signed_headers` | HMAC secrets: `[{ name, value }]` header templates; `null` for other kinds. |
| `rules` | The [request rules](#request-rules) for kinds that have them; `null` otherwise. |

An unknown kind or id is a `404`.

#### Role grants of a secret

Ordinary [grants](#grants) scoped to one secret, so a revoke cannot remove a
grant of a different secret or a direct principal grant.

| Method | Path | Notes |
|---|---|---|
| `GET` | `/api/v1/console/secrets/:kind/:secret_id/role_grants` | `{ data: [grant], assignable_roles: [role] }`. Grants are in creation order; `assignable_roles` are the roles not yet granted this secret. |
| `POST` | `/api/v1/console/secrets/:kind/:secret_id/role_grants` | Body `{ "data": { "role_id": "role_..." } }`. Grants at the default role priority. Returns `201`, or `200` with the existing grant when the role already has it. An unknown role is a `404`. |
| `DELETE` | `/api/v1/console/secrets/:kind/:secret_id/role_grants/:id` | Revoke. Returns `204`; `404` unless `:id` is a role grant of this secret. |

A grant object (a role is `{ id, foreign_id, name }`):

```json
{
  "id": "grant_...", "role_id": "role_...",
  "role": { "id": "role_...", "foreign_id": "infra", "name": "Infra" },
  "grantable": { "kind": "static", "kind_label": "Static", "id": "ssr_...", "foreign_id": "github-token", "name": "GitHub token" },
  "priority": 0, "created_at": "...", "updated_at": "..."
}
```

### Slack channels

`GET /api/v1/console/slack_channels` searches the Slack channel catalog for channel
pickers (admin-only, `Cache-Control: no-store`), returning
at most 20 active channels.

| Param | Notes |
|---|---|
| `q` | Name or channel ID fragment. |
| `exclude_owner` | `principal:<oid>` or `role:<oid>`; omits channels that owner already has a permission row for. Other values return `400`. |
| `ids[]` | Resolve these channel IDs (including archived channels) instead of searching. |

```json
{
  "data": [
    { "channel_id": "C0123456789", "name": "general", "private": false,
      "label": "#general", "description": "C0123456789 · Public" }
  ],
  "meta": { "catalog_error": null }
}
```

`meta.catalog_error` explains a missing bot token or a catalog that is still
loading.

### Users

Console operator accounts, addressed by `usr_…` oid. Admin-only.

| Method | Path | Notes |
|---|---|---|
| `GET` | `/api/v1/console/users` | Every user, unpaginated, admins first then by email. Each user carries `teams`, the teams they belong to (`id`, `slug`, `name`), ordered by name. Optional `status` (`pending`, `active`, `disabled`; anything else returns `400`). |
| `POST` | `/api/v1/console/users/:id/approve` | Activate a pending user and record the approver. |
| `POST` | `/api/v1/console/users/:id/disable` | Revoke access: revokes the user's MCP OAuth refresh tokens, stops their API keys, and signs out their console session on its next request. Your own account returns `422` (`"You can't disable your own account."`, `details.reason = "self"`). |
| `POST` | `/api/v1/console/users/:id/promote` | Make the user an admin; also activates the account. |
| `POST` | `/api/v1/console/users/:id/demote` | Remove admin; the user's API keys stop working while they are not an active admin (see [Authorization](#credentials-and-authorization)). Your own account returns `422` (`"You can't demote your own account."`, `details.reason = "self"`). |

Each action returns the updated user as `{ "data": user }`. List response:

```json
{
  "data": [
    {
      "id": "usr_…", "email": "ops@example.com", "name": "Ops", "status": "active",
      "admin": true, "current": true, "identity_providers": ["google"],
      "approved_at": null, "approved_by": null,
      "created_at": "…", "updated_at": "…"
    }
  ],
  "meta": { "total": 1 }
}
```

`current` marks the caller's own account. `identity_providers` lists the
distinct linked SSO providers, sorted (empty for password-only accounts).
`approved_by` is `{ "id", "email" }` or `null`.

### API clients

Machine callers of the api-rs session API, such as eval runners. Each client
runs sessions as one of its attached principals. Admin-only. While `CENTAUR_CONSOLE_API_CLIENTS_ENABLED` is off, every endpoint
returns `404` `{"error":{"message":"not found"}}` before authentication, so the
feature is not advertised. Clients are addressed by `acl_…` oid (the client
id), principal links by `aclp_…` oid.

```json
{
  "data": {
    "id": "acl_…", "name": "eval-runner", "scopes": ["sessions:read", "sessions:write"],
    "disabled": false, "disabled_at": null, "principals_count": 1,
    "principals": [
      { "id": "aclp_…", "default": true,
        "principal": { "id": "prn_…", "foreign_id": "evals", "name": "Evals", "kind": "user" } }
    ],
    "created_at": "…", "updated_at": "…"
  }
}
```

The client secret (`acs_…`) appears as `data.secret` **only** in the create and
`rotate_secret` responses, sent with `Cache-Control: no-store`. Only a digest is
stored, so it cannot be returned again.

| Method | Path | Notes |
|---|---|---|
| `GET` | `/api/v1/console/api_clients` | Every client, unpaginated, by creation order (`meta.total`). |
| `GET` | `/api/v1/console/api_clients/:id` | One client. |
| `POST` | `/api/v1/console/api_clients` | `{"data": {"name", "scopes": [...], "principal"}}`. `scopes` is a subset of `sessions:read` and `sessions:write`; blank entries are dropped and at least one is required. The optional `principal` (oid or foreign ID) is attached as the default; if it matches nothing, returns `422` with `details.base = ["No principal matches \"x\"."]` and creates nothing. Returns `201` with `secret`. |
| `PUT`/`PATCH` | `/api/v1/console/api_clients/:id` | Update `name` and/or `scopes`; omitted fields are kept. Never changes the secret. |
| `DELETE` | `/api/v1/console/api_clients/:id` | Delete the client and its principal links. Returns `204`. |
| `POST` | `/api/v1/console/api_clients/:id/rotate_secret` | Issue a new secret; the previous secret and its access tokens stop working immediately. Returns the client with `secret`. |
| `POST` | `/api/v1/console/api_clients/:id/disable` | Disable (idempotent). The client's access tokens stop working. |
| `POST` | `/api/v1/console/api_clients/:id/enable` | Re-enable. |
| `POST` | `/api/v1/console/api_clients/:id/principals` | `{"data": {"principal": "<oid or foreign ID>"}}`. Returns `201` with the link. The first link becomes the default; an already attached principal returns the existing link. No match returns `422` (`"No principal matches that OID or foreign ID."`). |
| `DELETE` | `/api/v1/console/api_clients/:id/principals/:link_id` | Detach; sessions already bound to that principal stop accepting turns. Returns `204`. |
| `POST` | `/api/v1/console/api_clients/:id/principals/:link_id/default` | Make this link the default principal. Returns the link. |

A `link_id` that belongs to another client returns `404`.

### System settings

Deployment-wide defaults for new control-plane records and the custom system
prompt for agent turns. Admin-only.

`GET /api/v1/console/system_settings`:

```json
{
  "data": {
    "default_sandbox_repo_cache": "all",
    "default_sandbox_observability_enabled": true,
    "default_sandbox_sessions_read_enabled": false,
    "default_sandbox_workflows_read_enabled": false,
    "default_sandbox_workflows_write_enabled": false,
    "default_role_ids": ["role_…"],
    "system_prompt": null,
    "roles": [{ "id": "role_…", "foreign_id": "infra", "name": "Infra", "assign_by_default": true, "team_id": null }],
    "updated_at": "…"
  }
}
```

`roles` lists every role (by name, then foreign ID), including `team_id` when
a team owns the role. New principals with no preassigned roles receive the
roles in `default_role_ids`.

`system_prompt` is the deployment's custom system prompt, or `null` when unset.
Only `nanocode` threads apply it so far: the brain adds it after its built-in
prompt. A thread keeps the prompt its first turn brought, so an edit applies to
new threads.

`PUT`/`PATCH /api/v1/console/system_settings` takes `{"data": {...}}` with any of the
`default_sandbox_*` fields (`default_sandbox_repo_cache` is `none`, `public`,
or `all`) and `default_role_ids`, a list of role oids that replaces the default
set (`[]` clears it; omitted keeps it), and `system_prompt`, stored trimmed
(`null` or a blank string clears it; at most 32 KiB). Invalid values, unknown
role oids, and team-owned roles in `default_role_ids` return `422` and change
nothing. The response matches `GET`.

#### Slack Connect workspaces

The allowlist of external Slack workspaces whose messages and actions Agent K
accepts. api-rs stores it, Slackbot reads it, and the console proxies it.

| Method | Path | Notes |
|---|---|---|
| `GET` | `/api/v1/console/system_settings/slack_external_teams` | `{"data": {"slack_external_team_ids": ["T0…"]}}`. Returns `503` if the Agent K API is unreachable. |
| `PUT` | `/api/v1/console/system_settings/slack_external_teams` | `{"data": {"slack_external_team_ids": [...]}}` replaces the whole list; the value may also be one string split on whitespace and commas. Returns the stored list. An Agent K API validation error (HTTP 400) returns `422` with its message; any other failure returns `503`. |

### Console scheduled tasks

Any active user. The bearer `GET /api/v1/scheduled_tasks/:id` execution-state lookup is separate (see [Scheduled Tasks](#scheduled-tasks)). Each endpoint is scoped to tasks the
caller authored: another user's task is a `404` for every caller, admins
included. Tasks owned by a Slack channel are managed from Slack and never
returned. Responses set `Cache-Control: no-store`.

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET` | `/api/v1/console/scheduled_tasks` | The caller's tasks, ordered by name. |
| `GET` | `/api/v1/console/scheduled_tasks/new` | Defaults for a new task: daily at 9:00 PT, enabled, delivered to the caller's Slack DM when one is linked. |
| `GET` | `/api/v1/console/scheduled_tasks/:id/edit` | One of the caller's tasks in the console shape below. |
| `POST` | `/api/v1/console/scheduled_tasks` | Create a task authored by the caller. Returns `201`. |
| `PUT`/`PATCH` | `/api/v1/console/scheduled_tasks/:id` | Update the fields sent; keep the rest. |
| `DELETE` | `/api/v1/console/scheduled_tasks/:id` | Returns `204`. |
| `POST` | `/api/v1/console/scheduled_tasks/:id/run` | Start an immediate run. Returns `202` with the task, `queued: true`, and the workflow `run_id`. A disabled task returns `422` with `details.reason=task_disabled` and `Enable the task before running it.`; a destination the author can no longer deliver to returns `422` with the reason, and `503` means the run could not be started. |
| `GET` | `/api/v1/console/scheduled_tasks/slack_channel_options` | Delivery channel search (`q`, at most 20): public channels plus private channels both the caller and the bot are in. `?task_id=` (when editing) must be one of the caller's tasks, else `404`. Same shape as `GET /api/v1/console/slack_channels`; `meta.catalog_error` can also be `Slack channel memberships are loading.` |

Write bodies take `data` with:

| Field | Notes |
|---|---|
| `name`, `prompt`, `enabled` | Same validation as the sandbox endpoints. |
| `schedule_preset` | `manual`, `daily`, `weekdays`, `mondays`, `fridays` (all at 9:00 PT), `custom`, or `cron` (uses `cron_expression` verbatim, in the grammar above). Omitted keeps the stored schedule. |
| `custom_days`, `custom_time` | For `custom`: weekday values `"1"`..`"6"` and `"0"` (Sunday), plus `"HH:MM"`. Missing days or time returns `422` on `cron_expression`. |
| `delivery_mode` | `dm` delivers to the author's linked Slack DM and ignores `delivery_channel`; `channel` uses `delivery_channel`. A destination the author's Slack permissions do not allow returns `422` on `delivery_channel`. |
| `harness`, `model`, `reasoning` | Same validation as the sandbox endpoints. `null` or an empty string uses the default; omitted keeps the stored value. |

```json
{
  "data": {
    "id": "tsk_...", "name": "Daily support summary", "prompt": "...",
    "author_id": "usr_...", "principal_id": null,
    "delivery_channel": "C0123456789", "delivery_mode": "channel", "delivery_name": "#support",
    "direct_message_user_id": "U0123456789",
    "cron_expression": "0 9 * * *", "timezone": "America/Los_Angeles",
    "schedule_preset": "daily", "schedule_label": "Daily at 9:00 PT",
    "custom_days": ["0", "1", "2", "3", "4", "5", "6"], "custom_time": "09:00",
    "enabled": true, "harness": null, "model": null, "reasoning": "high",
    "next_run_at": "...", "last_enqueued_at": null,
    "last_run_id": null, "last_run_at": null, "last_error": null,
    "created_at": "...", "updated_at": "..."
  }
}
```

`delivery_name` is the channel's catalog name, or "Direct message to you" for a
DM. `direct_message_user_id` is the caller's linked Slack user ID, or `null`.

### Workflows

The workflow dashboard over the api-rs workflow read-only views. Admin-only
(including force start). Schedules and run details come
from the workflows API and are best-effort. `:id` is the workflow key: the
workflow name, or the task name for older runs, and may contain dots. Missing
or unreadable workflow views return `503` with
`details.reason=workflow_database_unavailable`. Responses set
`Cache-Control: no-store`. Pages hold 50 rows; `meta` is
`{ page, limit, total, total_pages }`.

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET` | `/api/v1/console/workflows` | The latest run of each workflow (`?page=`): `workflow_key`, `label`, `task_name`, `status`, `queue_name`, `queue_label`, `attempts`, `max_attempts`, `started_at`, `created_at`, `finished_at`, and `queues[]` (`queue_name`, `queue_label`, `status`, `last_activity_at`, `run_count`). No run or task IDs. |
| `GET` | `/api/v1/console/workflows/:id` | The latest run's fields, plus `harness_type`, `engine_label`, `duration_label`, `run_count`, `status_counts[]` (`status`, `count`, in tab order), `queues[]`, `schedule` (`label`, `summary`, `timezone`, `enabled`, `source_path`, `source_url`; `null` when unknown), and `debug[]` (`label`, `value`, `run_id`: Input, Result, Failure, Last failure). Returns `404` when the workflow has no runs. |
| `GET` | `/api/v1/console/workflows/:id/runs` | Runs, filtered by `?status=` and `?queue=`, plus `run_id` and `task_id`. |
| `POST` | `/api/v1/console/workflows/:id/runs` | Force-start a run with the first registered schedule's input. Returns `201` `{ run_id, created: true }`, or `200` with `created: false` if a run with the same idempotency key is already queued. A workflows API error returns `502` with `details.reason=workflow_api_error`. |

Debug values can include run input and results, which is why the dashboard is
admin-only.

### Console skills

Any active user. Visibility matches the agent catalog:
every public skill plus the skills the caller owns, edits, or holds a read grant
on; any other skill is a `404`. Owners and editors can update content. Only the
owner can manage readers, editors, share, or archive; an admin can also make any public skill private
(moderation).

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET` | `/api/v1/console/skills` | List. `tab=directory` (default, active public skills) or `tab=mine` (skills the caller owns or edits, plus private skills it may read). Optional `q` does a full-text search within the tab. Ordered by `updated_at` desc. No pagination. |
| `GET` | `/api/v1/console/skills/:id` | Read a visible skill by `skl_...` OID. |
| `POST` | `/api/v1/console/skills` | Create from `data.name`, `data.description`, `data.instructions`, optional `data.listed_in_prompt` (default `false`), and optional `data.reader_ids` and `data.editor_ids` (user OIDs). New skills are public. Returns `201`. |
| `PUT`/`PATCH` | `/api/v1/console/skills/:id` | Update an owned or editable skill, including `data.listed_in_prompt` (omitted keeps it). Send `data.lock_version` from the last read; a stale version returns `409` with `details.reason = "stale"`. For owners, `data.reader_ids` and `data.editor_ids` replace the reader and editor lists (ignored for editors; omitted keeps them). |
| `DELETE` | `/api/v1/console/skills/:id` | Archive an owned skill. Returns `204`. The name becomes reusable. |
| `POST` | `/api/v1/console/skills/:id/share` | Make an owned skill public. |
| `POST` | `/api/v1/console/skills/:id/unshare` | Make an owned skill private. An admin can do this to any public skill. |
| `GET` | `/api/v1/console/skills/editor_candidates` | Active users other than the caller, ordered by email: `{id, name, email}`. Optional `q` filters by name or email. |

List rows contain `id`, `name`, `description`, `visibility` (`private` or `shared`), `listed_in_prompt`, `author`, `owner` (`{id, name, email}`), `updated_at`, and `viewer.owner`. A single skill adds:

- `instructions`: the raw Markdown.
- `content_html`: the instructions rendered as a sanitized GitHub-flavoured subset. Every source character is HTML-escaped, only `http(s)` links are kept, and only the tags `a blockquote br code del div em h1-h4 li ol p pre strong table tbody td th thead tr ul` and the attributes `class href rel target` survive.
- `lock_version`, `checksum`, and `created_at`.
- `editors`: active editors, ordered by email.
- `readers`: active readers, ordered by email; only in the owner's response.
- `viewer`: `{owner, can_edit, can_manage, can_unshare}`.

Validation failures return `422` with per-field `details` (`name`, `description`, `instructions`, `editors`, `readers`), e.g. `readers: ["include an unavailable user"]` for an unknown, inactive, or owner OID.

### Personal SSH key

`/api/v1/console/me/ssh_key` manages the **caller's own** personal SSH key (an `SshKeySecret` owned by the caller); with no ID in the path, nobody can reach another user's key. Any active user. Every response sets `Cache-Control: no-store`. The private key is write-only and appears in no response, including validation errors.

| Method | Path | Notes |
| ------ | ---- | ----- |
| `GET` | `/api/v1/console/me/ssh_key` | The caller's key. If none is saved, returns `saved: false` with the default name `My SSH key` and null key fields. |
| `PUT`/`PATCH` | `/api/v1/console/me/ssh_key` | Save `data.name` and `data.private_key`; a blank or omitted `private_key` keeps the stored key. On success the key is granted to the caller's own principals (their Console principal, plus their Slack DM principal when a verified Slack identity is linked); saving again repairs missing grants. `422` returns `details.name` and `details.private_key`. |
| `DELETE` | `/api/v1/console/me/ssh_key` | Delete the key and every grant of it. Returns `204`, even when nothing was saved. |
| `POST` | `/api/v1/console/me/ssh_key/validate` | Check `data.private_key` without saving. `200` returns `{valid: true, message, fingerprint}`; `422` returns `error.message` with `details.valid = false`. |

The key object has `id`, `saved`, `name`, `has_private_key`, `fingerprint` (SHA256), `public_key` (OpenSSH `type base64`), `created_at`, `updated_at`, and `grants` (`{id, grantee_type: "role"|"principal", grantee_id, label, principal_kind}`).

Admins see personal keys as ordinary `ssh_key` secrets in [`GET /api/v1/console/secrets`](#secrets-all-kinds) and can grant them elsewhere.
