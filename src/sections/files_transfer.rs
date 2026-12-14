//! Files: streaming downloads and uploads over the session's SSH master.
//! Bytes go straight through `ssh … cat` / `tar`, so progress can be counted
//! (scp gives none). All of this blocks, so it runs on background threads.

use crate::ssh::{Session, sh_quote};
use anyhow::{Result, anyhow, bail};
use parking_lot::Mutex;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Shared between the UI (progress, cancel) and the worker thread.
#[derive(Clone, Default)]
pub struct Progress {
    pub bytes: Arc<AtomicU64>,
    pub cancel: Arc<AtomicBool>,
    pids: Arc<Mutex<Vec<u32>>>,
}

impl Progress {
    pub fn done(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }
    pub fn abort(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        for pid in self.pids.lock().iter() {
            unsafe {
                libc::kill(*pid as i32, libc::SIGTERM);
            }
        }
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
    fn track(&self, child: &Child) {
        self.pids.lock().push(child.id());
    }
}

fn ssh(session: &Session, script: &str) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(session.client_args());
    cmd.arg("--").arg(format!("bash -c {}", sh_quote(script)));
    cmd
}

fn drain(mut r: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = r.read_to_end(&mut b);
        String::from_utf8_lossy(&b).into_owned()
    })
}

fn pump(mut from: impl Read, mut to: impl Write, p: &Progress) -> Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if p.cancelled() {
            bail!("Cancelled");
        }
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        to.write_all(&buf[..n])?;
        p.bytes.fetch_add(n as u64, Ordering::Relaxed);
    }
    to.flush()?;
    Ok(())
}

pub fn downloads_dir() -> PathBuf {
    dirs::download_dir().or_else(|| dirs::home_dir().map(|h| h.join("Downloads"))).unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// `dir/name`, or `dir/name (1).ext`… when taken.
pub fn unique_local(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() && std::fs::symlink_metadata(&first).is_err() {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists() && std::fs::symlink_metadata(p).is_err())
        .unwrap()
}

fn tmp_name() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..10].to_owned()
}

pub struct Fetched {
    pub local: PathBuf,
    /// Files tar couldn't read (permission denied) and left out.
    pub skipped: usize,
}

/// Streams the remote file `remote` into ~/Downloads (or `dest`) as `name`.
pub fn download_file(session: &Session, remote: &str, dest: &Path, name: &str, p: &Progress) -> Result<Fetched> {
    download_stream(session, &format!("cat -- {}", sh_quote(remote)), dest, name, p)
}

/// Saves whatever `cmd` writes to stdout on the server (for example
/// `sudo -n cat -- file`) into `dest` as `name`. Nothing is written on the server.
pub fn download_stream(session: &Session, cmd: &str, dest: &Path, name: &str, p: &Progress) -> Result<Fetched> {
    std::fs::create_dir_all(dest)?;
    let part = dest.join(format!(".{}.rigs-{}.part", name, tmp_name()));
    let result = (|| -> Result<()> {
        let mut child = ssh(session, cmd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        p.track(&child);
        let err = drain(child.stderr.take().unwrap());
        let out = child.stdout.take().unwrap();
        let file = std::fs::File::create(&part)?;
        let pumped = pump(out, std::io::BufWriter::new(file), p);
        if pumped.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        let stderr = err.join().unwrap_or_default();
        pumped?;
        if !status.success() {
            bail!("{}", nonempty(stderr.trim(), "The download failed."));
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            let fin = unique_local(dest, name);
            std::fs::rename(&part, &fin)?;
            Ok(Fetched { local: fin, skipped: 0 })
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

/// Runs `producer` (which writes a tar stream to stdout) on the server and
/// unpacks it locally; the top-level `name` lands in `dest`.
pub fn download_tree(session: &Session, producer: &str, dest: &Path, name: &str, p: &Progress) -> Result<Fetched> {
    std::fs::create_dir_all(dest)?;
    let stage = dest.join(format!(".rigs-dl-{}", tmp_name()));
    std::fs::create_dir_all(&stage)?;
    let result = (|| -> Result<usize> {
        let mut remote = ssh(session, producer).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        p.track(&remote);
        let mut local = Command::new("tar").arg("-xf").arg("-").arg("-C").arg(&stage).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
        p.track(&local);
        let rerr = drain(remote.stderr.take().unwrap());
        let lerr = drain(local.stderr.take().unwrap());
        let pumped = pump(remote.stdout.take().unwrap(), local.stdin.take().unwrap(), p);
        if pumped.is_err() {
            let _ = remote.kill();
            let _ = local.kill();
        }
        let rstatus = remote.wait()?;
        let lstatus = local.wait()?;
        let (rerr, lerr) = (rerr.join().unwrap_or_default(), lerr.join().unwrap_or_default());
        pumped?;
        let skipped = rerr.lines().filter(|l| super::model::is_denied(l)).count();
        if !lstatus.success() {
            bail!("{}", nonempty(if rerr.trim().is_empty() { lerr.trim() } else { rerr.trim() }, "The download failed."));
        }
        // GNU tar exits 1 when a file changed while read, 2 after unreadable files.
        if !rstatus.success() && skipped == 0 && rstatus.code() != Some(1) {
            bail!("{}", nonempty(rerr.trim(), "The download failed."));
        }
        Ok(skipped)
    })();
    let out = match result {
        Ok(skipped) => {
            // The archive holds one top-level entry (a link's target may have another name).
            let got = std::fs::read_dir(&stage).ok().and_then(|rd| rd.flatten().map(|e| e.path()).find(|p| !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("._"))));
            let Some(got) = got else {
                let _ = std::fs::remove_dir_all(&stage);
                return Err(anyhow!("Nothing was downloaded."));
            };
            let fin = unique_local(dest, name);
            std::fs::rename(&got, &fin)?;
            Ok(Fetched { local: fin, skipped })
        }
        Err(e) => Err(e),
    };
    let _ = std::fs::remove_dir_all(&stage);
    out
}

/// `tar cf -` of one remote folder (uncompressed, so byte counts track du).
/// A link to a folder is resolved first, so its contents are sent.
pub fn tar_producer(remote: &str) -> String {
    let q = sh_quote(remote);
    format!("p=$(readlink -f -- {q} 2>/dev/null) || p={q}; [ -n \"$p\" ] || p={q}; cd -- \"$(dirname -- \"$p\")\" && tar cf - -- \"$(basename -- \"$p\")\"")
}

/// Total size of a local file or folder.
pub fn local_size(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return 0 };
    if meta.is_dir() {
        std::fs::read_dir(path).map(|rd| rd.flatten().map(|e| local_size(&e.path())).sum()).unwrap_or(0)
    } else {
        meta.len()
    }
}

/// Copies a local file or folder into the remote directory `remote_dir`.
pub fn upload(session: &Session, local: &Path, remote_dir: &str, p: &Progress) -> Result<()> {
    let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| anyhow!("Not a file"))?;
    let meta = std::fs::metadata(local)?;
    if meta.is_dir() {
        let parent = local.parent().unwrap_or(Path::new("/"));
        let mut tar = Command::new("tar")
            .env("COPYFILE_DISABLE", "1")
            .args(["--no-mac-metadata", "--no-xattrs", "--no-fflags", "-cf", "-", "-C"])
            .arg(parent)
            .arg(&name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        p.track(&tar);
        let script = format!("tar -x -o -f - -C {} 2>&1 >/dev/null | grep -v -i 'unknown extended header' >&2; exit ${{PIPESTATUS[0]}}", sh_quote(remote_dir));
        let mut remote = ssh(session, &script).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
        p.track(&remote);
        let terr = drain(tar.stderr.take().unwrap());
        let rerr = drain(remote.stderr.take().unwrap());
        let pumped = pump(tar.stdout.take().unwrap(), remote.stdin.take().unwrap(), p);
        if pumped.is_err() {
            let _ = tar.kill();
            let _ = remote.kill();
        }
        let tstatus = tar.wait()?;
        let rstatus = remote.wait()?;
        let (terr, rerr) = (terr.join().unwrap_or_default(), rerr.join().unwrap_or_default());
        pumped?;
        if !rstatus.success() {
            bail!("{}", nonempty(rerr.trim(), "The upload failed."));
        }
        if !tstatus.success() {
            bail!("{}", nonempty(terr.trim(), "Couldn't read the folder."));
        }
        Ok(())
    } else {
        let dest = super::model::join(remote_dir, &name);
        let file = std::fs::File::open(local)?;
        let mut remote = ssh(session, &format!("cat > {}", sh_quote(&dest))).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
        p.track(&remote);
        let rerr = drain(remote.stderr.take().unwrap());
        let pumped = pump(std::io::BufReader::new(file), remote.stdin.take().unwrap(), p);
        if pumped.is_err() {
            let _ = remote.kill();
        }
        let status = remote.wait()?;
        let rerr = rerr.join().unwrap_or_default();
        if let Err(e) = pumped {
            // A broken pipe usually means the remote side failed: show its reason.
            if !rerr.trim().is_empty() {
                bail!("{}", rerr.trim());
            }
            return Err(e);
        }
        if !status.success() {
            bail!("{}", nonempty(rerr.trim(), "The upload failed."));
        }
        Ok(())
    }
}

fn nonempty<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    if s.is_empty() { fallback } else { s }
}
