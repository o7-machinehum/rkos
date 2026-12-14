PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS accounts (
    username TEXT PRIMARY KEY,
    password TEXT NOT NULL,
    email_address TEXT NOT NULL COLLATE NOCASE,
    email_verified INTEGER NOT NULL DEFAULT 0
);

CREATE UNIQUE INDEX IF NOT EXISTS verified_account_email ON accounts(email_address)
    WHERE email_verified = 1;

CREATE TABLE IF NOT EXISTS account_email_links (
    username TEXT NOT NULL REFERENCES accounts(username),
    purpose TEXT NOT NULL,
    digest TEXT NOT NULL UNIQUE,
    expires INTEGER NOT NULL,
    PRIMARY KEY (username, purpose)
);

CREATE TABLE IF NOT EXISTS sessions (
    token TEXT PRIMARY KEY,
    username TEXT NOT NULL REFERENCES accounts(username),
    expires INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS terms_acceptances (
    username TEXT NOT NULL REFERENCES accounts(username) ON DELETE CASCADE,
    version TEXT NOT NULL,
    accepted_at INTEGER NOT NULL,
    PRIMARY KEY (username, version)
);

CREATE TABLE IF NOT EXISTS devices (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL DEFAULT '',
    username TEXT NOT NULL REFERENCES accounts(username),
    key_hash TEXT NOT NULL UNIQUE,
    last_seen INTEGER,
    address TEXT,
    specs TEXT
);

CREATE INDEX IF NOT EXISTS devices_by_username ON devices(username);

CREATE TABLE IF NOT EXISTS firmware_updates (
    id INTEGER NOT NULL DEFAULT (max(1, abs(random()))),
    device_id INTEGER PRIMARY KEY REFERENCES devices(id) ON DELETE CASCADE,
    bytes INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'queued',
    detail TEXT NOT NULL DEFAULT ''
);
