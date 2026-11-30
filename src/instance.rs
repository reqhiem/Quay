//! Single instance: the first Quay listens on a Unix socket, later ones hand it a request and exit.
//! One request per line, the command name; unknown commands are ignored.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub enum Command {
    Focus,
    /// `Some` when the sender knows whether Quay has focus, as the X11 hotkey does.
    Quota(Option<bool>),
    /// Never on the wire: a failure from inside this process to show the user.
    Notice(String),
}

impl Command {
    fn parse(line: &str) -> Option<Self> {
        match line.trim() {
            "focus" => Some(Self::Focus),
            "quota" => Some(Self::Quota(None)),
            _ => None,
        }
    }
}

/// The request line for what this process was started with: `quay quota` or plain `quay`.
pub fn request_line() -> String {
    match std::env::args().nth(1).as_deref() {
        Some("quota") => "quota\n".into(),
        _ => "focus\n".into(),
    }
}

pub fn socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => Path::new(&dir).join("quay.sock"),
        _ => {
            let uid = std::fs::metadata("/proc/self").map_or(0, |meta| meta.uid());
            std::env::temp_dir().join(format!("quay-{uid}.sock"))
        }
    }
}

/// Becomes the primary by returning the listener, or sends `line` to the running primary
/// and returns `None`. A socket nobody listens on is left over from a crash and is replaced.
pub fn claim(path: &Path, line: &str) -> io::Result<Option<UnixListener>> {
    match UnixListener::bind(path) {
        Ok(listener) => return Ok(Some(listener)),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {}
        Err(e) => return Err(e),
    }
    match UnixStream::connect(path) {
        Ok(mut stream) => {
            stream.set_write_timeout(Some(Duration::from_secs(1)))?;
            stream.write_all(line.as_bytes())?;
            Ok(None)
        }
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            std::fs::remove_file(path)?;
            UnixListener::bind(path).map(Some)
        }
        Err(e) => Err(e),
    }
}

/// Reads requests on a thread of its own and sends them to the UI thread.
pub fn serve(listener: UnixListener, sender: async_channel::Sender<Command>) {
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // A client that never finishes its line must not wedge the others.
            if stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .is_err()
            {
                continue;
            }
            let mut line = String::new();
            if BufReader::new(stream).read_line(&mut line).is_err() {
                continue;
            }
            if let Some(command) = Command::parse(&line)
                && sender.send_blocking(command).is_err()
            {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn socket(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("quay-{name}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn stale_socket_is_replaced() {
        let path = socket("stale");
        // Another test forking a child can hold the listener's fd for a moment, which makes the
        // socket briefly live; try again until the child has exec'd.
        let replaced = (0..50).any(|_| {
            let _ = std::fs::remove_file(&path);
            drop(UnixListener::bind(&path).unwrap());
            let replaced = claim(&path, "focus\n").unwrap().is_some();
            std::thread::sleep(Duration::from_millis(10));
            replaced
        });
        assert!(replaced);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn second_instance_reaches_the_first() {
        let path = socket("live");
        let listener = claim(&path, "focus\n").unwrap().unwrap();
        assert!(claim(&path, "focus\n").unwrap().is_none());
        assert!(claim(&path, "quota\n").unwrap().is_none());
        let (sender, receiver) = async_channel::unbounded();
        serve(listener, sender);
        assert!(matches!(receiver.recv_blocking(), Ok(Command::Focus)));
        assert!(matches!(receiver.recv_blocking(), Ok(Command::Quota(None))));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn unknown_commands_are_ignored() {
        assert!(Command::parse("bogus x\n").is_none());
        assert!(Command::parse("\n").is_none());
    }
}
