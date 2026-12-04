//! Single instance: the first Quay listens on a Unix socket, later ones hand it a request and exit.
//! One request per line: the command name, then the sender's XDG activation token if it has one.
//! Unknown commands are ignored.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub enum Command {
    /// The activation token the sender's launcher gave it, if any.
    Focus(Option<String>),
    Quota {
        /// `Some` when the sender knows whether Quay has focus, as the X11 hotkey does.
        focused: Option<bool>,
        token: Option<String>,
    },
    /// Never on the wire: a failure from inside this process to show the user.
    Notice(String),
}

impl Command {
    fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_whitespace();
        let command = words.next()?;
        let token = words.next().map(str::to_owned);
        match command {
            "focus" => Some(Self::Focus(token)),
            "quota" => Some(Self::Quota {
                focused: None,
                token,
            }),
            _ => None,
        }
    }
}

pub fn request_line() -> String {
    let token = std::env::var("XDG_ACTIVATION_TOKEN").ok();
    line(std::env::args().nth(1).as_deref(), token.as_deref())
}

fn line(argument: Option<&str>, token: Option<&str>) -> String {
    let command = if argument == Some("quota") {
        "quota"
    } else {
        "focus"
    };
    match token.filter(|token| !token.is_empty()) {
        Some(token) => format!("{command} {token}\n"),
        None => format!("{command}\n"),
    }
}

pub fn socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => Path::new(&dir).join("quay.sock"),
        _ => {
            let uid = rustix::process::getuid().as_raw();
            std::env::temp_dir().join(format!("quay-{uid}.sock"))
        }
    }
}

/// Becomes the primary by returning the listener, or sends `line` to the running primary
/// and returns `None`. A socket nobody listens on is left over from a crash and is replaced.
pub fn claim(path: &Path, line: &str) -> io::Result<Option<UnixListener>> {
    let uid = rustix::process::getuid().as_raw();
    let foreign =
        |path: &Path| io::Error::other(format!("{} belongs to another user", path.display()));
    // Two starts after a crash would each replace the stale socket, the second the first's.
    let lock_path = path.with_extension("lock");
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&lock_path)?;
    if lock.metadata()?.uid() != uid {
        return Err(foreign(&lock_path));
    }
    lock.lock()?;
    match UnixListener::bind(path) {
        Ok(listener) => return Ok(Some(listener)),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {}
        Err(e) => return Err(e),
    }
    // In a shared /tmp another user may have bound it first, to be sent our activation token.
    if std::fs::symlink_metadata(path)?.uid() != uid {
        return Err(foreign(path));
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
        let _ = std::fs::remove_file(path.with_extension("lock"));
    }

    #[test]
    fn racing_starts_after_a_crash_make_one_primary() {
        let path = socket("race");
        drop(UnixListener::bind(&path).unwrap());
        let starts: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || claim(&path, "focus\n"))
            })
            .collect();
        let claims: Vec<_> = starts
            .into_iter()
            .map(|start| start.join().unwrap().unwrap())
            .collect();
        assert!(claims.iter().filter(|claim| claim.is_some()).count() <= 1);
        std::fs::remove_file(&path).unwrap();
        let _ = std::fs::remove_file(path.with_extension("lock"));
    }

    #[test]
    fn second_instance_reaches_the_first() {
        let path = socket("live");
        let listener = claim(&path, "focus\n").unwrap().unwrap();
        assert!(claim(&path, "focus abc\n").unwrap().is_none());
        assert!(claim(&path, "quota\n").unwrap().is_none());
        let (sender, receiver) = async_channel::unbounded();
        serve(listener, sender);
        assert!(matches!(receiver.recv_blocking(), Ok(Command::Focus(Some(t))) if t == "abc"));
        assert!(matches!(
            receiver.recv_blocking(),
            Ok(Command::Quota {
                focused: None,
                token: None
            })
        ));
        std::fs::remove_file(&path).unwrap();
        let _ = std::fs::remove_file(path.with_extension("lock"));
    }

    #[test]
    fn the_request_line_carries_the_launchers_token() {
        assert_eq!(line(None, Some("abc")), "focus abc\n");
        assert_eq!(line(Some("quota"), Some("abc")), "quota abc\n");
        assert_eq!(line(Some("quota"), None), "quota\n");
        assert_eq!(line(None, Some("")), "focus\n");
    }

    #[test]
    fn commands_parse_with_and_without_a_token() {
        assert!(matches!(
            Command::parse("focus\n"),
            Some(Command::Focus(None))
        ));
        assert!(
            matches!(Command::parse("focus a/b_TIME1\n"), Some(Command::Focus(Some(t))) if t == "a/b_TIME1")
        );
        assert!(matches!(
            Command::parse("quota\n"),
            Some(Command::Quota { token: None, .. })
        ));
        assert!(matches!(
            Command::parse("quota abc\n"),
            Some(Command::Quota { token: Some(t), .. }) if t == "abc"
        ));
    }

    #[test]
    fn unknown_commands_are_ignored() {
        assert!(Command::parse("bogus x\n").is_none());
        assert!(Command::parse("\n").is_none());
    }
}
