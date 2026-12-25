CREATE TABLE http_latency_histogram (
    bucket INTEGER NOT NULL,
    resolution INTEGER NOT NULL,
    process_id TEXT NOT NULL,
    application_id TEXT NOT NULL,
    server_id TEXT NOT NULL,
    domain TEXT NOT NULL,
    upper_ms INTEGER NOT NULL,
    count INTEGER NOT NULL,
    PRIMARY KEY(bucket,resolution,process_id,domain,upper_ms)
);
CREATE INDEX http_latency_time ON http_latency_histogram(resolution,bucket);
ALTER TABLE replicas ADD COLUMN restart_count INTEGER NOT NULL DEFAULT 0;
CREATE TABLE worker_restarts (
    replica_id TEXT NOT NULL,
    process_id TEXT NOT NULL,
    observed_at INTEGER NOT NULL,
    count INTEGER NOT NULL
);
CREATE INDEX worker_restarts_time ON worker_restarts(observed_at);
ALTER TABLE processes ADD COLUMN restart_policy TEXT NOT NULL DEFAULT 'unless-stopped' CHECK(restart_policy IN ('no','always','unless-stopped','on-failure'));
ALTER TABLE processes ADD COLUMN stop_grace_seconds INTEGER NOT NULL DEFAULT 10 CHECK(stop_grace_seconds BETWEEN 1 AND 300);
UPDATE deployments SET status='failed', finished_at=strftime('%Y-%m-%dT%H:%M:%SZ','now') WHERE status IN ('queued','cloning','building','deploying');
CREATE UNIQUE INDEX one_active_deployment ON deployments(application_id) WHERE status IN ('queued','cloning','building','deploying');
