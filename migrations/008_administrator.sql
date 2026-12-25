CREATE TABLE administrator (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    user_id TEXT NOT NULL REFERENCES users(id)
);
INSERT INTO administrator (singleton, user_id)
SELECT 1, id FROM users WHERE role = 'admin'
AND (SELECT COUNT(*) FROM users WHERE role = 'admin') = 1;

CREATE TABLE sessions (
    token_hash TEXT PRIMARY KEY,
    expires_at INTEGER NOT NULL
);
