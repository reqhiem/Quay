use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Host {
    Local,
    /// An `ssh` destination, e.g. `user@box` or a `~/.ssh/config` alias.
    Ssh(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub host: Host,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    pub locations: Vec<Location>,
}

impl Project {
    /// A project with one local location at `path`, named after its directory.
    pub fn local(path: PathBuf) -> Self {
        Self {
            name: path
                .file_name()
                .map_or("/".into(), |n| n.to_string_lossy().into_owned()),
            locations: vec![Location {
                host: Host::Local,
                path,
            }],
        }
    }
}

/// Concrete `Host` aliases from `~/.ssh/config`; empty when there is none.
pub fn ssh_aliases() -> Vec<String> {
    std::env::var_os("HOME")
        .and_then(|home| std::fs::read_to_string(Path::new(&home).join(".ssh/config")).ok())
        .map_or_else(Vec::new, |text| parse_ssh_aliases(&text))
}

/// The `Host` names in an ssh config, in file order. Wildcard and negated patterns are skipped.
// ponytail: `Include`d files are not followed.
fn parse_ssh_aliases(config: &str) -> Vec<String> {
    let mut aliases: Vec<String> = Vec::new();
    for line in config.lines() {
        let line = line.trim().replace('=', " ");
        let mut words = line.split_whitespace();
        if !words.next().is_some_and(|k| k.eq_ignore_ascii_case("host")) {
            continue;
        }
        for alias in words.take_while(|w| !w.starts_with('#')) {
            let pattern = alias.contains(['*', '?']) || alias.starts_with('!');
            if !pattern && !aliases.iter().any(|a| a == alias) {
                aliases.push(alias.to_owned());
            }
        }
    }
    aliases
}

/// The SSH location the form describes, or what to fix. `existing` are the project's locations.
pub fn ssh_location(host: &str, path: &str, existing: &[Location]) -> Result<Location, String> {
    let (host, path) = (host.trim(), path.trim());
    if host.is_empty() || host.contains(char::is_whitespace) || host.starts_with('-') {
        return Err("Enter a host as user@host or an alias from your SSH config.".into());
    }
    // `~` and `~/…` are expanded on the host; `~user` is not.
    if !(path.starts_with('/') || path == "~" || path.starts_with("~/")) {
        return Err("Enter the folder's path on the host, starting with / or ~/.".into());
    }
    let location = Location {
        host: Host::Ssh(host.to_owned()),
        path: path.into(),
    };
    if existing.contains(&location) {
        return Err(format!("This project already has {host}:{path}."));
    }
    Ok(location)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    /// `None` when HEAD is detached.
    pub branch: Option<String>,
    pub head: String,
}

/// `$XDG_CONFIG_HOME/quay/projects.json`, defaulting to `~/.config`.
fn projects_file() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")))?;
    Some(config.join("quay/projects.json"))
}

/// The saved projects; empty when none were saved yet.
pub fn load() -> Vec<Project> {
    projects_file().map_or_else(Vec::new, |file| load_from(&file))
}

pub fn save(projects: &[Project]) -> io::Result<()> {
    let file = projects_file().ok_or_else(|| io::Error::other("no config directory"))?;
    save_to(&file, projects)
}

fn load_from(file: &Path) -> Vec<Project> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_else(|err| {
        // Keep the unreadable file instead of overwriting it on the next save.
        let backup = file.with_extension("json.bak");
        eprintln!(
            "quay: {} is unreadable ({err}); moved to {}",
            file.display(),
            backup.display()
        );
        let _ = std::fs::rename(file, backup);
        Vec::new()
    })
}

fn save_to(file: &Path, projects: &[Project]) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Write then rename, so a crash mid-write never leaves a truncated list.
    let tmp = file.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(projects).map_err(io::Error::other)?,
    )?;
    std::fs::rename(tmp, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_round_trip_and_bad_files_are_kept() {
        let dir = std::env::temp_dir().join(format!("quay-projects-{}", std::process::id()));
        let file = dir.join("quay/projects.json");
        assert!(load_from(&file).is_empty());

        let mut remote = Project::local("/srv/app".into());
        remote.locations.push(Location {
            host: Host::Ssh("box".into()),
            path: "/home/me/app".into(),
        });
        save_to(&file, &[remote]).unwrap();
        let loaded = load_from(&file);
        assert_eq!(loaded[0].name, "app");
        assert_eq!(loaded[0].locations[1].host, Host::Ssh("box".into()));

        std::fs::write(&file, "not json").unwrap();
        assert!(load_from(&file).is_empty());
        assert!(file.with_extension("json.bak").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ssh_aliases_should_skip_patterns_and_hostname_lines() {
        let config = "Host *\n  User me\nhost box  dev # note\n\tHostName 1.2.3.4\nHost=eq !not ?x web*\nHost box\n";
        assert_eq!(parse_ssh_aliases(config), ["box", "dev", "eq"]);
    }

    #[test]
    fn ssh_location_should_validate_host_path_and_duplicates() {
        let at = |host: &str, path: &str| Location {
            host: Host::Ssh(host.into()),
            path: path.into(),
        };
        assert_eq!(
            ssh_location(" me@box ", "/srv/app/", &[]),
            Ok(at("me@box", "/srv/app"))
        );
        assert!(ssh_location("", "/srv", &[]).is_err());
        assert!(ssh_location("a b", "/srv", &[]).is_err());
        assert!(ssh_location("-oProxyCommand=x", "/srv", &[]).is_err());
        assert!(ssh_location("box", "", &[]).is_err());
        assert!(ssh_location("box", "srv/app", &[]).is_err());
        assert!(ssh_location("box", "~/app", &[]).is_ok());
        assert!(ssh_location("box", "~bob/app", &[]).is_err());
        let existing = [at("box", "/srv/app")];
        assert!(ssh_location("box", "/srv/app/", &existing).is_err());
        assert!(ssh_location("other", "/srv/app", &existing).is_ok());
    }
}
