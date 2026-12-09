use std::iter;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Hsla, rgb};
use serde::{Deserialize, Serialize};

use crate::project::{Host, Location};
use crate::terminal::{shell, without_inherited_env};
use crate::theme::palette;
use crate::worktree::{self, quote, remote_path};
use crate::{quota, teams};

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
            // Runs inside tmux (see `tmux_control`). The env vars are in the command because a
            // tmux server that is already running gives new sessions its own environment.
            // Hooks add to the user's own hooks and teammates inherit them, but not
            // QUAY_TEAM_LEAD. An `Agent` call stays inside the lead's pane unless it has a
            // `name` and no `isolation`, `cwd` or fork, so PreToolUse denies the lead those;
            // teammates keep their subagents. It is plain `sh` for SSH hosts, with `?` for `"`:
            // the JSON sits in single quotes, and fish reads `\` there.
            // Claude rings no bell in tmux, so the other hooks mark the pane waiting on the user
            // (`tmux::PaneInfo::asks`) and end in `|| true`: a failing UserPromptSubmit hook
            // blocks the prompt.
            // No `idle_prompt`: it fires for every teammate idle a minute, waiting on the lead.
            // A teammate approving its lead's shutdown request records a clean exit before the
            // lead hears of it and kills its pane (`tmux::RECORD_EXITS`).
            // ponytail: an approval Claude Code then rejects (a wrong request id) still records,
            // so a later Stop Task leaves a shell; drop the record in PostToolUse if that matters.
            Agent::ClaudeTeams => Some(concat!(
                "env CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1 QUAY_TEAM_LEAD=1 claude --teammate-mode tmux --settings '",
                r#"{"hooks":{"#,
                r#""PreToolUse":[{"matcher":"Agent","hooks":[{"type":"command","command":""#,
                "[ ${QUAY_TEAM_LEAD:-0} = 1 ] || exit 0; in=$(cat); ti=${in#*?tool_input?:}; ",
                "case $ti in *[,{]?subagent_type?:?web-fetch?[,}]*) exit 0 ;; ",
                "*[,{]?isolation?:* | *[,{]?cwd?:* | *[,{]?subagent_type?:?fork?[,}]*) ;; ",
                "*[,{]?name?:?*) exit 0 ;; esac; ",
                "echo In this Quay Teams tab every agent must run as a teammate in its own pane. ",
                "Call Agent again with a name, and without isolation, cwd or a fork. ",
                "To give a teammate its own worktree, tell it to call EnterWorktree first. >&2; exit 2",
                r#""}]},{"matcher":"SendMessage","hooks":[{"type":"command","command":""#,
                "in=$(cat); case $in in *?shutdown_response?*) case $in in *?approve?:true[,}]*) ",
                "tmux set -ga @quay_exits ,$TMUX_PANE=0 ;; esac ;; esac; exit 0",
                r#""}]}],"#,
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

    /// No config file (`-f /dev/null`): a user's hooks or options would fight the layout and
    /// pane handling Quay imposes.
    pub fn tmux_control(
        self,
        location: &Location,
        path: &Path,
        session: &str,
        claude: Option<Session>,
        yolo: bool,
    ) -> Vec<String> {
        let tmux = [
            "tmux",
            "-L",
            "quay",
            "-f",
            "/dev/null",
            "-C",
            "new-session",
            "-A",
        ];
        let tmux = tmux
            .into_iter()
            .chain(["-s", session, "-x", "80", "-y", "24"])
            .map(String::from);
        let dir = path.to_string_lossy();
        let revive = teams::end_if_lead_exited("quay", session);
        match &location.host {
            Host::Local => {
                let run = self.command(location, path, claude, yolo);
                let run = run.unwrap_or_else(|| vec![shell(), "-l".into()]);
                let start = ["-c".into(), dir.into_owned(), "--".into()];
                let sh = ["sh", "-c", &format!("{revive}; exec \"$@\""), "sh"];
                let sh = sh.map(String::from).into_iter();
                sh.chain(tmux).chain(start).chain(run).collect()
            }
            Host::Ssh(dest) => {
                let tmux: Vec<String> = tmux.collect();
                let remote = format!(
                    "{revive}; cd {} && exec {} {}",
                    remote_path(&dir),
                    tmux.join(" "),
                    quote(&self.run(claude, yolo))
                );
                ["ssh", "-T", "--", dest, &remote].map(String::from).into()
            }
        }
    }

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

    fn run(self, session: Option<Session>, yolo: bool) -> String {
        match self.inner(session, yolo) {
            Some(inner) => format!(r#"exec "$SHELL" -lic {}"#, quote(&inner)),
            None => r#"exec "$SHELL" -l"#.into(),
        }
    }
}

const FOUND: &str = "quay-lookup:";

fn programs() -> Vec<&'static str> {
    let mut programs: Vec<_> = Agent::ALL
        .into_iter()
        .filter(|agent| *agent != Agent::Shell)
        .map(Agent::program)
        .collect();
    programs.dedup();
    programs
}

/// Looks up, without running anything, tmux the way Teams starts it and each agent's program
/// the way it launches, in `location`'s folder. Only `;` and `&&` reach the login shell, which
/// may be fish or csh.
pub fn lookup_command(location: &Location) -> Command {
    let found = |program: &str| format!("command -v {program} && echo {FOUND}{program}");
    let login: Vec<_> = iter::once("sh").chain(programs()).map(found).collect();
    let login = format!("{}; echo {FOUND}end", login.join("; "));
    let script = format!(
        r#"{}; cd {} && exec "${{SHELL:-/bin/sh}}" -lic {}"#,
        found("tmux"),
        remote_path(&location.path.to_string_lossy()),
        quote(&login)
    );
    let mut cmd = match &location.host {
        Host::Local => {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(script);
            cmd
        }
        Host::Ssh(dest) => worktree::ssh(dest, &format!("sh -c {}", quote(&script))),
    };
    without_inherited_env(&mut cmd);
    cmd
}

/// Runs [`lookup_command`], giving up after 20 s; its output, or `None` when it didn't finish.
pub fn look_up(location: &Location) -> Option<String> {
    quota::run(&mut lookup_command(location), None, Duration::from_secs(20))
}

/// The programs a [`lookup_command`] output reports missing, `None` unless it ran to the end.
/// A login shell where `command -v` can't find `sh` (csh has no `command`) reports none.
pub fn not_found(out: &str) -> Option<Vec<&'static str>> {
    let found: Vec<_> = out
        .split(FOUND)
        .skip(1)
        .filter_map(|marked| marked.split_whitespace().next())
        .collect();
    if !found.contains(&"end") {
        return None;
    }
    let login = if found.contains(&"sh") {
        programs()
    } else {
        Vec::new()
    };
    Some(
        iter::once("tmux")
            .chain(login)
            .filter(|program| !found.contains(program))
            .collect(),
    )
}

/// `title` without the status glyph Claude Code puts in front: a star when idle, a spinner while
/// it works. Any one non-ASCII symbol and its space counts, as the set isn't fixed; ASCII
/// punctuation is part of the name.
pub(crate) fn strip_glyph(title: &str) -> &str {
    let mut chars = title.chars();
    let glyph = chars
        .next()
        .is_some_and(|c| !c.is_ascii() && !c.is_alphanumeric());
    let rest = chars.as_str();
    if glyph && (rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        rest.trim_start()
    } else {
        title
    }
}

/// The name an agent gave its session through its terminal title, as one line; `None` while it
/// has none, or only Claude Code's default.
pub(crate) fn session_title(title: &str) -> Option<String> {
    let line = title.lines().next().unwrap_or_default();
    let line: String = line.chars().filter(|c| !c.is_control()).collect();
    named(strip_glyph(line.trim()).trim()).map(str::to_owned)
}

/// `name` unless it is empty or only Claude Code's default title.
pub(crate) fn named(name: &str) -> Option<&str> {
    (!name.is_empty() && name != "Claude Code").then_some(name)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn session_title_should_strip_only_claudes_status_glyph() {
        assert_eq!(session_title("✳ my-session").as_deref(), Some("my-session"));
        assert_eq!(session_title("⠂ my-session").as_deref(), Some("my-session"));
        assert_eq!(session_title("#12 fix").as_deref(), Some("#12 fix"));
        assert_eq!(session_title("✳ #12 fix").as_deref(), Some("#12 fix"));
        assert_eq!(
            session_title("user@host: ~/w").as_deref(),
            Some("user@host: ~/w")
        );
    }

    #[test]
    fn named_should_not_strip_a_second_glyph() {
        assert_eq!(named("🚀 launch"), Some("🚀 launch"));
        assert_eq!(session_title("✳ 🚀 launch").as_deref(), Some("🚀 launch"));
    }

    #[test]
    fn session_title_should_fall_back_without_a_name() {
        for title in ["", "  ", "✳", "✳ ", "Claude Code", "✳ Claude Code", "\x07"] {
            assert_eq!(session_title(title), None, "{title:?}");
        }
    }

    #[test]
    fn session_title_should_keep_the_first_line_without_control_characters() {
        assert_eq!(session_title("✳ one\ntwo").as_deref(), Some("one"));
        assert_eq!(session_title("a\x1b[31mb").as_deref(), Some("a[31mb"));
    }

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
    fn tmux_control_should_attach_or_start_teams_on_the_quay_socket() {
        let argv =
            Agent::ClaudeTeams.tmux_control(&at(Host::Local), Path::new("/w"), "s1", None, true);
        let revive = teams::end_if_lead_exited("quay", "s1");
        assert_eq!(
            argv[..4],
            ["sh", "-c", &format!("{revive}; exec \"$@\""), "sh"]
        );
        assert_eq!(
            argv[4..21],
            [
                "tmux",
                "-L",
                "quay",
                "-f",
                "/dev/null",
                "-C",
                "new-session",
                "-A",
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
        assert_eq!(argv[22], "-lic");
        assert_eq!(
            argv[23],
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
                "{revive}; cd '/srv' && exec tmux -L quay -f /dev/null -C new-session -A -s s1 -x 80 -y 24 {}",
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
                .filter(|event| *event != "PreToolUse")
                .all(|event| command(event).ends_with("|| true"))
        );
    }

    #[test]
    fn teams_hook_should_deny_the_lead_any_agent_that_is_no_teammate() {
        let input = |tool_input: &str| {
            format!(
                r#"{{"session_id":"s","cwd":"/w","permission_mode":"bypassPermissions","effort":{{"level":"medium"}},"hook_event_name":"PreToolUse","tool_name":"Agent","tool_input":{tool_input},"tool_use_id":"t"}}"#
            )
        };
        let denied = [
            r#"{"description":"d","prompt":"p"}"#,
            r#"{"prompt":"p","name":"w1","isolation":"worktree"}"#,
            r#"{"prompt":"p","name":"c1","cwd":"/x"}"#,
            r#"{"prompt":"p","subagent_type":"fork","name":"f1"}"#,
            r#"{"prompt":"p","team_name":"t"}"#,
            r#"{"prompt":"reply {\"name\":\"x\"}","subagent_type":"Explore"}"#,
        ];
        let allowed = [
            r#"{"description":"d","prompt":"p","subagent_type":"Explore","name":"ex1"}"#,
            r#"{"prompt":"Write k.txt: k\nNothing else.","subagent_type":"caveman:cavecrew-builder","model":"haiku","name":"cb1"}"#,
            r#"{"prompt":"Load it with ToolSearch (\"select:EnterWorktree\") first.","name":"wt1"}"#,
            r#"{"description":"d","prompt":"p","subagent_type":"web-fetch"}"#,
        ];
        for host in [Host::Local, Host::Ssh("me@box".into())] {
            let argv =
                Agent::ClaudeTeams.tmux_control(&at(host), Path::new("/w"), "s1", None, true);
            let line = argv.last().unwrap();
            assert!(line.contains("QUAY_TEAM_LEAD=1 claude"));
            let json = &line[line.find("{\"").unwrap()..=line.rfind('}').unwrap()];
            assert!(!json.contains(['\'', '\\']));
            let settings: serde_json::Value = serde_json::from_str(json).unwrap();
            let hook = &settings["hooks"]["PreToolUse"][0];
            assert_eq!(hook["matcher"], "Agent");
            let hook = hook["hooks"][0]["command"].as_str().unwrap();
            let run = |lead: bool, tool_input: &str| {
                let mut sh = Command::new("sh");
                sh.args(["-c", hook]).env_remove("QUAY_TEAM_LEAD");
                if lead {
                    sh.env("QUAY_TEAM_LEAD", "1");
                }
                let mut child = sh
                    .stdin(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                // Outside the lead the hook exits without reading.
                let _ = child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(input(tool_input).as_bytes());
                let out = child.wait_with_output().unwrap();
                (out.status.code(), String::from_utf8(out.stderr).unwrap())
            };
            for tool_input in denied {
                let (code, stderr) = run(true, tool_input);
                assert_eq!(code, Some(2), "{tool_input}");
                assert!(stderr.contains("EnterWorktree"));
                assert_eq!(run(false, tool_input).0, Some(0), "{tool_input}");
            }
            for tool_input in allowed {
                assert_eq!(run(true, tool_input).0, Some(0), "{tool_input}");
            }
        }
    }

    #[test]
    fn teams_hook_should_record_an_approved_shutdown_as_a_clean_exit() {
        let line = Agent::ClaudeTeams.line().unwrap();
        let json = &line[line.find("{\"").unwrap()..=line.rfind('}').unwrap()];
        let settings: serde_json::Value = serde_json::from_str(json).unwrap();
        let hook = &settings["hooks"]["PreToolUse"][1];
        assert_eq!(hook["matcher"], "SendMessage");
        let hook = hook["hooks"][0]["command"].as_str().unwrap();
        let bin = std::env::temp_dir().join(format!("quay-approve-{}", std::process::id()));
        std::fs::create_dir_all(&bin).unwrap();
        let tmux = bin.join("tmux");
        std::fs::write(&tmux, "#!/bin/sh\necho \"$@\" >> \"$0.log\"\n").unwrap();
        std::fs::set_permissions(&tmux, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let run = |message: &str| {
            let mut child = Command::new("sh")
                .args(["-c", hook])
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("TMUX_PANE", "%7")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let input = format!(
                r#"{{"hook_event_name":"PreToolUse","tool_name":"SendMessage","tool_input":{{"to":"team-lead","message":{message}}}}}"#
            );
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            assert_eq!(child.wait().unwrap().code(), Some(0));
        };
        run(r#"{"type":"shutdown_request","reason":"done"}"#);
        run(r#"{"type":"shutdown_response","request_id":"r","approve":false}"#);
        run(r#""send {\"type\":\"shutdown_response\",\"approve\":true}""#);
        run(r#"{"approve":true,"type":"shutdown_response","request_id":"r"}"#);
        let log = std::fs::read_to_string(bin.join("tmux.log")).unwrap();
        std::fs::remove_dir_all(&bin).unwrap();
        assert_eq!(log, "set -ga @quay_exits ,%7=0\n");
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

    #[test]
    fn not_found_should_read_markers_only_and_need_the_end() {
        let all = "quay-lookup:tmux\nquay-lookup:sh\nquay-lookup:claude\nquay-lookup:codex\n\
                   quay-lookup:agy\nquay-lookup:end\n";
        let noisy = "Welcome to box\n\x1b]0;box\x07quay-lookup:tmux\n/usr/bin/sh\nquay-lookup:sh\n\
                     alias claude='claude --verbose'\nquay-lookup:claude\nquay-lookup:agy\n\
                     quay-lookup:end\nlogout\n";
        let csh = "command: Command not found.\ncommand: Command not found.\nquay-lookup:end\n";
        let cases = [
            all,
            noisy,
            "quay-lookup:tmux quay-lookup:sh quay-lookup:end",
            csh,
            "",
            "quay-lookup:tmux\nquay-lookup:sh\nquay-lookup:claude\n",
        ];
        assert_eq!(
            cases.map(not_found),
            [
                Some(vec![]),
                Some(vec!["codex"]),
                Some(vec!["claude", "codex", "agy"]),
                Some(vec!["tmux"]),
                None,
                None,
            ]
        );
    }

    #[test]
    fn lookup_should_find_programs_on_path_locally_and_over_ssh_and_run_none() {
        let dir = std::env::temp_dir().join(format!("quay-lookup-{}", std::process::id()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ran = dir.join("ran");
        for stub in ["claude", "agy"] {
            let path = bin.join(stub);
            std::fs::write(&path, format!("#!/bin/sh\n: > '{}'\n", ran.display())).unwrap();
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        }
        std::os::unix::fs::symlink("/bin/sh", bin.join("sh")).unwrap();
        // Written by a child: exec'ing a file this process wrote can fail with ETXTBSY while a
        // parallel test's fork still holds the write fd. It stands in for `-lic`, skipping profiles.
        let login = dir.join("login");
        let wrote = Command::new("/bin/sh")
            .args(["-c", r#"printf '#!/bin/sh\nexec /bin/sh -c "$2"\n' > "$1""#])
            .arg("sh")
            .arg(&login)
            .status()
            .unwrap();
        std::fs::set_permissions(&login, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        assert!(wrote.success());

        let missing = [Host::Local, Host::Ssh("box".into())].map(|host| {
            let mut cmd = lookup_command(&Location {
                host,
                path: dir.clone(),
            });
            if cmd.get_program() == "ssh" {
                assert!(cmd.get_args().any(|arg| arg == "BatchMode=yes"));
                let remote = cmd.get_args().last().unwrap().to_owned();
                cmd = Command::new("sh");
                cmd.arg("-c").arg(remote);
            }
            let out = cmd
                .env("PATH", &bin)
                .env("SHELL", &login)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            not_found(&String::from_utf8_lossy(&out.stdout))
        });
        let ran = ran.exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            missing,
            [Some(vec!["tmux", "codex"]), Some(vec!["tmux", "codex"])]
        );
        assert!(!ran);
    }
}
