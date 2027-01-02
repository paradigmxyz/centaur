# Hand image

`services/hand` builds the slim image a Centaur hand runs: a Linux box with a
shell, Git, GitHub CLI, and `centaur-hand`, which serves nanocode's Codex
workspace tools (`exec_command`, `write_stdin`, `apply_patch`, `job_*`) over
HTTP. Code Mode cells call them as `tools.hand.<name>(...)`. It is not the
sandbox image and has no harness, session state, repo cache, or credentials of
its own.

## HTTP API

| Route | Auth | Answer |
|---|---|---|
| `POST /tools/{name}` on `:7070` | `Authorization: Bearer <hand token>` | The tool's answer for its JSON input (at most 4 MiB): `{success, output}`, and for `exec_command` and `write_stdin` also `exit_code` once the command exits or a numeric `session_id` while it runs; `404` for an unknown tool, `400` for bad JSON |
| `GET /files?path=<path>` on `:7070` | `Authorization: Bearer <hand token>` | Streams a regular file from the workspace as `application/octet-stream` with `Content-Length`; `404` if missing, `403` on symlink escape, `400` for invalid path or non-regular file |
| `PUT /files?path=<path>` on `:7070` | `Authorization: Bearer <hand token>` | Streams an upload (at most 100 MiB) atomically into the workspace and returns `{path, bytes}`; `413` if oversized, `403` on symlink escape, `400` for invalid path or directory target |
| `GET /healthz` on `:7071` | none | `ok`, once the tool server is serving |

Process state (`exec_command` sessions polled by `write_stdin`) lives in the
daemon across calls and turns. Calls run concurrently; a client that
disconnects mid-call stops that call and the process it started.

## Environment

| Variable | Default | Meaning |
|---|---|---|
| `CENTAUR_HAND_LISTEN` | `0.0.0.0:7070` | Tool server address. |
| `CENTAUR_HAND_HEALTH_LISTEN` | `0.0.0.0:7071` | Readiness address. |
| `CENTAUR_HAND_TOKEN_FILE` | `/var/run/centaur-hand/token` | The per-hand bearer, read once and never logged. The daemon refuses to start without it. |
| `CENTAUR_HAND_WORKSPACE` | `/home/agent/workspace` | Where tools run. |
| `CENTAUR_HAND_EGRESS_PROXY` | _(unset)_ | Shared multi-tenant `iron-proxy` URL; enables the built-in loopback proxy forwarder. |
| `CENTAUR_HAND_PROXY_LISTEN` | `127.0.0.1:8080` | Loopback address for the built-in HTTP proxy forwarder. |

Everything else comes from the pod spec, `hands.extraEnv` included. When
`/etc/centaur-hand/ca.crt` is mounted, `/entrypoint.sh` points
`SSL_CERT_FILE` and the usual client variables at the image's roots plus that
certificate.

The image sets `NO_COLOR=1` and `PY_COLORS=0` so tool output carries no color
escapes. Git has no identity: set `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`,
`GIT_COMMITTER_NAME`, and `GIT_COMMITTER_EMAIL` in `hands.extraEnv` or a
derived image so the hand's commits are attributed the way you want.

Git rewrites GitHub SSH URLs to HTTPS and uses `gh auth git-credential`. For
private clones, pushes, and `gh`, set `GITHUB_TOKEN` in `hands.extraEnv` to the
principal's iron-proxy replace placeholder (by convention the literal
`GITHUB_TOKEN`, never a real token); the shared multi-tenant `iron-proxy` swaps
it on the wire.

## Extending the image

Deployments build their own hand image with the toolchains their repositories
need, and describe them in `~/AGENTS.md`, which the model reads after checkout.
The base image's `~/AGENTS.md` describes the base; append a section for what
you add:

```dockerfile
FROM centaur-hand:latest

USER root
RUN apt-get update \
    && apt-get install -y --no-install-recommends python3 python3-venv \
    && rm -rf /var/lib/apt/lists/* \
    && curl -fsSL https://github.com/astral-sh/uv/releases/latest/download/uv-x86_64-unknown-linux-gnu.tar.gz \
       | tar -xz --strip-components=1 -C /usr/local/bin uv-x86_64-unknown-linux-gnu/uv
USER agent
RUN printf '%s\n' '' '## Python' \
    '- Python 3.12 and uv are installed. Use `uv venv` and `uv pip install`; system pip refuses installs.' \
    >> /home/agent/AGENTS.md
```

Keep the full entrypoint, `["/usr/bin/tini", "--", "/entrypoint.sh"]`, and the
`agent` user at uid/gid 1001. Add runtimes, CLIs, and libraries; never
per-lease files or secrets.

## Running locally

```bash
just _build-hand
install -d -m 0700 /tmp/hand-token
printf 'dev-token\n' > /tmp/hand-token/token
docker run --rm -p 7070:7070 -p 7071:7071 \
  -v /tmp/hand-token/token:/var/run/centaur-hand/token:ro \
  centaur-hand:latest
curl -fsS -H 'Authorization: Bearer dev-token' \
  -d '{"cmd": "uname -a"}' http://127.0.0.1:7070/tools/exec_command
```
