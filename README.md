# Rigs

A native macOS app for looking after Linux servers over SSH: terminal, files,
logs, Docker, PM2, deployments, OS updates, backups, SSH access and alerts.
Built in Rust with [GPUI](https://www.gpui.rs). Rigs uses your Mac's own
OpenSSH and `~/.ssh/config`, and installs nothing on your servers.

## Download

Get the latest **Rigs-x.y.z-macos-arm64.dmg** from
[Releases](https://github.com/rabeeh-ta/rigs/releases/latest), open it and drag
Rigs to Applications. It runs on Apple Silicon Macs with macOS 13 or later.

Rigs is signed with its own certificate, not an Apple Developer ID. So the
**first time** you open it, macOS says it can't verify the developer. Go to
**System Settings → Privacy & Security** and click **Open Anyway**. You only
do this once.

### Updates

Rigs checks GitHub for a new release once a day. You can also check yourself
with **Check for updates** on the All Servers page, or **Rigs → Check for
Updates…** in the menu bar. When an update is out, the button becomes **Update
to x.y.z**. Rigs then downloads the update and checks that it was signed with the
Rigs certificate. It replaces itself and reopens, without asking you to approve
it again.

## Mods

Add your own pages to Rigs: inside every server (next to Files, Logs, …) or
under Workspace. A mod is a folder with a `main.js` and a `mod.json` in
`~/Library/Application Support/Rigs/mods/`. It's written in JavaScript with
the same gpui-kit views Herdr's mods use, and imports the `rigs` module to
read its server and run commands on it over SSH. Saving a file reloads the
page.

```js
import { View, div } from "gpui-kit";
import { server, exec, theme } from "rigs";

export default class Uptime extends View {
  init(_props, cx) {
    cx.spawn(async (cx) => { this.up = (await exec("uptime -p")).stdout; cx.notify(); });
  }
  render() {
    return div().p(24).text_color(theme().foreground).child(`${server().name}: ${this.up ?? "…"}`);
  }
}
```

`"when": "test -d /var/lib/myapp"` in `mod.json` shows a page only on servers
where the test passes. Make, install (from a folder or Git), turn off and
remove mods in **Workspace → Mods**. The full guide, written for people and
AI agents alike, is [docs/mods/AGENTS.md](docs/mods/AGENTS.md); Rigs also
writes it, with `rigs.d.ts` and `gpui-kit.d.ts`, into the mods folder.

Mods run with your SSH access to your servers: install only mods you trust.

## Build from source

```sh
cargo run                      # debug build
scripts/bundle.sh --install    # release build into /Applications/Rigs.app
cargo test --bin rigs
```

You need Rust (stable) and the Xcode command line tools.

The installer window's background is drawn by
`scripts/make-dmg-background.swift` (`swift scripts/make-dmg-background.swift
assets/dmg`), and `scripts/package-dmg.sh` lays out the window with
[dmgbuild](https://github.com/dmgbuild/dmgbuild).

## Releasing

```sh
scripts/release.sh 0.2.0
```

This bumps the version in `Cargo.toml`, then commits, tags `v0.2.0` and pushes.
The [Release workflow](.github/workflows/release.yml) builds Rigs on a macOS
runner and signs it with the certificate stored in the `MACOS_CERT_P12` and
`MACOS_CERT_PASSWORD` repository secrets. It then publishes the `.dmg`, the
`.zip` the updater uses, and `SHA256SUMS.txt` to a GitHub Release.

The certificate's SHA-1 is pinned in `src/updater.rs` (`SIGNER`) and in the
workflow. If you ever replace the certificate, update both places. Apps already
installed will then refuse updates until they're reinstalled by hand.

## Third-party code

- `crates/herdr-shell`: Herdr's QuickJS mod runtime and GPUI bridge, from
  upstream gpui-kit's shell (Apache-2.0, see its `LICENSE-APACHE`).
- `vendor/quickjs-jit-runtime` and the `quickjs-jit` crates: MIT; QuickJS itself
  is by Fabrice Bellard and Charlie Gordon, MIT (`licenses/QuickJS*.txt`).
- LLRT modules used by the runtime's standard library: Apache-2.0
  (https://github.com/awslabs/llrt).
- `vendor/gpui-kit`, `vendor/gpui-pre*`: Apache-2.0, patches marked `HERDR:`.
