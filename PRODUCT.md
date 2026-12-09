# Quay

A lightweight, Rust-native Agent Development Environment (ADE) for running CLI coding agents side by side across projects and hosts.

## Problem

Orca's workflow is the right one, but the app is heavy and ships features that go unused. Quay keeps the workflow and drops the rest.

## Goals

- Fast startup and low memory use.
- One window for all projects, across the laptop and remote hosts.
- First-class support for Claude Code, Codex, and Antigravity CLI.
- Token consumption visible at a glance.

## Non-goals

- No built-in model or AI: Quay runs each agent's own CLI.
- No IDE features beyond viewing and editing files and reviewing an agent's git changes: stage, unstage, discard, commit and diff (no debugger, no extension system, no push or pull).
- No mobile companion or cloud sync in v1.

## Features

| Feature | Description |
|---|---|
| Projects | A project is a named workspace with one or more locations. A location is a host (local or SSH) plus a path, so a project can live on the laptop and on a remote host at the same time. The sidebar lists projects with their locations, worktrees, and agent status. Quay connects to an SSH host only once one of its locations is opened: by a click on its card, by holding the saved selection at startup, or by being added. Until then the card shows only its path, its asleep tabs, and its host icon says the host isn't connected; local locations are listed at startup. Disconnect, in an opened SSH location's card menu, puts its worktrees to sleep (see Tabs) and returns it to not connected; its host stops getting ssh once no other opened location is on it. Each card of an SSH location shows on its host icon whether the host answers, and a collapsed project card shows a host that fails: Quay checks a connected host every 45 s while the window is focused, or now on a click, and tells unreachable, authentication failed and unconfirmed host key apart. Projects can be reordered by dragging a project card, or with Move up and Move down in its menu (Alt+Up and Alt+Down on a focused card); the order is kept across restarts. Adding an SSH location opens a dialog where you pick the host (from your SSH config and the hosts your projects already use, or type user@host) and browse its folders, starting at the home folder, by mouse or keyboard; Add location saves the selected or shown folder by its absolute path, and unreachable, authentication, host key, permission denied and not found failures each show their own message. |
| Worktrees | Each git repository in a location can have several git worktrees. Quay lists, creates, and removes them; a location that isn't a git repository, or whose worktrees can't be listed, is selectable as its own worktree. The worktree selected in the sidebar decides which tabs, files, and git changes are shown, and is kept across restarts, even after a crash. A worktree with open tabs can't be removed until they are closed. |
| Tabs | Each worktree has its own tabs, terminal and file tabs side by side, with its own back and forward history. Drag a tab along the strip to reorder it, or move the active tab with Move tab left and right (Ctrl+Shift+Page Up and Page Down, also in the ⋯ menu); terminals don't receive those two keys. A clicked file opens in the worktree's single preview tab (italic title, eye icon), which the next click replaces; editing, saving, double-clicking or Ctrl+Shift+K keeps it open. Selecting another worktree swaps the whole tab strip; tabs in worktrees that aren't shown keep running, and the sidebar shows their agents and when one needs input. Any tab can be split into resizable panes, each an independent terminal with its own agent, all in the tab's worktree. A new tab opens in the selected worktree and asks which agent to launch (Claude Code, Claude Code Teams, Codex, Antigravity CLI) or a plain shell. Quay keeps each worktree's tabs, splits, file tabs and active tab across restarts, and a worktree's agents start the first time it is shown; Claude Code panes resume their session, a Teams tab attaches to its team again (see Agents) or, once the team is gone, resumes its lead's session with no teammates (Claude Code doesn't restore them), and other agents start fresh. Until then the worktree is asleep: its card shows its saved tabs with a moon. Sleep, in a folder card's menu, puts a worktree with running tabs back to sleep to free their memory: it asks to save unsaved files and to end a team with running teammates, ends every tab, and leaves nothing selected if it was. Selecting an asleep worktree wakes it as a restart does; Quay never selects one on its own after the first selection of a run. |
| Agents | Claude Code, Codex, and Antigravity CLI run as terminal sessions. Claude Code has two launch options: standard, and Teams, which launches it inside tmux with the agent-teams feature flag and teammate mode set to tmux. Quay attaches to that tmux session in control mode and shows each teammate in its own Quay split: the lead in a full-height column on the left, teammates in a grid on the right. Every agent the lead spawns runs as a teammate in its own split, apart from web fetches; teammates keep their own subagents. Requires tmux on the host. With tmux 3.5 or later, a team keeps running, and spending tokens, when Quay quits or crashes, and the reopened tab attaches to it; a reboot ends it. Closing its tab or pane ends a team, and at startup Quay ends the teams no saved tab will attach to. With older tmux, quitting Quay ends its teams. Agents launch with their permission prompts off (YOLO mode); the new-tab picker can launch one in normal mode, and Restart reuses the mode. The new-tab picker looks up each agent's program on the host, without running it, and disables an agent that isn't installed, with the reason beside it; Teams also needs tmux, and a missing tmux adds a note on installing it. R looks again. Until the lookup answers, or when it can't tell (an unreachable host, a timeout), every agent stays enabled. Ending an agent (Ctrl+D, Ctrl+C, `/exit`) turns its pane into a shell in the same worktree and host, a Teams tab into one shell pane; an agent that fails to start, crashes or loses its SSH connection keeps its error with Restart, which brings a team back as reopening Quay does. An agent pane's header shows the session title its agent sets (Claude Code's `/rename`, a Teams lead included), on one line and truncated, and the agent's name (team-lead for a Teams lead) until it sets one; a shell pane's says Shell. |
| Token usage | Tokens or estimated cost (a Usage & Stats setting) and context use per tab and in total, shown in the status bar. Its tooltip splits input, output, cache read and cache write, with the cost, for the tab and all tabs. Quay keeps the usage of its local Claude Code and Codex panes across restarts: per log session, its agent, host, project, worktree and, by local day and model, the token kinds and an estimated cost at API prices (not what a subscription bills; none for a model without a price). It lives in `$XDG_STATE_HOME/quay/usage/` (default `~/.local/state/quay/usage/`), one JSON file per month, written at most every 30 s, when a pane closes and on quit. A session read again after a resume replaces its record, so nothing is counted twice. Preferences > Usage & Stats shows the history by range (Today, 7 days, 30 days, All): total tokens, estimated cost, cache share and active days; tokens or cost per day, or per week over 60 days; the top 5 agents, models and projects; and the 8 latest sessions, a team counted as its lead. It updates while open. Clear history deletes it after asking, and requests logged before a clear are never counted again. |
| Files | Per worktree, a Files tab and, in git repositories, a Changes tab. Files shows the tree and searches it by file name. Changes shows the branch (a detached HEAD's short SHA) and its open pull request when `gh` finds one, then the staged and unstaged changes: stage or unstage a file or all, discard a file's changes after confirming, commit, and open a file's diff inline as a center tab. Viewer and editor for standard formats: source code, Markdown, JSON/YAML/TOML, CSV, images (zoom and pan, an SVG's source, on remote locations too, up to 32 MB), PDFs (page navigation, password-protected ones, on remote locations too, up to 128 MB). Remote locations are read-only in v1, except creating and removing worktrees: their changes and diffs show, without git actions or the pull request. |

## Layout

Projects sidebar (left) · terminal and file tabs (center) · files panel (right) · status bar (bottom). Prototype: Figma file "Quay".

## Constraints

- Native Rust UI built with GPUI (via gpui-kit): no Electron or webview.
- Token usage is read from each agent's local session logs. These formats are unofficial and may change.

## Decisions

- Teammate panes use tmux control mode (real tmux, as iTerm2 does), not a tmux shim: Claude Code already drives real tmux, a shim would need installing on every remote host, and it breaks whenever Claude Code changes the commands it sends.
- Worktrees can be created and removed over SSH.

## Open decisions

- Token usage: the design follows the Trayci project (context to be supplied). Antigravity has no documented log format. The history keeps only sessions Quay ran on the local host. A crash loses up to the last 30 s of a Codex session's usage; a resumed Claude Code session gets it back.
- Locations: each is an independent checkout and Quay does not sync them (assumed).
