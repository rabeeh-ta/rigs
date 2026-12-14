//! Updates from GitHub Releases.
//!
//! Rigs checks `rabeeh-ta/rigs` for a newer release once a day (and when you
//! press "Check for updates"). Installing downloads the release zip with curl,
//! checks that it is signed with the Rigs certificate pinned below, swaps the
//! app bundle in place and relaunches. Files curl downloads are not
//! quarantined, so macOS does not ask again after an update.

use crate::overlay;
use crate::ui::{self, Tone};
use gpui::*;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;

const REPO: &str = "rabeeh-ta/rigs";
/// SHA-1 of the Rigs code-signing certificate. Releases signed with anything
/// else are refused.
const SIGNER: &str = "08F33D0D2C64DD7E01F2F1E81CEB1A563DA9FA7D";
const STATE_FILE: &str = "updates.json";
const DAY: i64 = 24 * 60 * 60;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub zip_url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Idle,
    Checking { manual: bool },
    Available(Release),
    Installing(Release),
}

pub struct Updater {
    pub state: State,
    /// Unix time of the last finished check.
    last_check: i64,
    /// The release we already told the user about, so the toast shows once.
    announced: Option<String>,
    _tick: Option<Task<()>>,
    _job: Option<Task<()>>,
}

struct Handle(Entity<Updater>);
impl Global for Handle {}

pub fn init(cx: &mut App) {
    let saved = crate::store::load_json(STATE_FILE);
    let last_check = saved.get("last_check").and_then(|v| v.as_i64()).unwrap_or(0);
    let entity = cx.new(|cx| {
        // Look once an hour whether a day has passed since the last check.
        let tick = crate::remote::every(cx, 60 * 60, |u: &mut Updater, cx| {
            if crate::store::now() - u.last_check >= DAY {
                u.check(false, cx);
            }
        });
        Updater { state: State::Idle, last_check, announced: None, _tick: Some(tick), _job: None }
    });
    cx.set_global(Handle(entity));
}

pub fn updater(cx: &App) -> Entity<Updater> {
    cx.global::<Handle>().0.clone()
}

pub fn check_now(cx: &mut App) {
    updater(cx).update(cx, |u, cx| u.check(true, cx));
}

impl Updater {
    fn check(&mut self, manual: bool, cx: &mut Context<Self>) {
        if matches!(self.state, State::Checking { .. } | State::Installing(_)) {
            return;
        }
        self.state = State::Checking { manual };
        cx.notify();
        self._job = Some(crate::remote::run(cx, latest_release, move |u: &mut Updater, result, cx| {
            u.last_check = crate::store::now();
            crate::store::save_json(STATE_FILE, &serde_json::json!({ "last_check": u.last_check }));
            match result {
                Ok(Some(r)) if newer(&r.version, VERSION) => {
                    if manual || u.announced.as_deref() != Some(&r.version) {
                        overlay::toast(cx, Tone::Accent, format!("Rigs {} is available. Use Update on All Servers to install it.", r.version));
                    }
                    u.announced = Some(r.version.clone());
                    u.state = State::Available(r);
                }
                Ok(_) => {
                    u.state = State::Idle;
                    if manual {
                        overlay::ok(cx, format!("Rigs {VERSION} is the latest version."));
                    }
                }
                Err(e) => {
                    u.state = State::Idle;
                    if manual {
                        overlay::toast(cx, Tone::Danger, format!("Couldn't check for updates: {e}"));
                    } else {
                        tracing::info!("update check failed: {e}");
                    }
                }
            }
        }));
    }

    pub fn install(&mut self, cx: &mut Context<Self>) {
        let State::Available(release) = self.state.clone() else { return };
        self.state = State::Installing(release.clone());
        cx.notify();
        let r = release.clone();
        self._job = Some(crate::remote::run(cx, move || install(&r), move |u: &mut Updater, result, cx| match result {
            Ok(app) => {
                // Relaunch the new bundle once this process has exited.
                let script = format!("while kill -0 {} 2>/dev/null; do sleep 0.2; done; open {}", std::process::id(), crate::ssh::sh_quote(&app.to_string_lossy()));
                match Command::new("/bin/sh").args(["-c", &script]).spawn() {
                    Ok(_) => cx.quit(),
                    Err(e) => {
                        u.state = State::Idle;
                        overlay::toast(cx, Tone::Warn, format!("Updated to {}. Quit and reopen Rigs to finish ({e}).", release.version));
                    }
                }
            }
            Err(e) => {
                u.state = State::Available(release);
                overlay::toast(cx, Tone::Danger, format!("Update failed: {e}"));
            }
        }));
    }
}

/// The header control: "Check for updates", or "Update to x.y.z" when one is out.
pub fn button(t: &crate::theme::Theme, cx: &App) -> AnyElement {
    let u = updater(cx);
    match u.read(cx).state.clone() {
        State::Available(r) => ui::primary("upd-install", format!("Update to {}", r.version))
            .icon("download")
            .tooltip("Downloads the new version, replaces Rigs and reopens it. Open servers reconnect.")
            .on_click(move |_, _, cx| u.update(cx, |u, cx| u.install(cx)))
            .render(t)
            .into_any_element(),
        State::Installing(r) => ui::primary("upd-install", format!("Updating to {}…", r.version)).icon("download").loading(true).render(t).into_any_element(),
        State::Checking { .. } => ui::button("upd-check", "Checking…").icon("refresh-cw").small().loading(true).render(t).into_any_element(),
        State::Idle => ui::button("upd-check", "Check for updates")
            .icon("refresh-cw")
            .small()
            .tooltip(format!("Rigs {VERSION}. Checks GitHub once a day."))
            .on_click(|_, _, cx| check_now(cx))
            .render(t)
            .into_any_element(),
    }
}

// ---- GitHub ----

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
}

fn arch() -> &'static str {
    if cfg!(target_arch = "aarch64") { "arm64" } else { "x86_64" }
}

fn latest_release() -> Result<Option<Release>, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let out = Command::new("/usr/bin/curl")
        .args(["-fsSL", "--max-time", "20", "-H", "Accept: application/vnd.github+json", "-H", "User-Agent: Rigs-updater", &url])
        .output()
        .map_err(|e| format!("could not run curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        // 404: no release published yet.
        if err.contains("404") {
            return Ok(None);
        }
        return Err(if crate::net::online() { first_line(&err) } else { "this Mac is offline".into() });
    }
    parse_release(&String::from_utf8_lossy(&out.stdout))
}

fn parse_release(json: &str) -> Result<Option<Release>, String> {
    let r: ApiRelease = serde_json::from_str(json).map_err(|e| format!("unexpected reply from GitHub ({e})"))?;
    if r.draft || r.prerelease {
        return Ok(None);
    }
    let suffix = format!("-macos-{}.zip", arch());
    let Some(a) = r.assets.iter().find(|a| a.name.ends_with(&suffix)) else { return Ok(None) };
    Ok(Some(Release { version: r.tag_name.trim_start_matches('v').to_owned(), zip_url: a.browser_download_url.clone() }))
}

fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.trim().trim_start_matches('v').split(['.', '-', '+']).map(|p| p.parse::<u64>().ok());
    Some((it.next()??, it.next().flatten().unwrap_or(0), it.next().flatten().unwrap_or(0)))
}

fn newer(candidate: &str, current: &str) -> bool {
    matches!((parse_version(candidate), parse_version(current)), (Some(a), Some(b)) if a > b)
}

// ---- install ----

/// The .app bundle this process runs from.
fn current_bundle() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let app = exe.ancestors().nth(3).map(Path::to_path_buf).ok_or("unexpected executable path")?;
    if app.extension().and_then(|e| e.to_str()) != Some("app") {
        return Err("this copy of Rigs isn't running from an app bundle, so it can't update itself".into());
    }
    Ok(app)
}

fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd).args(args).output().map_err(|e| format!("could not run {cmd}: {e}"))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() { Ok(text) } else { Err(first_line(&text)) }
}

fn install(r: &Release) -> Result<PathBuf, String> {
    let app = current_bundle()?;
    let parent = app.parent().ok_or("no parent folder")?.to_path_buf();
    let work = std::env::temp_dir().join(format!("rigs-update-{}", r.version));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let zip = work.join("Rigs.zip");
    let (zip_s, work_s) = (zip.to_string_lossy().to_string(), work.join("x").to_string_lossy().to_string());
    run("/usr/bin/curl", &["-fsSL", "--max-time", "600", "-o", &zip_s, &r.zip_url]).map_err(|e| format!("download failed: {e}"))?;
    run("/usr/bin/ditto", &["-x", "-k", &zip_s, &work_s]).map_err(|e| format!("couldn't unpack the update: {e}"))?;
    let new_app = work.join("x").join("Rigs.app");
    let new_s = new_app.to_string_lossy().to_string();
    verify(&new_s)?;

    // Stage next to the current bundle (same volume), then swap.
    let staged = parent.join(".Rigs-update.app");
    let old = parent.join(".Rigs-old.app");
    let _ = std::fs::remove_dir_all(&staged);
    let _ = std::fs::remove_dir_all(&old);
    run("/usr/bin/ditto", &[&new_s, &staged.to_string_lossy()]).map_err(|e| format!("couldn't copy into {}: {e}", parent.display()))?;
    std::fs::rename(&app, &old).map_err(|e| format!("couldn't replace {}: {e}", app.display()))?;
    if let Err(e) = std::fs::rename(&staged, &app) {
        let _ = std::fs::rename(&old, &app);
        return Err(format!("couldn't move the new version into place: {e}"));
    }
    let _ = std::fs::remove_dir_all(&old);
    let _ = std::fs::remove_dir_all(&work);
    Ok(app)
}

/// The update must have a valid signature made with the pinned certificate.
fn verify(app: &str) -> Result<(), String> {
    run("/usr/bin/codesign", &["--verify", "--deep", "--strict", app]).map_err(|e| format!("the update's signature is invalid: {e}"))?;
    let req = run("/usr/bin/codesign", &["-d", "-r-", app]).map_err(|e| format!("couldn't read the update's signature: {e}"))?;
    if !signed_by_rigs(&req) {
        return Err("the update isn't signed with the Rigs certificate, so it was not installed".into());
    }
    Ok(())
}

fn signed_by_rigs(requirement: &str) -> bool {
    requirement.lines().any(|l| l.contains("designated =>") && l.contains("identifier \"dev.rigs.app\"") && l.to_uppercase().contains(&format!("H\"{SIGNER}\"")))
}

fn first_line(s: &str) -> String {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("unknown error").chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::{Release, SIGNER, arch, newer, parse_release, signed_by_rigs};

    #[test]
    fn versions_compare_numerically() {
        assert!(newer("v0.2.0", "0.1.0"));
        assert!(newer("0.10.0", "0.9.9"));
        assert!(newer("1.0", "0.9.9"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("v0.0.9", "0.1.0"));
        assert!(!newer("nightly", "0.1.0"));
    }

    #[test]
    fn picks_the_zip_for_this_mac() {
        let json = format!(
            r#"{{"tag_name":"v0.2.0","draft":false,"prerelease":false,"assets":[
                {{"name":"Rigs-0.2.0.dmg","browser_download_url":"https://x/dmg"}},
                {{"name":"Rigs-0.2.0-macos-{a}.zip","browser_download_url":"https://x/zip"}}]}}"#,
            a = arch()
        );
        assert_eq!(parse_release(&json).unwrap(), Some(Release { version: "0.2.0".into(), zip_url: "https://x/zip".into() }));
        assert_eq!(parse_release(r#"{"tag_name":"v0.3.0","prerelease":true,"assets":[]}"#).unwrap(), None);
    }

    #[test]
    fn signature_must_match_the_pinned_certificate() {
        let good = format!("Executable=/x\ndesignated => identifier \"dev.rigs.app\" and certificate root = H\"{}\"", SIGNER.to_lowercase());
        assert!(signed_by_rigs(&good));
        assert!(!signed_by_rigs("designated => identifier \"dev.rigs.app\" and certificate root = H\"0000\""));
        assert!(!signed_by_rigs("designated => cdhash H\"abcd\""));
    }
}
