# Quay

Rust-native ADE for running CLI coding agents (Claude Code, Codex, Antigravity CLI) side by side, across local and SSH worktrees. Native GPUI, no Electron. See [PRODUCT.md](PRODUCT.md).

## Install

Download the `.deb` from [Releases](https://github.com/reqhiem/Quoy/releases) (x86_64 Linux):

```sh
sudo apt install ./quay-*-x86_64-linux.deb
```

Optional: `tmux` for Claude Code Teams.

## Build

```sh
sudo apt install pkg-config libfontconfig-dev libfreetype-dev libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev
cargo run --release
```

The toolchain is pinned in `rust-toolchain.toml`; rustup installs it on first build.

## License

[MIT](LICENSE)
