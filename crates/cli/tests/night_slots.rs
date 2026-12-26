//! The build directories a night's agents share (specs/night-shift.md R-006).

use std::process::Command;

/// Two clones of one workspace, one build directory: each runs its own code, also when its
/// files are older than the other's build.
// spec: night-shift.AC-009
#[test]
fn a_clone_never_gets_another_clones_build() {
    let t = tempfile::tempdir().unwrap();
    let slots = t.path().join("slots");
    let tree = |name: &str| {
        let at = t.path().join(name);
        std::fs::create_dir_all(at.join("src")).unwrap();
        std::fs::write(at.join("Cargo.toml"), "[package]\nname = \"twin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n").unwrap();
        std::fs::write(at.join("src/main.rs"), format!("fn main() {{ println!(\"{name}\") }}\n")).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).current_dir(&at).status().unwrap().success());
        at
    };
    let (one, two) = (tree("one"), tree("two"));
    for (at, name) in [(&one, "one"), (&two, "two"), (&one, "one")] {
        let out = Command::new(env!("CARGO_BIN_EXE_fleetos"))
            .args(["night", "slot", "--count", "1", "--max-gb", "1", "--env", "CARGO_TARGET_DIR", "--shim", "/none", "--dir"])
            .arg(&slots)
            .args(["--", "cargo", "run", "-q", "--offline"])
            .current_dir(at)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), name, "{}", String::from_utf8_lossy(&out.stderr));
    }
}
