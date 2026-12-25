CREATE TABLE worker_executions (
    id TEXT PRIMARY KEY,
    process_id TEXT NOT NULL REFERENCES processes(id) ON DELETE CASCADE,
    release_id TEXT NOT NULL REFERENCES deployments(id),
    trigger TEXT NOT NULL,
    scheduled_at INTEGER,
    started_at INTEGER,
    finished_at INTEGER,
    status TEXT NOT NULL,
    container_id TEXT,
    exit_code INTEGER,
    logs TEXT NOT NULL DEFAULT '',
    UNIQUE(process_id, scheduled_at)
);
CREATE UNIQUE INDEX worker_active ON worker_executions(process_id) WHERE status IN ('queued','running','cancelling');
CREATE INDEX worker_history ON worker_executions(process_id,started_at);
CREATE TABLE worker_runtime (
    replica_id TEXT PRIMARY KEY,
    process_id TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    finished_at INTEGER
);
CREATE INDEX worker_runtime_process ON worker_runtime(process_id,started_at);
CREATE TABLE http_access_logs (
    request_id TEXT PRIMARY KEY,
    process_id TEXT NOT NULL,
    application_id TEXT NOT NULL,
    server_id TEXT NOT NULL,
    domain TEXT NOT NULL,
    method TEXT NOT NULL,
    status INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    timestamp INTEGER NOT NULL
);
CREATE INDEX http_access_time ON http_access_logs(timestamp);
CREATE TABLE http_traffic (
    bucket INTEGER NOT NULL,
    resolution INTEGER NOT NULL,
    process_id TEXT NOT NULL,
    application_id TEXT NOT NULL,
    server_id TEXT NOT NULL,
    domain TEXT NOT NULL,
    requests INTEGER NOT NULL,
    errors INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL,
    PRIMARY KEY(bucket,resolution,process_id,domain)
);
CREATE INDEX http_traffic_time ON http_traffic(resolution,bucket);
