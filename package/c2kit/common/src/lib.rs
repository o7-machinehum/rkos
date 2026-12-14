use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs,
    num::NonZeroU16,
    path::{Path, PathBuf},
    time::Duration,
};

pub const VERSION: &str = env!("C2KIT_VERSION");
pub const DEVICE_KEY_SIZE: usize = 64;
pub const DEVICE_FRAME_LIMIT: usize = 64 * 1024;
pub const CHECKIN_INTERVAL: Duration = Duration::from_secs(15);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEVICE_PROTOCOL: u8 = 2;
pub const MAX_FIRMWARE_ZIP_BYTES: u64 = 561 * 1024 * 1024;
pub const FIRMWARE_TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize, Serialize)]
pub struct CheckIn {
    pub protocol: u8,
    pub specs: serde_json::Value,
    pub result: Option<JobResult>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckInReply {
    pub job: Option<DeviceJob>,
    pub diagnostic_poll: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceJob {
    pub id: i64,
    pub action: DeviceAction,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeviceAction {
    FirmwareUpload { bytes: u64, sha256: String },
    Diagnostic { command: String },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobResult {
    pub id: i64,
    pub success: bool,
    pub detail: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceProvision {
    pub server: String,
    pub port: NonZeroU16,
    pub device_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_pem: Option<String>,
}

impl DeviceProvision {
    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string(self)?)
    }
}

pub fn valid_device_host(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

pub fn valid_token(token: &[u8]) -> bool {
    token.len() == DEVICE_KEY_SIZE
        && token
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn load_settings<T: DeserializeOwned>(path: &Path) -> Result<(T, PathBuf)> {
    let path = path
        .canonicalize()
        .with_context(|| format!("Could not open config file {}", path.display()))?;
    let contents = fs::read_to_string(&path)
        .with_context(|| format!("Could not read config file {}", path.display()))?;
    let settings = toml::from_str(&contents)
        .with_context(|| format!("Invalid TOML config in {}", path.display()))?;
    let directory = path
        .parent()
        .context("Config file must be in a directory")?;
    Ok((settings, directory.to_owned()))
}
