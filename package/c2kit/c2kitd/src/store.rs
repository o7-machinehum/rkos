mod accounts;
mod firmware;

use crate::{AppError, AppResult};
pub use accounts::{Accounts, Login, SESSION_AGE, TERMS_VERSION};
use anyhow::{Context, Result};
use c2kit_common::{CHECKIN_INTERVAL, JobResult};
use hyper::StatusCode;
use openssl::{rand::rand_bytes, sha::sha256};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fmt::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, oneshot};

const DEVICE_NOT_FOUND: AppError = AppError::Rejected(StatusCode::NOT_FOUND, "Device not found.");

pub type SharedStore = Arc<Mutex<Store>>;

pub struct LiveDiagnostic {
    pub command: String,
    pub result: oneshot::Sender<JobResult>,
}

struct DiagnosticSlot {
    key_hash: String,
    sender: oneshot::Sender<LiveDiagnostic>,
}

pub async fn with_store<S, T, F>(store: Arc<Mutex<S>>, operation: F) -> AppResult<T>
where
    S: Send + 'static,
    T: Send + 'static,
    F: FnOnce(&mut S) -> AppResult<T> + Send + 'static,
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

pub(crate) fn hex(bytes: &[u8]) -> String {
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

pub struct Store {
    db: Connection,
    firmware_dir: PathBuf,
    diagnostic_slots: HashMap<i64, DiagnosticSlot>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)
            .with_context(|| format!("Could not open SQLite database {}", path.display()))?;
        db.execute_batch(include_str!("schema.sql"))?;
        let store = Self {
            db,
            firmware_dir: path.with_extension("updates"),
            diagnostic_slots: HashMap::new(),
        };
        store.clean_firmware_uploads()?;
        Ok(store)
    }

    pub fn devices(&self, username: &str) -> AppResult<Value> {
        let mut query = self.db.prepare(
            "SELECT d.id, d.name, d.last_seen, d.address, d.specs, f.state, f.detail
             FROM devices d LEFT JOIN firmware_updates f ON f.device_id = d.id
             WHERE d.username = ?1 ORDER BY d.id",
        )?;
        let cutoff = unix_time() - (CHECKIN_INTERVAL * 3).as_secs() as i64;
        let devices = query
            .query_map([username], |row| {
                let last_seen = row.get::<_, Option<i64>>("last_seen")?.unwrap_or_default();
                let specs = row
                    .get::<_, Option<String>>("specs")?
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok());
                Ok(json!({
                    "id": row.get::<_, i64>("id")?,
                    "name": row.get::<_, String>("name")?,
                    "lastSeen": last_seen,
                    "address": row.get::<_, Option<String>>("address")?,
                    "online": last_seen > cutoff,
                    "specs": specs.unwrap_or_else(|| json!({})),
                    "firmwareState": row.get::<_, Option<String>>("state")?,
                    "firmwareDetail": row.get::<_, Option<String>>("detail")?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({ "email": username, "devices": devices }))
    }

    pub fn verify_device_key(&self, username: &str, id: i64, key: &str) -> AppResult<()> {
        let valid = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE username = ?1 AND id = ?2 AND key_hash = ?3)",
            params![username, id, token_hash(key)],
            |row| row.get::<_, bool>(0),
        )?;
        if !valid {
            return Err(AppError::Rejected(
                StatusCode::CONFLICT,
                "The device key is no longer valid. Replace it and try again.",
            ));
        }
        Ok(())
    }

    pub fn issue_device_key(&self, username: &str, id: Option<i64>) -> AppResult<(i64, String)> {
        let key = random_token()?;
        let digest = token_hash(&key);
        let id = if let Some(id) = id {
            let rows = self.db.execute(
                "UPDATE devices SET key_hash = ?1, last_seen = NULL, address = NULL
                 WHERE username = ?2 AND id = ?3",
                params![digest, username, id],
            )?;
            require_device(rows)?;
            id
        } else {
            self.db.execute(
                "INSERT INTO devices (key_hash, username) VALUES (?1, ?2)",
                params![digest, username],
            )?;
            self.db.last_insert_rowid()
        };
        Ok((id, key))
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
        )?)?;
        self.remove_firmware(id);
        Ok(())
    }

    pub fn check_in(
        &self,
        key: &str,
        address: &str,
        specs: &Value,
        report: Option<JobResult>,
    ) -> AppResult<Option<i64>> {
        let device = self
            .db
            .query_row(
                "UPDATE devices SET last_seen = ?1, address = ?2, specs = ?3
                 WHERE key_hash = ?4 RETURNING id",
                params![unix_time(), address, specs.to_string(), token_hash(key)],
                |row| row.get(0),
            )
            .optional()?;
        if let (Some(id), Some(result)) = (device, report) {
            self.finish_firmware(id, result)?;
        }
        Ok(device)
    }

    pub fn ready_for_diagnostics(
        &mut self,
        id: i64,
        key: &str,
    ) -> oneshot::Receiver<LiveDiagnostic> {
        let key_hash = token_hash(key);
        let (sender, receiver) = oneshot::channel();
        self.diagnostic_slots
            .retain(|_, slot| !slot.sender.is_closed());
        self.diagnostic_slots
            .insert(id, DiagnosticSlot { key_hash, sender });
        receiver
    }

    pub fn start_diagnostic(
        &mut self,
        username: &str,
        id: i64,
        command: String,
    ) -> AppResult<oneshot::Receiver<JobResult>> {
        let device = self
            .db
            .query_row(
                "SELECT key_hash, json_type(specs, '$.diagnostic_poll') IS 'true'
                 FROM devices WHERE username = ?1 AND id = ?2",
                params![username, id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()?;
        let (key_hash, supported) = device.ok_or(DEVICE_NOT_FOUND)?;
        if !supported {
            return Err(AppError::Rejected(
                StatusCode::CONFLICT,
                "Update the device firmware to use the remote shell.",
            ));
        }
        let unavailable =
            || AppError::Rejected(StatusCode::CONFLICT, "The device is offline or busy.");
        let slot = self
            .diagnostic_slots
            .remove(&id)
            .filter(|slot| slot.key_hash == key_hash)
            .ok_or_else(unavailable)?;
        let (result, receiver) = oneshot::channel();
        slot.sender
            .send(LiveDiagnostic { command, result })
            .map_err(|_| unavailable())?;
        Ok(receiver)
    }
}

fn require_device(rows: usize) -> AppResult<()> {
    if rows == 1 {
        Ok(())
    } else {
        Err(DEVICE_NOT_FOUND)
    }
}
