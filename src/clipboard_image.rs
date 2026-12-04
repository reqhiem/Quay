use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::*;

use crate::project::Host;
use crate::worktree;

const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

pub enum Pasted {
    Text(String),
    Image(Image),
}

/// Text wins, since a copied table or page carries both its text and a picture of it.
pub fn pick(item: &ClipboardItem) -> Option<Pasted> {
    item.text().map(Pasted::Text).or_else(|| {
        item.entries().iter().find_map(|entry| match entry {
            ClipboardEntry::Image(image) => Some(Pasted::Image(image.clone())),
            _ => None,
        })
    })
}

pub fn save(image: &Image, host: &Host) -> io::Result<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!("paste-{stamp}.{}", image.format.extension());
    match host {
        Host::Local => save_local(&image.bytes, &name),
        Host::Ssh(dest) => save_remote(&image.bytes, &name, dest),
    }
}

fn save_local(bytes: &[u8], name: &str) -> io::Result<PathBuf> {
    let uid = rustix::process::getuid().as_raw();
    let (dir, shared) = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => (PathBuf::from(dir).join("quay"), false),
        // /tmp is shared: keep each user to a dir of their own.
        _ => (std::env::temp_dir().join(format!("quay-{uid}")), true),
    };
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    if shared {
        ours_alone(&dir, uid)?;
    }
    remove_old(&dir);
    let path = dir.join(name);
    write_private(&path, bytes)?;
    Ok(path)
}

/// A dir another user made first, or can write to, would let them swap the image.
fn ours_alone(dir: &Path, uid: u32) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0 {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "{} isn't private to this user",
        dir.display()
    )))
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}

fn remove_old(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry.file_name().to_string_lossy().starts_with("paste-")
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > MAX_AGE));
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn remote_script(name: &str) -> String {
    format!(
        r#"umask 077; d="${{TMPDIR:-/tmp}}/quay-$(id -u)"; mkdir -p "$d" && find "$d" -type f -name 'paste-*' -mtime +0 -delete; cat > "$d/{name}" && printf %s "$d/{name}""#
    )
}

fn save_remote(bytes: &[u8], name: &str, dest: &str) -> io::Result<PathBuf> {
    let script = remote_script(name);
    let remote = format!("sh -c {}", worktree::quote(&script));
    let mut child = worktree::ssh(dest, &remote)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // A failed write means ssh already died; its stderr below says why.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(bytes);
    }
    let out = child.wait_with_output()?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned().into())
    } else {
        Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
    use super::{Pasted, ours_alone, pick, remote_script, write_private};
    use gpui_kit::{ClipboardEntry, ClipboardItem, ClipboardString, Image, ImageFormat};
    use std::os::unix::fs::PermissionsExt as _;

    fn image() -> ClipboardEntry {
        ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, vec![1, 2, 3]))
    }

    fn item(entries: Vec<ClipboardEntry>) -> ClipboardItem {
        ClipboardItem { entries }
    }

    #[test]
    fn image_only_clipboard_pastes_the_image() {
        assert!(matches!(pick(&item(vec![image()])), Some(Pasted::Image(_))));
    }

    #[test]
    fn text_wins_over_an_accompanying_image() {
        let text = ClipboardEntry::String(ClipboardString::new("hi".into()));
        assert!(matches!(
            pick(&item(vec![image(), text])),
            Some(Pasted::Text(t)) if t == "hi"
        ));
    }

    #[test]
    fn empty_clipboard_pastes_nothing() {
        assert!(pick(&item(vec![])).is_none());
    }

    #[test]
    fn local_file_is_owner_only() {
        let path = std::env::temp_dir().join(format!("quay-paste-mode-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        write_private(&path, &[1, 2, 3]).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn remote_script_sets_umask_before_writing() {
        let script = remote_script("paste-1.png");
        assert!(script.find("umask 077").unwrap() < script.find("cat >").unwrap());
    }

    #[test]
    fn ours_alone_should_refuse_a_dir_others_could_write_or_own() {
        let dir = std::env::temp_dir().join(format!("quay-alone-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let uid = rustix::process::getuid().as_raw();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(ours_alone(&dir, uid).is_ok());
        assert!(ours_alone(&dir, uid + 1).is_err());
        let link = dir.with_extension("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(ours_alone(&link, uid).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ours_alone(&dir, uid).is_err());
        std::fs::remove_file(link).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
