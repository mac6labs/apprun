# AppRun documentation

## Install and configure

Run `./local-run.sh` to build and start a local image from a checkout. For a published-image deployment, create `.env` with a persistent secret and run `docker compose pull && docker compose up -d`. The Compose file uses `ghcr.io/mac6labs/apprun:latest`, the newest release; `APPRUN_IMAGE` selects a different [version](#versions-and-releases). The image is built from the Rust workspace and contains the embedded management HTML. AppRun needs Docker API access and a persistent database directory.

The management console defaults to port 3001, published only to loopback by the supplied Compose file. Configure `APPRUN_PUBLIC_URL=https://your-management-host` when using TLS so the session cookie is marked Secure. Serve the management interface over a private network or authenticated TLS. Each visitor gets 5 sign-in attempts a minute. Behind a proxy, visitors are told apart by the last `X-Forwarded-For` address, which Caddy adds on its own; other proxies must add it too. Mount SSH known-hosts information when using Git SSH credentials; libgit2 verifies certificates and host keys.

### First-time setup

AppRun checks its critical settings before you can use it:

1. **Before it starts.** If a required variable is missing or any setting below is invalid, the console shows only a page that says what to change in `.env`. Nothing else runs, and `GET /api/v1/health` answers 503.
2. **After you first sign in.** A checklist covers the secret key, Docker, the console's address, and how visitors reach your apps. Until it's finished, the console and its API stay closed. Apps that are already running keep serving visitors, and push deploys still work.

Setup is asked once, also when you upgrade from a version without it. If `APPRUN_JWT_SECRET` later changes, the console closes again until you put the earlier value back, or confirm that it's lost and enter your saved variables and credentials again.

### Versions and releases

| Image tag | What it is |
|---|---|
| `latest` | The newest release |
| `0.1.0` | That exact release |
| `0.1` | The newest `0.1` release |
| `edge` | The newest change on `main`, not released yet |

The console footer and `GET /api/v1/health` show the running version. To upgrade, back up the database, then run `docker compose pull && docker compose up -d`.

**If you used AppRun before 0.1.0**, its data volume was named `ployer-data` and is now `apprun-data`. Without a copy, AppRun starts empty. `./local-run.sh` copies it for you. Otherwise, run this once with the new Compose file, replacing `apprun` at the start of both volume names if `docker volume ls` shows another project name:

```sh
docker compose stop
docker compose create --force-recreate
docker run --rm -v apprun_ployer-data:/from:ro -v apprun_apprun-data:/to alpine cp -a /from/. /to/
docker compose up -d
```

Check that your services are there before you delete the old volume.

To release a version:

1. Set `version` under `[workspace.package]` in `Cargo.toml`, and run `cargo check` to update `Cargo.lock`.
2. Commit and push to `main`.
3. Tag that commit with the same version, such as `git tag v0.2.0`, and push the tag.

GitHub Actions then runs the checks, publishes the image and creates a GitHub release with Linux binaries. It stops if the tag and `Cargo.toml` don't match. A tag such as `v0.2.0-rc.1` is a pre-release and doesn't become `latest`.

### Disk use

- **Build cache**: trimmed after each build to `APPRUN_BUILD_CACHE_MAX_GB`. Docker shares this cache with anything else built on the host.
- **Images**: each service keeps its current image and up to five earlier ones. The image of a failed deploy is deleted.
- **Logs and reports**: kept for a limited time, set with the variables below.

### Environment variables

| Variable | Default / purpose |
|---|---|
| `APPRUN_JWT_SECRET` | Required persistent secret; generate with `openssl rand -hex 32` |
| `APPRUN_ADMIN_PASSWORD` | Required administrator password (8–128 characters), applied on startup |
| `APPRUN_DATABASE_URL` | `/data/apprun.db` in the container, `apprun.db` on a standalone installation; legacy database is detected when present |
| `APPRUN_HOST`, `APPRUN_PORT` | Management listener, `0.0.0.0:3001` |
| `APPRUN_PUBLIC_URL` | `http://localhost:3001`. With a public address, GitHub sends pushes to AppRun |
| `APPRUN_GITHUB_URL` | `https://github.com`. Change it only for GitHub Enterprise Server |
| `APPRUN_TOKEN_EXPIRY_HOURS` | 24 |
| `APPRUN_DOCKER_SOCKET` | `/var/run/docker.sock` |
| `APPRUN_PROXY_MODE` | `external`; also `none` or `managed_caddy` |
| `APPRUN_GATEWAY_BIND` | `127.0.0.1` standalone; Compose sets `0.0.0.0` inside the private network |
| `APPRUN_GATEWAY_HOST` | `localhost` standalone; Compose sets `apprun` |
| `APPRUN_INGRESS_PORT` | `3080`; one HTTP port for every app, chosen by domain name. `0` turns it off |
| `APPRUN_INGRESS_LISTEN` | Compose only: `127.0.0.1:3080`, the host address and port published for `APPRUN_INGRESS_PORT` |
| `APPRUN_TRUSTED_PROXIES` | Empty. Public IP addresses or ranges of your reverse proxies, separated by commas, such as `203.0.113.10, 198.51.100.0/24`. See [Visitor IP addresses](#visitor-ip-addresses) |
| `APPRUN_PORT_RANGE_START`, `APPRUN_PORT_RANGE_END` | 20000–29999 (automatic allocation) |
| `APPRUN_APP_NETWORK` | `apprun` |
| `APPRUN_BUILD_CACHE_MAX_GB` | `10`. After each build, Docker's build cache is trimmed to this size, oldest first. `0` never trims it |
| `APPRUN_REMOTE_SERVERS` | `false`. `true` shows the Servers page, where you can add and monitor other servers. Services still run only on this one |
| `APPRUN_ROUTE_TOKEN` | Optional scoped route-discovery secret |
| `APPRUN_CADDY_URL` | Private Caddy admin endpoint, `http://localhost:2019` |
| `APPRUN_CADDY_SERVER` | Existing Caddy server name, `srv0` |
| `APPRUN_ACCESS_LOG_DAYS` | 7 |
| `APPRUN_TRAFFIC_MINUTE_DAYS` | 30 |
| `APPRUN_TRAFFIC_HOUR_DAYS` | 365 |
| `APPRUN_TEMPLATES_URL` | Existing template catalog URL |

Variables with the prefix used by earlier versions still work. If both are set, the `APPRUN_` one wins. To use a nonstandard database location, set `APPRUN_DATABASE_URL=sqlite:///path/to/database.db?mode=rwc`.

## Migration

Before upgrading, retain a backup of the SQLite database and its original encryption secret. Stop the previous controller, preserve its database volume and use that volume with the AppRun container. The Compose file keeps the volume name from earlier versions, so existing data is found. If the old project used a different Compose project name or manually named volume, explicitly mount the existing volume using Compose's `external` and `name` options. AppRun does not delete the old data directory or previous images.

The migrations retain existing application, server, deployment, domain and environment IDs and add process definitions, replicas, reservations, sessions, workers and report tables. A legacy non-Compose app gets a default HTTP process. Existing reservations were ephemeral and cannot automatically become gateway listeners; deploy each migrating application, inspect its assigned endpoint and update the external proxy. The previous container is removed after new readiness succeeds. Existing user records are retained. The configured environment password is applied to the administrator on startup; other legacy users have no access. To change the administrator password, edit `APPRUN_ADMIN_PASSWORD` in `.env` and recreate the container (`docker compose up -d`, or `./local-run.sh` for the local image). Existing sessions are revoked when the password changes. The local launcher generates an initial random password if the setting is absent.

## Database export and import

Open Settings → Database while signed in to export the complete SQLite snapshot. The export is consistent even when WAL mode is enabled. Store exported files securely because they contain application and credential records. Retain the original `APPRUN_JWT_SECRET` separately so restored credentials and environment variables can be decrypted.

To restore, select a previously exported AppRun SQLite file (up to 1 GiB). Confirm the import. AppRun validates the uploaded database, stages a consistent snapshot, and exits so Docker's restart policy can restart it. On startup it saves the current database as `*.before-restore-*.sqlite` beside the active database, then atomically replaces the database with the imported snapshot. Sessions are revoked and the current environment administrator password is applied. Stop active workloads before importing an older database whose runtime state differs from the current one. The import changes database records; it does not restore Docker images or volumes.

## Automatic backups

Open **Settings → Automatic backups** to copy the database to Amazon S3 or any S3-compatible storage on a schedule. Enter the bucket, an access key that can write, list and delete in it, how often to back up, and how many backups to keep. Leave the storage address empty for Amazon S3. AppRun writes, lists and deletes a small test file before it saves the settings, and stores the keys encrypted.

- Files are named `apprun-<instance>-<date>-<time>.sqlite` in the folder you choose. AppRun deletes only its own files once there are more than you keep.
- Settings shows the last five runs. A failed run is tried again later, and its reason is shown.
- To restore, download a file from the bucket and use **Settings → Database → Import database**. Keep `APPRUN_JWT_SECRET` somewhere else: without it, the credentials in a backup can't be read.
- Backups hold AppRun's own data: services, settings, variables and history. They don't hold your apps' data.

## Services, apps and workers

The console groups everything you deploy under **Services**. A service is one source, such as a Git repository, and is either an **App** (it has a web process, and can also have workers) or a **Worker** (background processes only). All processes in a service share one release image, so a single push or deploy updates the web process and its workers together. The API and database keep the name `application` for a service.

Open a service to see its live release, processes, replica controls and recent logs. Use **Add a worker to this app** to run a worker from the same image; on a service that is already live it starts immediately. The **Deployments** page lists releases across all services. Older `#/applications/…` console links redirect to `#/services/…`.

## Deployment sources

Services run a Git repository with a Dockerfile, or a Docker image. AppRun doesn't detect languages, so a repository needs a Dockerfile. See the [starter Dockerfiles](docs/dockerfiles.md) for Node, Python, Go and static sites. Git allows branch/tag selection, a repository-relative build context and Dockerfile, optional saved Git PAT or SSH deployment key. Use HTTPS for token credentials and a read-only token limited to the intended repository. Registry credentials specify the image's registry host and user. Secrets are encrypted using the instance secret and credential listings return metadata only.

An image deployment pulls and tags an immutable release; Git builds a versioned image. Add HTTP or worker processes to an application and deploy once for its definitions. Type commands as text, such as `python -m jobs.clean`. They run without a shell, so wrap pipes and `&&` in one: `sh -c "a && b"`. Process environment overrides take precedence over application values. Environment fields are masked by default and can be revealed individually in the console. Changes to the command, limits, variables, health path or container port apply from the next deployment, or to replicas started after the change. Running replicas keep what they went live with.

### Builds

Dockerfiles are built with BuildKit, so `RUN --mount=type=cache` and `RUN --mount=type=secret` work. Every variable of the service is available as a build secret with the same name, and isn't stored in the image:

```dockerfile
RUN --mount=type=secret,id=NPM_TOKEN,env=NPM_TOKEN npm ci
```

`.dockerignore` files are not applied. Builds start from a fresh clone, so only files in Git are included.

The console no longer offers Compose for new services. Existing Compose services keep working. Compose uses the existing template parser and image-based service installation. Compose stacks are managed separately from the gateway replica model. The template catalog may require network access. Remote servers can be listed, added, validated and monitored for connectivity. The release runtime currently targets the local Docker engine; cross-host gateway placement and remote execution require subsequent implementation.

## Deployments

Open a service's **Deployments** tab for progress, build output, cancellation and rollback. One deployment per service runs at a time. The log is split into steps with the time each took, and a failed deployment says why, for example which health path was checked and what it returned.

Cancelling keeps the current release. Rolling back deploys a retained image again with the current process settings. Compose services are replaced in place, so they can't be rolled back, or cancelled once replacement starts.

If AppRun restarts during a deployment, that deployment is marked as failed, the previous release stays live, and you can deploy again.

### Release command

Set a **Release command** in the service's settings to run something once per deployment, such as a database migration. It runs in the new image with the variables of the service's first process, after the build and before the new release starts.

- If it exits with an error, or runs longer than 30 minutes, the deployment fails and the current release stays live.
- Rollbacks don't run it. The current release is still serving while it runs, so keep migrations compatible with the previous version.

## GitHub

Open **Settings → GitHub → Connect GitHub**. GitHub creates a private GitHub App for this AppRun, in your account or an organization you name. The app can only read code. Then choose which repositories it may read.

After that, the New service form lists those repositories and their branches. Private ones need no credential. Turn on **Deploy on every push to this branch** and there is nothing else to set up:

- If `APPRUN_PUBLIC_URL` is a public address, GitHub tells AppRun about each push. AppRun also checks every 5 minutes, which finds pushes that never arrived because AppRun was down or a firewall blocked GitHub. Behind a firewall, allow `/api/v1/webhooks/github-app` for immediate deploys. Set the address before connecting, because GitHub stores it in the app. If it changes, disconnect and connect again.
- Otherwise, AppRun checks the branch every minute.

Pushes that arrive during a deployment are combined into one more deployment of the newest commit. The queue survives restarts. A rollback stays in place until the next push.

The **Repository** section of a service's settings shows how pushes reach AppRun and when the last one arrived. Deployments show the commit, branch and author, with links to GitHub.

Disconnecting removes the app's key from AppRun. Delete the app itself in GitHub under Settings → Developer settings → GitHub Apps.

### Without the GitHub App

Any Git URL works, with a saved Git token or SSH key for private repositories. To deploy on push from GitHub, open the service's settings, choose **GitHub webhook** and generate the URL and secret. Add them in the repository under Settings → Webhooks, with content type `application/json` and push events. GitHub must be able to reach `APPRUN_PUBLIC_URL`. AppRun checks the signature, repository and branch.

## Application logs

Open a service's Logs tab to view recent stdout and stderr from its containers. Lines from all processes are merged by time and shown in your local time. Filter by process, level or time range, search the text, or download what you see. New lines appear every five seconds.

The level is read from each line, in common formats such as `level=warn`, `"level":"error"`, `[ERROR]` or `WARN message`. Lines without one have no level. AppRun reads up to the last 2,000 lines of each container. Deploy logs are on the Deployments tab.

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

`external` and `none` modes leave proxy configuration independent. `managed_caddy` keeps domain routes in an existing Caddy HTTP server through its private admin API, using AppRun-owned route IDs. Changes are sent within a few seconds, and Caddy is checked every 60 seconds. Settings shows the last sync and any error. Once a minute AppRun also requests `/.well-known/apprun-check` on each domain, and Routes shows whether the domain reaches its app. Caddy must be reachable from AppRun and configured for DNS/TLS independently. Do not publish its admin API to the host or internet.

### Route discovery

`GET /api/v1/routes` accepts the configured bearer token or the administrator session. The response contains registered domains, application/process labels, stable advertised upstreams, enabled state and an authoritative revision hash. Compare hashes or the ETag to reconcile additions, changes and removals. The token does not authorize other APIs. Disabled routes retain their reservation but are marked disabled.

### caddy.daddy

caddy.daddy is the main proxy integration. AppRun adds your domains to it through its HTTP API, so the two can run on different servers with no shared Docker network.

There are two connections:

- **AppRun to caddy.daddy:** API calls to its admin address.
- **caddy.daddy to AppRun:** every domain is forwarded to one address, AppRun's shared app port (`APPRUN_INGRESS_PORT`). AppRun picks the app from the domain name.

To connect them:

1. Make the shared app port reachable from caddy.daddy. Compose publishes it on `127.0.0.1:3080` only. For a caddy.daddy on another server, set `APPRUN_INGRESS_LISTEN` in `.env` to an address it can reach, such as `10.0.0.5:3080`, then run `docker compose up -d`. Traffic on this port is plain HTTP, so use a private network or VPN, or allow only caddy.daddy's IP address in your firewall.
2. In caddy.daddy, open **Settings → API access keys** and create a key. Allow `domain.set`, `domain.remove` and `domain.list`, your domains, and forwarding only to the address from step 1.
3. In AppRun, open **Settings → caddy.daddy → Connect** and enter caddy.daddy's address, the key and the address from step 1. That last address is filled in with this server's detected public IP; change it if you use a private one. The connection is tested before it is saved, and the key is stored encrypted. Use an `https://` address unless both are on a private network.
4. Point each domain's DNS at caddy.daddy, or let caddy.daddy do it in Route53 as described below.

Domain changes are sent within a few seconds. caddy.daddy is also checked every 60 seconds, which repairs missing hosts and catches up after an outage. Deploying, scaling and stopping an app don't change caddy.daddy. **Routes** shows the state of each domain:

| State | Meaning |
| --- | --- |
| Connected | caddy.daddy forwards the domain to AppRun |
| Domain in use | caddy.daddy already uses the domain for something else. AppRun leaves it alone |
| Changed by hand | Someone changed where the host forwards, or turned it off, in caddy.daddy. AppRun leaves it alone |
| Not added | caddy.daddy refused the domain. The reason is shown |

#### Visitor IP addresses

Apps get each visitor's IP address in the `X-Forwarded-For` and `X-Real-IP` headers. AppRun works it out and replaces whatever the visitor sent, so it can't be faked.

- **The proxy reaches AppRun from a private address** (same machine, Docker, private network or VPN): nothing to set up.
- **The proxy reaches AppRun from a public address:** add that address to `APPRUN_TRUSTED_PROXIES` in `.env`, then run `docker compose up -d`. Until then, apps see the proxy's address instead of the visitor's.

The proxy must add the visitor to `X-Forwarded-For`, which Caddy does on its own. With a CDN in front of Caddy, set Caddy's `trusted_proxies` to the CDN's ranges too, and list them in `APPRUN_TRUSTED_PROXIES`.

#### DNS records in Route53

If Route53 is set up in caddy.daddy, turn on **Manage DNS records in Route53** in the connection. caddy.daddy then creates a record for each domain it serves for AppRun. It is off by default.

- A record that already points elsewhere is never replaced. Routes shows the conflict, and the domain is still added to caddy.daddy.
- When a domain is deleted, its record is removed only if AppRun had it created.
- Refused records are tried again every 10 minutes, or right away when you save the connection.

AppRun asks caddy.daddy to leave DNS out of its regular checks, so they don't query Route53. Versions of caddy.daddy without the `skipDns` option still work.

#### What AppRun changes

AppRun removes only hosts it created, when you delete the domain or its app. Other settings you add to a host in caddy.daddy, such as access lists and headers, are kept. Disconnecting leaves every host in place. Wildcard domains can't be added through the API, so add `*.example.com` in caddy.daddy yourself. `managed_caddy` mode can't be combined with caddy.daddy.

## Workers

Workers have no gateway endpoint. Continuous workers maintain desired replicas using the configured Docker restart policy. Scheduled workers use a five-field cron expression in the configured timezone, skip overlapping scheduled executions and record durable execution IDs. The scheduler evaluates the current minute and deduplicates scheduled slots. It does not replay past minutes after downtime. On-demand runs use the selected release and generate execution IDs, logs and exit status. Cancellation and timeout stop the temporary container with a grace period. Logs are bounded to recent output; jobs should be idempotent. Continuous runtime measures the container replica lifecycle, not internal jobs.

### Retries

Scheduled and on-demand workers can retry after a failure or timeout. Set **Retries after a failure** (0 to 20) and the wait between them. A retry uses the release that is live at that moment. A new run replaces a waiting retry, and you can cancel one in the worker's run history. Cancelled runs aren't retried.

## Reports

Requests never wait for the database. Domains and healthy replicas are kept in memory, and read again within a quarter of a second of any change, always before a container is stopped.

Every HTTP request passing through the gateway is counted, including unavailable/error responses. Totals are added up in memory and saved every 2 seconds and on shutdown, so a crash loses at most the last 2 seconds. Under heavy traffic, up to 2,000 requests per save are also listed one by one in the access log; the rest are only counted. Recent access logs omit query strings, request bodies, client IPs and headers. Domains are attributed only when matching an app's registered domain. The persisted per-minute/hour counters report request volume, error rate and response-header latency. P95 is an estimate from merged histogram bins. Long response streaming duration and external-proxy cache hits are outside the observed latency/traffic coverage. The bounded ingestion buffer preserves request handling and reports dropped samples since the last process start. Recent buffered samples may be lost on abrupt termination.

Worker reports use durable execution results and replica runtime intervals. Scheduled/on-demand durations measure execution time; continuous runtime sums replica running intervals. The initial retention policy keeps execution records for 30 days and uses the configurable HTTP retention variables above.

Resource reports sample running local Docker containers every minute with bounded concurrency and retain 30 days of observations. CPU is expressed in percent of one core (100% is one fully used core); memory is Docker-reported usage in MiB, including cache. Values are summed across containers for each process and application before calculating average and peak usage. Reports identify missing or partial samples and show the latest available observation within three minutes of the selected period's end. Short-lived worker executions may finish between samples; their execution outcome and runtime remain in worker reports. Compose applications include labeled services and tracked legacy containers. Remote hosts and untracked containers do not provide resource samples.

## Build and development

Rust 1.91.1 or compatible newer toolchain, Docker, an OpenSSL development package and SQLite are required to build the binary. SQLx compile-time metadata is committed. To compile without running tests:

```sh
SQLX_OFFLINE=true cargo check --workspace --locked
SQLX_OFFLINE=true cargo build --release --locked --bin apprun
```

The Dockerfile uses Cargo Chef with the same Rust flags for dependency and final compilation, and strips the release executable. No Node, Bun or frontend build stage is required. Runtime memory, image size and build performance depend on the host and workload; quantitative benchmarks have not been recorded.
