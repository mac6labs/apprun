# TODO

**Direction:** a service is built from a Dockerfile or runs a Docker image. AppRun does not detect languages or build without a Dockerfile.

Everything planned so far is done. How it works is in [DOCUMENTATION.md](DOCUMENTATION.md).

## Done

- [x] **Stuck deploys**: a restart during a deploy no longer blocks the service. The deploy is marked as failed, and the live release stays.
- [x] **Release command**: runs once per deploy, before the new release starts. A failure keeps the current release live.
- [x] **BuildKit**: cache and secret mounts work. Each service variable is available as a build secret.
- [x] **Automatic backups to S3** and S3-compatible storage, on a schedule, keeping a set number.
- [x] **Job retries**: a limit and a delay for scheduled and on-demand workers.
- [x] **Deploy from GitHub**: connect a GitHub App, then pick a repository and branch. Pushes deploy without a webhook to set up.
- [x] **GitHub in the console**: commit, branch, author and links on services and deployments, and how pushes arrive.
- [x] **Logs**: one view for all processes, with search, filters, time range, colors, local times and download. Deploy logs are split into steps and end with a plain reason when they fail.
- [x] **caddy.daddy over HTTP**: domains sync on change and every 60 seconds.
- [x] **Route53 records through caddy.daddy**: off by default.
- [x] **caddy.daddy `skipDns`**: regular checks no longer query Route53. This needs the matching change in the caddy.daddy repo. Older versions still work, but keep querying it.
- [x] **`managed_caddy` sync and status**: changes are sent within seconds and checked every 60. Settings and Routes show the state.
- [x] **Dockerfile or image only**: Compose is hidden for new services, `nixpacks` is removed, and [starter Dockerfiles](docs/dockerfiles.md) are in the docs.
- [x] **Disk use**: the build cache is trimmed after each build, and images of failed deploys are deleted.
- [x] **Versioned releases**: version tags publish images and binaries, only when the checks pass.

## Ideas, not planned yet

- [ ] **Apply `.dockerignore`**: builds send every file in the repository.
- [ ] **Deploy to remote servers**: they can be added and monitored, but releases only run on the local Docker engine. The Servers page is hidden until this works. `APPRUN_REMOTE_SERVERS=true` shows it.

## Not planned

- Builds without a Dockerfile.
- A separate static site service type. Use the static site Dockerfile example instead.
- Password-restricted access. Handle it in the reverse proxy, for example with Caddy `basic_auth`.
- Persistent volumes. Apps keep their data in an external database or storage service.
- Traefik integration. caddy.daddy is the main one.
