//! The per-server sections. Each lives in its own file and exposes a view
//! built from a `Ctx`.

use crate::ssh::Session;
use crate::store::Server;
use crate::workspace::{HostInfo, Section, Workspace};
use gpui::*;
use std::sync::Arc;

pub mod alerts;
pub mod backup;
pub mod cron;
pub mod cron_model;
pub mod deployments;
pub mod docker;
pub mod files;
pub mod logs;
pub mod overview;
pub mod pm2;
pub mod ssh_keys;
pub mod terminal;
pub mod updates;

/// What every section gets: the live session and the server it belongs to.
#[derive(Clone)]
pub struct Ctx {
    pub session: Arc<Session>,
    pub server: Server,
    pub workspace: WeakEntity<Workspace>,
    pub info: HostInfo,
}

pub fn make(section: Section, ctx: Ctx, window: &mut Window, cx: &mut App) -> AnyView {
    match section {
        Section::Overview => cx.new(|cx| overview::OverviewView::new(ctx, window, cx)).into(),
        Section::Mod(id) => crate::mods::server_page(id, ctx, window, cx),
        Section::Terminal => cx.new(|cx| terminal::TerminalSection::new(ctx, window, cx)).into(),
        Section::Files => cx.new(|cx| files::FilesView::new(ctx, window, cx)).into(),
        Section::Logs => cx.new(|cx| logs::LogsView::new(ctx, window, cx)).into(),
        Section::Docker => cx.new(|cx| docker::DockerView::new(ctx, window, cx)).into(),
        Section::Pm2 => cx.new(|cx| pm2::Pm2View::new(ctx, window, cx)).into(),
        Section::Deployments => cx.new(|cx| deployments::DeploymentsView::new(ctx, window, cx)).into(),
        Section::Updates => cx.new(|cx| updates::UpdatesView::new(ctx, window, cx)).into(),
        Section::Cron => cx.new(|cx| cron::CronView::new(ctx, window, cx)).into(),
        Section::Backup => cx.new(|cx| backup::BackupView::new(ctx, window, cx)).into(),
        Section::SshKeys => cx.new(|cx| ssh_keys::SshKeysView::new(ctx, window, cx)).into(),
        Section::Alerts => cx.new(|cx| alerts::AlertsView::new(ctx, window, cx)).into(),
    }
}

/// A scrolling page body with Herdr's settings-page padding.
pub fn page(id: &'static str) -> Stateful<Div> {
    div().id(id).size_full().overflow_y_scroll().px(px(24.)).py(px(20.))
}

/// True while `section` is the one on screen in its workspace (polling views
/// stay alive when hidden, so they check this before each tick).
pub fn is_visible(ctx: &Ctx, section: Section, cx: &App) -> bool {
    let on_route = crate::model::model(cx).read(cx).route == crate::model::Route::Server(ctx.server.id);
    on_route && ctx.workspace.upgrade().is_some_and(|w| w.read(cx).section == section)
}

/// True when sudo refused for want of a password.
pub fn needs_sudo_password(out: &crate::ssh::Output) -> bool {
    let e = out.stderr.to_lowercase();
    !out.ok() && (e.contains("a password is required") || e.contains("a terminal is required") || e.contains("incorrect password") || e.contains("sorry, try again"))
}

/// Runs `script` as root; if sudo wants a password, asks for it (masked),
/// remembers it for the session and in the Keychain, and retries once.
pub fn sudo_exec<V: 'static>(
    cx: &mut Context<V>,
    session: &Arc<Session>,
    script: impl Into<String>,
    done: impl FnOnce(&mut V, anyhow::Result<crate::ssh::Output>, &mut Context<V>) + 'static,
) {
    let script: String = script.into();
    let (s, s2, script2) = (session.clone(), session.clone(), script.clone());
    crate::remote::run(cx, move || s.exec_sudo(&script), move |v: &mut V, out, cx: &mut Context<V>| match out {
        Ok(o) if needs_sudo_password(&o) => {
            let weak = cx.entity().downgrade();
            let done = std::cell::RefCell::new(Some(done));
            let Some(window) = cx.active_window() else { return };
            let body = format!("sudo on {} needs the password for {}. Rigs keeps it in your Keychain.", s2.server.name, s2.server.user);
            cx.defer(move |cx| {
                let _ = window.update(cx, move |_, window, cx| {
                    crate::overlay::prompt(window, cx, "Administrator password", body, "Password", "", true, "Continue", move |pw, _, cx| {
                        s2.set_sudo_password(Some(pw.clone()));
                        let _ = crate::keychain::set(&s2.server.id.to_string(), "sudo", &pw);
                        let (s3, script3) = (s2.clone(), script2.clone());
                        if let (Some(done), Some(view)) = (done.borrow_mut().take(), weak.upgrade()) {
                            view.update(cx, |_, cx| {
                                crate::remote::run(cx, move || {
                                    let out = s3.exec_sudo(&script3);
                                    if matches!(&out, Ok(o) if needs_sudo_password(o)) {
                                        s3.set_sudo_password(None);
                                        crate::keychain::delete(&s3.server.id.to_string(), "sudo");
                                    }
                                    out
                                }, done)
                                .detach();
                            });
                        }
                    });
                });
            });
        }
        other => done(v, other, cx),
    })
    .detach();
}

/// Makes sure root commands will work before a multi-step job starts:
/// tries sudo, asks for the password once if needed (kept for the session and
/// in the Keychain), then calls `then` with whether sudo is usable.
pub fn ensure_sudo<V: 'static>(cx: &mut Context<V>, session: &Arc<Session>, then: impl FnOnce(&mut V, bool, &mut Context<V>) + 'static) {
    if session.server.user == "root" {
        let weak = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |v, cx| then(v, true, cx));
        });
        return;
    }
    let s = session.clone();
    let s2 = session.clone();
    crate::remote::run(cx, move || s.exec_sudo("true"), move |v: &mut V, out, cx: &mut Context<V>| match out {
        Ok(o) if o.ok() => then(v, true, cx),
        Ok(o) if needs_sudo_password(&o) => {
            let weak = cx.entity().downgrade();
            let then = std::cell::RefCell::new(Some(then));
            let Some(window) = cx.active_window() else { return };
            let body = format!("Some steps run as root on {}. Enter the sudo password for {}; Rigs keeps it in your Keychain.", s2.server.name, s2.server.user);
            cx.defer(move |cx| {
                let _ = window.update(cx, move |_, window, cx| {
                    crate::overlay::prompt(window, cx, "Administrator password", body, "Password", "", true, "Continue", move |pw, _, cx| {
                        s2.set_sudo_password(Some(pw.clone()));
                        let (s3, s4) = (s2.clone(), s2.clone());
                        if let (Some(then), Some(view)) = (then.borrow_mut().take(), weak.upgrade()) {
                            view.update(cx, |_, cx| {
                                crate::remote::run(cx, move || s3.exec_sudo("true"), move |v: &mut V, out, cx: &mut Context<V>| {
                                    let ok = matches!(&out, Ok(o) if o.ok());
                                    if ok {
                                        let _ = crate::keychain::set(&s4.server.id.to_string(), "sudo", &pw);
                                    } else {
                                        s4.set_sudo_password(None);
                                        crate::overlay::err(cx, "That sudo password was not accepted.");
                                    }
                                    then(v, ok, cx)
                                })
                                .detach();
                            });
                        }
                    });
                });
            });
        }
        _ => then(v, false, cx),
    })
    .detach();
}
