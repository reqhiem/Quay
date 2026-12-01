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
install -Dm644 quay.desktop ~/.local/share/applications/quay.desktop
install -Dm644 quay.svg ~/.local/share/icons/hicolor/scalable/apps/quay.svg
install -Dm644 quay-512.png ~/.local/share/icons/hicolor/512x512/apps/quay.png
```

Optional: `tmux` for Claude Code Teams.

## Build

```sh
sudo apt install pkg-config libfontconfig-dev libfreetype-dev libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev
cargo run --release
```

The toolchain is pinned in `rust-toolchain.toml`; rustup installs it on first build.

To contribute, branch off `dev`, open PRs into `dev`, and enable the checks that run before each push: `git config core.hooksPath .githooks`.

## License

[MIT](LICENSE)
