# Quay

Rust-native ADE for running CLI coding agents side by side. Spec: [PRODUCT.md](PRODUCT.md). Figma: "Quay".

## Stack

- Rust, GPUI via gpui-kit. No Electron, no webview.
- UI font Geist, terminal and code Geist Mono. Palette based on Warp's Adeberry theme.

## Skills

Use the skills in `.agents/skills/` before writing code in their area:

- `gpui-kit`, `gpui-kit-design-guides`: any UI work.
- `rust-best-practices`: all Rust code.
- `rust-async-patterns`: async, PTYs, SSH, I/O.
- `find-skills`: when a task needs a skill we don't have.
- `triage`: turning a request into GitHub issues; UI changes go to Figma first.

## Workflow

- Use the `ponytail:ponytail` skill on every coding task.
- Call the advisor before committing to an approach and before declaring done.
- Subagents: `opus` for complex or judgement-heavy work, `sonnet` for well-scoped tasks. Brief them with these rules; they start with no context.
- Test the running app with `agent-desktop` (start with `agent-desktop skills get desktop`).

## Code

- Keep it brief and direct. Smallest change that works; no speculative abstractions.
- No comments unless strictly necessary: only a short non-obvious why the code can't say. Never the what, no narration, no notes about the change or its history (that goes in the commit or PR).
- `cargo fmt`, `cargo clippy` and `cargo test` pass before a push; the pre-push hook runs them.

## Git

- `main` is release-only: never commit to, push or check it out locally. Branch off `dev` and open PRs into it (`gh pr create --base dev`).
- Enable the hooks once per clone: `git config core.hooksPath .githooks`. Never `--no-verify`. `pre-push` runs fmt, clippy and tests on the checked-out branch with a clean tree; CI runs only on `dev` → `main` PRs.
- `main` is the default branch, so merging into `dev` doesn't close issues: close them by hand.
- Release: bump `Cargo.toml` and `Cargo.lock` on a branch off `dev` → PR into `dev` → PR `dev` → `main`, merged with a merge commit (never squash or rebase, never delete `dev`) → `git fetch` and tag `vX.Y.Z` on `origin/main`.
- Atomic commits: one logical change each, building and passing checks on its own.
- Conventional Commits: `type(scope): subject` (`feat`, `fix`, `refactor`, `docs`, `test`, `chore`, …), imperative, short subject, body only when the why isn't obvious.
- PRs use `.github/pull_request_template.md`; issues use `.github/ISSUE_TEMPLATE/`.
- No AI attribution in commits, PRs or issues: no `Co-Authored-By` trailers, no "Generated with" lines.
