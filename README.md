# Quay

Rust-native ADE for running CLI coding agents (Claude Code, Codex, Antigravity CLI) side by side, across local and SSH worktrees. Native GPUI, no Electron. See [PRODUCT.md](PRODUCT.md).

## Install

Download the `.deb` from [Releases](https://github.com/reqhiem/Quoy/releases) (x86_64 Linux):

```sh
sudo apt install ./quay-*-x86_64-linux.deb
```

From the tarball, put `quay` on your `PATH` and install the launcher and icon so docks and alt-tab show the Quay icon (Wayland reads it only from an installed `.desktop` file; X11 shows it either way):

```sh
install -Dm755 quay ~/.local/bin/quay
install -Dm644 io.github.reqhiem.Quay.desktop ~/.local/share/applications/io.github.reqhiem.Quay.desktop
install -Dm644 quay.svg ~/.local/share/icons/hicolor/scalable/apps/quay.svg
install -Dm644 quay-512.png ~/.local/share/icons/hicolor/512x512/apps/quay.png
```

If you installed 0.4.4 or earlier this way, remove its launcher: `rm ~/.local/share/applications/quay.desktop`.

Optional: `tmux` for Claude Code Teams.

## Build

```sh
sudo apt install pkg-config libfontconfig-dev libfreetype-dev libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev
cargo run --release
```

The toolchain is pinned in `rust-toolchain.toml`; rustup installs it on first build.

To contribute, branch off `dev`, open PRs into `dev`, and enable the checks that run before each push: `git config core.hooksPath .githooks`.

## Logs

Warnings and errors go to stderr and to `$XDG_STATE_HOME/quay/quay.log` (`~/.local/state/quay/quay.log` by default). Panics, with their backtrace, are appended to the same file; stderr gets the default panic message, with a backtrace only under `RUST_BACKTRACE=1`. Past 1 MB the log moves to `quay.log.1` at the next start. If Quay didn't close cleanly, the next start shows a notice with the log path; attach the log to bug reports.

## License

[MIT](LICENSE)
