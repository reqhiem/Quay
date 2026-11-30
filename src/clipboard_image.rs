use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt as _};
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

/// What to paste from a clipboard item: text wins, since a copied table or page carries both
/// its text and a picture of it.
pub fn pick(item: &ClipboardItem) -> Option<Pasted> {
    item.text().map(Pasted::Text).or_else(|| {
        item.entries().iter().find_map(|entry| match entry {
            ClipboardEntry::Image(image) => Some(Pasted::Image(image.clone())),
            _ => None,
        })
    })
}

/// Writes `image` into a temp dir on `host` and returns the file's path there.
/// Files over a day old are removed along the way.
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
    let dir = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("quay"),
        // /tmp is shared: keep each user to a dir of their own.
        _ => {
            let uid = fs::metadata("/proc/self").map_or(0, |meta| meta.uid());
            std::env::temp_dir().join(format!("quay-{uid}"))
        }
    };
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    remove_old(&dir);
    let path = dir.join(name);
    fs::write(&path, bytes)?;
    Ok(path)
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

fn save_remote(bytes: &[u8], name: &str, dest: &str) -> io::Result<PathBuf> {
    let script = format!(
        r#"umask 077; d="${{TMPDIR:-/tmp}}/quay-$(id -u)"; mkdir -p "$d" && find "$d" -type f -name 'paste-*' -mtime +0 -delete; cat > "$d/{name}" && printf %s "$d/{name}""#
    );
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
    use super::{Pasted, pick};
    use gpui_kit::{ClipboardEntry, ClipboardItem, ClipboardString, Image, ImageFormat};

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
}
