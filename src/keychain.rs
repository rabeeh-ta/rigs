//! Secrets in the login Keychain, through `/usr/bin/security`.
//! Service `dev.rigs.app`, account `<server id>:<kind>` (password, passphrase, sudo)
//! or `channel:<id>` for alert channel tokens.

use std::process::{Command, Stdio};

const SERVICE: &str = "dev.rigs.app";

fn account(id: &str, kind: &str) -> String {
    format!("{id}:{kind}")
}

pub fn get(id: &str, kind: &str) -> Option<String> {
    let out = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", SERVICE, "-a", &account(id, kind), "-w"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_owned();
    (!s.is_empty()).then_some(s)
}

pub fn set(id: &str, kind: &str, secret: &str) -> anyhow::Result<()> {
    let status = Command::new("/usr/bin/security")
        .args(["add-generic-password", "-U", "-s", SERVICE, "-a", &account(id, kind), "-w", secret])
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .status()?;
    anyhow::ensure!(status.success(), "Keychain refused to store the secret");
    Ok(())
}

pub fn delete(id: &str, kind: &str) {
    let _ = Command::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", SERVICE, "-a", &account(id, kind)])
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .status();
}

pub fn delete_all(id: &str) {
    for kind in ["password", "passphrase", "sudo"] {
        delete(id, kind);
    }
}
