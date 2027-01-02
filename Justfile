set dotenv-load := true

namespace := env_var_or_default("CENTAUR_NAMESPACE", "centaur")
release := env_var_or_default("CENTAUR_RELEASE", "centaur")
source := env_var_or_default("CENTAUR_IMAGE_SOURCE", "local")
chart := "contrib/chart"
dev_values := "contrib/chart/values.dev.yaml"
# Command used to import images into k3s's containerd. Override for rootless or
# remote setups, e.g. CENTAUR_K3S_CTR="k3s ctr" or "ssh host sudo k3s ctr".
k3s_ctr := env_var_or_default("CENTAUR_K3S_CTR", "sudo k3s ctr")
# Local image registry `just up k3s` pushes to. Images are pushed under the
# `library/` namespace so k3s resolves the chart's bare `:latest` tags through a
# docker.io registry mirror — configure that on the node with:
#   /etc/rancher/k3s/registries.yaml
#     mirrors:
#       docker.io:
#         endpoint: ["http://localhost:5000"]
registry := env_var_or_default("CENTAUR_LOCAL_REGISTRY", "localhost:5000")
agent_dockerfile := env_var_or_default("CENTAUR_AGENT_DOCKERFILE", "services/sandbox/Dockerfile")
agent_build_target := env_var_or_default("CENTAUR_AGENT_BUILD_TARGET", "sandbox")
agent_image := env_var_or_default("CENTAUR_AGENT_IMAGE", "centaur-agent:latest")
# Optional HTTP proxy for plain-HTTP downloads during image builds, such as
# an apt-cacher-ng instance (CENTAUR_BUILD_HTTP_PROXY=http://172.17.0.1:3142).
# HTTPS downloads still go direct.
build_http_proxy := env_var_or_default("CENTAUR_BUILD_HTTP_PROXY", "")
docker_build := if build_http_proxy == "" { "docker build" } else { "docker build --build-arg http_proxy=" + build_http_proxy }

default:
    just --list

build:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ "${JUST_BUILD_SEQUENTIAL:-0}" =~ ^(1|true|yes)$ ]]; then
      just _build-all-sequential
    else
      pids=()
      for recipe in _build-api-rs _build-company-context _build-proxy-sync _build-codemode _build-hand _build-token-broker _build-brain _build-iron-proxy _build-slackbotv2 _build-linearbot _build-discordbot _build-githubbot _build-teamsbot _build-workflow-python _build-agent; do
        just "$recipe" &
        pids+=("$!")
      done
      status=0
      for pid in "${pids[@]}"; do
        wait "$pid" || status=1
      done
      exit "$status"
    fi

_build-all-sequential:
    just _build-api-rs
    just _build-company-context
    just _build-proxy-sync
    just _build-codemode
    just _build-hand
    just _build-token-broker
    just _build-brain
    just _build-iron-proxy
    just _build-slackbotv2
    just _build-linearbot
    just _build-discordbot
    just _build-githubbot
    just _build-teamsbot
    just _build-workflow-python
    just _build-agent

build-one service:
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{service}}" in
      api-rs) just _build-api-rs ;;
      company-context) just _build-company-context ;;
      proxy-sync) just _build-proxy-sync ;;
      codemode) just _build-codemode ;;
      hand) just _build-hand ;;
      chart-renderer) just _build-chart-renderer ;;
      token-broker) just _build-token-broker ;;
      brain) just _build-brain ;;
      iron-proxy) just _build-iron-proxy ;;
      slackbotv2) just _build-slackbotv2 ;;
      linearbot) just _build-linearbot ;;
      discordbot) just _build-discordbot ;;
      githubbot) just _build-githubbot ;;
      teamsbot) just _build-teamsbot ;;
      agent|sandbox) just _build-agent ;;
      workflow-python) just _build-workflow-python ;;
      *) echo "unknown service: {{service}}" >&2; exit 2 ;;
    esac

_build-api-rs:
    {{docker_build}} --target api-rs -t centaur-api-rs:latest -f Dockerfile.rust .

_build-company-context:
    {{docker_build}} --target company-context -t centaur-company-context:latest -f Dockerfile.rust .

_build-proxy-sync:
    {{docker_build}} --target proxy-sync -t centaur-proxy-sync:latest -f Dockerfile.rust .

_build-codemode:
    {{docker_build}} --target codemode -t centaur-codemode:latest -f Dockerfile.rust .

_build-hand:
    {{docker_build}} --target hand -t centaur-hand:latest -f Dockerfile.rust .

_build-chart-renderer:
    {{docker_build}} -t centaur-chart-renderer:latest -f services/chart-renderer/Dockerfile .

_build-token-broker:
    {{docker_build}} --target token-broker -t centaur-token-broker:latest -f Dockerfile.rust .

_build-brain:
    {{docker_build}} --target brain -t centaur-brain:latest -f Dockerfile.rust .

_build-iron-proxy:
    {{docker_build}} -t centaur-iron-proxy:latest -f services/iron-proxy/Dockerfile .

_build-slackbotv2:
    {{docker_build}} -t centaur-slackbotv2:latest -f services/slackbotv2/Dockerfile .

_build-linearbot:
    {{docker_build}} -t centaur-linearbot:latest -f services/linearbot/Dockerfile .

_build-discordbot:
    {{docker_build}} -t centaur-discordbot:latest -f services/discordbot/Dockerfile .

_build-githubbot:
    {{docker_build}} -t centaur-githubbot:latest -f services/githubbot/Dockerfile .

_build-teamsbot:
    {{docker_build}} -t centaur-teamsbot:latest -f services/teamsbot/Dockerfile .

_build-agent:
    {{docker_build}} --target "{{agent_build_target}}" -t "{{agent_image}}" -f "{{agent_dockerfile}}" .

# The Python workflow host ships in the agent image, where workflows run.
_build-workflow-python:
    {{docker_build}} -t centaur-workflow-python:latest -f services/workflow-python/Dockerfile .

# Push locally-built images to the local registry under library/ so k3s pulls
# them via its docker.io mirror. Used by `just up k3s`. Only changed layers are
# pushed, so this is much faster than `_import-k3s` on repeat runs.
_push-registry:
    #!/usr/bin/env bash
    set -euo pipefail
    for img in centaur-api-rs centaur-company-context centaur-proxy-sync centaur-codemode centaur-hand centaur-token-broker centaur-brain centaur-iron-proxy centaur-slackbotv2 centaur-linearbot centaur-discordbot centaur-githubbot centaur-teamsbot centaur-workflow-python centaur-agent; do
      target="{{registry}}/library/${img}:latest"
      echo "pushing ${img}:latest -> ${target}..."
      docker tag "${img}:latest" "${target}"
      docker push "${target}"
    done

# Legacy: import locally-built images straight into k3s's containerd (no registry
# needed). Slower than `_push-registry`; kept as a fallback. Run manually with
# `just _import-k3s`.
_import-k3s:
    #!/usr/bin/env bash
    set -euo pipefail
    for img in centaur-api-rs centaur-company-context centaur-proxy-sync centaur-codemode centaur-hand centaur-token-broker centaur-brain centaur-iron-proxy centaur-slackbotv2 centaur-linearbot centaur-discordbot centaur-githubbot centaur-teamsbot centaur-workflow-python centaur-agent; do
      echo "importing ${img}:latest into k3s containerd..."
      docker save "${img}:latest" | {{k3s_ctr}} images import -
    done

bootstrap-secrets *args:
    contrib/scripts/bootstrap-k8s-secrets.sh --namespace {{namespace}} {{args}}

# Create the Code Mode Secret (turn-token keypair and the iron-proxy/proxy-sync
# sync token) if missing; see the Code Mode executor values in contrib/chart/values.yaml.
bootstrap-codemode-secret name="centaur-codemode":
    #!/usr/bin/env bash
    set -euo pipefail
    if kubectl -n {{namespace}} get secret {{name}} >/dev/null 2>&1; then
      echo "secret {{name}} already exists"; exit 0
    fi
    work="$(mktemp -d)"
    trap 'rm -rf "$work"' EXIT
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-384 -pkeyopt ec_param_enc:named_curve -out "$work/signing.pem" 2>/dev/null
    openssl pkey -in "$work/signing.pem" -pubout -out "$work/public.pem"
    (umask 077; openssl rand -hex 32 | tr -d '\n' > "$work/sync-token")
    kubectl create namespace {{namespace}} --dry-run=client -o yaml | kubectl apply -f - >/dev/null
    kubectl -n {{namespace}} create secret generic {{name}} \
      --from-file=token-signing-key="$work/signing.pem" \
      --from-file=token-public-key="$work/public.pem" \
      --from-file=sync-token="$work/sync-token" >/dev/null
    echo "created secret {{name}}"

deploy:
    #!/usr/bin/env bash
    set -euo pipefail
    helm dependency update {{chart}} >/dev/null
    extra_args=()
    case "{{source}}" in
      local) ;;
      ghcr)
        extra_args+=(
          --set apiRs.image.repository=ghcr.io/paradigmxyz/centaur/centaur-api-rs
          --set companyContext.image.repository=ghcr.io/paradigmxyz/centaur/centaur-company-context
          --set proxySync.image.repository=ghcr.io/paradigmxyz/centaur/centaur-proxy-sync
          --set codemode.image.repository=ghcr.io/paradigmxyz/centaur/centaur-codemode
          --set tokenBroker.image.repository=ghcr.io/paradigmxyz/centaur/centaur-token-broker
          --set brain.image.repository=ghcr.io/paradigmxyz/centaur/centaur-brain
          --set chartRenderer.image.repository=ghcr.io/paradigmxyz/centaur/centaur-chart-renderer
          --set ironProxy.image.repository=ghcr.io/paradigmxyz/centaur/centaur-iron-proxy
          --set slackbotv2.image.repository=ghcr.io/paradigmxyz/centaur/centaur-slackbotv2
          --set linearbot.image.repository=ghcr.io/paradigmxyz/centaur/centaur-linearbot
          --set discordbot.image.repository=ghcr.io/paradigmxyz/centaur/centaur-discordbot
          --set githubbot.image.repository=ghcr.io/paradigmxyz/centaur/centaur-githubbot
          --set teamsbot.image.repository=ghcr.io/paradigmxyz/centaur/centaur-teamsbot
          --set workflowDiscovery.image.repository=ghcr.io/paradigmxyz/centaur/centaur-workflow-python
          --set sandbox.image.repository=ghcr.io/paradigmxyz/centaur/centaur-agent
        )
        ;;
      *) echo "unknown source: {{source}} (expected local or ghcr)" >&2; exit 2 ;;
    esac
    if [[ -n "${OP_CONNECT_CREDENTIALS_FILE:-}" ]]; then
      extra_args+=(
        --set ironProxy.secretSource=onepassword-connect
        --set onepasswordConnect.connect.create=true
      )
    fi
    if [[ -n "${CODEX_AUTH_MODE:-}" ]]; then
      extra_args+=(
        --set sandbox.codexAuthMode=${CODEX_AUTH_MODE}
      )
    fi
    if [[ -n "${CLAUDE_CODE_AUTH_MODE:-}" ]]; then
      extra_args+=(
        --set sandbox.claudeCodeAuthMode=${CLAUDE_CODE_AUTH_MODE}
      )
    fi
    # Layer an optional local-only values file (e.g. Tailscale Funnel ingress) on
    # top of values.dev.yaml. Kept out of the shared dev values so teammates'
    # `just up` is unaffected. Appended after -f {{dev_values}} so it wins
    # (helm applies -f files left-to-right).
    if [[ -n "${CENTAUR_EXTRA_VALUES:-}" ]]; then
      extra_args+=(-f "${CENTAUR_EXTRA_VALUES}")
    fi
    helm upgrade --install {{release}} {{chart}} -n {{namespace}} --create-namespace -f {{dev_values}} ${extra_args[@]+"${extra_args[@]}"}

# Bring up the dev stack; pass `k3s` (just up k3s) to push local images to the
# local registry (CENTAUR_LOCAL_REGISTRY, default localhost:5000) for k3s to pull.
up import="":
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ -n "{{import}}" && "{{import}}" != "k3s" ]]; then
      echo "unknown argument: {{import}} (expected nothing or 'k3s')" >&2; exit 2
    fi
    just bootstrap-secrets
    case "{{source}}" in
      local)
        just build
        if [[ "{{import}}" == "k3s" ]]; then
          just _push-registry
        fi
        ;;
      ghcr) ;;
      *) echo "unknown source: {{source}} (expected local or ghcr)" >&2; exit 2 ;;
    esac
    just source={{source}} deploy

down:
    kubectl delete namespace {{namespace}} --ignore-not-found --wait

reinstall:
    just down
    just up

status:
    kubectl get all -n {{namespace}}

logs component:
    kubectl logs -n {{namespace}} deploy/{{release}}-centaur-{{component}} --tail=200 -f

shell component:
    kubectl exec -it -n {{namespace}} deploy/{{release}}-centaur-{{component}} -- sh
