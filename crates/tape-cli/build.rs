//! Records which engine this is: commit, uncommitted changes, dependency
//! lockfile and compiler. `tape run` writes them into experiment manifests.
//!
//! Every value is optional. Without git, or outside a checkout, the build
//! still works and the manifest says "unknown".

use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

use sha2::{Digest, Sha256};

fn output(command: &mut Command) -> Option<String> {
    let output = command.output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    output(
        Command::new("git")
            .arg("--no-optional-locks")
            .arg("-C")
            .arg(root)
            .args(args),
    )
}

fn main() {
    let root = Path::new(&env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let set = |name: &str, value: Option<String>| {
        println!("cargo::rustc-env={name}={}", value.unwrap_or_default());
    };

    // A copy of the source unpacked inside some other repository must not
    // be credited with that repository's commit.
    let ours = git(&root, &["rev-parse", "--show-toplevel"])
        .and_then(|top| Some(fs::canonicalize(top).ok()? == fs::canonicalize(&root).ok()?))
        .unwrap_or(false);
    let git = |args: &[&str]| if ours { git(&root, args) } else { None };
    set("TAPE_GIT_COMMIT", git(&["rev-parse", "HEAD"]));
    // Only what goes into the build: editing a README doesn't change the
    // engine.
    let built_from = [
        "status",
        "--porcelain",
        "--",
        "crates",
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
    ];
    set(
        "TAPE_GIT_DIRTY",
        git(&built_from).map(|changes| (!changes.is_empty()).to_string()),
    );
    set(
        "TAPE_CARGO_LOCK_SHA256",
        fs::read(root.join("Cargo.lock"))
            .ok()
            .map(|bytes| hex::encode(Sha256::digest(bytes))),
    );
    set(
        "TAPE_RUSTC",
        output(Command::new(env::var_os("RUSTC").unwrap()).arg("--version")),
    );

    // Run again when the source or the commit changes. Cargo treats a path
    // that doesn't exist as always changed, so name only the ones that do.
    let mut watch: Vec<_> = ["crates", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]
        .iter()
        .map(|path| root.join(path))
        .collect();
    // Every commit, checkout and reset is appended to this log.
    if let Some(log) = git(&["rev-parse", "--git-path", "logs/HEAD"]) {
        watch.push(root.join(log));
    }
    for path in watch.iter().filter(|path| path.exists()) {
        println!("cargo::rerun-if-changed={}", path.display());
    }
}
