use anyhow::{Context, Result};
use c2kit_common::{LegacyConfig, parse_port};
use serde::Deserialize;
use std::{net::Ipv4Addr, num::NonZeroU16, path::PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub database: PathBuf,
    pub web: WebSettings,
    #[serde(default)]
    pub device: DeviceSettings,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSettings {
    pub port: NonZeroU16,
    pub origin: String,
    pub root: PathBuf,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSettings {
    pub bind: Option<Ipv4Addr>,
    pub port: Option<NonZeroU16>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
}

impl Settings {
    pub fn from_legacy(config: LegacyConfig<'_>) -> Result<Self> {
        let mut device = DeviceSettings {
            tls_cert: config.optional("tls_cert").map(PathBuf::from),
            tls_key: config.optional("tls_key").map(PathBuf::from),
            ..DeviceSettings::default()
        };
        if device.tls_cert.is_some() && device.tls_key.is_some() {
            device.bind = Some(
                config
                    .get("device_bind")?
                    .parse()
                    .context("device_bind must be an IPv4 address.")?,
            );
            device.port = Some(parse_port(config.get("device_port")?)?);
        }
        Ok(Self {
            database: config.get("database")?.into(),
            web: WebSettings {
                port: parse_port(config.get("web_port")?)?,
                origin: config.get("web_origin")?.to_owned(),
                root: config.get("web_root")?.into(),
            },
            device,
        })
    }
}
