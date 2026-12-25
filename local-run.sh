#!/usr/bin/env sh
set -eu
cd "$(dirname "$0")"

if [ ! -f .env ]; then
  umask 077
  printf 'APPRUN_JWT_SECRET=%s\nAPPRUN_PUBLIC_URL=http://localhost:3001\n' "$(openssl rand -hex 32)" > .env
fi

if [ -z "${APPRUN_ADMIN_PASSWORD:-}" ] && ! grep -Eq '^[[:space:]]*APPRUN_ADMIN_PASSWORD[[:space:]]*=' .env; then
  umask 077
  printf '\nAPPRUN_ADMIN_PASSWORD=%s\n' "$(openssl rand -hex 16)" >> .env
fi

docker build --network host -t apprun:local .
APPRUN_IMAGE=apprun:local docker compose up -d --pull never --wait
printf 'AppRun is available at http://localhost:3001\n'
