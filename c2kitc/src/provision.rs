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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    pub bundle: DeviceProvision,
    pub current_password: String,
    #[serde(default)]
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
    ensure!(
        setup.new_password.is_empty() || setup.new_password.chars().take(8).count() == 8,
        "Use a root password of at least eight characters."
    );

    let config = Path::new(CONFIG);
    let directory = persistent_directory()?;
    // Share the lock used by the local passwd wrapper.
    ensure!(
        unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "Another password or settings change is in progress."
    );
    let shadow = Path::new("/etc/shadow");
    let contents = fs::read_to_string(shadow)?;
    let root = contents
        .lines()
        .find(|line| line.starts_with("root:"))
        .context("Could not find the local root account.")?;
    let (previous, rest) = root[5..]
        .split_once(':')
        .context("Invalid root password entry.")?;
    verify_password(&setup.current_password, previous)?;
    let config_toml = setup.bundle.to_toml()?;
    if !setup.new_password.is_empty() {
        let replacement = hash_password(&setup.new_password, None)?;
        let next_shadow = contents.replacen(root, &format!("root:{replacement}:{rest}"), 1);
        replace_file(
            &config.join("root-password"),
            format!("{replacement}\n").as_bytes(),
        )?;
        replace_file(shadow, next_shadow.as_bytes())?;
    }
    replace_file(&config.join("c2kitc.toml"), config_toml.as_bytes())?;
    CONFIG_CHANGED.notify_one();
    Ok(())
}
