# AppRun operations

## Install and configure

Run `./local-run.sh` to build and start a local image from a checkout. For a published-image deployment, create `.env` with a persistent secret and run `docker compose pull && docker compose up -d`. The Compose file uses `ghcr.io/mac6labs/apprun:latest`, published on pushes to `main`; `APPRUN_IMAGE` selects a different tag. The image is built from the Rust workspace and contains the embedded management HTML. AppRun needs Docker API access and a persistent database directory.

The management console defaults to port 3001, published only to loopback by the supplied Compose file. Configure `APPRUN_PUBLIC_URL=https://your-management-host` when using TLS so the session cookie is marked Secure. Serve the management interface over a private network or authenticated TLS. Mount SSH known-hosts information when using Git SSH credentials; libgit2 verifies certificates and host keys.

### Environment variables

| Variable | Default / purpose |
|---|---|
| `APPRUN_JWT_SECRET` | Required persistent secret; generate with `openssl rand -hex 32` |
| `APPRUN_ADMIN_PASSWORD` | Required administrator password (8–128 characters), applied on startup |
| `APPRUN_DATABASE_URL` | `/data/apprun.db` in the container, `apprun.db` on a standalone installation; legacy database is detected when present |
| `APPRUN_HOST`, `APPRUN_PORT` | Management listener, `0.0.0.0:3001` |
| `APPRUN_PUBLIC_URL` | `http://localhost:3001` |
| `APPRUN_TOKEN_EXPIRY_HOURS` | 24 |
| `APPRUN_DOCKER_SOCKET` | `/var/run/docker.sock` |
| `APPRUN_PROXY_MODE` | `external`; also `none` or `managed_caddy` |
| `APPRUN_GATEWAY_BIND` | `127.0.0.1` standalone; Compose sets `0.0.0.0` inside the private network |
| `APPRUN_GATEWAY_HOST` | `localhost` standalone; Compose sets `apprun` |
| `APPRUN_PORT_RANGE_START`, `APPRUN_PORT_RANGE_END` | 20000–29999 (automatic allocation) |
| `APPRUN_APP_NETWORK` | `apprun` |
| `APPRUN_ROUTE_TOKEN` | Optional scoped route-discovery secret |
| `APPRUN_CADDY_URL` | Private Caddy admin endpoint, `http://localhost:2019` |
| `APPRUN_CADDY_SERVER` | Existing Caddy server name, `srv0` |
| `APPRUN_ACCESS_LOG_DAYS` | 7 |
| `APPRUN_TRAFFIC_MINUTE_DAYS` | 30 |
| `APPRUN_TRAFFIC_HOUR_DAYS` | 365 |
| `APPRUN_TEMPLATES_URL` | Existing template catalog URL |

For supported legacy variables, the `APPRUN_` name takes precedence over the `PLOYER_` name. To use a nonstandard database location, set `APPRUN_DATABASE_URL=sqlite:///path/to/database.db?mode=rwc`.

## Migration

Before upgrading, retain a backup of the SQLite database and its original encryption secret. Stop the previous controller, preserve its database volume and use that volume with the AppRun container. The Compose file retains the `ployer-data` volume key. If the old project used a different Compose project name or manually named volume, explicitly mount the existing volume using Compose's `external` and `name` options. AppRun does not delete the old data directory or previous images.

The migrations retain existing application, server, deployment, domain and environment IDs and add process definitions, replicas, reservations, sessions, workers and report tables. A legacy non-Compose app gets a default HTTP process. Existing reservations were ephemeral and cannot automatically become gateway listeners; deploy each migrating application, inspect its assigned endpoint and update the external proxy. The previous container is removed after new readiness succeeds. Existing user records are retained. The configured environment password is applied to the administrator on startup; other legacy users have no access. To change the administrator password, edit `APPRUN_ADMIN_PASSWORD` in `.env` and recreate the container (`docker compose up -d`, or `./local-run.sh` for the local image). Existing sessions are revoked when the password changes. The local launcher generates an initial random password if the setting is absent.

## Database export and import

Open Settings → Database while signed in to export the complete SQLite snapshot. The export is consistent even when WAL mode is enabled. Store exported files securely because they contain application and credential records. Retain the original `APPRUN_JWT_SECRET` separately so restored credentials and environment variables can be decrypted.

To restore, select a previously exported AppRun SQLite file (up to 1 GiB). Confirm the import. AppRun validates the uploaded database, stages a consistent snapshot, and exits so Docker's restart policy can restart it. On startup it saves the current database as `*.before-restore-*.sqlite` beside the active database, then atomically replaces the database with the imported snapshot. Sessions are revoked and the current environment administrator password is applied. Stop active workloads before importing an older database whose runtime state differs from the current one. The import changes database records; it does not restore Docker images or volumes.

## Deployment sources

Applications can reference a Git repository, a Docker image or a supported Compose configuration. Git allows branch/tag selection, a repository-relative build context and Dockerfile, optional saved Git PAT or SSH deployment key. Use HTTPS for token credentials and a read-only token limited to the intended repository. Registry credentials specify the image's registry host and user. Secrets are encrypted using the instance secret and credential listings return metadata only.

An image deployment pulls and tags an immutable release; Git builds a versioned image. Add HTTP or worker processes to an application and deploy once for its definitions. Commands are JSON argument arrays such as `["python", "-m", "jobs.clean"]`. Process environment overrides take precedence over application values. Environment fields are masked by default and can be revealed individually in the console. Changes to command, resource limits or environment apply on the next release deployment or replica creation.

Compose uses the existing template parser and image-based service installation. Compose stacks are managed separately from the gateway replica model. The template catalog may require network access. Remote servers can be listed, added, validated and monitored for connectivity. The release runtime currently targets the local Docker engine; cross-host gateway placement and remote execution require subsequent implementation.

## Deployment lifecycle and GitHub auto-deploy

Open an application’s Deployments tab for live progress, build output, cancellation and rollback. AppRun permits one in-progress deployment per application. Cancellation prevents an uncommitted release from replacing the active release. Rollback creates a fresh deployment from a retained successful image using the current process configuration. Compose deployments replace services in place, so cancellation after replacement starts and image rollback are unavailable for Compose.

For a GitHub repository, select the branch and enable **Deploy on Git push** in application settings. Open **GitHub webhook**, generate the URL and secret, then add the webhook under the repository’s Settings → Webhooks. Choose application/json and push events. The webhook URL must be reachable by GitHub (configure `APPRUN_PUBLIC_URL` to the public HTTPS management address). AppRun verifies the signature, repository and branch before scheduling a release. Pushes arriving during a deployment are coalesced into a subsequent deployment of the latest configured branch. The pending queue survives restarts. Use recent webhook deliveries to inspect acceptance and deployment status.

## Application logs

Open an application's Logs tab to view recent stdout and stderr from its containers. Select a container or an archived replica and choose the tail length. Live tail refreshes every five seconds while the tab is open. Enable stdout/stderr logging in your application or worker. Build and deployment logs remain available separately.

New containers use Docker's compressed local logging driver, capped at three 10 MB files per container. Active logs are read on demand through Docker's API. AppRun keeps a bounded snapshot of the recent output before removing a managed container, so recent logs remain available after a redeployment or worker execution. Snapshots are separate files under `/data/runtime-logs`, outside the application database and its exports. Existing containers retain their original Docker logging driver until they are recreated.

| Environment variable | Default |
| --- | --- |
| `APPRUN_RUNTIME_LOG_HOURS` | 24 hours |
| `APPRUN_RUNTIME_LOG_MAX_MB` | 64 MB across archived containers |

The viewer requests active logs from the configured time window. Docker rotates its active log files by size. Archived snapshots expire after the configured hours and are also evicted oldest-first when the archive cap is exceeded. Each archive holds up to 2,000 recent log entries and at most 512 KiB of log text. The cleanup job runs every five minutes and removes expired legacy worker output from SQLite while preserving execution status and history.

## HTTP gateway

HTTP processes require an internal container port or an image with an exposed port. Each owns a stable gateway reservation. Set a specific available port (excluding the management port), or let AppRun select one from the configured allocation range. The published gateway port is reachable on the AppRun network and is independent of the container port. Docker replicas attach to a shared private network. The gateway forwards to healthy current-release replicas in round-robin order and returns 503 when none is ready. Requests and response bodies are streamed; WebSocket upgrades are tunneled. The gateway checks upstream readiness with the configured HTTP path and a 2-second request timeout. Set an appropriate health endpoint returning 2xx.

Scale between 1 and 32 replicas. Stop disables routing while retaining the port; start reconciles the desired count. An explicit port release requires a stopped process. Offboarding a process stops its containers, cancels active worker executions, releases its gateway port and removes its domain mappings and process configuration. The parent application and other processes remain available. If Docker cleanup fails or worker cancellation takes longer than the allowed wait, the process remains disabled and offboarding can be retried. Rollouts create and check replacement replicas, switch current-release routing, wait a bounded drain period and stop the old replicas. A failed build or readiness check leaves the previous release active when possible. Rollback uses one of the five retained local prior release images; capacity must permit the replacements. AppRun does not provide shared application storage, sticky sessions or exact zero-downtime guarantees.

The gateway binds privately in the default standalone installation. In Compose, connect the external proxy to the `apprun` network:

```caddyfile
app.example.com {
    reverse_proxy apprun:20001
}
```

`external` and `none` modes leave proxy configuration independent. `managed_caddy` periodically reconciles stable domain routes in the configured existing Caddy HTTP server through its private admin API, using AppRun-owned route IDs. Caddy must be reachable from AppRun and configured for DNS/TLS independently. Do not publish its admin API to the host or internet.

### Route discovery

`GET /api/v1/routes` accepts the configured bearer token or the administrator session. The response contains registered domains, application/process labels, stable advertised upstreams, enabled state and an authoritative revision hash. Compare hashes or the ETag to reconcile additions, changes and removals. The token does not authorize other APIs. Disabled routes retain their reservation but are marked disabled.

## Workers

Workers have no gateway endpoint. Continuous workers maintain desired replicas using the configured Docker restart policy. Scheduled workers use a five-field cron expression in the configured timezone, skip overlapping scheduled executions and record durable execution IDs. The scheduler evaluates the current minute and deduplicates scheduled slots. It does not replay past minutes after downtime. On-demand runs use the selected release and generate execution IDs, logs and exit status. Cancellation and timeout stop the temporary container with a grace period. Logs are bounded to recent output; jobs should be idempotent. Continuous runtime measures the container replica lifecycle, not internal jobs.

## Reports

HTTP requests passing through the gateway are sampled once, including unavailable/error responses. Recent access logs omit query strings, request bodies, client IPs and headers. Domains are attributed only when matching an app's registered domain. The persisted per-minute/hour counters report request volume, error rate and response-header latency. P95 is an estimate from merged histogram bins. Long response streaming duration and external-proxy cache hits are outside the observed latency/traffic coverage. The bounded ingestion buffer preserves request handling and reports dropped samples since the last process start. Recent buffered samples may be lost on abrupt termination.

Worker reports use durable execution results and replica runtime intervals. Scheduled/on-demand durations measure execution time; continuous runtime sums replica running intervals. The initial retention policy keeps execution records for 30 days and uses the configurable HTTP retention variables above.

Resource reports sample running local Docker containers every minute with bounded concurrency and retain 30 days of observations. CPU is expressed in percent of one core (100% is one fully used core); memory is Docker-reported usage in MiB, including cache. Values are summed across containers for each process and application before calculating average and peak usage. Reports identify missing or partial samples and show the latest available observation within three minutes of the selected period's end. Short-lived worker executions may finish between samples; their execution outcome and runtime remain in worker reports. Compose applications include labeled services and tracked legacy containers. Remote hosts and untracked containers do not provide resource samples.

## Build and development

Rust 1.91.1 or compatible newer toolchain, Docker, an OpenSSL development package and SQLite are required to build the binary. SQLx compile-time metadata is committed. To compile without running tests:

```sh
SQLX_OFFLINE=true cargo check --workspace --locked
SQLX_OFFLINE=true cargo build --release --locked --bin apprun
```

The Dockerfile uses Cargo Chef with the same Rust flags for dependency and final compilation, and strips the release executable. No Node, Bun or frontend build stage is required. Runtime memory, image size and build performance depend on the host and workload; quantitative benchmarks have not been recorded.
