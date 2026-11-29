use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;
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
