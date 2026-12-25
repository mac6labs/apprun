CREATE TABLE credentials (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL CHECK (kind IN ('git_token','ssh_key','registry')),
    username TEXT,
    server TEXT,
    secret_encrypted TEXT NOT NULL
);
CREATE TABLE application_sources (
    application_id TEXT PRIMARY KEY REFERENCES applications(id) ON DELETE CASCADE,
    image TEXT,
    build_context TEXT NOT NULL DEFAULT '.',
    credential_id TEXT REFERENCES credentials(id) ON DELETE SET NULL,
    compose_path TEXT
);
CREATE TABLE process_environment (
    process_id TEXT NOT NULL REFERENCES processes(id) ON DELETE CASCADE,
    key TEXT NOT NULL,
    value_encrypted TEXT NOT NULL,
    PRIMARY KEY(process_id,key)
);
