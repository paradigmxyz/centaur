#!/usr/bin/env bash
set -euo pipefail

wait_for_postgres() {
  local container_name="$1"
  local database="$2"
  for _ in {1..300}; do
    if docker logs "${container_name}" 2>&1 \
      | grep -q 'PostgreSQL init process complete' \
      && docker exec "${container_name}" \
      psql -U postgres -d "${database}" -tAc 'select 1' >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.2
  done

  docker logs "${container_name}"
  return 1
}

if [[ "${1:-}" == "--wait" ]]; then
  if [[ "$#" -ne 3 ]]; then
    echo "usage: $0 --wait <container-name> <database>" >&2
    exit 64
  fi
  wait_for_postgres "$2" "$3"
  exit 0
fi

wait_ready=true
if [[ "${1:-}" == "--no-wait" ]]; then
  wait_ready=false
  shift
fi

if [[ "$#" -lt 3 || "$#" -gt 4 ]]; then
  echo "usage: $0 [--no-wait] <container-name> <host-port> <database> [paradedb|pgvector]" >&2
  exit 64
fi

container_name="$1"
host_port="$2"
database="$3"
flavor="${4:-paradedb}"

case "${flavor}" in
  paradedb)
    image=paradedb/paradedb:0.23.0-pg16
    server_args=(-c shared_preload_libraries=pg_search,pg_cron)
    ;;
  pgvector)
    # Stock PostgreSQL plus pgvector, as on managed services such as RDS.
    image=pgvector/pgvector:pg16
    server_args=()
    ;;
  *)
    echo "unknown Postgres flavor: ${flavor}" >&2
    exit 64
    ;;
esac

docker run --detach --name "${container_name}" \
  --tmpfs /var/lib/postgresql/data:rw,noexec,nosuid \
  --publish "127.0.0.1:${host_port}:5432" \
  --env POSTGRES_USER=postgres \
  --env POSTGRES_PASSWORD=postgres \
  --env "POSTGRES_DB=${database}" \
  "${image}" \
  "${server_args[@]}" \
  -c max_connections=500 \
  -c fsync=off \
  -c synchronous_commit=off \
  -c full_page_writes=off

if [[ "${wait_ready}" == "true" ]]; then
  wait_for_postgres "${container_name}" "${database}"
fi
