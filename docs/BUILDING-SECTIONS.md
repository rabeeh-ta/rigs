# Building a Rigs section

Rigs is a native macOS app (Rust + GPUI, Zed's UI framework) that does what
CtrlOps does for a server, minus the AI, port forwarding, cron and audit
features. Its look comes from Herdr: dark, compact and quiet, with 12–13 px
text, rounded cards, thin subtle borders and no heavy colour.

Several sections are being built at the same time, by different people, in the
same checkout. Follow these rules exactly.

## Your files

- You own only the files named in your task, such as `src/sections/files.rs`.
  To split your code up, add files next to it and include them from your own
  file with `#[path = "files_tree.rs"] mod tree;`.
- **Do not edit any other file.** That includes `ui.rs`, `overlay.rs`, `ssh.rs`,
  `remote.rs`, `workspace.rs`, `sections/mod.rs`, `Cargo.toml` and `main.rs`.
  If you need a helper, write it in your own file. If you truly need a shared
  change, describe it in your final report.
- Keep the public constructor exactly as it is:
  `pub fn new(ctx: Ctx, window: &mut Window, cx: &mut Context<Self>) -> Self`.
  It is called once, the first time the section is opened, and the view stays
  alive while the user switches sections.

## Building

`cargo build` is shared, and other people's half-written files may fail to
compile at any moment. Look only at your own errors:

    cargo build --message-format short 2>&1 | grep "src/sections/<yourfile>"

When that prints nothing, your file compiles. Don't try to fix other people's
errors. Don't run `cargo clean`, `cargo update` or `cargo fmt` on the whole
crate, and don't launch the GUI. The lead runs and screenshots the app.

## Remote servers: safety

The user's servers are in production. `ssh oracle-vm` (Ubuntu 24.04 aarch64,
runs the Craftit apps) and `ssh replyr-vm` work from the terminal, and you may
use them to check that your parsing matches real output. Only run **read-only**
commands there: `ls`, `cat`, `ps`, `df`, `docker ps`, `pm2 jlist`, `apt list
--upgradable`, `crontab -l`, `journalctl -n`, and similar. Never install,
remove, restart, kill, write, `chmod`, change a crontab, or run any of the
mutating scripts you are writing. Test those only by reading them carefully.

## What you get: `Ctx` (src/sections/mod.rs)

```rust
pub struct Ctx { pub session: Arc<Session>, pub server: Server, pub workspace: WeakEntity<Workspace>, pub info: HostInfo }
```

- `super::page("id")`: a scrolling page body with standard padding.
- `super::is_visible(&ctx, Section::X, cx)`: check this before every polling
  tick, so hidden sections don't poll.
- `super::sudo_exec(cx, &session, script, done)` runs as root. If sudo wants a
  password it asks the user (masked), stores it and retries. **Use this for
  every root action.**
- `super::needs_sudo_password(&output)`.
- To jump to another section:
  `ctx.workspace.update(cx, |w, cx| w.select(Section::Alerts, window, cx))`.
- `ctx.info`: `hostname`, `os`, `os_id` (`ubuntu`, `debian`, `rhel`…),
  `kernel`, `tz`, `sudo` (`yes`/`password`/`no`).

## Running remote work (src/remote.rs, src/ssh.rs)

Every remote call blocks, so never run one on the UI thread.

- `crate::remote::exec(cx, &session, script, |view, Result<Output>, cx| …).detach()`
  runs the script with `bash -c`. `Output { stdout, stderr, code }` has `.ok()`.
- `crate::remote::exec_sudo(...)` is the same, as root, without the password
  prompt. Prefer `sudo_exec`.
- `crate::remote::run(cx, move || blocking_work(), |view, result, cx| …)` takes
  any closure, for example `session.download(..)`, `upload(..)` or
  `exec_with_stdin(..)`.
- `crate::remote::every(cx, secs, |view, cx| …) -> Task<()>` polls. Keep the
  task in a field, because dropping it stops the polling.
- `crate::remote::sections(stdout)` splits output that was printed with
  `echo "===NAME==="` marker lines into a `HashMap`. One round trip with
  markers is better than many calls.
- `crate::ssh::sh_quote(s)`: **always** quote values you put into scripts.
- `session.stream(script, sudo, |chunk| keep_going) -> StreamHandle`, with
  `.stop()`, runs a long command such as `tail -f`. The callback runs on a
  background thread, so send the chunks to the view through an
  `async_channel` and a `cx.spawn` loop.
- `session.download(remote, local_path)` and `session.upload(local, remote_dir)`
  use scp. `session.exec_with_stdin(script, Some(bytes), timeout)` sends bytes
  on stdin, for example to write a file:
  `cat > path` with the content as stdin.
- `session.exec_timeout(script, Duration)`.

## UI kit (src/ui.rs): use it, don't restyle by hand

- `let t = ui::t(cx);` returns the theme (`crate::theme::Theme`). Its colour
  fields are listed below.
- Buttons: `ui::button(id, label)` / `ui::primary(id, label)`, then
  `.icon("name")`, `.small()`, `.disabled(b)`, `.loading(b)`, `.tooltip(..)`,
  `.kind(ui::Kind::Danger)`, `.on_click(..)`, and finally `.render(&t)`.
  `ui::icon_button(&t, id, icon, tooltip, on_click)` makes an icon-only button.
- Containers and text: `ui::page_header(&t, title, Some(subtitle), actions)`,
  `ui::heading(&t, title, Some(hint))`, `ui::card(&t, rows)` (rows separated by
  lines), `ui::group(&t, title, rows, caption)`,
  `ui::row(&t, title, Some(about), Some(control))` (a settings row),
  `ui::empty_state(&t, icon, title, body, actions)`,
  `ui::notice(&t, Tone, icon, text, action)` (a banner),
  `ui::skeleton(&t, w, h)`, `ui::caption`.
- Small elements: `ui::pill(&t, label, Tone)` with Tone
  Muted/Accent/Warn/Danger/Success, `ui::dot(color, size)`,
  `ui::toggle(&t, id, on, on_click)`,
  `ui::segmented(&t, id, &[(value, "Label")], &current, |value, window, cx| …)`
  (tabs and filters), `ui::meter(&t, frac, color, 0.)` (0 fills the width),
  `ui::gauge`, `ui::sparkline(samples, color, 0., h)`,
  `ui::stat(&t, value, label, sub, color, icon)`, `ui::th(&t, "COLUMN")`,
  `ui::code(&t, text)`, `ui::code_block(&t, id, text)` (has a copy button).
- Text inputs: `ui::input(window, cx, placeholder, initial) -> Entity<InputState>`,
  shown with `ui::text_field(&t, id, &state)` or `ui::mono_field(..)`.
  `ui::masked_input` is for secrets. `ui::value(&state, cx)` reads the text.
  `ui::field(&t, label, required, control)` adds a label above a control.
  Subscribe to `gpui_base::input::InputEvent::{Change, PressEnter}`.
  `state.update(cx, |s, cx| s.set_value(text, window, cx))` needs `window`.
- Formatting: `ui::bytes(f64)`, `ui::ago(unix_secs)`, `ui::duration(secs)`.
- Icons: `ui::icon("name", size, color)`. The available names are the files in
  `assets/icons/*.svg` (Lucide). **Only use names that exist there**; a missing
  icon renders as nothing.
- Theme colours: `background` (pane), `card`, `control`
  (field/segment fill), `hover`, `row_hover`, `selected`, `border`,
  `subtle_border`, `foreground`, `muted`, `dim`, `accent`, `success`, `warn`,
  `danger`, `working` (orange/amber), `blocked` (red), `idle`.
  `crate::theme::alpha(color, a)`. Fonts: `crate::theme::MONO`.
- Layout: `gpui_base::{h_flex, v_flex}`, plus `div()`, `.gap(px(..))` and so on.
  Lists that scroll need an element `.id(..)` and `.overflow_y_scroll()`.
  For very long lists (logs, file listings) use `gpui::uniform_list`.
- More components are available in `vendor/gpui-kit/crates/base`
  (`gpui_base::…`): Table, Select, Popover, Tooltip, Scrollbar, VirtualList,
  Tabs, Textarea/Editor (multi-line text, code editing). Restyle them to match.

## Overlays (src/overlay.rs)

- `overlay::ok(cx, msg)`, `overlay::err(cx, msg)`, `overlay::toast(cx, Tone, msg)`.
- `overlay::confirm(cx, title, body, Some(detail), "Delete", danger, |window, cx| …)`.
  Use it before anything destructive.
- `overlay::prompt(window, cx, title, body, label, initial, masked, "Save", |text, window, cx| …)`
  asks for one line of text.
- For a custom modal, make a view whose `render` returns
  `overlay::frame(&t, title, width, body, footer_buttons)`, then call
  `overlay::open_modal(cx, entity.into())` and later `overlay::close_modal(cx)`.

## Reference implementation

Read `src/sections/overview.rs` first. It is a finished section: polling with
`every` + `is_visible`, marker parsing, a loading skeleton, an error state,
cards, a table, sudo actions with confirmation, and a custom modal. Copy its
patterns.

## Quality bar

- Every state needs a design: loading (skeleton), empty, error with retry,
  not-installed with an install action, and permission-needed.
- Long work shows progress: a button with `.loading(true)`, or a live log.
- Destructive actions are confirmed. Results show a toast. Errors show the
  server's stderr, trimmed.
- Write the copy like CtrlOps' spec, but plain and short. Drop anything about
  AI, analytics, trials or "DevOpsFlow".
- The spec in `docs/spec/` is the source of truth for behaviour. Where it notes
  a CtrlOps bug or a missing confirmation, fix it.
