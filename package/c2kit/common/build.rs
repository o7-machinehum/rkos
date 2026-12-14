use std::{env, process::Command};

fn main() {
    // Buildroot copies the sources without Git metadata.
    println!("cargo:rerun-if-env-changed=C2KIT_GIT_SOURCE");
    let source = env::var("C2KIT_GIT_SOURCE").unwrap_or_else(|_| ".".into());
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&source)
            .args(args)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    if let Some(path) = git(&["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={path}/HEAD");
        println!("cargo:rerun-if-changed={path}/refs");
    }
    let version = git(&["describe", "--tags", "--always"])
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into());
    println!("cargo:rustc-env=C2KIT_VERSION={version}");
}
