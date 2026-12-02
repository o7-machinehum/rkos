use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use std::{
    collections::HashMap, fs, io::ErrorKind, num::NonZeroU16, path::Path, path::PathBuf,
    time::Duration,
};

pub const DEVICE_KEY_SIZE: usize = 64;
pub const DEVICE_FRAME_LIMIT: usize = 1024;
pub const DEVICE_REPLY: &[u8] = b"OK\n";
pub const CHECKIN_INTERVAL: Duration = Duration::from_secs(15);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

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
