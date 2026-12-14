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
