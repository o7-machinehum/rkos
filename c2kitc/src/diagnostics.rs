use anyhow::{Context, Result, ensure};
use c2kit_common::{DIAGNOSTIC_OUTPUT_LIMIT, DiagnosticCommand};
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

pub async fn run(command: DiagnosticCommand) -> Result<String> {
    timeout(Duration::from_secs(3), collect(command))
        .await
        .context("The diagnostic timed out.")?
}

async fn collect(command: DiagnosticCommand) -> Result<String> {
    let args: &[&str] = match command {
        DiagnosticCommand::Uptime => &["uptime"],
        DiagnosticCommand::Free => &["free", "-h"],
        DiagnosticCommand::Df => &["df", "-h", "/", "/config"],
        DiagnosticCommand::IpAddress => &["ip", "addr", "show"],
        DiagnosticCommand::Uname => &["uname", "-a"],
    };

    let mut child = Command::new("/bin/busybox")
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start the diagnostic.")?;

    let mut output = Vec::new();

    child
        .stdout
        .take()
        .context("Missing diagnostic output.")?
        .take(DIAGNOSTIC_OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut output)
        .await?;

    let truncated = output.len() > DIAGNOSTIC_OUTPUT_LIMIT;

    if truncated {
        child.kill().await?;
        output.truncate(DIAGNOSTIC_OUTPUT_LIMIT - "\n[truncated]".len());
    } else {
        ensure!(child.wait().await?.success(), "The diagnostic failed.");
    }

    let mut text: String = output
        .into_iter()
        .map(|byte| match byte {
            b' '..=b'~' | b'\n' | b'\t' => char::from(byte),
            _ => '?',
        })
        .collect();

    if truncated {
        text.push_str("\n[truncated]");
    }

    Ok(text)
}
