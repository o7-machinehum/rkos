use anyhow::{Context, Result, bail, ensure};
use c2kit_common::valid_device_host;
use openssl::x509::X509;
use serde::Deserialize;
use std::{
    net::Ipv4Addr,
    num::NonZeroU16,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub database: PathBuf,
    pub web: WebSettings,
    pub device: Option<DeviceSettings>,
    pub email: Option<EmailSettings>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmailSettings {
    pub from: String,
    pub verification_template: String,
    pub reset_template: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSettings {
    pub port: NonZeroU16,
    pub origin: String,
    pub root: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceSettings {
    pub bind: Ipv4Addr,
    pub port: NonZeroU16,
    pub tls_cert: PathBuf,
    pub tls_key: PathBuf,
    pub public_host: Option<String>,
    pub provision_ca: Option<PathBuf>,
}

pub fn canonical_origin(origin: &str) -> Result<String> {
    let Some((scheme @ ("http" | "https"), authority)) = origin.split_once("://") else {
        bail!("Use http://127.0.0.1 locally or an HTTPS origin.");
    };
    let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
    if !valid_device_host(host)
        || (scheme == "http" && host != "127.0.0.1")
        || (host != authority
            && (port.is_empty()
                || port.len() > 5
                || !port.bytes().all(|byte| byte.is_ascii_digit())))
    {
        bail!("Use http://127.0.0.1 locally or an HTTPS origin.");
    }
    let host = host.to_ascii_lowercase();
    let default_port = if scheme == "https" { 443 } else { 80 };
    let port = if port.is_empty() {
        default_port
    } else {
        port.parse::<NonZeroU16>()?.get()
    };
    if port == default_port {
        Ok(format!("{scheme}://{host}"))
    } else {
        Ok(format!("{scheme}://{host}:{port}"))
    }
}

pub struct Provisioning {
    pub server: String,
    pub port: NonZeroU16,
    pub ca_pem: Option<String>,
}

impl Provisioning {
    pub fn from_settings(config: &DeviceSettings, directory: &Path, origin: &str) -> Result<Self> {
        let dashboard_host = origin
            .split_once("://")
            .unwrap()
            .1
            .split(':')
            .next()
            .unwrap();
        let server = config.public_host.as_deref().unwrap_or(dashboard_host);
        ensure!(
            valid_device_host(server),
            "Set device.public_host to the public DNS name or IPv4 address."
        );
        let ca_pem = if let Some(path) = &config.provision_ca {
            Some(std::fs::read_to_string(directory.join(path)).context("Read provisioning CA.")?)
        } else {
            let pem = std::fs::read(directory.join(&config.tls_cert))?;
            let cert = X509::from_pem(&pem)?;
            let key = cert.public_key()?;
            if cert.subject_name().to_der()? == cert.issuer_name().to_der()? && cert.verify(&key)? {
                Some(String::from_utf8(cert.to_pem()?)?)
            } else {
                None
            }
        };
        if let Some(pem) = &ca_pem {
            ensure!(
                pem.len() <= 24 * 1024 && !X509::stack_from_pem(pem.as_bytes())?.is_empty(),
                "Provisioning CA must be a PEM certificate or chain of at most 24 KiB."
            );
        }
        Ok(Self {
            server: server.to_owned(),
            port: config.port,
            ca_pem,
        })
    }
}
