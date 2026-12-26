#!/usr/bin/env bash
# Runs on the box, copied next to compose.yaml by the deploy workflow and called over `ssh box`.
# Only ever touches its own directory, the pantry compose project and its volume.
#
#   write-env     atomically write .env from stdin with 0600 permissions
#   deploy IMAGE  pull IMAGE and (re)start
#   check         self-check inside the running bot
#   logs          the bot's recent log lines and health (for direct SSH debugging)
#   remove        stop and delete everything, volume included
set -euo pipefail
cd "$(dirname "$0")"
export COMPOSE_PROJECT_NAME=pantry
compose() { docker compose --env-file .image "$@"; }
in_bot() { compose exec -T pantry "$@"; }

wait_healthy() {
  local id status
  for _ in $(seq 72); do
    id=$(compose ps -q pantry)
    [ -n "$id" ] && [ "$(docker inspect -f '{{.State.Health.Status}}' "$id" 2>/dev/null)" = healthy ] && return
    sleep 5
  done
  id=$(compose ps -q pantry)
  if [ -n "$id" ]; then
    status=$(docker inspect -f 'state={{.State.Status}} health={{.State.Health.Status}} exit={{.State.ExitCode}}' "$id" 2>/dev/null || echo "unknown")
  else
    status="container not found"
  fi
  echo "the bot did not become healthy ($status); inspect logs in Loki ({service_name=\"pantry\"}) or over SSH" >&2
  return 1
}

# A new bot token: before the running bot stops, it tells everyone where the new one is.
# Fails, keeping the running bot, if the new token doesn't work.
moving() {
  local compose_file="${1:-compose.yaml}" env_file="${2:-.image}" id old new
  id=$(compose ps -q pantry)
  [ -n "$id" ] || return 0
  old=$(docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$id" | sed -n 's/^TELEGRAM_BOT_TOKEN=//p')
  new=$(sed -n 's/^TELEGRAM_BOT_TOKEN=//p' .env)
  [ -n "$old" ] && [ "$old" != "$new" ] || return 0
  OLD_TELEGRAM_BOT_TOKEN="$old" docker compose -f "$compose_file" --env-file "$env_file" run --rm --no-deps -e OLD_TELEGRAM_BOT_TOKEN pantry pantry moved
}

case "${1:?command}" in
  write-env)
    umask 077
    tmp=$(mktemp .env.XXXXXX)
    trap 'rm -f "$tmp"' EXIT
    cat > "$tmp"
    chmod 600 "$tmp"
    mv -f "$tmp" .env
    ;;
  deploy)
    image="${2:?image}"
    # Never export APP_IMAGE: process env overrides --env-file .image and would defeat rollback.
    unset APP_IMAGE
    next_compose=compose.yaml
    [ ! -f compose.yaml.next ] || next_compose=compose.yaml.next
    printf 'APP_IMAGE=%s\n' "$image" > .image.next

    docker compose -f "$next_compose" --env-file .image.next pull -q
    docker logout ghcr.io >/dev/null 2>&1 || true  # drop short-lived CI token before the long stop/health wait
    moving "$next_compose" .image.next

    # Preserve existing .previous on retry after an interrupted deploy.
    [ -f compose.yaml.previous ] || [ ! -f compose.yaml ] || cp -p compose.yaml compose.yaml.previous
    [ -f .image.previous ] || [ ! -f .image ] || cp -p .image .image.previous
    [ "$next_compose" = compose.yaml ] || mv -f compose.yaml.next compose.yaml
    mv -f .image.next .image  # so later commands (and reboots) use the same image

    rollback() {
      trap - EXIT
      set +e
      unset APP_IMAGE
      echo "deploy failed; restoring previous release" >&2
      if [ -f compose.yaml.previous ] && [ -f .image.previous ]; then
        mv -f compose.yaml.previous compose.yaml
        mv -f .image.previous .image
        compose up -d --no-build --remove-orphans
        wait_healthy
      fi
      exit 1
    }
    trap rollback EXIT

    compose up -d --no-build --remove-orphans  # the old bot finishes its jobs first: stop_grace_period
    wait_healthy
    trap - EXIT
    rm -f compose.yaml.previous .image.previous
    # -a: short-SHA tags are not dangling, so `prune -f` alone never removes older releases.
    docker image prune -af --filter "label=org.opencontainers.image.source=https://github.com/pungoyal/pantry" >/dev/null || true
    ;;
  check)
    in_bot pantry check
    ;;
  logs)
    docker inspect -f 'health: {{.State.Health.Status}}, started {{.State.StartedAt}}' "$(compose ps -q pantry)"
    compose logs --no-log-prefix --tail 200 pantry
    ;;
  remove)
    dir=$(pwd -P)
    if [[ "$dir" != /*/* || "$dir" != *pantry* || ! -f "$dir/compose.yaml" || ! -f "$dir/box.sh" ]]; then
      echo "refusing to remove unexpected directory: $dir" >&2
      exit 1
    fi
    compose down --volumes --rmi all --remove-orphans
    sudo rm -rf -- "$dir"  # the directory sits in /opt
    ;;
  *)
    echo "unknown command: $1" >&2
    exit 2
    ;;
esac
