#!/usr/bin/env sh
set -eu
cd "$(dirname "$0")"
if ! command -v docker >/dev/null 2>&1; then
  echo 'Docker and the Docker Compose plugin are required.' >&2
  exit 1
fi
if [ ! -f .env ]; then
  umask 077
  printf 'APPRUN_JWT_SECRET=%s\nAPPRUN_PUBLIC_URL=http://localhost:3001\n' "$(openssl rand -hex 32)" > .env
fi
docker compose up -d --build
printf 'AppRun is available on http://localhost:3001\n'
