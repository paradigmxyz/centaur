# Hand image

`services/hand` builds the slim image a Centaur hand runs: a Linux box with a
shell, Git, GitHub CLI, and `centaur-hand`, which serves nanocode's Codex
workspace tools (`exec_command`, `write_stdin`, `apply_patch`, job tools, etc.)
over HTTP. It is not the sandbox image and has no harness, session state, repo
cache, or credentials of its own.

Derived images are the intended extension point: add the tools your principal
needs with `FROM centaur-hand:latest`, keep the full tini entrypoint
`["/usr/bin/tini","--","/entrypoint.sh"]`, and keep the `agent` user at
uid/gid 1001. A hand writes only inside its workspace and `$HOME`.

## HTTP API

All routes on `CENTAUR_HAND_LISTEN` (`:7070`) require
`Authorization: Bearer <token>` matching the token file (constant-time
comparison):

- `GET /tools` -> `[{name, description, input_schema}]`
- `POST /tools/{name}` (JSON body, capped at 4 MiB) -> `{success: bool, output: string}`. Unknown tool returns `404`; invalid JSON returns `400`.

Process state (`exec_command` sessions polled by `write_stdin`) lives in the
daemon across calls and turns. Concurrent requests execute concurrently; if a
client disconnects mid-call, the daemon aborts that call's task and terminates
only the foreground process started by that call.

`GET /healthz` on `CENTAUR_HAND_HEALTH_LISTEN` (`:7071`) is unauthenticated and
binds only once the tool server is serving.

## Environment contract

`centaur-hand` reads these variables (long flags of the same names also work):

| Variable | Default | Meaning |
|---|---|---|
| `CENTAUR_HAND_LISTEN` | `0.0.0.0:7070` | Tool HTTP server address. |
| `CENTAUR_HAND_HEALTH_LISTEN` | `0.0.0.0:7071` | `GET /healthz`; 200 once the hand is serving. |
| `CENTAUR_HAND_TOKEN_FILE` | `/var/run/centaur-hand/token` | Per-hand bearer token. The daemon refuses to start if it is missing or empty. |
| `CENTAUR_HAND_WORKSPACE` | `/home/agent/workspace` | Tool root: shell commands, patches, and clones start here. |

The token file is the lease credential. It is read once at startup and never
logged. Do not pass it as an argument or bake it into an image.

The hand's runtime environment comes from the pod spec (`hands.extraEnv`);
there is no per-lease `env.sh`. `api-rs` rejects `hands.extraEnv` entries that
attempt to override reserved daemon or proxy variables (`CENTAUR_HAND_*`,
`HTTP_PROXY`, `HTTPS_PROXY`, `http_proxy`, `https_proxy`, `NO_PROXY`,
`no_proxy`, `HOME`).

`/entrypoint.sh` prepares the runtime before starting `centaur-hand`:

- when `/etc/centaur-hand/ca.crt` exists, it writes a combined bundle to
  `$HOME/.centaur/ca-certificates.crt` and exports `SSL_CERT_FILE`,
  `REQUESTS_CA_BUNDLE`, `NODE_EXTRA_CA_CERTS`, `GIT_SSL_CAINFO`, and
  `CURL_CA_BUNDLE` to it. A hand runs as uid 1001, so it cannot edit the system
  trust store.

The image also configures Git in `/etc/gitconfig` to rewrite GitHub SSH URLs to
HTTPS and to use `gh auth git-credential`. For private GitHub clones/pushes or
authenticated `gh` commands to work through the hand's `iron-proxy` sidecar,
set `GITHUB_TOKEN` in `hands.extraEnv` to the principal's `iron-proxy` replace
secret placeholder (`replace_config.proxy_value`, by convention the literal
string `"GITHUB_TOKEN"` — never a real token). `gh` and `gh auth git-credential`
send that placeholder in the `Authorization` header, and the pod's `iron-proxy`
sidecar swaps it on the wire with the leased principal's real GitHub
credential. The image itself never contains a real secret.

## Extending the image

```dockerfile
FROM centaur-hand:latest

USER root
RUN apt-get update \
    && apt-get install -y --no-install-recommends postgresql-client \
    && rm -rf /var/lib/apt/lists/*
USER agent

# Optional: additional CA certificates belong in the documented mount, not in
# the image, so one image works for every hand lease.
```

Keep the base image's full entrypoint (`/usr/bin/tini -- /entrypoint.sh`) and
uid/gid 1001 so the token file and writable trust bundle keep working. Tini is
PID 1 and forwards signals to `/entrypoint.sh` and `centaur-hand`; replacing it
with only `/entrypoint.sh` drops that signal handling. Add language runtimes,
CLIs, or libraries in a derived image; do not add per-lease files or secrets.

## Building and running locally

From the repository root:

```bash
just _build-hand
install -d -m 0700 /tmp/hand-token
printf 'dev-token\n' > /tmp/hand-token/token
docker run --rm -p 7070:7070 -p 7071:7071 \
  -v /tmp/hand-token/token:/var/run/centaur-hand/token:ro \
  centaur-hand:latest
curl -fsS http://127.0.0.1:7071/healthz
curl -fsS -H 'Authorization: Bearer dev-token' http://127.0.0.1:7070/tools
```

The hand serves one bearer; checkout verifies it and Code Mode cells present it
when calling tools on the hand. The pod is deleted when the lease ends.
