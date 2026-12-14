# Rigs mods

A mod adds a page to Rigs: inside every server (next to Overview, Files,
Logs…) or under Workspace. It's a folder of JavaScript that describes native
GPUI views, the same way Herdr's mods do (Rigs runs Herdr's mod runtime).
This guide is rewritten on every start to match your version of Rigs.

## The files

```
<this folder>/                 ~/Library/Application Support/Rigs/mods
  AGENTS.md                    this guide
  rigs.d.ts                    the `rigs` module: servers, exec, theme, …
  gpui-kit.d.ts                every element and builder a view can use
  jsconfig.json                lets your editor type-check mods
  <name>/                      one mod (lowercase letters, digits, - and _)
    main.js                    default-exports a View
    mod.json                   where it shows and what it's called
    *.js, *.svg                more modules (`import x from "./ui.js"`), icons
```

`mod.json`:

```json
{
  "title": "CraftIt",
  "icon": "boxes",
  "place": "server",
  "when": "test -d /var/lib/craftit",
  "description": "Apps, deploys and logs of CraftIt.",
  "version": "1.0.0",
  "author": "you"
}
```

- `place`: `"server"` (a page under each server, the default) or `"workspace"`
  (one page under Workspace).
- `when` (server pages): a shell test Rigs runs once on each server after
  connecting. The page shows only where it exits 0. Leave it out to show the
  page on every server. Keep it fast and read-only.
- `icon`: a Lucide icon name Rigs ships (`boxes`, `rocket`, `database`,
  `server`, `globe`, `activity`, …; unknown names show a puzzle piece) or an
  `.svg` file in the mod folder (`"icon": "icon.svg"`, drawn in the text color).

Rigs picks up a new folder within two seconds. Saving any file of a mod
reloads its open pages in place. A broken save shows the error on the page;
fix it and save again. Mods are listed, turned on and off, and removed in
**Workspace → Mods**.

## A mod

```js
import { View, div } from "gpui-kit";
import { v_flex, h_flex } from "gpui-base";
import { server, exec, theme, toast } from "rigs";

export default class Services extends View {
  init(_props, cx) {
    this.failed = [];
    this.refresh(cx);
    cx.timer.every(30000, (cx) => this.refresh(cx));
  }

  refresh(cx) {
    cx.spawn(async (cx) => {
      const r = await exec("systemctl --failed --no-legend --plain | awk '{print $1}'");
      this.failed = r.stdout.split("\n").filter(Boolean);
      cx.notify();
    });
  }

  render(cx) {
    const t = theme();
    return v_flex().size_full().p(24).gap(8).bg(t.background)
      .child(div().text_size(18).font_semibold().child(`Failed units on ${server().name}`))
      .children(this.failed.map((u) => div().id(u).text_color(t.danger).child(u)));
  }
}
```

Rules:
- `main.js` default-exports a class extending `View`. `init(props, cx)` runs
  once when the page first opens; `render(cx)` runs again after `cx.notify()`.
  A server page stays alive while its server is open, shown or not.
- **Never keep a `cx` and use it later.** Every callback gets its own:
  `.on_click((event, cx) => …)`, `cx.spawn(async (cx) => …)`,
  `cx.timer.every(ms, (cx) => …)`.
- No `setTimeout`/`setInterval` (use `cx.timer`), no top-level `await`
  (use `cx.spawn` in `init`).
- Poll gently: every `exec` is an SSH round trip to a real server. 10–60 s
  is plenty for status; refresh on click for anything heavier.
- Read `theme()` in `render` and use its colors, so the page follows the
  user's theme (dark, light, Dracula).
- No HTML, CSS, DOM or Node APIs, and no `fetch` or WebSockets: programs on
  this Mac can't run and mods don't reach the network themselves. Everything
  happens on the servers through `exec`; to call an HTTP API, run `curl` there
  (`exec("curl -fsS http://localhost:8080/health")`).

## The `rigs` module

See `rigs.d.ts` for every function. The ones you'll use most:

- `server()`: the server this page is inside (name, host, user, os, sudo, …).
- `exec(script, { sudo, timeout, server })`: runs a bash script on the server
  and resolves with `{ code, stdout, stderr }`. A non-zero exit is not an
  error; an unreachable server is. `sudo: true` runs it as root.
- `servers()`: every saved server (for workspace pages; pass
  `{ server: id }` to `exec`).
- `toast(message, "success" | "error")`, `copy(text)`, `openUrl(url)`,
  `open("Logs")` (switch to a built-in section of this server).

**These are real, often production, servers.** A mod should read first and
change things only when the user clicks something that says what it does.
Ask before anything destructive (restarts, deletes, deploys), for example with
a confirm step in your own UI, and show what ran and how it went.

## UI

Chained builders with GPUI's snake_case names: `div()`, `h_flex()`,
`v_flex()`; `.size_full()`, `.flex_1()`, `.gap(n)`, `.p(n)`, `.px(n)`,
`.w(n)`, `.h(n)`, `.items_center()`, `.justify_between()`,
`.overflow_y_scrollbar()`; `.child("text")`, `.children([...])`,
`.text_size(n)`, `.font_semibold()`, `.truncate()`, `.text_color(c)`;
`.bg(c)`, `.border(1)`, `.border_t(1)`, `.border_color(c)`, `.rounded(n)`;
`.id("unique")` then `.on_click(...)`, `.hover((s) => s.bg(c))`;
`.when(cond, (el) => …)`. Colors are `#rrggbb` strings.

Controls from `gpui-base` (`Button`, `Checkbox`, `Switch`, `InputState` +
`Input`) are unstyled: style them. Text states (`InputState`,
`TextareaState`, `EditorState`) take the keyboard with `focus()` and give it
back with `blur()`. `TextView.markdown(id, text)` renders Markdown.
`EditorState.new({ language, value, readonly })` + `Editor.new(state)` is a
code view or editor. Long lists: `v_virtual_list` from `gpui-base` or
`uniform_list` from `gpui-kit`, inside a container with a definite height.

Animate natively, never with a timer: `.frames(["⠋", "⠙", "⠹"], 90)` for a
text spinner, `.loop("opacity", { from: 0.4, to: 1, period: 1200 })`, and
`.transition(...)` for changes.

The full surface is in `gpui-kit.d.ts` next to this file.

## Sharing a mod

A mod is just its folder. Put it in a Git repository (one mod per repo, with
`main.js` at the top) and others install it from **Workspace → Mods →
Install → From Git**, or zip the folder and they install it with **From
folder**. Rigs copies it into this folder; updating is installing again.

Mods run with your SSH access to your servers. Install only mods you trust,
and read what a mod's `exec` calls do before you open it on production.
