use anyhow::{Context, Result, ensure};
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

pub async fn run(command: &str) -> Result<String> {
    timeout(Duration::from_secs(3), collect(command))
        .await
        .context("The diagnostic timed out.")?
}

async fn collect(command: &str) -> Result<String> {
    let output = Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start the diagnostic.")?
        .wait_with_output()
        .await?;
    ensure!(output.status.success(), "The diagnostic failed.");
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
