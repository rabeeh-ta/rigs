//! The app's state: saved servers, settings, open workspaces and where we are.

use crate::store::{self, Server, Settings};
use crate::workspace::{Section, Workspace};
use gpui::*;
use std::collections::HashMap;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HomePage {
    Servers,
    SshSetup,
    Channels,
    Scripts,
    Forwards,
    Access,
    Settings,
    /// Workspace → Mods: the installed mods.
    Mods,
    /// A mod's workspace page, by its id.
    Mod(u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    Home(HomePage),
    Server(Uuid),
}

pub struct Model {
    pub servers: Vec<Server>,
    pub settings: Settings,
    pub route: Route,
    pub workspaces: HashMap<Uuid, Entity<Workspace>>,
    /// Servers whose section list is folded in the sidebar.
    pub folded: std::collections::HashSet<Uuid>,
}

struct ModelHandle(Entity<Model>);
impl Global for ModelHandle {}

pub fn init(cx: &mut App) -> Entity<Model> {
    let settings = store::load_settings();
    let m = cx.new(|_| Model {
        servers: store::load_servers(),
        settings,
        route: Route::Home(HomePage::Servers),
        workspaces: HashMap::new(),
        folded: Default::default(),
    });
    cx.set_global(ModelHandle(m.clone()));
    m
}

pub fn model(cx: &App) -> Entity<Model> {
    cx.global::<ModelHandle>().0.clone()
}

pub fn settings(cx: &App) -> Settings {
    model(cx).read(cx).settings.clone()
}

pub fn server(cx: &App, id: Uuid) -> Option<Server> {
    model(cx).read(cx).servers.iter().find(|s| s.id == id).cloned()
}

pub fn go(cx: &mut App, route: Route) {
    model(cx).update(cx, |m, cx| {
        m.route = route;
        cx.notify();
    });
}

pub fn update_settings(cx: &mut App, f: impl FnOnce(&mut Settings)) {
    model(cx).update(cx, |m, cx| {
        f(&mut m.settings);
        store::save_settings(&m.settings);
        cx.notify();
    });
}

pub fn upsert_server(cx: &mut App, server: Server) {
    model(cx).update(cx, |m, cx| {
        match m.servers.iter_mut().find(|s| s.id == server.id) {
            Some(s) => *s = server,
            None => m.servers.push(server),
        }
        store::save_servers(&m.servers);
        cx.notify();
    });
}

pub fn delete_server(cx: &mut App, id: Uuid) {
    model(cx).update(cx, |m, cx| {
        m.servers.retain(|s| s.id != id);
        store::save_servers(&m.servers);
        if let Some(w) = m.workspaces.remove(&id) {
            w.update(cx, |w, _| w.disconnect());
        }
        if m.route == Route::Server(id) {
            m.route = Route::Home(HomePage::Servers);
        }
        cx.notify();
    });
    crate::keychain::delete_all(&id.to_string());
}

pub fn touch_connected(cx: &mut App, id: Uuid) {
    model(cx).update(cx, |m, cx| {
        if let Some(s) = m.servers.iter_mut().find(|s| s.id == id) {
            s.last_connected = Some(store::now());
            store::save_servers(&m.servers);
        }
        cx.notify();
    });
}

/// Opens (connecting if needed) the workspace for `id`, optionally at a section.
pub fn open_server(window: &mut Window, cx: &mut App, id: Uuid, section: Option<Section>) {
    let m = model(cx);
    let existing = m.read(cx).workspaces.get(&id).cloned();
    let ws = match existing {
        Some(w) => w,
        None => {
            let Some(server) = server(cx, id) else { return };
            let w = cx.new(|cx| Workspace::new(server, window, cx));
            m.update(cx, |m, cx| {
                // The sidebar and main pane read the workspace's state, so
                // redraw the app whenever it changes (connected, lost, …).
                cx.observe(&w, |_, _, cx| cx.notify()).detach();
                m.workspaces.insert(id, w.clone());
            });
            w
        }
    };
    if let Some(s) = section {
        ws.update(cx, |w, cx| w.select(s, window, cx));
    }
    m.update(cx, |m, cx| {
        m.route = Route::Server(id);
        // One server's sections open at a time in the sidebar; the others
        // fold up but stay connected.
        let others: Vec<Uuid> = m.workspaces.keys().copied().filter(|k| *k != id).collect();
        m.folded.extend(others);
        m.folded.remove(&id);
        cx.notify();
    });
}

pub fn close_server(cx: &mut App, id: Uuid) {
    model(cx).update(cx, |m, cx| {
        if let Some(w) = m.workspaces.remove(&id) {
            w.update(cx, |w, _| w.disconnect());
        }
        if m.route == Route::Server(id) {
            m.route = Route::Home(HomePage::Servers);
        }
        cx.notify();
    });
}
