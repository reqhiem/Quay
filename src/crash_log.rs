use std::backtrace::Backtrace;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{Level, LevelFilter, Log, Metadata, Record};

const LOG: &str = "quay.log";
const OLD_LOG: &str = "quay.log.1";
const MARKER: &str = "running";
const MAX_LEN: u64 = 1 << 20;

static DIR: OnceLock<PathBuf> = OnceLock::new();

/// `$XDG_STATE_HOME/quay`, defaulting to `~/.local/state/quay`; relative or empty values are ignored.
pub(crate) fn state_dir(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |dir: &OsString| Path::new(dir).is_absolute();
    let state = xdg.filter(absolute).map(PathBuf::from).or_else(|| {
        home.filter(absolute)
            .map(|home| Path::new(&home).join(".local/state"))
    })?;
    Some(state.join("quay"))
}

/// Creates `dir`, moves the log to `quay.log.1` once it passes 1 MB (unless the last run was unclean), and marks this run as in progress.
/// `None` when the log can't be written; `Some(true)` when the last run never cleared its mark.
fn prepare(dir: &Path) -> Option<bool> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .ok()?;
    let log = dir.join(LOG);
    let unclean = dir.join(MARKER).exists();
    if !unclean && fs::metadata(&log).is_ok_and(|meta| meta.len() > MAX_LEN) {
        fs::rename(&log, dir.join(OLD_LOG)).ok()?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .ok()?;
    fs::write(dir.join(MARKER), "").ok()?;
    Some(unclean)
}

/// Clears the in-progress mark; a mark left behind means the run didn't end cleanly.
pub fn quit() {
    if let Some(dir) = DIR.get() {
        let _ = fs::remove_file(dir.join(MARKER));
    }
}

fn append(text: &str) {
    if let Some(dir) = DIR.get()
        && let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(LOG))
    {
        let _ = file.write_all(text.as_bytes());
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

struct Logger;

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= Level::Warn
    }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            let line = format!(
                "{} {} {}: {}\n",
                now(),
                record.level(),
                record.target(),
                record.args()
            );
            let _ = std::io::stderr().write_all(line.as_bytes());
            append(&line);
        }
    }

    fn flush(&self) {}
}

/// Logs warnings, errors and panics to stderr and the state-dir log. Returns the log path
/// when the previous run didn't end cleanly.
pub fn init() -> Option<PathBuf> {
    let _ = log::set_logger(&Logger);
    log::set_max_level(LevelFilter::Warn);
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        append(&format!(
            "{} PANIC thread '{name}': {info}\n{}\n",
            now(),
            Backtrace::force_capture()
        ));
        previous(info);
    }));
    let dir = state_dir(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))?;
    let crashed = prepare(&dir)?;
    let log = dir.join(LOG);
    let _ = DIR.set(dir);
    append(&format!(
        "--- quay {} started {}\n",
        env!("CARGO_PKG_VERSION"),
        now()
    ));
    crashed.then_some(log)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_cuts_big_logs_and_consumes_the_marker_once() {
        assert_eq!(
            state_dir(Some("/s".into()), Some("/h".into())),
            Some("/s/quay".into())
        );
        assert_eq!(
            state_dir(Some("".into()), Some("/h".into())),
            Some("/h/.local/state/quay".into())
        );
        assert_eq!(
            state_dir(Some("rel".into()), Some("/h".into())),
            Some("/h/.local/state/quay".into())
        );
        assert_eq!(state_dir(None, Some("".into())), None);
        assert_eq!(state_dir(None, Some("h".into())), None);
        assert_eq!(state_dir(None, None), None);

        let dir = std::env::temp_dir().join(format!("quay-crash-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(prepare(&dir), Some(false));
        fs::write(dir.join(LOG), vec![b'x'; MAX_LEN as usize + 1]).unwrap();
        assert_eq!(prepare(&dir), Some(true));
        assert_eq!(fs::metadata(dir.join(LOG)).unwrap().len(), MAX_LEN + 1);
        fs::remove_file(dir.join(MARKER)).unwrap();
        assert_eq!(prepare(&dir), Some(false));
        assert_eq!(fs::metadata(dir.join(LOG)).unwrap().len(), 0);
        assert_eq!(fs::metadata(dir.join(OLD_LOG)).unwrap().len(), MAX_LEN + 1);
        fs::write(dir.join(LOG), vec![b'x'; MAX_LEN as usize]).unwrap();
        fs::remove_file(dir.join(MARKER)).unwrap();
        assert_eq!(prepare(&dir), Some(false));
        assert_eq!(fs::metadata(dir.join(LOG)).unwrap().len(), MAX_LEN);
        fs::remove_dir_all(&dir).unwrap();
        let file = std::env::temp_dir().join(format!("quay-crash-file-{}", std::process::id()));
        fs::write(&file, "").unwrap();
        assert_eq!(prepare(&file.join("quay")), None);
        fs::remove_file(&file).unwrap();
    }
}
