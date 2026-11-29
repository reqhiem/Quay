use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Host {
    Local,
    /// An `ssh` destination, e.g. `user@box` or a `~/.ssh/config` alias.
    Ssh(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub host: Host,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Project {
    pub name: String,
    pub locations: Vec<Location>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    /// `None` when HEAD is detached.
    pub branch: Option<String>,
    pub head: String,
}
