use std::{env, path::Path, process::Command};

fn git(source: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(source)
        .env_remove("GIT_DIR")
        .output()
        .expect("Run Git to determine the c2kit version");
    assert!(
        output.status.success(),
        "Could not read the c2kit Git version. Build from a checkout with its tags. {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8(output.stdout)
        .expect("Git version must be UTF-8")
        .trim()
        .to_owned()
}

fn main() {
    println!("cargo:rerun-if-env-changed=C2KIT_GIT_SOURCE");
    let source = env::var_os("C2KIT_GIT_SOURCE")
        .map(Into::into)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."));
    assert!(
        source.join(".git").exists(),
        "Build from the c2kit Git checkout."
    );

    for path in git(
        &source,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "HEAD",
            "--git-path",
            "refs",
            "--git-path",
            "packed-refs",
        ],
    )
    .lines()
    .filter(|path| Path::new(path).exists())
    {
        println!("cargo:rerun-if-changed={path}");
    }

    let description = git(
        &source,
        &["describe", "--tags", "--long", "--abbrev=12", "HEAD"],
    );
    let (tag_and_distance, hash) = description
        .rsplit_once("-g")
        .expect("Git describe commit hash");
    let (tag, distance) = tag_and_distance
        .rsplit_once('-')
        .expect("Git describe tag distance");
    let version = if distance == "0" {
        tag.to_owned()
    } else {
        format!("{tag}-rc-{hash}")
    };
    println!("cargo:rustc-env=C2KIT_VERSION={version}");
}
