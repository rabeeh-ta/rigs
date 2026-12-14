//! Rigs: watch and run your servers over SSH. A native macOS app built on
//! GPUI and Herdr's component kit and theme.

mod access;
mod app;
mod assets;
mod channels;
mod connection;
mod home;
mod keychain;
mod model;
mod mods;
mod mods_page;
mod net;
mod overlay;
mod forwards;
mod remote;
mod scripts;
mod sections;
mod ssh;
mod store;
mod theme;
mod ui;
mod updater;
mod workspace;
#[cfg(test)]
mod testkit;

use gpui::*;

actions!(rigs_app, [Quit, About, Minimize, Zoom, CheckForUpdates]);

fn main() {
    // OpenSSH runs us as its askpass helper to read a secret from the Keychain.
    if let Ok(account) = std::env::var(ssh::ASKPASS_ENV) {
        ssh::askpass_main(&account);
    }
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_env("RIGS_LOG").unwrap_or_else(|_| "warn".into())).init();
    // Apps launched from Finder get a bare PATH; ssh/scp live in /usr/bin anyway.
    let path = std::env::var("PATH").unwrap_or_default();
    if !path.contains("/usr/bin") {
        // SAFETY: single-threaded at this point.
        unsafe { std::env::set_var("PATH", format!("/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:{path}")) };
    }

    gpui_platform::application().with_assets(assets::Assets).run(|cx| {
        cx.set_app_identity("dev.rigs.app", "Rigs");
        let fonts = assets::FONTS.iter().map(|f| std::borrow::Cow::Borrowed(*f)).collect();
        if let Err(e) = cx.text_system().add_fonts(fonts) {
            tracing::warn!("bundled fonts not loaded: {e:#}");
        }
        gpui_base::init(cx);
        let model = model::init(cx);
        let palette = model.read(cx).settings.palette.clone();
        theme::install(cx, &palette);
        let overlay = overlay::init(cx);
        updater::init(cx);
        forwards::init(cx);
        mods::init(cx);

        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_action(|_: &CheckForUpdates, cx| updater::check_now(cx));
        cx.on_action(|_: &About, cx| overlay::toast(cx, ui::Tone::Accent, format!("Rigs {}", env!("CARGO_PKG_VERSION"))));
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-n", app::NewServer, None),
            KeyBinding::new("cmd-,", app::ShowSettings, None),
            KeyBinding::new("cmd-\\", app::ToggleSidebar, None),
            KeyBinding::new("cmd-shift-h", app::ShowServers, None),
            KeyBinding::new("cmd-shift-w", app::CloseServer, None),
        ]);
        cx.set_menus(vec![
            Menu {
                name: "Rigs".into(),
                items: vec![
                    MenuItem::action("About Rigs", About),
                    MenuItem::action("Check for Updates…", CheckForUpdates),
                    MenuItem::separator(),
                    MenuItem::action("Settings…", app::ShowSettings),
                    MenuItem::separator(),
                    MenuItem::action("Quit Rigs", Quit),
                ],
                disabled: false,
            },
            Menu {
                name: "Server".into(),
                items: vec![
                    MenuItem::action("New Connection…", app::NewServer),
                    MenuItem::action("All Servers", app::ShowServers),
                    MenuItem::action("Disconnect", app::CloseServer),
                ],
                disabled: false,
            },
            Menu {
                name: "Edit".into(),
                items: vec![
                    MenuItem::os_action("Copy", gpui_base::input::Copy, OsAction::Copy),
                    MenuItem::os_action("Paste", gpui_base::input::Paste, OsAction::Paste),
                    MenuItem::os_action("Cut", gpui_base::input::Cut, OsAction::Cut),
                    MenuItem::os_action("Select All", gpui_base::input::SelectAll, OsAction::SelectAll),
                ],
                disabled: false,
            },
            Menu { name: "View".into(), items: vec![MenuItem::action("Toggle Sidebar", app::ToggleSidebar)], disabled: false },
            Menu { name: "Window".into(), items: vec![], disabled: false },
        ]);

        let bounds = Bounds::centered(None, size(px(1320.), px(840.)), cx);
        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions { title: Some("Rigs".into()), appears_transparent: true, traffic_light_position: Some(point(px(14.), px(13.))) }),
                    app_owns_titlebar_drag: true,
                    window_min_size: Some(size(px(900.), px(560.))),
                    app_id: Some("dev.rigs.app".into()),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| app::RigsApp::new(model.clone(), overlay.clone(), window, cx)),
            )
            .expect("cannot open the Rigs window");
        #[cfg(debug_assertions)]
        if let Ok(spec) = std::env::var("RIGS_START") {
            let _ = window.update(cx, |app, window, cx| app.debug_start(spec, window, cx));
        }
        let _ = window;
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}
