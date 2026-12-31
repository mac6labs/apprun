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
export APPRUN_IMAGE=apprun:local

# Before 0.1.0 the data volume was named ployer-data. Copy it once, and keep the
# old one as a fallback.
project=$(docker compose config | sed -n 's/^name: //p')
old="${project}_ployer-data"
new="${project}_apprun-data"
if docker volume inspect "$old" >/dev/null 2>&1 && ! docker volume inspect "$new" >/dev/null 2>&1; then
  printf 'Copying data from %s to %s\n' "$old" "$new"
  docker compose stop
  docker compose create --pull never --force-recreate
  if ! docker run --rm --entrypoint sh -v "$old:/from:ro" -v "$new:/to" apprun:local -c 'cp -a /from/. /to/'; then
    docker compose rm -f
    docker volume rm "$new"
    echo "The data could not be copied. AppRun is stopped, and your data is still in $old." >&2
    exit 1
  fi
fi

docker compose up -d --pull never --wait
printf 'AppRun is available at http://localhost:3001\n'
