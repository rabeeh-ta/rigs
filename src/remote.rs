//! Running remote work off the UI thread and landing the result back in a view.

use crate::ssh::{Output, Session};
use gpui::{AppContext, Context, Task};
use std::sync::Arc;

/// Runs `work` on a background thread, then `done` on the view.
pub fn run<V: 'static, T: Send + 'static>(
    cx: &mut Context<V>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Context<V>) + 'static,
) -> Task<()> {
    let job = cx.background_spawn(async move { work() });
    cx.spawn(async move |this, cx| {
        let result = job.await;
        let _ = this.update(cx, |v, cx| {
            done(v, result, cx);
            cx.notify();
        });
    })
}

/// `run` for a single shell script on `session`.
pub fn exec<V: 'static>(
    cx: &mut Context<V>,
    session: &Arc<Session>,
    script: impl Into<String>,
    done: impl FnOnce(&mut V, anyhow::Result<Output>, &mut Context<V>) + 'static,
) -> Task<()> {
    let s = session.clone();
    let script = script.into();
    run(cx, move || s.exec(&script), done)
}

/// `exec` as root (sudo -S with the stored password, else sudo -n).
pub fn exec_sudo<V: 'static>(
    cx: &mut Context<V>,
    session: &Arc<Session>,
    script: impl Into<String>,
    done: impl FnOnce(&mut V, anyhow::Result<Output>, &mut Context<V>) + 'static,
) -> Task<()> {
    let s = session.clone();
    let script = script.into();
    run(cx, move || s.exec_sudo(&script), done)
}

/// Calls `tick` now and then every `secs` seconds while the view lives.
pub fn every<V: 'static>(cx: &mut Context<V>, secs: u64, tick: impl Fn(&mut V, &mut Context<V>) + 'static) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            if this.update(cx, |v, cx| tick(v, cx)).is_err() {
                break;
            }
            cx.background_executor().timer(std::time::Duration::from_secs(secs.max(1))).await;
        }
    })
}

/// Splits `out` into sections written as `===NAME===` marker lines.
pub fn sections(out: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let mut name: Option<String> = None;
    let mut buf = String::new();
    for line in out.lines() {
        let l = line.trim();
        if l.len() > 6 && l.starts_with("===") && l.ends_with("===") {
            if let Some(n) = name.take() {
                map.insert(n, std::mem::take(&mut buf));
            }
            name = Some(l.trim_matches('=').to_owned());
            buf.clear();
        } else if name.is_some() {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    if let Some(n) = name {
        map.insert(n, buf);
    }
    map
}
