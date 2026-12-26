# AppRun

AppRun is a lightweight, self-hosted application runtime built with Rust, Axum, SQLite and Docker. It embeds its management console in one executable.

- Deploy Git repositories, Docker images and supported Compose stacks.
- Define HTTP and worker processes sharing an immutable release image.
- Allocate stable HTTP gateway ports and scale healthy replicas manually.
- Run continuous, scheduled and on-demand workers.
- Manage reusable credentials, servers, domains and deployment webhooks.
- View gateway traffic, worker activity and deployment logs in the console with light and dark themes.

## Quick start

From this repository on a Docker host with the Compose plugin:

```sh
./local-run.sh
```

The script preserves any existing `.env`, generates a persistent secret for a fresh local instance, and builds and starts the AppRun container. Browse to `http://localhost:3001` and sign in with `APPRUN_ADMIN_PASSWORD` in `.env`. The launcher generates it if missing. The management port is bound to loopback by default. For remote access, use an SSH tunnel or a TLS reverse proxy and set `APPRUN_PUBLIC_URL` accordingly.

For deployment using the image published by GitHub Actions, configure `APPRUN_ADMIN_PASSWORD` and a persistent `APPRUN_JWT_SECRET` in `.env` and run `docker compose pull && docker compose up -d`. Compose uses `ghcr.io/mac6labs/apprun:latest` by default. `APPRUN_IMAGE` can select another tag.

## Standalone binary

```sh
export APPRUN_JWT_SECRET="$(openssl rand -hex 32)"
export APPRUN_ADMIN_PASSWORD="$(openssl rand -hex 16)"
SQLX_OFFLINE=true cargo build --release --locked --bin apprun
./target/release/apprun start
```

Keep the secret stable across restarts because it protects stored credentials and environment values. The executable includes the console and migrations. A Docker socket accessible to the executable is required for application deployment.

## Database backup

Use Settings → Database to export a consistent SQLite snapshot or import a backup. An import restarts AppRun and saves the previous database alongside the active file. Keep the original `APPRUN_JWT_SECRET` to decrypt restored credentials.

## Networking

The default external proxy mode requires no Caddy service. AppRun reserves stable gateway ports on its application network. A reverse proxy connected to the `apprun` Docker network can route requests to `apprun:<stable-port>`. The Compose example publishes only the management port; application gateway ports remain on the private network.

Enable the read-only route discovery API by setting a randomly generated `APPRUN_ROUTE_TOKEN`. An external proxy manager can fetch `GET /api/v1/routes` using that token as a bearer credential and compare the returned revision or ETag.

## Configuration and migration

See [Documentation](DOCUMENTATION.md) for environment variables, migration from Ployer, credentials, process management, proxy modes and reporting coverage. [HANDOFF.md](HANDOFF.md) records the intended architecture and the [mockup gallery](docs/mockups/index.html) records the approved design.

Use the existing Ployer database and its original secret when upgrading. AppRun supports legacy `PLOYER_*` environment-variable names. Existing legacy applications are migrated to an HTTP process definition; deploy them into the gateway before switching external proxy routes.

## License

MIT.
