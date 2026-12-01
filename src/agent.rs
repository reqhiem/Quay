use std::path::Path;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Hsla, rgb};
use serde::{Deserialize, Serialize};

use crate::project::{Host, Location};
use crate::terminal::shell;
use crate::theme::palette;
use crate::worktree::remote_path;

/// In the order of the new-tab picker (keys 1-5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Agent {
    ClaudeCode,
    ClaudeTeams,
    Codex,
    Antigravity,
    Shell,
}

#[derive(Clone, Copy)]
pub enum Session<'a> {
    Start(&'a str),
    Resume(&'a str),
}

impl Agent {
    pub const ALL: [Agent; 5] = [
        Agent::ClaudeCode,
        Agent::ClaudeTeams,
        Agent::Codex,
        Agent::Antigravity,
        Agent::Shell,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Agent::ClaudeCode => "Claude Code",
            Agent::ClaudeTeams => "Claude Code Teams",
            Agent::Codex => "Codex",
            Agent::Antigravity => "Antigravity CLI",
            Agent::Shell => "Shell",
        }
    }

    /// The agent's icon, served by `crate::assets::Assets`.
    pub fn icon_path(self) -> &'static str {
        match self {
            Agent::ClaudeCode => "icons/agents/claude.svg",
            Agent::ClaudeTeams => "icons/agents/claude-teams.svg",
            Agent::Codex => "icons/agents/codex.svg",
            Agent::Antigravity => "icons/agents/antigravity.svg",
            Agent::Shell => "icons/agents/shell.svg",
        }
    }

    /// The icons are monochrome masks: this is the color each one is painted in.
    pub fn tint(self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self {
            Agent::ClaudeCode | Agent::ClaudeTeams => theme.warning,
            Agent::Codex => theme.foreground,
            Agent::Antigravity => rgb(palette().ansi[4]).into(),
            Agent::Shell => theme.muted_foreground,
        }
    }

    /// The executable shown next to the label.
    pub fn program(self) -> &'static str {
        match self {
            Agent::ClaudeCode | Agent::ClaudeTeams => "claude",
            Agent::Codex => "codex",
            Agent::Antigravity => "agy",
            Agent::Shell => "$SHELL",
        }
    }

    /// Whether a restored pane resumes its session, a team its lead's.
    pub fn resumes(self) -> bool {
        self.program() == "claude"
    }

    fn yolo_flag(self) -> Option<&'static str> {
        match self {
            Agent::ClaudeCode | Agent::ClaudeTeams | Agent::Antigravity => {
                Some("--dangerously-skip-permissions")
            }
            Agent::Codex => Some("--dangerously-bypass-approvals-and-sandbox"),
            Agent::Shell => None,
        }
    }

    /// The command line the agent runs, `None` for a plain shell.
    fn line(self) -> Option<&'static str> {
        match self {
            Agent::ClaudeCode => Some("claude"),
            // Runs inside tmux (see `tmux_control`). The env var is in the command because a
            // tmux server that is already running gives new sessions its own environment.
            // Claude rings no bell in tmux, so hooks mark the pane waiting on the user
            // (`tmux::PaneInfo::asks`). They add to the user's own hooks, teammates inherit
            // them, and each ends in `|| true`: a failing UserPromptSubmit hook blocks the prompt.
            // No `idle_prompt`: it fires for every teammate idle a minute, waiting on the lead.
            Agent::ClaudeTeams => Some(concat!(
                "env CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1 claude --teammate-mode tmux --settings '",
                r#"{"hooks":{"#,
                r#""PermissionRequest":[{"hooks":[{"type":"command","command":"tmux set -p -t $TMUX_PANE @quay_state needs-input || true"}]}],"#,
                r#""Notification":[{"matcher":"permission_prompt|elicitation_dialog","#,
                r#""hooks":[{"type":"command","command":"tmux set -p -t $TMUX_PANE @quay_state needs-input || true"}]}],"#,
                r#""UserPromptSubmit":[{"hooks":[{"type":"command","command":"tmux set -p -u -t $TMUX_PANE @quay_state || true"}]}],"#,
                r#""PostToolUse":[{"hooks":[{"type":"command","command":"tmux set -p -u -t $TMUX_PANE @quay_state || true"}]}],"#,
                r#""Stop":[{"hooks":[{"type":"command","command":"tmux set -p -u -t $TMUX_PANE @quay_state || true"}]}]"#,
                "}}'"
            )),
            Agent::Codex => Some("codex"),
            Agent::Antigravity => Some("agy"),
            Agent::Shell => None,
        }
    }

    /// The argv for a terminal pane, `None` to run the local `$SHELL` in the pane's cwd.
    /// `path` is a path on `location`'s host. Agents run through the login shell so PATH and
    /// version managers apply; the agent exiting ends the pane, which the workspace turns into
    /// a shell when the user ended it.
    pub fn command(
        self,
        location: &Location,
        path: &Path,
        session: Option<Session>,
        yolo: bool,
    ) -> Option<Vec<String>> {
        match &location.host {
            Host::Local => Some(vec![shell(), "-lic".into(), self.inner(session, yolo)?]),
            Host::Ssh(dest) => {
                let remote = format!(
                    "cd {} && {}",
                    remote_path(&path.to_string_lossy()),
                    self.run(session, yolo)
                );
                Some(
                    [
                        "ssh",
                        "-t",
                        "-o",
                        "ServerAliveInterval=30",
                        "-o",
                        "ServerAliveCountMax=3",
                        "--",
                        dest,
                        &remote,
                    ]
                    .map(String::from)
                    .into(),
                )
            }
        }
    }

    /// The argv of a tmux control client (`-C`, on plain pipes) for a new session `session`
    /// on Quay's own tmux server (`-L quay`), running the agent in `path`; over `ssh -T` for a
    /// remote location. No config file (`-f /dev/null`): a user's hooks or options would fight
    /// the layout and pane handling Quay imposes.
    pub fn tmux_control(
        self,
        location: &Location,
        path: &Path,
        session: &str,
        claude: Option<Session>,
        yolo: bool,
    ) -> Vec<String> {
        let tmux = ["tmux", "-L", "quay", "-f", "/dev/null", "-C", "new-session"];
        let tmux = tmux
            .into_iter()
            .chain(["-s", session, "-x", "80", "-y", "24"])
            .map(String::from);
        let dir = path.to_string_lossy();
        match &location.host {
            Host::Local => {
                let run = self.command(location, path, claude, yolo);
                let run = run.unwrap_or_else(|| vec![shell(), "-l".into()]);
                let start = ["-c".into(), dir.into_owned(), "--".into()];
                tmux.chain(start).chain(run).collect()
            }
            Host::Ssh(dest) => {
                let tmux: Vec<String> = tmux.collect();
                let remote = format!(
                    "cd {} && exec {} {}",
                    remote_path(&dir),
                    tmux.join(" "),
                    quote(&self.run(claude, yolo))
                );
                ["ssh", "-T", "--", dest, &remote].map(String::from).into()
            }
        }
    }

    /// The agent's line, replacing the login shell once PATH is set up.
    fn inner(self, session: Option<Session>, yolo: bool) -> Option<String> {
        let mut line = format!("exec {}", self.line()?);
        if let Some(flag) = self.yolo_flag().filter(|_| yolo) {
            line = format!("{line} {flag}");
        }
        match session.filter(|_| self.program() == "claude") {
            Some(Session::Start(id)) => line = format!("{line} --session-id {id}"),
            Some(Session::Resume(id)) => line = format!("{line} --resume {id}"),
            None => {}
        }
        Some(line)
    }

    /// The agent, or a shell, through the remote login shell.
    fn run(self, session: Option<Session>, yolo: bool) -> String {
        match self.inner(session, yolo) {
            Some(inner) => format!(r#"exec "$SHELL" -lic {}"#, quote(&inner)),
            None => r#"exec "$SHELL" -l"#.into(),
        }
    }
}

/// Single-quotes `s` for a POSIX shell.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(host: Host) -> Location {
        Location {
            host,
            path: "/".into(),
        }
    }

    #[test]
    fn command_should_run_local_agents_through_the_login_shell() {
        let argv = Agent::Codex
            .command(&at(Host::Local), Path::new("/w"), None, true)
            .unwrap();
        assert_eq!(
            argv[1..],
            [
                "-lic",
                "exec codex --dangerously-bypass-approvals-and-sandbox"
            ]
        );
        assert_eq!(
            Agent::Shell.command(&at(Host::Local), Path::new("/w"), None, true),
            None
        );
    }

    #[test]
    fn tmux_control_should_start_teams_on_the_quay_socket() {
        let argv =
            Agent::ClaudeTeams.tmux_control(&at(Host::Local), Path::new("/w"), "s1", None, true);
        assert_eq!(
            argv[..16],
            [
                "tmux",
                "-L",
                "quay",
                "-f",
                "/dev/null",
                "-C",
                "new-session",
                "-s",
                "s1",
                "-x",
                "80",
                "-y",
                "24",
                "-c",
                "/w",
                "--"
            ]
        );
        assert_eq!(argv[17], "-lic");
        assert_eq!(
            argv[18],
            format!(
                "exec {} --dangerously-skip-permissions",
                Agent::ClaudeTeams.line().unwrap()
            )
        );
        let remote = Agent::ClaudeTeams.tmux_control(
            &at(Host::Ssh("me@box".into())),
            Path::new("/srv"),
            "s1",
            None,
            true,
        );
        assert_eq!(remote[..4], ["ssh", "-T", "--", "me@box"]);
        let line = Agent::ClaudeTeams.line().unwrap();
        assert_eq!(
            remote[4],
            format!(
                "cd '/srv' && exec tmux -L quay -f /dev/null -C new-session -s s1 -x 80 -y 24 {}",
                quote(&format!(
                    r#"exec "$SHELL" -lic {}"#,
                    quote(&format!("exec {line} --dangerously-skip-permissions"))
                ))
            )
        );
    }

    #[test]
    fn teams_hooks_should_mark_asking_panes_and_never_fail() {
        let line = Agent::ClaudeTeams.line().unwrap();
        let json = line
            .split_once("--settings '")
            .unwrap()
            .1
            .strip_suffix('\'');
        let settings: serde_json::Value = serde_json::from_str(json.unwrap()).unwrap();
        let hooks = settings["hooks"].as_object().unwrap();
        let command = |event: &str| hooks[event][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(command("PermissionRequest").ends_with("@quay_state needs-input || true"));
        assert!(command("Stop").contains(" -u "));
        assert!(
            hooks
                .keys()
                .all(|event| command(event).ends_with("|| true"))
        );
    }

    #[test]
    fn command_should_pass_the_session_id_to_claude_only() {
        let local = at(Host::Local);
        let claude =
            Agent::ClaudeCode.command(&local, Path::new("/w"), Some(Session::Start("abc")), true);
        assert_eq!(
            claude.unwrap()[2],
            "exec claude --dangerously-skip-permissions --session-id abc"
        );
        let teams =
            Agent::ClaudeTeams.command(&local, Path::new("/w"), Some(Session::Start("abc")), true);
        assert!(teams.unwrap()[2].ends_with("}}' --dangerously-skip-permissions --session-id abc"));
        let resumed =
            Agent::ClaudeCode.command(&local, Path::new("/w"), Some(Session::Resume("abc")), true);
        assert_eq!(
            resumed.unwrap()[2],
            "exec claude --dangerously-skip-permissions --resume abc"
        );
        let codex =
            Agent::Codex.command(&local, Path::new("/w"), Some(Session::Start("abc")), true);
        assert_eq!(
            codex.unwrap()[2],
            "exec codex --dangerously-bypass-approvals-and-sandbox"
        );
    }

    #[test]
    fn command_should_quote_the_remote_path_for_ssh() {
        let host = Host::Ssh("me@box".into());
        let argv = Agent::ClaudeCode
            .command(&at(host.clone()), Path::new("/srv/it's here"), None, false)
            .unwrap();
        assert_eq!(
            argv[..8],
            [
                "ssh",
                "-t",
                "-o",
                "ServerAliveInterval=30",
                "-o",
                "ServerAliveCountMax=3",
                "--",
                "me@box",
            ]
        );
        assert_eq!(
            argv[8],
            r#"cd '/srv/it'\''s here' && exec "$SHELL" -lic 'exec claude'"#
        );
        let shell = Agent::Shell
            .command(&at(host), Path::new("/srv"), None, true)
            .unwrap();
        assert_eq!(shell[8], r#"cd '/srv' && exec "$SHELL" -l"#);
    }

    #[test]
    fn command_should_flag_every_agent_in_yolo_mode_and_none_otherwise() {
        let local = at(Host::Local);
        let line = |agent: Agent, yolo| agent.command(&local, Path::new("/w"), None, yolo);
        let flags = [
            (Agent::ClaudeCode, "--dangerously-skip-permissions"),
            (Agent::Antigravity, "--dangerously-skip-permissions"),
            (Agent::Codex, "--dangerously-bypass-approvals-and-sandbox"),
        ];
        for (agent, flag) in flags {
            assert!(line(agent, true).unwrap()[2].ends_with(flag));
            assert!(!line(agent, false).unwrap()[2].contains("dangerously"));
        }
        assert_eq!(line(Agent::Shell, true), None);
    }
}
