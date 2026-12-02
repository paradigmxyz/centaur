# syntax=docker/dockerfile:1.7

FROM ubuntu:24.04 AS toolchain

ENV PYTHONDONTWRITEBYTECODE=1

# Bump this pin to refresh the trust store even when the base image is cached.
ARG CA_CERTIFICATES_VERSION=20260816ubuntu0.24.04.2

# ── System packages (cached unless base image or package pins change) ─────────
RUN --mount=type=cache,id=sandbox-apt-cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,id=sandbox-apt-lib,target=/var/lib/apt,sharing=locked \
    printf '%s\n' "Acquire::Retries \"5\";" "Acquire::http::Timeout \"30\";" "Acquire::https::Timeout \"30\";" > /etc/apt/apt.conf.d/80-network-retries \
    && apt-get update && apt-get install -y --no-install-recommends \
    openssh-client git curl wget ca-certificates=${CA_CERTIFICATES_VERSION} gnupg lsb-release sudo \
    build-essential pkg-config cmake ninja-build \
    ffmpeg ghostscript dvisvgm file \
    libssl-dev libclang-dev protobuf-compiler \
    libcairo2-dev libpango1.0-dev \
    ripgrep fd-find jq tree tmux unzip xz-utils gettext-base vim \
    postgresql-client libpq-dev \
    python3 python3-pip python3-venv python3-dev python3-yaml \
    texlive texlive-latex-base texlive-latex-extra \
    texlive-latex-recommended texlive-fonts-recommended \
    texlive-plain-generic texlive-science tipa cm-super \
    procps htop \
    && ln -sf /usr/bin/fdfind /usr/local/bin/fd \
    && rm -rf /usr/share/doc /usr/share/man /usr/share/info

# reth's default JIT build uses revmc, which depends on llvm-sys 221.
RUN --mount=type=cache,id=sandbox-apt-cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,id=sandbox-apt-lib,target=/var/lib/apt,sharing=locked \
    curl -fsSL https://apt.llvm.org/llvm-snapshot.gpg.key \
      | gpg --dearmor -o /usr/share/keyrings/llvm-snapshot.gpg \
    && echo "deb [signed-by=/usr/share/keyrings/llvm-snapshot.gpg] https://apt.llvm.org/noble/ llvm-toolchain-noble-22 main" \
      | tee /etc/apt/sources.list.d/llvm-22.list > /dev/null \
    && apt-get update && apt-get install -y --no-install-recommends \
      clang-22 lld-22 llvm-22-dev libclang-22-dev libpolly-22-dev \
    && rm -rf /usr/share/doc /usr/share/man /usr/share/info

ENV LLVM_SYS_221_PREFIX=/usr/lib/llvm-22
ENV LIBCLANG_PATH=/usr/lib/llvm-22/lib

# ── Python deps ──────────────────────────────────────────────────────────────
RUN --mount=type=cache,target=/root/.cache/pip,sharing=locked \
    pip3 install --break-system-packages --no-compile --ignore-installed "packaging>=24.2.0" \
    && pip3 install --break-system-packages --no-compile \
    python-docx==1.2.0 lxml==6.1.3 docx-revisions==0.1.5 \
    matplotlib==3.11.2 numpy==2.5.5 pandas==3.1.1 \
    python-pptx==1.0.2 openpyxl==3.1.5 PyMuPDF==1.28.2 mammoth==1.13.0 \
    faster-whisper \
    asyncpg==0.32.0 \
    boto3>=1.40.0 \
    google-api-python-client>=2.100.0 \
    google-auth-httplib2>=0.2.0 \
    google-auth-oauthlib>=1.2.0 \
    "google-cloud-bigquery>=3.25.0" \
    feedparser>=6.0.0 \
    httplib2>=0.20.0 \
    httpx>=0.28.0 \
    "openai>=2.53.0" \
    "psycopg[binary]>=3.2.0" \
    "githubkit>=0.16.1" \
    pysocks>=1.7.1 \
    rich>=13.0.0 \
    slack-sdk==3.47.0 \
    tomli-w==1.2.0 \
    && find /usr/local/lib/python3.12 /usr/lib/python3 -type d -name __pycache__ -prune -exec rm -rf '{}' +

# ── GitHub CLI + Node.js 24 (LTS) + Docker CLI + Google Cloud CLI (cached) ──
ARG NODE_VERSION=24.22.3
RUN --mount=type=cache,id=sandbox-apt-cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,id=sandbox-apt-lib,target=/var/lib/apt,sharing=locked \
    curl -fsSL https://cli.github.com/packages/githubcli-archive-keyring.gpg \
      | dd of=/usr/share/keyrings/githubcli-archive-keyring.gpg \
    && echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main" \
      | tee /etc/apt/sources.list.d/github-cli.list > /dev/null \
    && curl -fsSL https://deb.nodesource.com/setup_24.x | bash - \
    && curl -fsSL https://download.docker.com/linux/ubuntu/gpg \
      | gpg --dearmor -o /usr/share/keyrings/docker-archive-keyring.gpg \
    && echo "deb [arch=$(dpkg --print-architecture) signed-by=/usr/share/keyrings/docker-archive-keyring.gpg] https://download.docker.com/linux/ubuntu $(lsb_release -cs) stable" \
      | tee /etc/apt/sources.list.d/docker.list > /dev/null \
    && curl -fsSL https://packages.cloud.google.com/apt/doc/apt-key.gpg \
      | gpg --dearmor -o /usr/share/keyrings/cloud.google.gpg \
    && echo "deb [signed-by=/usr/share/keyrings/cloud.google.gpg] https://packages.cloud.google.com/apt cloud-sdk main" \
      | tee /etc/apt/sources.list.d/google-cloud-sdk.list > /dev/null \
    && apt-get update && apt-get install -y --no-install-recommends gh "nodejs=${NODE_VERSION}-1nodesource1" docker-ce-cli google-cloud-cli \
    && node --version | grep -Fx "v${NODE_VERSION}" \
    && gcloud --version >/dev/null \
    && bq version >/dev/null \
    && rm -rf /usr/share/doc /usr/share/man /usr/share/info

# ── Non-root agent user ─────────────────────────────────────────────────────
RUN useradd -m -s /bin/bash -u 1001 agent \
    && echo "agent ALL=(ALL) NOPASSWD:ALL" >> /etc/sudoers.d/agent

ARG CLAUDE_CODE_VERSION=2.1.327
# Bumping CODEX_VERSION: refresh services/sandbox/codex-base-instructions.md
# from openai/codex rust-v<version>/codex-rs/models-manager/prompt.md.
ARG CODEX_VERSION=0.171.0
ARG PI_CODING_AGENT_VERSION=1.6.0
# Hermes Agent (NousResearch) — pinned by commit SHA per the dependency policy.
ARG HERMES_AGENT_REF=e5e2fb8b2dbe1cae85aa5ad6ce45aef376016e43
ARG NUSHELL_VERSION=0.117.0
ARG KUBECTL_VERSION=v1.37.2
ARG KACHE_VERSION=v0.28.1
# Bootstrap pnpm for agents working in JS monorepos. The exact baked version
# doesn't constrain repos: when a repo's `packageManager` field declares a
# different version, pnpm downloads and runs that one (v11 `pmOnFail=download`
# default; `manage-package-manager-versions` in v10) over the same registry
# egress a dependency install already needs.
ARG PNPM_VERSION=11.28.13

# ── kubectl ──────────────────────────────────────────────────────────────────
RUN set -eux; \
    kubectl_arch="$(case "$(dpkg --print-architecture)" in \
      amd64) echo amd64 ;; \
      arm64) echo arm64 ;; \
      *) echo unsupported-architecture >&2; exit 1 ;; \
    esac)"; \
    curl -fsSL \
      "https://dl.k8s.io/release/${KUBECTL_VERSION}/bin/linux/${kubectl_arch}/kubectl" \
      -o /usr/local/bin/kubectl; \
    chmod +x /usr/local/bin/kubectl; \
    kubectl version --client=true | grep -F "${KUBECTL_VERSION#v}"

# ── AWS CLI v2 ─────────────────────────────────────────────────────────────
RUN set -eux; \
    aws_arch="$(case "$(dpkg --print-architecture)" in \
      amd64) echo x86_64 ;; \
      arm64) echo aarch64 ;; \
      *) echo unsupported-architecture >&2; exit 1 ;; \
    esac)"; \
    curl -fsSL "https://awscli.amazonaws.com/awscli-exe-linux-${aws_arch}.zip" -o /tmp/awscliv2.zip; \
    unzip -q /tmp/awscliv2.zip -d /tmp; \
    /tmp/aws/install; \
    rm -rf /tmp/awscliv2.zip /tmp/aws; \
    aws --version

# ── Nushell ─────────────────────────────────────────────────────────────────
RUN set -eux; \
    nu_arch="$(case "$(dpkg --print-architecture)" in \
      amd64) echo x86_64 ;; \
      arm64) echo aarch64 ;; \
      *) echo unsupported-architecture >&2; exit 1 ;; \
    esac)"; \
    curl -fsSL --retry 5 --retry-delay 2 --retry-all-errors \
      "https://github.com/nushell/nushell/releases/download/${NUSHELL_VERSION}/nu-${NUSHELL_VERSION}-${nu_arch}-unknown-linux-gnu.tar.gz" \
      -o /tmp/nu.tar.gz; \
    mkdir -p /tmp/nu; \
    tar -xzf /tmp/nu.tar.gz -C /tmp/nu --strip-components=1; \
    install -m 0755 /tmp/nu/nu /usr/local/bin/nu; \
    rm -rf /tmp/nu /tmp/nu.tar.gz; \
    nu --version | grep -F "${NUSHELL_VERSION}"

# ── Global npm CLIs (root) ──────────────────────────────────────────────────
RUN --mount=type=cache,target=/root/.npm,sharing=locked \
    npm install -g --prefer-online --force \
      "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" \
      "@openai/codex@${CODEX_VERSION}" \
      "@earendil-works/pi-coding-agent@${PI_CODING_AGENT_VERSION}" \
      "pnpm@${PNPM_VERSION}" \
      agent-browser@0.43.0 \
    && find /usr/lib/node_modules -type f \( -name '*.map' -o -name '*.tsbuildinfo' \) -delete \
    && claude --version | grep -F "${CLAUDE_CODE_VERSION}" \
    && codex --version | grep -F "${CODEX_VERSION}" \
    && pi --version | grep -Fx "${PI_CODING_AGENT_VERSION}" \
    && pnpm --version | grep -F "${PNPM_VERSION}"
# Keep every pi run, the harness's and the agent's own, from phoning home.
ENV PI_TELEMETRY=0 \
    PI_SKIP_VERSION_CHECK=1

# ── Hermes Agent (own venv; exposes `hermes` + the tui_gateway module) ───────
# The hermes harness drives `python -m tui_gateway.entry` (see
# crates/harness-server/src/hermes.rs). HERMES_PYTHON points the harness at
# this venv's interpreter; the `hermes` shim serves cron ticks + CLI use.
# Hermes intentionally rejects wheel builds because its runtime assets depend
# on the source-checkout layout, so install the pinned checkout editable.
RUN git init /opt/hermes-agent \
    && git -C /opt/hermes-agent remote add origin https://github.com/NousResearch/hermes-agent.git \
    && git -C /opt/hermes-agent fetch --depth 1 origin "${HERMES_AGENT_REF}" \
    && git -C /opt/hermes-agent checkout --detach FETCH_HEAD \
    && python3 -m venv /opt/hermes \
    && /opt/hermes/bin/pip install --no-cache-dir --editable /opt/hermes-agent \
    && rm -rf /opt/hermes-agent/.git \
    && ln -s /opt/hermes/bin/hermes /usr/local/bin/hermes \
    && hermes version
ENV HERMES_PYTHON=/opt/hermes/bin/python3

# ── agent-browser system deps (must run as root before USER agent) ───────────
# Chrome for Testing doesn't provide Linux ARM64 builds; fall back to system chromium
RUN --mount=type=cache,id=sandbox-apt-cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,id=sandbox-apt-lib,target=/var/lib/apt,sharing=locked \
    if [ "$(dpkg --print-architecture)" = "amd64" ]; then \
      apt-get update && apt-get install -y --no-install-recommends \
        libxcb-shm0 libx11-xcb1 libx11-6 libxcb1 libxext6 libxrandr2 \
        libxcomposite1 libxcursor1 libxdamage1 libxfixes3 libxi6 \
        libgtk-3-0t64 libpangocairo-1.0-0 libpango-1.0-0 libatk1.0-0t64 \
        libcairo-gobject2 libcairo2 libgdk-pixbuf-2.0-0 libxrender1 \
        libasound2t64 libfreetype6 libfontconfig1 libdbus-1-3 libnss3 \
        libnspr4 libatk-bridge2.0-0t64 libdrm2 libxkbcommon0 \
        libatspi2.0-0t64 libcups2t64 libxshmfence1 libgbm1 \
        fonts-noto-color-emoji fonts-noto-cjk fonts-freefont-ttf; \
    else \
      echo "Skipping browser install: Chrome for Testing does not publish Linux ARM64 builds"; \
    fi

USER agent
WORKDIR /home/agent

ENV PATH="/home/agent/.cargo/bin:/home/agent/.local/bin:/home/agent/.foundry/bin:/home/agent/.bun/bin:${PATH}"

ARG FOUNDRY_VERSION=v1.9.0
ARG AMP_CLI_VERSION=0.0.1794945632-gf6a800
ARG MANIM_VERSION=0.22.1
ARG BUN_VERSION=bun-v1.4.4
ARG OMP_VERSION=19.1.1

# ── Agent-scoped toolchains ─────────────────────────────────────────────────
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain nightly --component rustfmt --component clippy \
    && rustup toolchain install stable --profile minimal \
    && rustc --version \
    && cargo --version \
    && cargo +stable --version \
    && cargo +nightly fmt --version \
    && cargo +nightly clippy --version \
    && rm -rf "$HOME/.rustup/toolchains"/*/share/doc "$HOME/.rustup/toolchains"/*/share/man
RUN --mount=type=cache,target=/home/agent/.cargo/registry,uid=1001,gid=1001,sharing=locked \
    --mount=type=cache,target=/home/agent/.cargo/git,uid=1001,gid=1001,sharing=locked \
    --mount=type=cache,target=/home/agent/.cache/kache-install-target,uid=1001,gid=1001,sharing=locked \
    CARGO_TARGET_DIR=/home/agent/.cache/kache-install-target \
    cargo install --git https://github.com/kunobi-ninja/kache --tag "${KACHE_VERSION}" --locked kache \
    && kache --version
RUN curl -LsSf https://astral.sh/uv/install.sh | sh
RUN curl -fsSL https://bun.sh/install | bash -s "${BUN_VERSION}"
# Optional and peer dependencies are OMP's local-model features (onnxruntime,
# transformers, speech), off by default and about 600 MB. Omitting them also
# omits pi-natives' platform addon, so that is installed explicitly. Bun still
# downloads them into its cache, which is dropped; the install keeps its files.
RUN set -eux; \
    omp_platform="$(case "$(dpkg --print-architecture)" in \
      amd64) echo linux-x64 ;; \
      arm64) echo linux-arm64 ;; \
      *) echo unsupported-architecture >&2; exit 1 ;; \
    esac)"; \
    bun install -g --omit=optional --omit=peer \
      "@oh-my-pi/pi-coding-agent@${OMP_VERSION}" \
      "@oh-my-pi/pi-natives-${omp_platform}@${OMP_VERSION}"; \
    rm -rf "$HOME/.bun/install/cache"; \
    omp --version | grep -Fx "omp/${OMP_VERSION}"
RUN --mount=type=cache,target=/home/agent/.cache/uv,uid=1001,gid=1001,sharing=locked \
    uv tool install "manim==${MANIM_VERSION}" \
    && manim --version
RUN curl -L https://foundry.paradigm.xyz | bash \
    && /home/agent/.foundry/bin/foundryup --install ${FOUNDRY_VERSION} \
    && for bin in forge cast anvil chisel; do \
      src="$(find "$HOME/.foundry/versions" -type f -name "$bin" | head -n1)"; \
      [ -n "$src" ] || { echo "foundry: $bin not found under ~/.foundry/versions" >&2; exit 1; }; \
      ln -sf "$src" "$HOME/.foundry/bin/$bin"; \
    done \
    && cast --version && forge --version && anvil --version
RUN set -eux; \
    amp_platform="$(case "$(dpkg --print-architecture)" in \
      amd64) echo linux-x64 ;; \
      arm64) echo linux-arm64 ;; \
      *) echo unsupported-architecture >&2; exit 1 ;; \
    esac)"; \
    mkdir -p "$HOME/.amp/bin" "$HOME/.local/bin"; \
    curl -fsSL "https://static.ampcode.com/cli/${AMP_CLI_VERSION}/${amp_platform}-amp.sha256" -o /tmp/amp.sha256; \
    curl -fsSL "https://static.ampcode.com/cli/${AMP_CLI_VERSION}/amp-${amp_platform}" -o "$HOME/.amp/bin/amp"; \
    echo "$(cat /tmp/amp.sha256)  $HOME/.amp/bin/amp" | sha256sum -c -; \
    chmod +x "$HOME/.amp/bin/amp"; \
    ln -sf "$HOME/.amp/bin/amp" "$HOME/.local/bin/amp"; \
    rm -f /tmp/amp.sha256; \
    amp --version >/dev/null

# ── agent-browser: download Chrome binary (runs as agent, deps already installed) ─
# Pinned to Chrome for Testing Stable 158.0.8127.88, which fixes CVE-2026-134401
# (earlier pins covered CVE-2026-130963, CVE-2026-126846, CVE-2026-125350, and
# CVE-2026-121030, -121035, -121071, -121189).
# agent-browser discovers the browser at ~/.agent-browser/browsers/chrome-<version>.
ARG CHROME_FOR_TESTING_VERSION=158.0.8127.88
RUN if [ "$(dpkg --print-architecture)" = "amd64" ]; then \
      set -eux; \
      dest="$HOME/.agent-browser/browsers/chrome-${CHROME_FOR_TESTING_VERSION}"; \
      curl -fsSL "https://storage.googleapis.com/chrome-for-testing-public/${CHROME_FOR_TESTING_VERSION}/linux64/chrome-linux64.zip" \
        -o /tmp/chrome-linux64.zip; \
      unzip -q /tmp/chrome-linux64.zip -d /tmp; \
      mkdir -p "$(dirname "$dest")"; \
      mv /tmp/chrome-linux64 "$dest"; \
      rm /tmp/chrome-linux64.zip; \
      "$dest/chrome" --version | grep -F "${CHROME_FOR_TESTING_VERSION}"; \
    fi

# Keep Playwright in uv's image-backed cache so isolated tool environments do
# not download its large Python driver package on first use. Browser binaries
# are intentionally omitted because DocSend connects to Browserbase over CDP.
ARG PLAYWRIGHT_VERSION=1.65.2
RUN uv tool install "playwright==${PLAYWRIGHT_VERSION}" \
    && playwright --version | grep -F "${PLAYWRIGHT_VERSION}"

# ── Agent skills + workspace setup (rarely changes) ─────────────────────────
# Codex installs into .agents/skills, which startup shares with every harness.
RUN --mount=type=cache,target=/home/agent/.npm,uid=1001,gid=1001,sharing=locked \
    npx -y skills add vercel-labs/agent-browser --agent codex --skill agent-browser --yes \
    && test -s .agents/skills/agent-browser/SKILL.md
# git-branch configures each writable clone with the publishing GitHub account.
# A baked agent identity would reappear as a co-author when GitHub squash-merges its commits.
RUN mkdir -p ~/.amp/bin ~/.config/amp ~/.codex ~/github ~/workspace \
    && git config --global init.defaultBranch main \
    && git config --global push.autoSetupRemote true \
    && git config --global core.hooksPath /opt/centaur/git-hooks \
    && git config --global --add safe.directory '*' \
    && git config --global user.useConfigOnly true

# harness-server is a member of the repo-wide Cargo workspace, so the build
# needs the workspace manifest, lockfile, and every crate's sources. Build it
# in its own stage so only the binary reaches the sandbox image.
FROM toolchain AS harness-server-build

WORKDIR /home/agent/centaur-src
COPY --chown=1001:1001 Cargo.toml Cargo.lock ./
COPY --chown=1001:1001 crates/ crates/
# The target dir cache is shared by every build, on every branch, and cargo
# decides freshness by mtime: a checkout older than another branch's cached
# artifacts would ship that branch's binary. Touching the workspace sources
# under the cache lock makes them newer than anything cached, so workspace
# crates always rebuild while third-party crates stay cached.
RUN --mount=type=cache,target=/home/agent/.cargo/registry,uid=1001,gid=1001,sharing=locked \
    --mount=type=cache,target=/home/agent/.cargo/git,uid=1001,gid=1001,sharing=locked \
    --mount=type=cache,target=/home/agent/.cache/harness-server-target,uid=1001,gid=1001,sharing=locked \
    find Cargo.toml Cargo.lock crates -type f -exec touch {} + \
    && CARGO_TARGET_DIR=/home/agent/.cache/harness-server-target \
    cargo +stable install --locked --path crates/harness-server --root /home/agent/harness-server \
    && cargo +stable install --locked --path crates/centaur-codemode --root /home/agent/harness-server

# ==============================================================================
# Final thin stage: only frequently-changing local files below.
# Changing harness_session.py / SYSTEM_PROMPT.md / entrypoint.sh rebuilds only
# the COPY layers — the entire toolchain stage stays cached.
# ==============================================================================

FROM toolchain AS sandbox

USER root
RUN rm -f /etc/sudoers.d/agent
# BuildKit's COPY --link creates parent directories without an explicit mode,
# which can leave /etc/centaur without the execute bit for non-root users.
# Pre-create it as 0755 so the agent user can traverse into it at runtime.
RUN install -d -m 0755 /etc/centaur /opt/centaur \
    && install -d -o 1001 -g 1001 -m 0700 /tmp/downloads
COPY --link centaur_sdk/ /opt/centaur/centaur_sdk/
# Tool runs write bytecode (see install_tool_shims.py tool_env), but the SDK is
# root-owned, so compile it here rather than on every tool call.
RUN python3 -m compileall -q /opt/centaur/centaur_sdk
COPY --link --chmod=0755 services/sandbox/git-hooks/ /opt/centaur/git-hooks/
COPY --link --chown=1001:1001 tools/ /opt/centaur/tools/
# Code Mode connectors; the chart's CENTAUR_CODEMODE_CONNECTORS lists this root first.
COPY --link --chown=1001:1001 connectors/ /opt/centaur/connectors/
COPY --link --chmod=644 services/sandbox/codex-auth.json /etc/centaur/codex-auth.default.json
COPY --link --chmod=644 services/sandbox/claude-credentials.json /etc/centaur/claude-credentials.default.json
COPY --link --chmod=755 services/sandbox/md2docx.py /usr/local/bin/md2docx
COPY --link --chmod=755 services/workflow-python/workflow_host.py /usr/local/bin/workflow-host
COPY --link services/workflow-python/api/ /usr/local/bin/api/
COPY --link --chmod=755 services/sandbox/git-branch.sh /usr/local/bin/git-branch
COPY --link --chmod=755 services/sandbox/install_tool_shims.py /usr/local/bin/install-tool-shims
COPY --link --chmod=755 services/sandbox/seed_hermes_codex_auth.py /usr/local/bin/seed-hermes-codex-auth
COPY --link --chmod=755 services/sandbox/compose_system_prompt.py /usr/local/bin/compose-system-prompt
COPY --link --chmod=755 services/sandbox/compose_hermes_config.py /usr/local/bin/compose-hermes-config
COPY --link --chmod=755 services/sandbox/repo_cache_sync.py /usr/local/bin/repo-cache-sync
COPY --link --chmod=755 services/sandbox/repo_cache_watch.py /usr/local/bin/repo-cache-watch
COPY --link --chmod=755 services/sandbox/configure_codex_models.py /usr/local/bin/configure-codex-models
# Codex's generic base prompt (Apache-2.0, vendored from openai/codex
# rust-v0.167.1 codex-rs/models-manager/prompt.md) for custom catalog models.
COPY --link --chmod=644 services/sandbox/codex-base-instructions.md /etc/centaur/codex-base-instructions.md
COPY --link --chmod=755 services/sandbox/entrypoint.sh /entrypoint.sh
COPY --link --chown=1001:1001 --from=harness-server-build /home/agent/harness-server/bin/harness-server /home/agent/.local/bin/harness-server
COPY --link --chmod=755 --from=harness-server-build /home/agent/harness-server/bin/centaur-codemode /usr/local/bin/centaur-codemode

USER agent
WORKDIR /home/agent

# No RUN instructions after these — all repo-local content at the very end.
COPY --link --chown=1001:1001 .agents/skills/ /home/agent/.agents/skills/
COPY --link --chown=1001:1001 harness/ /home/agent/harness/
COPY --link --chown=1001:1001 workflows/ /opt/centaur/workflows/
COPY --link --chown=1001:1001 services/sandbox/SYSTEM_PROMPT.md /home/agent/AGENTS.md

ENTRYPOINT ["/entrypoint.sh"]
# Default CMD uses Rust blocks mode; pass --mode=jsonrpc for raw App Server JSON-RPC.
CMD ["harness-server", "codex"]
