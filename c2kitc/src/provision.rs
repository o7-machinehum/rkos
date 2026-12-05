use anyhow::{Context, Result, bail, ensure};
use c2kit_common::{DeviceProvision, valid_device_host, valid_firmware_repo, valid_token};
use openssl::{memcmp, x509::X509};
use serde::Deserialize;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    process::{Command, Stdio},
};
use tokio::sync::Notify;

pub static CONFIG_CHANGED: Notify = Notify::const_new();
pub const CONFIG: &str = "/config";
const SHADOW: &str = "/etc/shadow";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    pub bundle: DeviceProvision,
    pub current_password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasswordChange {
    pub current_password: String,
    pub new_password: String,
}

fn hash_password(password: &str, salt: Option<&str>) -> Result<String> {
    ensure!(
        password.len() <= 128 && !password.chars().any(char::is_control),
        "Use a password of at most 128 bytes without control characters."
    );
    let mut command = Command::new("/bin/busybox");
    command.arg("mkpasswd");
    if let Some(salt) = salt {
        command.args(["-S", salt]);
    } else {
        command.args(["-m", "sha512"]);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Start the device password hasher.")?;
    let mut stdin = child.stdin.take().context("Open password input.")?;
    let input_result = writeln!(stdin, "{password}");
    drop(stdin);
    let output = child.wait_with_output()?;
    input_result?;
    ensure!(
        output.status.success(),
        "The device could not hash the password."
    );
    let hash = std::str::from_utf8(&output.stdout)?.trim().to_owned();
    ensure!(
        hash.starts_with("$5$") || hash.starts_with("$6$"),
        "Unsupported root password hash."
    );
    Ok(hash)
}

fn verify_password(password: &str, expected: &str) -> Result<()> {
    if expected.is_empty() && password.is_empty() {
        return Ok(());
    }
    if expected.starts_with("$5$") || expected.starts_with("$6$") {
        let (salt, _) = expected
            .rsplit_once('$')
            .context("Invalid root password hash.")?;
        let actual = hash_password(password, Some(&format!("{salt}$")))?;
        if actual.len() == expected.len() && memcmp::eq(actual.as_bytes(), expected.as_bytes()) {
            return Ok(());
        }
    }
    bail!("The current root password is incorrect or the root account is locked.");
}

pub fn replace_file(path: &Path, contents: &[u8]) -> Result<()> {
    let temporary = path.with_extension("provision-new");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs::rename(temporary, path)?;
    File::open(path.parent().context("Missing settings directory.")?)?.sync_all()?;
    Ok(())
}

pub fn persistent_directory() -> Result<File> {
    let directory = File::open(CONFIG).context("Persistent settings are unavailable.")?;
    ensure!(
        directory.metadata()?.dev() != fs::metadata("/")?.dev(),
        "Persistent settings are unavailable."
    );
    Ok(directory)
}

fn lock_settings() -> Result<File> {
    let directory = persistent_directory()?;
    // Share the lock used by the local passwd wrapper.
    ensure!(
        unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "Another password or settings change is in progress."
    );
    Ok(directory)
}

fn root_entry(contents: &str) -> Result<(&str, &str, &str)> {
    let root = contents
        .lines()
        .find(|line| line.starts_with("root:"))
        .context("Could not find the local root account.")?;
    let (hash, rest) = root[5..]
        .split_once(':')
        .context("Invalid root password entry.")?;
    Ok((root, hash, rest))
}

pub fn install(setup: Setup) -> Result<()> {
    ensure!(
        valid_device_host(&setup.bundle.server) && valid_token(setup.bundle.device_key.as_bytes()),
        "The setup data has an invalid server or device key."
    );
    ensure!(
        setup
            .bundle
            .firmware_repo
            .as_deref()
            .is_none_or(valid_firmware_repo),
        "The setup data has an invalid firmware repository."
    );
    if let Some(pem) = &setup.bundle.ca_pem {
        ensure!(
            pem.len() <= 24 * 1024
                && X509::stack_from_pem(pem.as_bytes()).is_ok_and(|certs| !certs.is_empty()),
            "The setup data has an invalid TLS certificate chain."
        );
    }
    let _lock = lock_settings()?;
    let contents = fs::read_to_string(SHADOW)?;
    let (_, previous, _) = root_entry(&contents)?;
    verify_password(&setup.current_password, previous)?;
    let config_toml = setup.bundle.to_toml()?;
    replace_file(&Path::new(CONFIG).join("c2kitc.toml"), config_toml.as_bytes())?;
    CONFIG_CHANGED.notify_one();
    Ok(())
}

pub fn change_password(change: PasswordChange) -> Result<()> {
    ensure!(
        change.new_password.chars().take(8).count() == 8,
        "Use a root password of at least eight characters."
    );
    let _lock = lock_settings()?;
    let contents = fs::read_to_string(SHADOW)?;
    let (root, previous, rest) = root_entry(&contents)?;
    verify_password(&change.current_password, previous)?;
    let replacement = hash_password(&change.new_password, None)?;
    let next_shadow = contents.replacen(root, &format!("root:{replacement}:{rest}"), 1);
    replace_file(
        &Path::new(CONFIG).join("root-password"),
        format!("{replacement}\n").as_bytes(),
    )?;
    replace_file(Path::new(SHADOW), next_shadow.as_bytes())
}
