CREATE TABLE resource_samples (
    timestamp INTEGER NOT NULL,
    application_id TEXT NOT NULL REFERENCES applications(id) ON DELETE CASCADE,
    process_id TEXT NOT NULL,
    cpu_percent REAL,
    memory_mb REAL,
    sampled INTEGER NOT NULL,
    containers INTEGER NOT NULL,
    PRIMARY KEY(timestamp, application_id, process_id)
);
CREATE INDEX resource_application_time ON resource_samples(application_id, timestamp);
