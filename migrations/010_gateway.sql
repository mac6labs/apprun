CREATE TABLE port_reservations (
    process_id TEXT PRIMARY KEY REFERENCES processes(id) ON DELETE CASCADE,
    server_id TEXT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    port INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
    UNIQUE(server_id, port)
);
ALTER TABLE domains ADD COLUMN process_id TEXT REFERENCES processes(id) ON DELETE CASCADE;
UPDATE domains SET process_id = application_id WHERE EXISTS (SELECT 1 FROM processes WHERE id = application_id);
