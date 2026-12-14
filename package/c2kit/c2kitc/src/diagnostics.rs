use anyhow::{Context, Result, ensure};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
// Leaves room in a device frame even if every byte needs JSON escaping.
const OUTPUT_LIMIT: usize = 8 * 1024;
const MARKER: &str = "__c2kit_status__";

/// A persistent `sh` so the working directory and variables carry between commands.
#[derive(Default)]
pub struct Shell(Option<Session>);

struct Session {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

pub struct Output {
    pub text: String,
    pub status: i32,
}

impl Shell {
    pub async fn run(&mut self, command: &str) -> Result<Output> {
        if self.0.is_none() {
            self.0 = Some(spawn()?);
        }
        let session = self.0.as_mut().expect("shell started");
        let result = timeout(COMMAND_TIMEOUT, session.run(command))
            .await
            .context("The command timed out. The shell was restarted.")
            .and_then(|result| result);

        // A timed-out or broken shell is in an unknown state, so start fresh next time.
        if result.is_err() {
            self.0 = None;
        }
        result
    }
}

fn spawn() -> Result<Session> {
    let mut child = Command::new("sh")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start the shell.")?;
    let stdin = child.stdin.take().context("Shell stdin unavailable.")?;
    let stdout = BufReader::new(child.stdout.take().context("Shell stdout unavailable.")?);
    Ok(Session {
        _child: child,
        stdin,
        stdout,
    })
}

impl Session {
    async fn run(&mut self, command: &str) -> Result<Output> {
        // Run in the current shell with stderr merged, then print a status marker on its own line.
        let script =
            format!("{{\n{command}\n}} </dev/null 2>&1; printf '\\n{MARKER} %d\\n' \"$?\"\n");
        self.stdin
            .write_all(script.as_bytes())
            .await
            .context("The shell exited.")?;

        let mut output = Vec::new();
        let mut truncated = false;
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut self.stdout)
                .take(4096)
                .read_until(b'\n', &mut line)
                .await?;
            ensure!(
                read > 0,
                "The shell exited. It will restart on the next command."
            );
            if let Some(status) = line.strip_prefix(MARKER.as_bytes()) {
                // Drop the newline printed before the marker.
                if !truncated {
                    output.pop();
                }
                let status = std::str::from_utf8(status)?.trim().parse()?;
                let mut text = String::from_utf8_lossy(&output).into_owned();
                if truncated {
                    text.push_str("\n[output truncated]");
                }
                return Ok(Output { text, status });
            }
            let room = OUTPUT_LIMIT - output.len();
            truncated |= line.len() > room;
            output.extend_from_slice(&line[..line.len().min(room)]);
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn keeps_state_between_commands() {
    let mut shell = Shell::default();
    shell.run("cd /tmp; X=hi").await.unwrap();
    let output = shell.run("pwd; echo $X; echo err >&2").await.unwrap();
    assert_eq!(output.text, "/tmp\nhi\nerr\n");
    assert_eq!(shell.run("false").await.unwrap().status, 1);
    assert_eq!(shell.run("printf abc").await.unwrap().text, "abc");
}
