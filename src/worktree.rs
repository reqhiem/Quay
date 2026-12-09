use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::project::{Host, Location, Worktree};
use crate::terminal::without_inherited_env;

/// A folder that isn't a checkout lists as no worktrees: it is its own single worktree.
pub fn list(location: &Location) -> io::Result<Vec<Worktree>> {
    match run(location, &["worktree", "list", "--porcelain"]) {
        Ok(out) => Ok(parse(&out)),
        Err(e) if e.to_string() == NOT_A_REPO => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// A relative `path` is resolved against `location.path`.
pub fn create(location: &Location, path: &Path, branch: &str) -> io::Result<()> {
    let path = path.to_string_lossy();
    let exists = run(
        location,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok();
    if exists {
        run(location, &["worktree", "add", "--", &path, branch])
    } else {
        run(location, &["worktree", "add", "-b", branch, "--", &path])
    }
    .map(drop)
}

/// `force` discards uncommitted changes; pass it only after the user confirmed that loss.
pub fn remove(location: &Location, path: &Path, force: bool) -> io::Result<()> {
    let path = path.to_string_lossy();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.extend(["--", &path]);
    run(location, &args).map(drop)
}

pub fn uncommitted(location: &Location, path: &Path) -> io::Result<usize> {
    let worktree = Location {
        host: location.host.clone(),
        path: path.to_owned(),
    };
    run(&worktree, &["status", "--porcelain"]).map(|out| out.lines().count())
}

pub fn delete_branch(location: &Location, branch: &str) -> io::Result<()> {
    run(location, &["branch", "-d", "--", branch]).map(drop)
}

/// When ssh itself failed, the error holds an [`SshError`]; see [`ssh_error`].
/// ponytail: paths go through `to_string_lossy`, so non-UTF-8 paths are mangled; `~` is not expanded remotely.
pub(crate) fn run(location: &Location, args: &[&str]) -> io::Result<String> {
    let out = command(location, args).output()?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let message = friendly(&stderr);
    Err(
        match (&location.host, ssh_failure(out.status.code(), &stderr)) {
            (Host::Ssh(_), Some(failure)) => io::Error::other(SshError { failure, message }),
            _ => io::Error::other(message),
        },
    )
}

pub(crate) fn command(location: &Location, args: &[&str]) -> Command {
    let mut cmd = match &location.host {
        Host::Local => {
            let mut cmd = Command::new("git");
            cmd.env("LC_ALL", "C")
                .arg("-C")
                .arg(&location.path)
                .args(args);
            cmd
        }
        Host::Ssh(dest) => ssh(dest, &remote_command(location, args)),
    };
    without_inherited_env(&mut cmd);
    cmd
}

#[cfg(test)]
pub(crate) fn git_cmd() -> Command {
    let mut cmd = Command::new("git");
    without_inherited_env(&mut cmd);
    cmd
}

// An unreachable host would otherwise hold "Loading…" for the full TCP timeout.
pub(crate) const SSH_OPTIONS: [&str; 4] = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"];

pub(crate) fn ssh(dest: &str, remote: &str) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(SSH_OPTIONS).args(["--", dest, remote]);
    cmd
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SshFailure {
    Unreachable,
    AuthFailed,
    HostKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshError {
    pub failure: SshFailure,
    pub message: String,
}

impl std::fmt::Display for SshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SshError {}

pub fn ssh_error(e: &io::Error) -> Option<&SshError> {
    e.get_ref()?.downcast_ref()
}

/// What an ssh run says about the host: `None` when ssh ran the command, whatever it returned.
pub(crate) fn ssh_failure(code: Option<i32>, stderr: &str) -> Option<SshFailure> {
    // ssh exits 255 on its own errors; any other status is the remote command's.
    if code != Some(255) {
        return None;
    }
    Some(if stderr.contains("Host key verification failed") {
        SshFailure::HostKey
    } else if stderr.contains("Permission denied")
        || stderr.contains("Too many authentication failures")
    {
        SshFailure::AuthFailed
    } else {
        SshFailure::Unreachable
    })
}

/// `true`, so that only ssh's own failures count.
fn probe_command(dest: &str) -> Command {
    ssh(dest, "true")
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a finished command's pipes get to close: a process it left running can hold them.
const PIPE_GRACE: Duration = Duration::from_secs(1);

pub(crate) enum Ran {
    Done(Output),
    TimedOut,
    Cancelled,
}

/// Collects what `pipe` yields as it arrives; the receiver gets a message at its end.
fn drain(mut pipe: impl Read + Send + 'static) -> (Arc<Mutex<Vec<u8>>>, mpsc::Receiver<()>) {
    let sink = Arc::new(Mutex::new(Vec::new()));
    let (ended, end) = mpsc::channel();
    let shared = sink.clone();
    thread::spawn(move || {
        let mut chunk = [0; 8192];
        while let Ok(n @ 1..) = pipe.read(&mut chunk) {
            let mut bytes = shared.lock().unwrap_or_else(PoisonError::into_inner);
            bytes.extend_from_slice(&chunk[..n]);
        }
        let _ = ended.send(());
    });
    (sink, end)
}

fn take(sink: &Mutex<Vec<u8>>) -> Vec<u8> {
    std::mem::take(&mut *sink.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Runs `cmd` until it ends, `timeout` passes, or `cancel` is set, killing it in the last two.
/// ConnectTimeout bounds an ssh connection, not a session that stalls after it.
pub(crate) fn run_limited(
    mut cmd: Command,
    timeout: Duration,
    cancel: &AtomicBool,
) -> io::Result<Ran> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pipes = (child.stdout.take(), child.stderr.take());
    let (Some(stdout), Some(stderr)) = pipes else {
        return Err(io::Error::other("no pipes"));
    };
    let ((stdout, out_end), (stderr, err_end)) = (drain(stdout), drain(stderr));
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.load(Ordering::Relaxed) || start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            let cancelled = cancel.load(Ordering::Relaxed);
            return Ok(if cancelled {
                Ran::Cancelled
            } else {
                Ran::TimedOut
            });
        }
        thread::sleep(Duration::from_millis(50));
    };
    let _ = out_end.recv_timeout(PIPE_GRACE);
    let _ = err_end.recv_timeout(PIPE_GRACE);
    Ok(Ran::Done(Output {
        status,
        stdout: take(&stdout),
        stderr: take(&stderr),
    }))
}

/// Whether ssh can run a command on `dest`. Blocks for up to [`PROBE_TIMEOUT`].
pub fn probe(dest: &str) -> Result<(), SshError> {
    let unreachable = |message| SshError {
        failure: SshFailure::Unreachable,
        message,
    };
    let cancel = AtomicBool::new(false);
    match run_limited(probe_command(dest), PROBE_TIMEOUT, &cancel) {
        Err(e) => Err(unreachable(format!("Failed to run ssh: {e}"))),
        Ok(Ran::Done(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            match ssh_failure(out.status.code(), &stderr) {
                None => Ok(()),
                Some(failure) => Err(SshError {
                    failure,
                    message: stderr.trim().to_owned(),
                }),
            }
        }
        Ok(Ran::TimedOut | Ran::Cancelled) => {
            let secs = PROBE_TIMEOUT.as_secs();
            Err(unreachable(format!(
                "ssh: no answer from {dest} in {secs} s"
            )))
        }
    }
}

pub(crate) const NOT_A_REPO: &str = "Not a git repository";

/// git's `fatal: not a git repository …` is noise for a plain folder.
fn friendly(stderr: &str) -> String {
    if stderr.contains("not a git repository") {
        NOT_A_REPO.into()
    } else {
        stderr.trim().into()
    }
}

fn remote_command(location: &Location, args: &[&str]) -> String {
    let path = remote_path(&location.path.to_string_lossy());
    let mut words = vec!["LC_ALL=C".to_owned(), quote("git"), quote("-C"), path];
    words.extend(args.iter().map(|a| quote(a)));
    words.join(" ")
}

pub fn remote_path(path: &str) -> String {
    match path.strip_prefix('~') {
        Some("") => r#""$HOME""#.to_owned(),
        Some(rest) if rest.starts_with('/') => format!(r#""$HOME"{}"#, quote(rest)),
        _ => quote(path),
    }
}

pub(crate) fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Parses `git worktree list --porcelain`; bare entries are skipped.
fn parse(out: &str) -> Vec<Worktree> {
    out.split("\n\n")
        .filter_map(|block| {
            let (mut path, mut head, mut branch, mut bare) = (None, "", None, false);
            for line in block.lines() {
                if let Some(p) = line.strip_prefix("worktree ") {
                    path = Some(p);
                } else if let Some(h) = line.strip_prefix("HEAD ") {
                    head = h;
                } else if let Some(b) = line.strip_prefix("branch ") {
                    branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_owned());
                } else if line == "bare" {
                    bare = true;
                }
            }
            match path {
                Some(path) if !bare => Some(Worktree {
                    path: path.into(),
                    branch,
                    head: head.to_owned(),
                }),
                _ => None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn non_git_error_is_friendly() {
        let raw = "fatal: not a git repository (or any parent up to mount point /)\nStopping at filesystem boundary (GIT_DISCOVERY_ACROSS_FILESYSTEM not set).";
        assert_eq!(friendly(raw), "Not a git repository");
        assert_eq!(friendly("  fatal: other\n"), "fatal: other");
    }

    use super::*;
    use crate::terminal::INHERITED;

    #[test]
    fn ssh_failure_should_count_only_ssh_own_exit_status() {
        let denied = "git@box: Permission denied (publickey).";
        assert_eq!(ssh_failure(Some(255), denied), Some(SshFailure::AuthFailed));
        // Remote git saying the same exits 128: the host answered.
        assert_eq!(ssh_failure(Some(128), denied), None);
        assert_eq!(ssh_failure(Some(0), ""), None);
        assert_eq!(ssh_failure(None, ""), None);
    }

    #[test]
    fn ssh_failure_should_tell_unreachable_auth_and_host_key_apart() {
        let cases = [
            (
                "ssh: connect to host box port 22: Connection timed out",
                SshFailure::Unreachable,
            ),
            (
                "ssh: Could not resolve hostname quay-test.invalid: Name or service not known",
                SshFailure::Unreachable,
            ),
            (
                "No ED25519 host key is known for box and you have requested strict checking.\nHost key verification failed.",
                SshFailure::HostKey,
            ),
            (
                "Received disconnect from 10.0.0.1 port 22:2: Too many authentication failures",
                SshFailure::AuthFailed,
            ),
        ];
        for (stderr, failure) in cases {
            assert_eq!(ssh_failure(Some(255), stderr), Some(failure), "{stderr}");
        }
    }

    #[test]
    fn ssh_error_should_survive_io_error_and_keep_its_message() {
        let e = io::Error::other(SshError {
            failure: SshFailure::Unreachable,
            message: "ssh: connect to host box port 22: No route to host".into(),
        });
        assert_eq!(
            ssh_error(&e).map(|e| e.failure),
            Some(SshFailure::Unreachable)
        );
        assert_eq!(
            e.to_string(),
            "ssh: connect to host box port 22: No route to host"
        );
        assert!(ssh_error(&io::Error::other("fatal: bad revision")).is_none());
    }

    #[test]
    fn probe_command_should_never_prompt_and_run_true() {
        let cmd = probe_command("box");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            [
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "--",
                "box",
                "true"
            ]
        );
    }

    #[test]
    fn parse_should_handle_branch_detached_and_bare() {
        let out = "worktree /r\nHEAD aaa\nbranch refs/heads/main\n\n\
                   worktree /r-det\nHEAD bbb\ndetached\n\n\
                   worktree /r.git\nbare\n\n";
        let wts = parse(out);
        assert_eq!(wts.len(), 2);
        assert_eq!(wts[0].branch.as_deref(), Some("main"));
        assert_eq!(
            (wts[0].head.as_str(), wts[0].path.to_str()),
            ("aaa", Some("/r"))
        );
        assert_eq!(wts[1].branch, None);
    }

    #[test]
    fn list_should_return_no_worktrees_for_a_folder_that_isnt_a_checkout() {
        let dir = std::env::temp_dir().join(format!("quay-plain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let at = |path: &Path| Location {
            host: Host::Local,
            path: path.to_owned(),
        };
        let listed = list(&at(&dir));
        let missing = list(&at(&dir.join("missing")));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(listed.unwrap().is_empty());
        assert!(missing.is_err());
    }

    #[test]
    fn quote_should_escape_single_quotes_and_keep_spaces() {
        assert_eq!(quote("/a b/it's"), r"'/a b/it'\''s'");
        assert_eq!(remote_path("~/my app"), r#""$HOME"'/my app'"#);
        assert_eq!(remote_path("~"), r#""$HOME""#);
        assert_eq!(remote_path("~bob/x"), "'~bob/x'");
    }

    #[test]
    fn command_should_drop_inherited_repo_env_on_both_hosts() {
        let cleared = |cmd: &Command, var: &str| {
            cmd.get_envs()
                .any(|(k, v)| k == std::ffi::OsStr::new(var) && v.is_none())
        };
        for host in [Host::Local, Host::Ssh("h".into())] {
            let loc = Location {
                host,
                path: "/r".into(),
            };
            let cmd = command(&loc, &["status"]);
            assert!(INHERITED.iter().all(|v| cleared(&cmd, v)));
        }
    }

    #[test]
    fn inherited_should_cover_every_git_local_env_var() {
        let out = git_cmd()
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&out.stdout);
        for var in listed.lines() {
            assert!(INHERITED.contains(&var), "{var} missing from INHERITED");
        }
    }

    #[test]
    fn local_round_trip_should_create_list_and_remove() {
        let base = std::env::temp_dir().join(format!("quay-wt-{}'s dir", std::process::id()));
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let ok = git_cmd()
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);

        let loc = Location {
            host: Host::Local,
            path: repo.clone(),
        };
        let new = base.join("new wt");
        create(&loc, &new, "feature").unwrap();
        let wts = list(&loc).unwrap();
        assert!(
            wts.iter()
                .any(|w| w.path.ends_with("new wt") && w.branch.as_deref() == Some("feature"))
        );

        // the command ssh would send, run through a local shell
        let remote = remote_command(&loc, &["worktree", "list", "--porcelain"]);
        let mut sh = Command::new("sh");
        let out = without_inherited_env(&mut sh)
            .args(["-c", &remote])
            .output()
            .unwrap();
        assert!(
            parse(&String::from_utf8_lossy(&out.stdout))
                .iter()
                .any(|w| w.path.ends_with("new wt"))
        );

        std::fs::write(new.join("dirty"), "x").unwrap();
        assert_eq!(uncommitted(&loc, &new).unwrap(), 1);
        assert!(remove(&loc, &new, false).is_err());
        remove(&loc, &new, true).unwrap();
        assert_eq!(list(&loc).unwrap().len(), 1);

        create(&loc, &new, "feature").unwrap();
        remove(&loc, &new, false).unwrap();
        delete_branch(&loc, "feature").unwrap();
        create(&loc, &new, "feature").unwrap();
        remove(&loc, &new, false).unwrap();

        create(&loc, &new, "unmerged").unwrap();
        git(&[
            "-C",
            "../new wt",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "wip",
        ]);
        remove(&loc, &new, false).unwrap();
        assert!(delete_branch(&loc, "unmerged").is_err());
        git(&["rev-parse", "--verify", "-q", "unmerged"]);

        assert!(create(&loc, Path::new("/nonexistent/x/y"), "").is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    fn run_sh(script: &str, timeout: Duration) -> (Ran, Duration) {
        let start = Instant::now();
        let ran = run_limited(sh(script), timeout, &AtomicBool::new(false)).unwrap();
        (ran, start.elapsed())
    }

    #[test]
    fn run_limited_should_return_the_status_and_both_streams() {
        let (ran, _) = run_sh("printf out; echo err >&2; exit 3", Duration::from_secs(10));
        let Ran::Done(out) = ran else {
            panic!("did not finish")
        };
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(
            (&out.stdout[..], &out.stderr[..]),
            (&b"out"[..], &b"err\n"[..])
        );
    }

    #[test]
    fn run_limited_should_not_stall_on_output_larger_than_a_pipe() {
        let (ran, _) = run_sh("head -c 300000 /dev/zero", Duration::from_secs(10));
        assert!(matches!(ran, Ran::Done(out) if out.stdout.len() == 300_000));
    }

    #[test]
    fn run_limited_should_kill_a_command_that_outlasts_the_timeout() {
        let (ran, took) = run_sh("sleep 5", Duration::from_millis(200));
        assert!(matches!(ran, Ran::TimedOut));
        assert!(took < Duration::from_secs(3));
    }

    #[test]
    fn run_limited_should_stop_when_cancelled() {
        let cancel = AtomicBool::new(false);
        let ran = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(200));
                cancel.store(true, Ordering::Relaxed);
            });
            run_limited(sh("sleep 5"), Duration::from_secs(10), &cancel).unwrap()
        });
        assert!(matches!(ran, Ran::Cancelled));
    }

    #[test]
    fn run_limited_should_not_wait_for_a_process_the_command_left_holding_its_pipes() {
        let (ran, took) = run_sh("sleep 5 & wait", Duration::from_millis(200));
        assert!(matches!(ran, Ran::TimedOut) && took < Duration::from_secs(4));
        let (ran, took) = run_sh("sleep 5 & echo x", Duration::from_secs(10));
        assert!(matches!(ran, Ran::Done(out) if out.stdout == b"x\n"));
        assert!(took < Duration::from_secs(4));
    }
}
