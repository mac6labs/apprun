-- Release command, job retries, GitHub, build details and backups.
ALTER TABLE application_sources ADD COLUMN release_command TEXT;

ALTER TABLE processes ADD COLUMN max_retries INTEGER NOT NULL DEFAULT 0 CHECK(max_retries BETWEEN 0 AND 20);
ALTER TABLE processes ADD COLUMN retry_delay_seconds INTEGER NOT NULL DEFAULT 60 CHECK(retry_delay_seconds BETWEEN 1 AND 86400);
ALTER TABLE worker_executions ADD COLUMN attempt INTEGER NOT NULL DEFAULT 1;
ALTER TABLE worker_executions ADD COLUMN retry_at INTEGER;
CREATE INDEX worker_retries ON worker_executions(retry_at) WHERE retry_at IS NOT NULL;

ALTER TABLE deployments ADD COLUMN branch TEXT;
ALTER TABLE deployments ADD COLUMN trigger TEXT;
ALTER TABLE deployments ADD COLUMN commit_author TEXT;
ALTER TABLE deployments ADD COLUMN commit_login TEXT;
ALTER TABLE deployments ADD COLUMN commit_avatar TEXT;
ALTER TABLE deployments ADD COLUMN failure TEXT;

-- The nixpacks strategy was never implemented. Its services were built from their Dockerfile.
UPDATE applications SET build_strategy='dockerfile' WHERE build_strategy='nixpacks';

-- Pushes seen through the GitHub App, or by checking the branch.
CREATE TABLE github_pushes (
    id TEXT PRIMARY KEY,
    application_id TEXT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
    source TEXT NOT NULL,
    branch TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    commit_message TEXT,
    author TEXT,
    status TEXT NOT NULL,
    deployment_id TEXT REFERENCES deployments(id) ON DELETE SET NULL,
    received_at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX github_pushes_application ON github_pushes(application_id,received_at);

-- A waiting push no longer needs a per-service webhook.
CREATE TABLE auto_deploy_pending_next (
    application_id TEXT PRIMARY KEY REFERENCES applications(id) ON DELETE CASCADE,
    webhook_id TEXT REFERENCES webhooks(id) ON DELETE CASCADE,
    branch TEXT NOT NULL,
    repository_url TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
);
INSERT INTO auto_deploy_pending_next SELECT * FROM auto_deploy_pending;
DROP TABLE auto_deploy_pending;
ALTER TABLE auto_deploy_pending_next RENAME TO auto_deploy_pending;

CREATE TABLE backup_runs (
    id TEXT PRIMARY KEY,
    trigger TEXT NOT NULL,
    status TEXT NOT NULL,
    object_key TEXT,
    size INTEGER,
    message TEXT,
    started_at INTEGER NOT NULL DEFAULT (unixepoch()),
    finished_at INTEGER
);
CREATE INDEX backup_runs_time ON backup_runs(started_at);

-- DNS records AppRun asked caddy.daddy to manage: "set", "existing" or "error".
ALTER TABLE caddy_daddy_routes ADD COLUMN dns TEXT;
ALTER TABLE caddy_daddy_routes ADD COLUMN dns_message TEXT;
ALTER TABLE caddy_daddy_routes ADD COLUMN dns_checked_at INTEGER;

-- What a running replica is checked on, so saving a new health path or port
-- doesn't take the live release down before the next deploy.
ALTER TABLE replicas ADD COLUMN health_path TEXT;
ALTER TABLE replicas ADD COLUMN container_port INTEGER;
UPDATE replicas SET health_path=(SELECT health_path FROM processes p WHERE p.id=replicas.process_id),container_port=(SELECT container_port FROM processes p WHERE p.id=replicas.process_id);
