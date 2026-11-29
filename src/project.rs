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
}
