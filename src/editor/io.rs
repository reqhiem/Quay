use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, BufRead as _, BufReader, Read, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use crate::project::{Host, Location};
use crate::worktree;

/// Larger files show a notice: a 2 MB file stalls the UI for about 2 s while the editor lays it out.
pub(super) const MAX_BYTES: u64 = 1024 * 1024;

/// The file's text, or why it can't be shown. Never lossy: a decoded file may be saved back.
pub(super) fn read(file: &Location) -> Result<String, String> {
    let path = &file.path;
    let Host::Ssh(dest) = &file.host else {
        return read_local(path);
    };
    let out = worktree::ssh(dest, &remote_read(path))
        .output()
        .map_err(|e| format!("Can't open this file: {e}."))?;
    if !out.status.success() {
        let error = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Can't open this file: {}", error.trim()));
    }
    if out.stdout.len() as u64 > MAX_BYTES {
        return Err(TOO_LARGE.into());
    }
    decode(out.stdout)
}

/// The shell command that prints a remote file, cut one byte past the size limit.
pub(super) fn remote_read(path: &Path) -> String {
    format!(
        "head -c {} -- {}",
        MAX_BYTES + 1,
        worktree::quote(&path.to_string_lossy())
    )
}

/// What a remote fetch got, with the file's size.
#[derive(Debug, PartialEq)]
pub(super) enum Fetched {
    Copied(u64),
    /// Over the cap: nothing was copied.
    TooLarge(u64),
}

/// Copies the remote `path` to `local` over ssh, unless it's over `cap` bytes. `progress` gets the
/// bytes copied and the size, from the moment the size is known; returning false stops the copy.
pub(super) fn fetch(
    dest: &str,
    path: &Path,
    local: &Path,
    cap: u64,
    progress: impl FnMut(u64, u64) -> bool,
) -> Result<Fetched, String> {
    transfer(
        worktree::ssh(dest, &remote_fetch(path, cap)),
        local,
        cap,
        progress,
    )
}

/// The shell command that prints a remote file's size on a line, then the file unless it's over
/// `cap`. Run through `sh`, whatever the login shell.
pub(super) fn remote_fetch(path: &Path, cap: u64) -> String {
    let path = worktree::remote_path(&path.to_string_lossy());
    // `$((n))` drops the padding BSD `wc` adds.
    let script = format!(
        r#"n=$(wc -c < {path}) && n=$((n)) && echo "$n" && if [ "$n" -le {cap} ]; then exec head -c "$n" < {path}; fi"#
    );
    format!("sh -c {}", worktree::quote(&script))
}

/// Runs `command`, a [`remote_fetch`], and copies what it prints into `local`.
pub(super) fn transfer(
    mut command: Command,
    local: &Path,
    cap: u64,
    mut progress: impl FnMut(u64, u64) -> bool,
) -> Result<Fetched, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Can't run ssh: {e}."))?;
    let received = match child.stdout.take() {
        Some(out) => receive(out, local, cap, &mut progress),
        None => Err(io::Error::other("no output")),
    };
    if received.is_err() {
        // Stopped, or the copy failed: don't leave ssh running.
        let _ = child.kill();
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    match received {
        Ok(fetched) if out.status.success() => Ok(fetched),
        _ if !stderr.is_empty() => Err(stderr),
        Err(e) => Err(e.to_string()),
        Ok(_) => Err(format!("ssh failed: {}.", out.status)),
    }
}

fn receive(
    out: impl Read,
    local: &Path,
    cap: u64,
    progress: &mut impl FnMut(u64, u64) -> bool,
) -> io::Result<Fetched> {
    let mut out = BufReader::new(out);
    let mut line = String::new();
    out.read_line(&mut line)?;
    let len: u64 = line
        .trim()
        .parse()
        .map_err(|_| io::Error::other("no size"))?;
    if len > cap {
        return Ok(Fetched::TooLarge(len));
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(local)?;
    let (mut done, mut chunk) = (0, vec![0; 64 << 10]);
    while progress(done, len) {
        let n = out.read(&mut chunk)?;
        if n == 0 {
            return Ok(Fetched::Copied(len));
        }
        file.write_all(&chunk[..n])?;
        done += n as u64;
    }
    Err(io::Error::from(io::ErrorKind::Interrupted))
}

/// A new file name in `$XDG_CACHE_HOME/quay`, defaulting to `~/.cache/quay`, for one fetch of
/// `remote`.
pub(super) fn cache_file(remote: &Path) -> io::Result<PathBuf> {
    let absolute = |dir: &OsString| Path::new(dir).is_absolute();
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .filter(absolute)
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(absolute)
                .map(|home| Path::new(&home).join(".cache"))
        })
        .ok_or_else(|| io::Error::other("no cache directory"))?;
    let dir = cache.join("quay");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    Ok(dir.join(fetch_name(remote)))
}

/// Unique, with `remote`'s extension when short: a remote name may already be as long as the
/// system allows, with no room for a prefix.
pub(super) fn fetch_name(remote: &Path) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut name = format!("fetch-{}-{n}", std::process::id());
    if let Some(ext) = remote.extension().filter(|ext| ext.len() <= 16) {
        name = format!("{name}.{}", ext.to_string_lossy());
    }
    name
}

pub(super) const TOO_LARGE: &str = "Can't preview this file: it's larger than 1 MB.";

pub(super) fn read_local(path: &Path) -> Result<String, String> {
    let len = fs::metadata(path)
        .map_err(|e| format!("Can't open this file: {e}."))?
        .len();
    if len > MAX_BYTES {
        return Err(TOO_LARGE.into());
    }
    decode(fs::read(path).map_err(|e| format!("Can't open this file: {e}."))?)
}

pub(super) fn decode(bytes: Vec<u8>) -> Result<String, String> {
    const BINARY: &str = "Can't preview this file: it's binary or not UTF-8.";
    if bytes.contains(&0) {
        return Err(BINARY.into());
    }
    String::from_utf8(bytes).map_err(|_| BINARY.into())
}

/// Writes through a temp file in the same directory and renames it over `path`, keeping the
/// file's permissions. A symlink is followed, so the link survives and its target changes.
pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let permissions = fs::metadata(&path).ok().map(|m| m.permissions());
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("no file name"))?;
    let tmp = path.with_file_name(format!(".{}.quay-save", name.to_string_lossy()));
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// What a file looked like on disk: enough to notice that someone else wrote it.
// ponytail: mtime and size; an edit that keeps the size within the filesystem's timestamp
// granularity goes unseen. A content hash would catch it, at a reread of every file per tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Identity {
    mtime: SystemTime,
    len: u64,
}

/// `None` when the file is missing or can't be inspected.
pub(super) fn identity(path: &Path) -> Option<Identity> {
    let meta = fs::metadata(path).ok()?;
    Some(Identity {
        mtime: meta.modified().ok()?,
        len: meta.len(),
    })
}

/// Whether writing over `path` would lose someone else's changes: the file is there, and not as
/// it was loaded or last saved. A file deleted since then isn't one; saving recreates it.
pub(super) fn conflicts(known: Option<Identity>, now: Option<Identity>) -> bool {
    now.is_some() && now != known
}

#[derive(Debug)]
pub enum SaveError {
    /// The file changed on disk since it was loaded or last saved.
    Changed,
    Io(io::Error),
}

impl From<io::Error> for SaveError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Changed => f.write_str("it changed on disk"),
            Self::Io(e) => e.fmt(f),
        }
    }
}

/// Writes `bytes` over `path` unless it changed since `known`, and returns how the file looks now.
pub(super) fn save_file(
    path: &Path,
    bytes: &[u8],
    known: Option<Identity>,
    overwrite: bool,
) -> Result<Option<Identity>, SaveError> {
    if !overwrite && conflicts(known, identity(path)) {
        return Err(SaveError::Changed);
    }
    write_atomic(path, bytes)?;
    Ok(identity(path))
}
