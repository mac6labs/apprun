-- What AppRun last sent to caddy.daddy for each domain. No foreign key to
-- domains: a row outlives its domain until the host has been removed there.
CREATE TABLE caddy_daddy_routes (
    domain TEXT PRIMARY KEY NOT NULL,
    upstream TEXT NOT NULL,
    -- 1 only for hosts AppRun created. Others are never changed or removed.
    owned INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL,
    message TEXT,
    health TEXT,
    certificate TEXT,
    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
);
