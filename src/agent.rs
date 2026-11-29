use std::path::Path;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Hsla};

use crate::project::{Host, Location};
use crate::terminal::shell;

/// In the order of the new-tab picker (keys 1-5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    ClaudeCode,
    ClaudeTeams,
    Codex,
    Antigravity,
    Shell,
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
    // ponytail: Antigravity uses `info` (the accent blue), not the ANSI blue of the Figma glyph.
    pub fn tint(self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self {
            Agent::ClaudeCode | Agent::ClaudeTeams => theme.warning,
            Agent::Codex => theme.foreground,
            Agent::Antigravity => theme.info,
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

    /// The command line the agent runs, `None` for a plain shell.
    fn line(self) -> Option<&'static str> {
        match self {
            Agent::ClaudeCode => Some("claude"),
            // The env var is inside tmux's command: a tmux server that is already running
            // gives new sessions its own environment, not the caller's. `-L quay` keeps this
            // off the default tmux server.
            Agent::ClaudeTeams => Some(
                "tmux -L quay new-session 'env CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1 claude --teammate-mode tmux'",
            ),
            Agent::Codex => Some("codex"),
            Agent::Antigravity => Some("agy"),
            Agent::Shell => None,
        }
    }

    /// The argv for a terminal pane, `None` to run the local `$SHELL` in the pane's cwd.
    /// `path` is a path on `location`'s host. Agents run through the login shell so PATH and
    /// version managers apply, and fall back to a shell when the agent exits.
    /// ponytail: a remote `~` is not expanded, and the remote login shell must accept `&&`.
    pub fn command(self, location: &Location, path: &Path) -> Option<Vec<String>> {
        let inner = self.line().map(|line| format!(r#"{line}; exec "$SHELL""#));
        match &location.host {
            Host::Local => Some(vec![shell(), "-lic".into(), inner?]),
            Host::Ssh(dest) => {
                let run = match inner {
                    Some(inner) => format!(r#"exec "$SHELL" -lic {}"#, quote(&inner)),
                    None => r#"exec "$SHELL" -l"#.into(),
                };
                let remote = format!("cd {} && {run}", quote(&path.to_string_lossy()));
                Some(["ssh", "-t", "--", dest, &remote].map(String::from).into())
            }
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
            .command(&at(Host::Local), Path::new("/w"))
            .unwrap();
        assert_eq!(argv[1..], ["-lic", r#"codex; exec "$SHELL""#]);
        assert_eq!(
            Agent::Shell.command(&at(Host::Local), Path::new("/w")),
            None
        );
    }

    #[test]
    fn command_should_keep_teams_on_the_quay_tmux_socket() {
        let argv = Agent::ClaudeTeams
            .command(&at(Host::Local), Path::new("/w"))
            .unwrap();
        let line = &argv[2];
        assert!(line.contains("tmux -L quay new-session"));
        assert!(
            line.contains("CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1 claude --teammate-mode tmux")
        );
        assert_eq!(line.matches("tmux ").count(), 1);
        assert!(line.starts_with("tmux -L quay "));
    }

    #[test]
    fn command_should_quote_the_remote_path_for_ssh() {
        let host = Host::Ssh("me@box".into());
        let argv = Agent::ClaudeCode
            .command(&at(host.clone()), Path::new("/srv/it's here"))
            .unwrap();
        assert_eq!(argv[..4], ["ssh", "-t", "--", "me@box"]);
        assert_eq!(
            argv[4],
            r#"cd '/srv/it'\''s here' && exec "$SHELL" -lic 'claude; exec "$SHELL"'"#
        );
        let teams = Agent::ClaudeTeams
            .command(&at(host.clone()), Path::new("/srv"))
            .unwrap();
        assert_eq!(
            teams[4],
            r#"cd '/srv' && exec "$SHELL" -lic 'tmux -L quay new-session '\''env CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1 claude --teammate-mode tmux'\''; exec "$SHELL"'"#
        );
        let shell = Agent::Shell.command(&at(host), Path::new("/srv")).unwrap();
        assert_eq!(shell[4], r#"cd '/srv' && exec "$SHELL" -l"#);
    }
}
