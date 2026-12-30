//! `install.sh` getting a release from a stand-in for GitHub (specs/update.md). A cargo that only
//! leaves a mark shows whether it built from source.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};

use common::write_script;
use sha2::{Digest, Sha256};

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    /// A computer with an older fleetos.
    fn new() -> Machine {
        let m = Machine { dir: tempfile::tempdir().expect("tempdir") };
        std::fs::create_dir_all(m.path("bin")).expect("bin");
        std::fs::create_dir_all(m.path("home/.local/bin")).expect("home");
        write_script(&m.path("bin/cargo"), "#!/bin/sh\ntouch \"$HOME/built\"\n");
        write_script(&m.fleetos(), "#!/bin/sh\necho old\n");
        std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.sh"), m.path("get.sh")).expect("copy");
        m
    }

    fn path(&self, at: &str) -> PathBuf {
        self.dir.path().join(at)
    }

    fn fleetos(&self) -> PathBuf {
        self.path("home/.local/bin/fleetos")
    }

    /// Run the installer against a server that gives `status` and `archive`, with the sum `sum`.
    fn install(&self, status: &'static str, archive: Vec<u8>, sum: String) -> (Output, String) {
        let server = TcpListener::bind("127.0.0.1:0").expect("listen");
        let repo = format!("http://{}", server.local_addr().expect("address"));
        std::thread::spawn(move || {
            for stream in server.incoming().flatten() {
                let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
                let first = lines.next().unwrap_or_default();
                // All of the request, or closing the connection resets it.
                lines.take_while(|l| !l.is_empty()).for_each(drop);
                let path = first.split(' ').nth(1).unwrap_or_default();
                let (head, body) = match path.strip_prefix("/releases/latest/download/") {
                    // As GitHub does: the latest release's own address.
                    Some(file) => (format!("302 Found\r\nLocation: /releases/download/v9.9.9/{file}"), Vec::new()),
                    None if path.ends_with(".sha256") => (status.to_owned(), sum.clone().into_bytes()),
                    None => (status.to_owned(), archive.clone()),
                };
                let head = format!("HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = (&stream).write_all(head.as_bytes()).and_then(|()| (&stream).write_all(&body));
            }
        });
        let path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.path("bin").display());
        let out = Command::new("sh")
            .args([self.path("get.sh").as_os_str(), "--no-agents".as_ref()])
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.path("home"))
            .env("FLEETOS_REPO", repo)
            .output()
            .expect("run the installer");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (out, said)
    }

    fn unchanged(&self) {
        let now = Command::new(self.fleetos()).output().expect("fleetos").stdout;
        assert_eq!(String::from_utf8_lossy(&now), "old\n");
        assert!(!self.path("home/built").exists(), "it built from source");
    }
}

// spec: update.AC-001
#[test]
fn a_release_without_this_machines_file_changes_nothing() {
    let m = Machine::new();
    let (out, said) = m.install("404 Not Found", Vec::new(), String::new());
    assert!(!out.status.success());
    assert!(said.contains("FleetOS v9.9.9 has no file for this machine yet"), "{said}");
    assert!(said.contains("Try again later"), "{said}");
    m.unchanged();
}

// spec: update.AC-002
#[test]
fn a_failing_server_changes_nothing() {
    let m = Machine::new();
    let (out, said) = m.install("503 Service Unavailable", Vec::new(), String::new());
    assert!(!out.status.success());
    assert!(said.contains("failed with status 503"), "{said}");
    m.unchanged();
}

// spec: update.AC-003
// spec: update.AC-004
#[test]
fn only_a_file_that_matches_its_sum_is_installed() {
    let m = Machine::new();
    write_script(&m.path("fleetos"), "#!/bin/sh\necho new\n");
    let mut tar = Command::new("tar");
    tar.arg("-czf").arg(m.path("a.tar.gz")).arg("-C").arg(m.dir.path()).arg("fleetos");
    assert!(tar.status().expect("tar").success());
    let archive = std::fs::read(m.path("a.tar.gz")).expect("archive");
    let (out, said) = m.install("200 OK", archive.clone(), "0000  fleetos.tar.gz\n".into());
    assert!(!out.status.success());
    assert!(said.contains("does not match its checksum"), "{said}");
    m.unchanged();

    let sum: String = Sha256::digest(&archive).iter().map(|b| format!("{b:02x}")).collect();
    let (out, said) = m.install("200 OK", archive, format!("{sum}  fleetos.tar.gz\n"));
    assert!(out.status.success(), "{said}");
    let now = Command::new(m.fleetos()).output().expect("fleetos").stdout;
    assert_eq!(String::from_utf8_lossy(&now), "new\n");
    assert!(!m.path("home/built").exists());
}

// spec: agentos.AC-007
#[test]
fn agentos_gets_an_extension_and_keeps_a_changed_one() {
    let m = Machine::new();
    // From a checkout, so the skill is copied and nothing is downloaded.
    std::fs::create_dir_all(m.path("home/.cargo/bin")).expect("cargo");
    write_script(&m.path("home/.cargo/bin/fleetos"), "#!/bin/sh\necho new\n");
    write_script(&m.path("bin/agentos"), "#!/bin/sh\nexit 1\n");
    if let Some(jq) = std::env::split_paths(&std::env::var_os("PATH").expect("PATH")).map(|d| d.join("jq")).find(|p| p.exists()) {
        std::os::unix::fs::symlink(jq, m.path("bin/jq")).expect("jq");
    }
    let install = || {
        let out = Command::new("sh")
            .args([concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.sh"), "--agents", "agentos"])
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", m.path("bin").display()))
            .env("HOME", m.path("home"))
            .output()
            .expect("run the installer");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    install();
    let file = m.path("home/.config/agentos/extensions/fleetos.jsonc");
    let made: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).expect("extension")).expect("JSON");
    assert_eq!(
        made,
        serde_json::json!({
            "name": "fleetos",
            "mcpServers": { "fleetos": {
                "command": m.path("home/.cargo/bin/fleetos"),
                "args": ["mcp", "--kind", "agentos"],
            } },
            "channel": { "server": "fleetos", "env": { "FLEETOS_CHANNEL": "1", "FLEETOS_ENDPOINT": "${address}" } },
        })
    );
    assert!(m.path("home/.agents/skills/fleetos/SKILL.md").exists());

    let mine = "// mine\n{ \"mcpServers\": { \"fleetos\": { \"command\": \"fleetos\" } } }\n";
    std::fs::write(&file, mine).expect("change it");
    install();
    assert_eq!(std::fs::read_to_string(&file).expect("extension"), mine);
}
