use anyhow::{Context, Result, ensure};
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

pub async fn run(command: &str) -> Result<String> {
    ensure!(
        matches!(command, "uptime" | "free" | "df" | "ifconfig" | "uname"),
        "Unsupported diagnostic command."
    );
    timeout(Duration::from_secs(3), collect(command))
        .await
        .context("The diagnostic timed out.")?
}

async fn collect(command: &str) -> Result<String> {
    let output = Command::new(command)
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

#[cfg(test)]
#[tokio::test]
async fn runs_an_allowlisted_system_executable() {
    assert!(!run("uname").await.unwrap().is_empty());
}

#[cfg(test)]
#[tokio::test]
async fn rejects_commands_outside_the_allowlist() {
    for command in ["sh", "df /etc", "uptime; uname", "ip addr", "uname\n"] {
        assert_eq!(
            run(command).await.unwrap_err().to_string(),
            "Unsupported diagnostic command."
        );
    }
}
