use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap, fs, io::ErrorKind, num::NonZeroU16, path::Path, path::PathBuf,
    time::Duration,
};

pub const VERSION: &str = env!("C2KIT_VERSION");
pub const DEVICE_KEY_SIZE: usize = 64;
pub const DEVICE_FRAME_LIMIT: usize = 64 * 1024;
pub const DEVICE_REPLY: &[u8] = b"OK\n";
pub const CHECKIN_INTERVAL: Duration = Duration::from_secs(15);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEVICE_PROTOCOL: u8 = 2;
pub const MAX_FIRMWARE_ZIP_BYTES: u64 = 561 * 1024 * 1024;
pub const FIRMWARE_TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Deserialize, Serialize)]
pub struct CheckIn {
    pub protocol: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specs: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<JobResult>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckInReply {
    pub job: Option<DeviceJob>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_poll: Option<bool>,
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
    FirmwareUpload {
        bytes: u64,
        sha256: String,
    },
    Diagnostic {
        command: String,
    },
}

#[derive(Deserialize, Serialize, Clone)]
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
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            label.len() <= 63
                && label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

pub fn valid_token(token: &[u8]) -> bool {
    token.len() == DEVICE_KEY_SIZE
        && token
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn default_config_path<'a>(toml: &'a str, legacy: &'a str) -> &'a str {
    if matches!(Path::new(toml).symlink_metadata(), Err(error) if error.kind() == ErrorKind::NotFound)
        && Path::new(legacy).exists()
    {
        legacy
    } else {
        toml
    }
}

pub fn load_settings<T: DeserializeOwned>(
    path: &Path,
    from_legacy: impl FnOnce(LegacyConfig<'_>) -> Result<T>,
) -> Result<(T, PathBuf)> {
    let is_toml = path
        .extension()
        .is_some_and(|extension| extension == "toml");
    let path = path
        .canonicalize()
        .with_context(|| format!("Could not open config file {}", path.display()))?;
    let contents = fs::read_to_string(&path)
        .with_context(|| format!("Could not read config file {}", path.display()))?;
    let settings = if is_toml {
        toml::from_str(&contents)
            .with_context(|| format!("Invalid TOML config in {}", path.display()))?
    } else {
        from_legacy(LegacyConfig::parse(&path, &contents)?)?
    };
    let directory = path
        .parent()
        .context("Config file must be in a directory")?;
    Ok((settings, directory.to_owned()))
}

pub struct LegacyConfig<'a> {
    path: &'a Path,
    settings: HashMap<&'a str, &'a str>,
}

impl<'a> LegacyConfig<'a> {
    fn parse(path: &'a Path, contents: &'a str) -> Result<Self> {
        let mut settings = HashMap::new();
        for (line_number, line) in contents.lines().enumerate() {
            let line = line.trim_matches([' ', '\t', '\r']);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                bail!("Expected key=value on config line {}.", line_number + 1);
            };
            settings.insert(
                key.trim_matches([' ', '\t', '\r']),
                value.trim_matches([' ', '\t', '\r']),
            );
        }
        Ok(Self { path, settings })
    }

    pub fn get(&self, name: &str) -> Result<&'a str> {
        self.optional(name)
            .with_context(|| format!("Missing setting {name} in {}", self.path.display()))
    }

    pub fn optional(&self, name: &str) -> Option<&'a str> {
        self.settings
            .get(name)
            .copied()
            .filter(|value| !value.is_empty())
    }
}

pub fn parse_port(value: &str) -> Result<NonZeroU16> {
    if value.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(port) = value.parse()
    {
        return Ok(port);
    }
    bail!("Port must be between 1 and 65535.")
}
