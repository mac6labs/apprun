CREATE TABLE processes (
    id TEXT PRIMARY KEY,
    application_id TEXT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('http', 'worker')),
    mode TEXT NOT NULL DEFAULT 'continuous' CHECK (mode IN ('continuous','scheduled','on_demand')),
    command TEXT,
    container_port INTEGER CHECK (container_port BETWEEN 1 AND 65535),
    desired_replicas INTEGER NOT NULL DEFAULT 1 CHECK (desired_replicas BETWEEN 1 AND 32),
    enabled INTEGER NOT NULL DEFAULT 1,
    health_path TEXT NOT NULL DEFAULT '/',
    cpu_limit REAL,
    memory_limit INTEGER,
    schedule TEXT,
    timezone TEXT NOT NULL DEFAULT 'UTC',
    timeout_seconds INTEGER NOT NULL DEFAULT 1800 CHECK(timeout_seconds > 0),
    active_release_id TEXT REFERENCES deployments(id) ON DELETE SET NULL,
    UNIQUE(application_id, name),
    CHECK (kind = 'http' OR container_port IS NULL),
    CHECK (kind = 'worker' OR mode = 'continuous')
);
INSERT INTO processes(id, application_id, name, kind, container_port, enabled, cpu_limit, memory_limit, active_release_id)
SELECT a.id, a.id, 'web', 'http', a.port, a.status <> 'stopped', a.cpu_limit, a.memory_limit,
    (SELECT d.id FROM deployments d WHERE d.application_id = a.id AND d.status = 'running' ORDER BY d.started_at DESC LIMIT 1)
FROM applications a WHERE a.build_strategy <> 'docker_compose';
CREATE TABLE replicas (
    id TEXT PRIMARY KEY,
    process_id TEXT NOT NULL REFERENCES processes(id) ON DELETE CASCADE,
    release_id TEXT NOT NULL REFERENCES deployments(id) ON DELETE CASCADE,
    container_id TEXT NOT NULL UNIQUE,
    address TEXT,
    status TEXT NOT NULL DEFAULT 'starting',
    started_at INTEGER NOT NULL DEFAULT (unixepoch())
);
INSERT INTO replicas (id, process_id, release_id, container_id, status)
SELECT d.id, p.id, d.id, d.container_id, 'running' FROM processes p JOIN deployments d ON p.active_release_id = d.id WHERE d.container_id IS NOT NULL;
CREATE INDEX replicas_process ON replicas(process_id);
