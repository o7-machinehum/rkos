use crate::{AppError, AppResult};
use anyhow::{Context, Result};
use argon2::{
    Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString,
};
use c2kit_common::{CHECKIN_INTERVAL, valid_token};
use hyper::StatusCode;
use openssl::{rand::rand_bytes, sha::sha256};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    fmt::Write,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;

pub const SESSION_AGE: i64 = 8 * 60 * 60;

pub type SharedStore = Arc<Mutex<Store>>;

pub async fn with_store<T, F>(store: SharedStore, operation: F) -> AppResult<T>
where
    T: Send + 'static,
    F: FnOnce(&mut Store) -> AppResult<T> + Send + 'static,
{
    let mut store = store.lock_owned().await;
    tokio::task::spawn_blocking(move || operation(&mut store))
        .await
        .context("Database worker failed")?
}

fn unix_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut result, "{byte:02x}").unwrap();
    }
    result
}

fn random_token() -> Result<String> {
    let mut bytes = [0; 32];
    rand_bytes(&mut bytes)?;
    Ok(hex(&bytes))
}

fn token_hash(token: &str) -> String {
    hex(&sha256(token.as_bytes()))
}

fn hash_password(password: &str) -> Result<String> {
    let mut salt = [0; 16];
    rand_bytes(&mut salt)?;
    let salt = SaltString::encode_b64(&salt)?;
    // Match libsodium's interactive Argon2id parameters and PHC format.
    let params = Params::new(65_536, 2, 1, Some(32))?;
    Ok(
        Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
            .hash_password(password.as_bytes(), &salt)?
            .to_string(),
    )
}

fn validate_password(password: &str) -> AppResult<()> {
    if password.len() > 128 || password.chars().take(8).count() < 8 {
        return Err(AppError::Rejected(
            StatusCode::BAD_REQUEST,
            "Use at least 8 characters and at most 128 bytes.",
        ));
    }
    Ok(())
}

#[derive(Default)]
struct RateLimit {
    count: u8,
    until: Option<Instant>,
}

impl RateLimit {
    fn check(&mut self, limit: u8, message: &'static str) -> AppResult<()> {
        let now = Instant::now();
        if self.until.is_none_or(|until| now >= until) {
            self.count = 0;
            self.until = Some(now + Duration::from_secs(60));
        }
        if self.count >= limit {
            return Err(AppError::Rejected(StatusCode::TOO_MANY_REQUESTS, message));
        }
        self.count += 1;
        Ok(())
    }
}

pub struct Store {
    db: Connection,
    dummy_password: String,
    registrations: RateLimit,
    logins: RateLimit,
    recoveries: RateLimit,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let mut db = Connection::open(path)
            .with_context(|| format!("Could not open SQLite database {}", path.display()))?;
        db.execute_batch("PRAGMA foreign_keys = ON")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx
            .query_row(
                "SELECT 1 FROM pragma_table_info('accounts') WHERE name = 'email'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
        {
            tx.execute_batch(
                "
                ALTER TABLE accounts RENAME COLUMN email TO username;
                ALTER TABLE sessions RENAME COLUMN email TO username;
                ALTER TABLE accounts ADD COLUMN recovery_hash TEXT;
            ",
            )?;
        }
        let old_devices = tx.query_row(
            "
            SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type='table' AND name='devices')
                AND NOT EXISTS (SELECT 1 FROM pragma_table_info('devices') WHERE name='name')
        ",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        if old_devices {
            tx.execute_batch("ALTER TABLE devices RENAME TO old_devices")?;
        }
        tx.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS accounts (
                username TEXT PRIMARY KEY,
                password TEXT NOT NULL,
                recovery_hash TEXT
            );
            CREATE TABLE IF NOT EXISTS sessions (
                token TEXT PRIMARY KEY,
                username TEXT NOT NULL REFERENCES accounts(username),
                expires INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS devices (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL DEFAULT '',
                username TEXT NOT NULL REFERENCES accounts(username),
                key_hash TEXT NOT NULL UNIQUE,
                last_seen INTEGER,
                connected_at INTEGER,
                address TEXT,
                specs TEXT
            );
        ",
        )?;
        if old_devices {
            tx.execute_batch("
                INSERT INTO devices (id, username, key_hash, last_seen, connected_at, address, specs)
                    SELECT id, username, key_hash, last_seen, connected_at, address, specs FROM old_devices;
                DROP TABLE old_devices;
            ")?;
        }
        tx.execute_batch("CREATE INDEX IF NOT EXISTS devices_by_username ON devices(username)")?;
        if tx
            .query_row(
                "SELECT 1 FROM pragma_table_info('accounts') WHERE name = 'device_key'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
        {
            tx.execute_batch("
                INSERT INTO devices (username, key_hash, last_seen)
                    SELECT username, device_key, last_seen FROM accounts WHERE device_key IS NOT NULL;
                UPDATE accounts SET device_key = NULL, last_seen = NULL WHERE device_key IS NOT NULL;
            ")?;
        }
        tx.commit()?;
        Ok(Self {
            db,
            dummy_password: hash_password(&random_token()?)?,
            registrations: RateLimit::default(),
            logins: RateLimit::default(),
            recoveries: RateLimit::default(),
        })
    }

    pub fn register(&mut self, username: &str, password: &str) -> AppResult<()> {
        if username.is_empty()
            || username.len() > 32
            || !username.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'_' | b'-')
            })
        {
            return Err(AppError::Rejected(
                StatusCode::BAD_REQUEST,
                "Use 1 to 32 letters, numbers, dots, underscores, or hyphens for your username.",
            ));
        }
        validate_password(password)?;
        self.registrations
            .check(12, "Too many signup requests. Try again in a minute.")?;
        let rows = self.db.execute(
            "INSERT INTO accounts (username, password) VALUES (?1, ?2) ON CONFLICT(username) DO NOTHING",
            params![username, hash_password(password)?],
        )?;
        if rows != 1 {
            return Err(AppError::Rejected(
                StatusCode::CONFLICT,
                "That username is already taken.",
            ));
        }
        Ok(())
    }

    pub fn login(
        &mut self,
        username: &str,
        password: &str,
        old_token: &str,
        replace_key: bool,
    ) -> AppResult<(String, Option<String>)> {
        let incorrect = || {
            AppError::Rejected(
                StatusCode::UNAUTHORIZED,
                "Username or password is incorrect.",
            )
        };
        if username.is_empty()
            || username.len() > 254
            || password.is_empty()
            || password.len() > 128
        {
            return Err(incorrect());
        }
        self.logins
            .check(30, "Too many sign-in attempts. Try again in a minute.")?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let account: Option<(String, Option<String>)> = tx.query_row(
            "SELECT password, recovery_hash FROM accounts WHERE username = ?1 AND password IS NOT NULL",
            [username],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let hash = account
            .as_ref()
            .map_or(&self.dummy_password, |(hash, _)| hash);
        let verified = PasswordHash::new(hash).is_ok_and(|hash| {
            Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
        });
        let Some((_, recovery_hash)) = account.filter(|_| verified) else {
            return Err(incorrect());
        };
        let now = unix_time();
        let token = random_token()?;
        tx.execute(
            "DELETE FROM sessions WHERE expires <= ?1 OR token = ?2",
            params![now, token_hash(old_token)],
        )?;
        tx.execute(
            "INSERT INTO sessions (token, username, expires) VALUES (?1, ?2, ?3)",
            params![token_hash(&token), username, now + SESSION_AGE],
        )?;
        let mut recovery_key = None;
        if replace_key || recovery_hash.as_deref().unwrap_or_default().is_empty() {
            let replacement = random_token()?;
            let rows = tx.execute(
                "UPDATE accounts SET recovery_hash = ?1 WHERE username = ?2 AND (recovery_hash IS NULL OR ?3)",
                params![token_hash(&replacement), username, replace_key],
            )?;
            if rows == 1 {
                recovery_key = Some(replacement);
            }
        }
        tx.commit()?;
        Ok((token, recovery_key))
    }

    pub fn recover(&mut self, username: &str, key: &str, password: &str) -> AppResult<String> {
        let incorrect = || {
            AppError::Rejected(
                StatusCode::UNAUTHORIZED,
                "Username or recovery key is incorrect.",
            )
        };
        validate_password(password)?;
        if username.is_empty() || username.len() > 254 || !valid_token(key.as_bytes()) {
            return Err(incorrect());
        }
        self.recoveries
            .check(30, "Too many recovery attempts. Try again in a minute.")?;
        let digest = token_hash(key);
        let exists = self
            .db
            .query_row(
                "SELECT 1 FROM accounts WHERE username = ?1 AND recovery_hash = ?2",
                params![username, digest],
                |_| Ok(()),
            )
            .optional()?;
        if exists.is_none() {
            return Err(incorrect());
        }
        let password = hash_password(password)?;
        let replacement = random_token()?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE accounts SET password = ?1, recovery_hash = ?2 WHERE username = ?3 AND recovery_hash = ?4",
            params![password, token_hash(&replacement), username, digest],
        )?;
        if rows != 1 {
            return Err(incorrect());
        }
        tx.execute("DELETE FROM sessions WHERE username = ?1", [username])?;
        tx.commit()?;
        Ok(replacement)
    }

    pub fn account(&self, token: &str, message: &'static str) -> AppResult<String> {
        if valid_token(token.as_bytes())
            && let Some(username) = self
                .db
                .query_row(
                    "SELECT username FROM sessions WHERE token = ?1 AND expires > ?2",
                    params![token_hash(token), unix_time()],
                    |row| row.get(0),
                )
                .optional()?
        {
            return Ok(username);
        }
        Err(AppError::Rejected(StatusCode::UNAUTHORIZED, message))
    }

    pub fn logout(&self, token: &str) -> AppResult<()> {
        if valid_token(token.as_bytes()) {
            self.db
                .execute("DELETE FROM sessions WHERE token = ?1", [token_hash(token)])?;
        }
        Ok(())
    }

    pub fn devices(&self, username: &str) -> AppResult<Value> {
        let mut query = self.db.prepare("
            SELECT id, last_seen, connected_at, address, specs, name FROM devices WHERE username = ?1 ORDER BY id
        ")?;
        let cutoff = unix_time() - (CHECKIN_INTERVAL * 3).as_secs() as i64;
        let devices = query
            .query_map([username], |row| {
                let last_seen = row.get::<_, Option<i64>>(1)?.unwrap_or_default();
                let specs = row
                    .get::<_, Option<String>>(4)?
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok());
                Ok(json!({
                    "id": row.get::<_, i64>(0)?,
                    "name": row.get::<_, String>(5)?,
                    "lastSeen": last_seen,
                    "connectedAt": row.get::<_, Option<i64>>(2)?.unwrap_or_default(),
                    "address": row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    "online": last_seen > cutoff,
                    "specs": specs.filter(Value::is_object).unwrap_or_else(|| json!({})),
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({ "username": username, "devices": devices }))
    }

    pub fn device_key(&self, username: &str, id: Option<i64>) -> AppResult<Value> {
        let key = random_token()?;
        let digest = token_hash(&key);
        let id = if let Some(id) = id {
            let rows = self.db.execute("
                UPDATE devices SET key_hash = ?1, last_seen = NULL, connected_at = NULL, address = NULL
                WHERE username = ?2 AND id = ?3
            ", params![digest, username, id])?;
            require_device(rows)?;
            id
        } else {
            self.db.execute(
                "INSERT INTO devices (key_hash, username) VALUES (?1, ?2)",
                params![digest, username],
            )?;
            self.db.last_insert_rowid()
        };
        Ok(json!({ "id": id, "key": key }))
    }

    pub fn rename_device(&self, username: &str, id: i64, name: &str) -> AppResult<()> {
        require_device(self.db.execute(
            "UPDATE devices SET name = ?3 WHERE username = ?1 AND id = ?2",
            params![username, id, name],
        )?)
    }

    pub fn delete_device(&self, username: &str, id: i64) -> AppResult<()> {
        require_device(self.db.execute(
            "DELETE FROM devices WHERE username = ?1 AND id = ?2",
            params![username, id],
        )?)
    }

    pub fn check_in(
        &self,
        key: &str,
        address: &str,
        first: bool,
        specs: Option<&str>,
    ) -> AppResult<bool> {
        let rows = self.db.execute("
            UPDATE devices SET last_seen = ?1, connected_at = CASE WHEN ?2 THEN ?1 ELSE connected_at END,
                address = ?3, specs = COALESCE(?4, specs)
            WHERE key_hash = ?5
        ", params![unix_time(), first, address, specs, token_hash(key)])?;
        Ok(rows == 1)
    }
}

fn require_device(rows: usize) -> AppResult<()> {
    if rows == 1 {
        Ok(())
    } else {
        Err(AppError::Rejected(
            StatusCode::NOT_FOUND,
            "Device not found.",
        ))
    }
}
