use anyhow::{Context, Result, bail, ensure};
use c2kit_common::DIAGNOSTIC_OUTPUT_LIMIT;
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

pub async fn run(command: &str) -> Result<String> {
    let (program, args): (&str, &[&str]) = match command {
        "uptime" => ("uptime", &[]),
        "free" => ("free", &["-h"]),
        "df" => ("df", &["-h", "/", "/config"]),
        "ip addr" => ("ip", &["addr", "show"]),
        "uname" => ("uname", &["-a"]),
        _ => bail!("Unsupported diagnostic command."),
    };
    timeout(Duration::from_secs(3), collect(program, args))
        .await
        .context("The diagnostic timed out.")?
}

async fn collect(program: &str, args: &[&str]) -> Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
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

#[cfg(test)]
#[tokio::test]
async fn runs_an_allowlisted_system_executable() {
    assert!(!run("uname").await.unwrap().is_empty());
}

#[cfg(test)]
#[tokio::test]
async fn rejects_commands_outside_the_allowlist() {
    for command in ["sh", "df /etc", "uptime; uname", "ip addr show", "uname\n"] {
        assert_eq!(
            run(command).await.unwrap_err().to_string(),
            "Unsupported diagnostic command."
        );
    }
}
