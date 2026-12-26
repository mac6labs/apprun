-- Coalesce pushes received during an in-flight deployment into one follow-up release.
CREATE TABLE auto_deploy_pending (
    application_id TEXT PRIMARY KEY REFERENCES applications(id) ON DELETE CASCADE,
    webhook_id TEXT NOT NULL REFERENCES webhooks(id) ON DELETE CASCADE,
    branch TEXT NOT NULL,
    repository_url TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
);
