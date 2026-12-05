use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap, fs, io::ErrorKind, num::NonZeroU16, path::Path, path::PathBuf,
    time::Duration,
};

pub const DEVICE_KEY_SIZE: usize = 64;
pub const DEVICE_FRAME_LIMIT: usize = 8192;
pub const DEVICE_REPLY: &[u8] = b"OK\n";
pub const CHECKIN_INTERVAL: Duration = Duration::from_secs(15);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEVICE_PROTOCOL: u8 = 2;
pub const VISION_TRIGGER_LIMIT: usize = 24;
pub const DIAGNOSTIC_OUTPUT_LIMIT: usize = 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckIn {
    pub protocol: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specs: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<JobResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<VisionReport>,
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
    Firmware {
        tag: String,
        image_bytes: u64,
        sha256: String,
    },
    Vision {
        settings: VisionSettings,
    },
    Diagnostic {
        command: DiagnosticCommand,
    },
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticCommand {
    Uptime,
    Free,
    Df,
    #[serde(rename = "ip addr")]
    IpAddress,
    Uname,
}

#[cfg(test)]
mod diagnostics_tests {
    use super::DeviceAction;
    use serde_json::{from_value, json};

    #[test]
    fn accepts_only_fixed_diagnostics() {
        for command in ["uptime", "free", "df", "ip addr", "uname"] {
            assert!(from_value::<DeviceAction>(json!({
                "type": "diagnostic", "command": command
            })).is_ok());
        }
        for command in ["sh", "df /etc", "uptime; uname", "ip addr show"] {
            assert!(from_value::<DeviceAction>(json!({
                "type": "diagnostic", "command": command
            })).is_err());
        }
        assert!(from_value::<DeviceAction>(json!({
            "type": "diagnostic", "command": "df", "args": ["/etc"]
        })).is_err());
    }
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VisionSettings {
    pub enabled: bool,
    pub trigger_class: Option<u8>,
    #[serde(default)]
    pub model: VisionModel,
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionModel {
    #[default]
    Nano,
    Detail,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Detection {
    pub class_id: u8,
    pub confidence: u16,
    /// Left, top, right, bottom, scaled from 0 to 1000.
    pub bounds: [u16; 4],
}

impl Detection {
    pub fn valid(&self) -> bool {
        let [left, top, right, bottom] = self.bounds;
        self.class_id < 80
            && (250..=1000).contains(&self.confidence)
            && left < right
            && right <= 1000
            && top < bottom
            && bottom <= 1000
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VisionStatus {
    #[default]
    Disabled,
    WaitingForCamera,
    Detecting,
    WorkerFailed,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VisionReport {
    pub settings: VisionSettings,
    pub status: VisionStatus,
    pub detections: Vec<Detection>,
    pub trigger_count: u64,
    pub latest_trigger: Option<Detection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<DetectionTrigger>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DetectionTrigger {
    pub sequence: u32,
    pub detection: Detection,
}

impl VisionReport {
    pub fn valid(&self) -> bool {
        self.settings.trigger_class.is_none_or(|class| class < 80)
            && self.detections.len() <= 16
            && self.detections.iter().all(Detection::valid)
            && self.latest_trigger.as_ref().is_none_or(Detection::valid)
            && self
                .session
                .as_ref()
                .is_none_or(|id| valid_token(id.as_bytes()))
            && self.triggers.len() <= VISION_TRIGGER_LIMIT
            && (self.triggers.is_empty() || self.session.is_some())
            && self.triggers.iter().all(|event| {
                event.sequence != 0
                    && u64::from(event.sequence) <= self.trigger_count
                    && event.detection.valid()
            })
    }
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct JobResult {
    pub id: i64,
    pub success: bool,
    pub detail: String,
}

pub fn valid_release(tag: &str, bytes: u64, digest: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 100
        && tag != "."
        && tag != ".."
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && (512..=560 * 1024 * 1024).contains(&bytes)
        && bytes.is_multiple_of(512)
        && valid_token(digest.as_bytes())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceProvision {
    pub server: String,
    pub port: NonZeroU16,
    pub device_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_pem: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_repo: Option<String>,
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

pub fn valid_firmware_repo(repo: &str) -> bool {
    let valid_part = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part.len() <= 100
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    };
    repo.split_once('/')
        .is_some_and(|(owner, name)| valid_part(owner) && valid_part(name))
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
