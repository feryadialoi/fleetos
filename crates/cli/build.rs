//! Stamps the version `fleetos --version` prints (specs/version.md) as FLEETOS_BUILD_VERSION.

#[path = "src/version.rs"]
mod version;

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=FLEETOS_VERSION");
    let release = std::env::var("FLEETOS_VERSION").ok();
    let describe = if release.as_deref().is_some_and(|r| !r.trim().is_empty()) {
        None
    } else {
        git_describe()
    };
    let crate_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let made = version::make(release.as_deref(), describe.as_deref(), &crate_version);
    println!("cargo:rustc-env=FLEETOS_BUILD_VERSION={made}");
}

/// `git describe` of the checkout, and the files whose change should make it again.
fn git_describe() -> Option<String> {
    let dir = std::env::var("CARGO_MANIFEST_DIR").ok()?;
    let git_dir = Command::new("git")
        .args(["rev-parse", "--absolute-git-dir"])
        .current_dir(&dir)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let git_dir = String::from_utf8(git_dir.stdout).ok()?;
    let git_dir = Path::new(git_dir.trim());
    for f in ["HEAD", "index", "refs/tags", "packed-refs"] {
        let p = git_dir.join(f);
        if p.exists() {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }
    let out = Command::new("git")
        .args(["describe", "--tags", "--match", "v*", "--dirty"])
        .current_dir(&dir)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    String::from_utf8(out.stdout).ok()
}
