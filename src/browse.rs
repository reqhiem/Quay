use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::worktree::{self, Ran, SshError, SshFailure, quote, run_limited, ssh_failure};

pub const LIST_TIMEOUT: Duration = Duration::from_secs(20);
pub const MAX_FOLDERS: usize = 2000;

const DENIED: i32 = 21;
const NOT_A_FOLDER: i32 = 22;
const NOT_FOUND: i32 = 23;

/// `$1` is the folder, `~` and `~/…` meaning the home. Prints the folder's absolute path, then
/// its folders (symlinks to folders included, dot-folders left out), each ended by a NUL, and
/// stops one past the cap. The exit status says why a folder can't be listed, because shells
/// word that differently or not at all.
const SCRIPT: &str = r#"case "$1" in
"~") d=$HOME;;
"~/"*) d=$HOME/${1#"~/"};;
*) d=$1;;
esac
cd -- "$d" 2>/dev/null || {
  if [ -d "$d" ]; then exit 21; elif [ -e "$d" ]; then exit 22; else exit 23; fi
}
[ -r . ] || exit 21
printf "%s\0" "$PWD"
n=0
for f in */; do
  [ -d "$f" ] || continue
  printf "%s\0" "${f%/}"
  n=$((n+1))
  [ "$n" -le 2000 ] || break
done
"#;

#[derive(Debug, PartialEq, Eq)]
pub struct Folders {
    /// Absolute, as the host resolves it.
    pub path: PathBuf,
    /// Sorted by name, case aside.
    pub names: Vec<String>,
    /// There were more than [`MAX_FOLDERS`]; `names` holds the first ones.
    pub truncated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BrowseError {
    /// The host: unreachable, authentication failed or host key not confirmed.
    Ssh(SshError),
    /// The host answered, but not within [`LIST_TIMEOUT`].
    Timeout,
    /// Asked to stop by the caller.
    Cancelled,
    Denied,
    NotAFolder,
    NotFound,
    Other(String),
}

/// Lists the folders in `path` on `dest`: absolute, or `~` and `~/…`. Blocks for up to
/// [`LIST_TIMEOUT`], less once `cancel` is set.
pub fn list_folders(dest: &str, path: &str, cancel: &AtomicBool) -> Result<Folders, BrowseError> {
    if path.trim().is_empty() {
        return Err(BrowseError::Other("Enter a folder's path.".into()));
    }
    let remote = format!("sh -c {} sh {}", quote(SCRIPT), quote(path));
    match run_limited(worktree::ssh(dest, &remote), LIST_TIMEOUT, cancel) {
        Err(e) => Err(BrowseError::Ssh(SshError {
            failure: SshFailure::Unreachable,
            message: format!("Failed to run ssh: {e}"),
        })),
        Ok(Ran::TimedOut) => Err(BrowseError::Timeout),
        Ok(Ran::Cancelled) => Err(BrowseError::Cancelled),
        Ok(Ran::Done(out)) => classify(
            out.status.code(),
            &out.stdout,
            &String::from_utf8_lossy(&out.stderr),
        ),
    }
}

/// What a finished listing says: ssh's own failures first, then the script's status.
fn classify(code: Option<i32>, stdout: &[u8], stderr: &str) -> Result<Folders, BrowseError> {
    if let Some(failure) = ssh_failure(code, stderr) {
        return Err(BrowseError::Ssh(SshError {
            failure,
            message: stderr.trim().to_owned(),
        }));
    }
    match code {
        Some(0) => parse(stdout)
            .ok_or_else(|| BrowseError::Other("The host sent no folder listing.".into())),
        Some(DENIED) => Err(BrowseError::Denied),
        Some(NOT_A_FOLDER) => Err(BrowseError::NotAFolder),
        Some(NOT_FOUND) => Err(BrowseError::NotFound),
        _ => Err(BrowseError::Other(stderr.trim().to_owned())),
    }
}

/// A name that isn't UTF-8 can't be saved in a location, so it is left out.
fn parse(stdout: &[u8]) -> Option<Folders> {
    let mut records = stdout
        .split(|&b| b == 0)
        .filter_map(|record| std::str::from_utf8(record).ok());
    let path = PathBuf::from(records.next().filter(|p| !p.is_empty())?);
    let mut names: Vec<String> = records
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    let truncated = names.len() > MAX_FOLDERS;
    names.truncate(MAX_FOLDERS);
    names.sort_by_cached_key(|name| name.to_lowercase());
    Some(Folders {
        path,
        names,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::Path;
    use std::process::Command;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("quay-browse-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The script as a remote login shell would receive it, minus ssh itself.
    fn listed(path: &str, home: &Path) -> Result<Folders, BrowseError> {
        let remote = format!("sh -c {} sh {}", quote(SCRIPT), quote(path));
        let out = Command::new("sh")
            .args(["-c", &remote])
            .env("HOME", home)
            .output()
            .unwrap();
        classify(
            out.status.code(),
            &out.stdout,
            &String::from_utf8_lossy(&out.stderr),
        )
    }

    fn names(listed: Result<Folders, BrowseError>) -> Vec<String> {
        listed.unwrap().names
    }

    #[test]
    fn script_should_list_folders_and_symlinked_folders_but_no_files_or_dot_folders() {
        let dir = scratch("kinds");
        for folder in ["alpha", "Beta", ".hidden", "with space", "it's"] {
            std::fs::create_dir(dir.join(folder)).unwrap();
        }
        std::fs::write(dir.join("file.txt"), "").unwrap();
        symlink(dir.join("alpha"), dir.join("link")).unwrap();
        symlink(dir.join("nowhere"), dir.join("dangling")).unwrap();
        symlink(dir.join("file.txt"), dir.join("to-file")).unwrap();
        let listed = listed(dir.to_str().unwrap(), &dir);
        assert_eq!(
            names(listed),
            ["alpha", "Beta", "it's", "link", "with space"]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn script_should_report_the_absolute_path_and_expand_the_home() {
        let home = scratch("home");
        std::fs::create_dir_all(home.join("work/app")).unwrap();
        let at = |path: &str| listed(path, &home).unwrap();
        assert_eq!(at("~").path, home);
        assert_eq!(at("~/work").path, home.join("work"));
        assert_eq!(at("~/work").names, ["app"]);
        assert_eq!(at(home.to_str().unwrap()).names, ["work"]);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn script_should_list_an_empty_folder_as_no_names() {
        let dir = scratch("empty");
        let folders = listed(dir.to_str().unwrap(), &dir).unwrap();
        assert_eq!((folders.names.len(), folders.truncated), (0, false));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn script_should_stop_at_the_cap_and_say_so() {
        let dir = scratch("cap");
        for i in 0..MAX_FOLDERS + 5 {
            std::fs::create_dir(dir.join(format!("d{i:04}"))).unwrap();
        }
        let folders = listed(dir.to_str().unwrap(), &dir).unwrap();
        assert_eq!(
            (folders.names.len(), folders.truncated),
            (MAX_FOLDERS, true)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn script_should_not_call_a_folder_at_the_cap_truncated() {
        let dir = scratch("exact");
        for i in 0..MAX_FOLDERS {
            std::fs::create_dir(dir.join(format!("d{i:04}"))).unwrap();
        }
        let folders = listed(dir.to_str().unwrap(), &dir).unwrap();
        assert_eq!(
            (folders.names.len(), folders.truncated),
            (MAX_FOLDERS, false)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn script_should_tell_missing_from_a_file_from_denied() {
        let dir = scratch("errors");
        std::fs::write(dir.join("file"), "").unwrap();
        std::fs::create_dir(dir.join("closed")).unwrap();
        std::fs::create_dir(dir.join("unreadable")).unwrap();
        let (closed, unreadable) = (dir.join("closed"), dir.join("unreadable"));
        let at = |path: &Path| listed(path.to_str().unwrap(), &dir);
        assert_eq!(at(&dir.join("nowhere")), Err(BrowseError::NotFound));
        assert_eq!(at(&dir.join("file")), Err(BrowseError::NotAFolder));
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o100)).unwrap();
        // Root reads anything, so there is no denial to see.
        if std::fs::read_dir(&closed).is_err() {
            assert_eq!(at(&closed), Err(BrowseError::Denied));
            assert_eq!(at(&unreadable), Err(BrowseError::Denied));
        }
        for folder in [&closed, &unreadable] {
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn classify_should_keep_a_denied_folder_apart_from_a_failed_login() {
        let denied = "Permission denied";
        assert_eq!(
            classify(Some(DENIED), b"", denied),
            Err(BrowseError::Denied)
        );
        let login = classify(Some(255), b"", "box: Permission denied (publickey).");
        assert!(matches!(
            login,
            Err(BrowseError::Ssh(SshError {
                failure: SshFailure::AuthFailed,
                ..
            }))
        ));
    }

    #[test]
    fn classify_should_tell_unreachable_and_host_key_apart() {
        let failure = |stderr: &str| match classify(Some(255), b"", stderr) {
            Err(BrowseError::Ssh(e)) => e.failure,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            failure("ssh: connect to host box port 22: Connection refused"),
            SshFailure::Unreachable
        );
        assert_eq!(
            failure("Host key verification failed."),
            SshFailure::HostKey
        );
    }

    #[test]
    fn classify_should_pass_on_what_an_unknown_failure_says() {
        let other = classify(Some(127), b"", "sh: 1: sh: not found\n");
        assert_eq!(
            other,
            Err(BrowseError::Other("sh: 1: sh: not found".into()))
        );
    }

    #[test]
    fn parse_should_skip_names_that_are_not_utf8_and_need_a_path() {
        let listing = b"/srv\0b\0\xff\0a\0";
        let folders = parse(listing).unwrap();
        assert_eq!(
            (folders.path, folders.names),
            ("/srv".into(), vec!["a".into(), "b".into()])
        );
        assert_eq!(parse(b""), None);
        assert_eq!(parse(b"\0a\0"), None);
    }

    #[test]
    fn list_folders_should_refuse_an_empty_path_without_running_ssh() {
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            list_folders("box", "  ", &cancel),
            Err(BrowseError::Other(_))
        ));
    }
}
