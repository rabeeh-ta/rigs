//! SSH through the system OpenSSH client.
//!
//! Each connected server has one ControlMaster process; every command, shell
//! and file copy rides on its socket, so we authenticate once and honour the
//! user's ~/.ssh/config, agent, keys and ProxyCommand. Secrets (password, key
//! passphrase) come from the macOS Keychain through `SSH_ASKPASS`, which points
//! back at this binary (see `askpass_main`).

use crate::store::{Auth, Server};
use anyhow::{Context as _, Result, anyhow, bail};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const ASKPASS_ENV: &str = "RIGS_ASKPASS_ACCOUNT";

/// Output of one remote command.
#[derive(Clone, Debug, Default)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

/// Quote for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./:@%+=,".contains(&b)) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn socket_dir() -> PathBuf {
    // Unix socket paths are capped near 104 bytes, so not under Application Support.
    let dir = PathBuf::from(format!("/tmp/rigs-{}", unsafe { libc::getuid() }));
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

/// A live connection to one server.
pub struct Session {
    pub server: Server,
    socket: PathBuf,
    master: Mutex<Option<Child>>,
    /// Password used for `sudo -S`, once the user gave it (or it was in the Keychain).
    sudo_password: Mutex<Option<String>>,
    pub connected_at: Instant,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl Session {
    /// Opens the master connection, blocking until it is up or failed.
    pub fn connect(server: Server) -> Result<Arc<Session>> {
        let socket = socket_dir().join(&server.id.simple().to_string()[..12]);
        let _ = std::fs::remove_file(&socket);
        let mut cmd = Command::new("ssh");
        cmd.arg("-M").arg("-N").arg("-S").arg(&socket);
        cmd.args(["-o", "ControlPersist=no", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3"]);
        cmd.args(["-o", "ConnectTimeout=15", "-o", "StrictHostKeyChecking=accept-new", "-o", "ExitOnForwardFailure=no"]);
        cmd.args(["-o", "LogLevel=ERROR"]);
        add_target_args(&mut cmd, &server);
        askpass_env(&mut cmd, &server);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        let mut child = cmd.spawn().context("could not start ssh")?;
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            if let Some(status) = child.try_wait()? {
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    let _ = e.read_to_string(&mut err);
                }
                let err = err.trim();
                bail!(friendly_error(if err.is_empty() { format!("ssh exited with {status}") } else { err.to_owned() }));
            }
            if socket.exists() && check_socket(&socket, &server) {
                break;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                bail!("Timed out connecting to {}", server.host);
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        // Keep draining stderr so the master never blocks on a full pipe.
        if let Some(mut e) = child.stderr.take() {
            std::thread::spawn(move || {
                let mut sink = [0u8; 4096];
                while matches!(e.read(&mut sink), Ok(n) if n > 0) {}
            });
        }
        let sudo = crate::keychain::get(&server.id.to_string(), "sudo")
            .or_else(|| matches!(server.auth, Auth::Password).then(|| crate::keychain::get(&server.id.to_string(), "password")).flatten());
        Ok(Arc::new(Session { server, socket, master: Mutex::new(Some(child)), sudo_password: Mutex::new(sudo), connected_at: Instant::now() }))
    }

    pub fn is_alive(&self) -> bool {
        let mut m = self.master.lock();
        match m.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    pub fn disconnect(&self) {
        if let Some(mut child) = self.master.lock().take() {
            let _ = Command::new("ssh").arg("-S").arg(&self.socket).args(["-O", "exit", "rigs"]).stderr(Stdio::null()).stdout(Stdio::null()).status();
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_file(&self.socket);
    }

    /// `ssh` args that reuse the master for `host`.
    pub fn client_args(&self) -> Vec<String> {
        vec![
            "-S".into(),
            self.socket.display().to_string(),
            "-o".into(),
            "ControlMaster=no".into(),
            "-o".into(),
            "LogLevel=ERROR".into(),
            "-p".into(),
            self.server.port.to_string(),
            format!("{}@{}", self.server.user, self.server.host),
        ]
    }

    pub fn socket(&self) -> &PathBuf {
        &self.socket
    }

    /// Runs `script` with bash on the server and waits for it.
    pub fn exec(&self, script: &str) -> Result<Output> {
        self.exec_with_stdin(script, None, None)
    }

    pub fn exec_timeout(&self, script: &str, timeout: Duration) -> Result<Output> {
        self.exec_with_stdin(script, None, Some(timeout))
    }

    pub fn exec_with_stdin(&self, script: &str, stdin: Option<&[u8]>, timeout: Option<Duration>) -> Result<Output> {
        let mut cmd = Command::new("ssh");
        cmd.args(self.client_args());
        cmd.arg("--").arg(format!("bash -c {}", sh_quote(script)));
        cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().context("could not start ssh")?;
        if let Some(bytes) = stdin {
            let mut pipe = child.stdin.take().unwrap();
            let bytes = bytes.to_vec();
            std::thread::spawn(move || {
                let _ = pipe.write_all(&bytes);
            });
        }
        let mut out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        let out_t = std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = out.read_to_end(&mut b);
            b
        });
        let err_t = std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = err.read_to_end(&mut b);
            b
        });
        let deadline = timeout.map(|t| Instant::now() + t);
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if deadline.is_some_and(|d| Instant::now() > d) {
                let _ = child.kill();
                let _ = child.wait();
                bail!("The command timed out");
            }
            std::thread::sleep(Duration::from_millis(8));
        };
        let stdout = String::from_utf8_lossy(&out_t.join().unwrap_or_default()).into_owned();
        let stderr = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
        let code = status.code().unwrap_or(-1);
        if code == 255 && !self.is_alive() {
            bail!("Connection to {} was lost", self.server.name);
        }
        Ok(Output { stdout, stderr, code })
    }

    /// Runs `script` as root. Uses passwordless sudo, or the stored sudo password.
    pub fn exec_sudo(&self, script: &str) -> Result<Output> {
        if self.server.user == "root" {
            return self.exec(script);
        }
        let wrapped = format!("sudo -S -p '' bash -c {}", sh_quote(script));
        match self.sudo_password.lock().clone() {
            Some(pw) => self.exec_with_stdin(&wrapped, Some(format!("{pw}\n").as_bytes()), None),
            None => self.exec(&format!("sudo -n bash -c {}", sh_quote(script))),
        }
    }

    pub fn set_sudo_password(&self, pw: Option<String>) {
        *self.sudo_password.lock() = pw;
    }

    pub fn has_sudo_password(&self) -> bool {
        self.sudo_password.lock().is_some()
    }

    /// Streams stdout lines of a long-running command until `stop` is set or it ends.
    pub fn stream(&self, script: &str, sudo: bool, mut on_chunk: impl FnMut(&str) -> bool + Send + 'static) -> Result<StreamHandle> {
        let script = if sudo && self.server.user != "root" {
            match self.sudo_password.lock().clone() {
                Some(_) => format!("sudo -S -p '' bash -c {}", sh_quote(script)),
                None => format!("sudo -n bash -c {}", sh_quote(script)),
            }
        } else {
            script.to_owned()
        };
        let mut cmd = Command::new("ssh");
        cmd.args(self.client_args());
        cmd.arg("--").arg(format!("bash -c {}", sh_quote(&script)));
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        if let (true, Some(pw)) = (sudo, self.sudo_password.lock().clone()) {
            let _ = child.stdin.as_mut().unwrap().write_all(format!("{pw}\n").as_bytes());
        }
        let mut out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        std::thread::spawn(move || {
            let mut sink = [0u8; 4096];
            while matches!(err.read(&mut sink), Ok(n) if n > 0) {}
        });
        let child = Arc::new(Mutex::new(child));
        let handle = StreamHandle { child: child.clone() };
        std::thread::spawn(move || {
            let mut buf = [0u8; 16384];
            let mut pending = Vec::new();
            loop {
                match out.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        pending.extend_from_slice(&buf[..n]);
                        // Only hand over whole UTF-8 sequences.
                        let cut = match std::str::from_utf8(&pending) {
                            Ok(_) => pending.len(),
                            Err(e) => e.valid_up_to(),
                        };
                        let text = String::from_utf8_lossy(&pending[..cut]).into_owned();
                        pending.drain(..cut);
                        if !on_chunk(&text) {
                            break;
                        }
                    }
                }
            }
            let _ = child.lock().kill();
        });
        Ok(handle)
    }

    /// Copies a remote file to `local`.
    pub fn download(&self, remote: &str, local: &std::path::Path) -> Result<()> {
        let status = Command::new("scp")
            .args(["-q", "-o", "ControlMaster=no", "-o", "LogLevel=ERROR", "-o"])
            .arg(format!("ControlPath={}", self.socket.display()))
            .args(["-P", &self.server.port.to_string(), "-r"])
            .arg(format!("{}@{}:{}", self.server.user, self.server.host, sh_quote(remote)))
            .arg(local)
            .stdin(Stdio::null())
            .output()?;
        if !status.status.success() {
            bail!("{}", String::from_utf8_lossy(&status.stderr).trim());
        }
        Ok(())
    }

    /// Copies a local file or folder into the remote directory `remote_dir`.
    pub fn upload(&self, local: &std::path::Path, remote_dir: &str) -> Result<()> {
        let status = Command::new("scp")
            .args(["-q", "-o", "ControlMaster=no", "-o", "LogLevel=ERROR", "-o"])
            .arg(format!("ControlPath={}", self.socket.display()))
            .args(["-P", &self.server.port.to_string(), "-r"])
            .arg(local)
            .arg(format!("{}@{}:{}", self.server.user, self.server.host, sh_quote(remote_dir)))
            .stdin(Stdio::null())
            .output()?;
        if !status.status.success() {
            bail!("{}", String::from_utf8_lossy(&status.stderr).trim());
        }
        Ok(())
    }

    /// Round trip time of a no-op over the shared connection.
    pub fn ping(&self) -> Result<Duration> {
        let t = Instant::now();
        let out = self.exec_timeout("true", Duration::from_secs(10))?;
        if !out.ok() {
            return Err(anyhow!("{}", out.stderr.trim()));
        }
        Ok(t.elapsed())
    }
}

pub struct StreamHandle {
    child: Arc<Mutex<Child>>,
}

impl StreamHandle {
    pub fn stop(&self) {
        let _ = self.child.lock().kill();
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn check_socket(socket: &PathBuf, server: &Server) -> bool {
    Command::new("ssh")
        .arg("-S")
        .arg(socket)
        .args(["-O", "check"])
        .arg(format!("{}@{}", server.user, server.host))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn add_target_args(cmd: &mut Command, server: &Server) {
    cmd.arg("-p").arg(server.port.to_string());
    if let Auth::Key { path } = &server.auth {
        cmd.arg("-i").arg(expand_tilde(path)).args(["-o", "IdentitiesOnly=yes"]);
    }
    if matches!(server.auth, Auth::Password) {
        cmd.args(["-o", "PreferredAuthentications=password,keyboard-interactive", "-o", "PubkeyAuthentication=no"]);
    }
    if let Some(proxy) = server.proxy_command.as_deref().filter(|p| !p.trim().is_empty()) {
        cmd.arg("-o").arg(format!("ProxyCommand={proxy}"));
    }
    cmd.arg(format!("{}@{}", server.user, server.host));
}

fn askpass_env(cmd: &mut Command, server: &Server) {
    if let Ok(exe) = std::env::current_exe() {
        cmd.env("SSH_ASKPASS", exe);
        cmd.env("SSH_ASKPASS_REQUIRE", "force");
        cmd.env("DISPLAY", ":0");
        cmd.env(ASKPASS_ENV, server.id.to_string());
    }
}

pub fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest).display().to_string();
        }
    }
    path.to_owned()
}

fn friendly_error(raw: String) -> String {
    let l = raw.to_lowercase();
    if l.contains("permission denied") {
        format!("Authentication failed. Check the user, key or password.\n{raw}")
    } else if l.contains("could not resolve hostname") {
        format!("The host name could not be found.\n{raw}")
    } else if l.contains("connection refused") {
        format!("The server refused the connection on this port.\n{raw}")
    } else if l.contains("timed out") {
        format!("The server did not answer in time.\n{raw}")
    } else if l.contains("host key verification failed") || l.contains("remote host identification has changed") {
        format!("The server's host key changed. Remove the old entry from ~/.ssh/known_hosts if this is expected.\n{raw}")
    } else {
        raw
    }
}

/// Entry point when OpenSSH runs us as its askpass helper: print the secret.
pub fn askpass_main(account: &str) -> ! {
    let prompt = std::env::args().nth(1).unwrap_or_default().to_lowercase();
    let kind = if prompt.contains("passphrase") { "passphrase" } else { "password" };
    let secret = crate::keychain::get(account, kind).or_else(|| crate::keychain::get(account, "password"));
    match secret {
        Some(s) => {
            println!("{s}");
            std::process::exit(0)
        }
        None => std::process::exit(1),
    }
}

/// Live sessions by server id.
#[derive(Default)]
pub struct Sessions {
    pub map: HashMap<uuid::Uuid, Arc<Session>>,
}
