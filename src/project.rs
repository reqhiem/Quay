use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Host {
    Local,
    /// An `ssh` destination, e.g. `user@box` or a `~/.ssh/config` alias.
    Ssh(String),
}

impl Host {
    pub fn label(&self) -> String {
        match self {
            Host::Local => HOSTNAME.clone(),
            Host::Ssh(h) => h.clone(),
        }
    }

    /// The host icon's tooltip; `target` is what ssh resolves an ssh destination to.
    pub fn tooltip(&self, target: Option<&str>) -> String {
        match (self, target) {
            (Host::Local, _) => format!("Local · {}", self.label()),
            (Host::Ssh(dest), Some(target)) if target != dest => {
                format!("SSH · {dest} ({target})")
            }
            (Host::Ssh(dest), _) => format!("SSH · {dest}"),
        }
    }
}

/// `user@hostname` as `ssh -G <dest>` resolves it, or `None` when ssh can't say.
pub fn ssh_target(dest: &str) -> Option<String> {
    let out = Command::new("ssh").args(["-G", "--", dest]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_ssh_target(&String::from_utf8_lossy(&out.stdout))
}

fn parse_ssh_target(config: &str) -> Option<String> {
    let value = |key: &str| {
        config
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
    };
    Some(format!("{}@{}", value("user")?, value("hostname")?))
}

// /etc/hostname exists on Linux only; elsewhere the label is "Local".
static HOSTNAME: LazyLock<String> = LazyLock::new(|| {
    std::fs::read_to_string("/etc/hostname").map_or("Local".into(), |h| h.trim().to_owned())
});

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Location {
    pub host: Host,
    pub path: PathBuf,
}

impl Location {
    pub fn folder_name(&self) -> String {
        match self.path.file_name().filter(|n| *n != "~") {
            Some(name) => name.to_string_lossy().into_owned(),
            // `~` names no folder; the host does.
            None if self.host == Host::Local => "/".into(),
            None => self.host.label(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    pub locations: Vec<Location>,
    /// Names for folders, shown in Quay only; nothing on disk is renamed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<(Location, String)>,
}

pub fn display_name(aliases: &[(Location, String)], folder: &Location) -> String {
    aliases
        .iter()
        .find(|(key, _)| key == folder)
        .map_or_else(|| folder.folder_name(), |(_, alias)| alias.clone())
}

/// Gives `folder` the alias `entered`; an empty one, or its folder name, clears the alias.
pub fn set_alias(aliases: &mut Vec<(Location, String)>, folder: &Location, entered: &str) {
    let entered = entered.trim();
    aliases.retain(|(key, _)| key != folder);
    if !entered.is_empty() && entered != folder.folder_name() {
        aliases.push((folder.clone(), entered.to_owned()));
    }
}

/// A project's name after renaming: `entered`, or the first folder's name when cleared.
pub fn project_name(entered: &str, first: &Location) -> String {
    match entered.trim() {
        "" => first.folder_name(),
        name => name.to_owned(),
    }
}

impl Project {
    pub fn local(path: PathBuf) -> Self {
        let location = Location {
            host: Host::Local,
            path,
        };
        Self {
            name: location.folder_name(),
            locations: vec![location],
            aliases: Vec::new(),
        }
    }
}

pub fn ssh_aliases() -> Vec<String> {
    std::env::var_os("HOME").map_or_else(Vec::new, |home| {
        let ssh = Path::new(&home).join(".ssh");
        aliases_in(&ssh.join("config"), &ssh, 1)
    })
}

fn aliases_in(file: &Path, ssh_dir: &Path, depth: u8) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let mut aliases = parse_ssh_aliases(&text);
    if depth == 0 {
        return aliases;
    }
    for pattern in keyword_values(&text, "include") {
        for included in expand_include(pattern, ssh_dir) {
            for alias in aliases_in(&included, ssh_dir, depth - 1) {
                if !aliases.contains(&alias) {
                    aliases.push(alias);
                }
            }
        }
    }
    aliases
}

fn keyword_values<'a>(config: &'a str, keyword: &str) -> Vec<&'a str> {
    config
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let (key, rest) = line.split_once(|c: char| c.is_whitespace() || c == '=')?;
            key.eq_ignore_ascii_case(keyword).then_some(rest)
        })
        .flat_map(|rest| rest.split_whitespace().take_while(|w| !w.starts_with('#')))
        .collect()
}

/// The files an `Include` pattern names: `~/` is home, a relative path is under `~/.ssh`.
// ponytail: globs only in the file name (`config.d/*`), not in directories.
fn expand_include(pattern: &str, ssh_dir: &Path) -> Vec<PathBuf> {
    let path = match pattern.strip_prefix("~/") {
        Some(rest) => ssh_dir.parent().unwrap_or(ssh_dir).join(rest),
        None => ssh_dir.join(pattern),
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let (Some(dir), Some(name)) = (path.parent(), name) else {
        return Vec::new();
    };
    if !name.contains(['*', '?']) {
        return vec![path];
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| wildcard(&name, &e.file_name().to_string_lossy()))
        .map(|e| e.path())
        .collect();
    files.sort();
    files
}

fn wildcard(pattern: &str, name: &str) -> bool {
    match (pattern.chars().next(), name.chars().next()) {
        (None, None) => true,
        (Some('*'), _) => {
            wildcard(&pattern[1..], name)
                || name
                    .chars()
                    .next()
                    .is_some_and(|c| wildcard(pattern, &name[c.len_utf8()..]))
        }
        (Some('?'), Some(c)) => wildcard(&pattern[1..], &name[c.len_utf8()..]),
        (Some(p), Some(c)) if p == c => wildcard(&pattern[p.len_utf8()..], &name[c.len_utf8()..]),
        _ => false,
    }
}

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

/// The hosts to pick from: `aliases` from the SSH config, then any other host a location uses.
pub fn host_choices<'a>(
    mut aliases: Vec<String>,
    used: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    for dest in used {
        if !aliases.iter().any(|alias| alias == dest) {
            aliases.push(dest.to_owned());
        }
    }
    aliases
}

/// Whether the project already has `location`'s folder: a saved `~/…` is the same folder as its
/// absolute path under `home`, which is where the folder browser saves it.
pub fn has_folder(existing: &[Location], location: &Location, home: &Path) -> bool {
    let absolute = |path: &Path| match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path.to_owned(),
    };
    existing.iter().any(|saved| {
        saved.host == location.host && absolute(&saved.path) == absolute(&location.path)
    })
}

/// Whether `host` can be an ssh destination: no spaces, and not an option.
pub fn valid_host(host: &str) -> bool {
    !host.is_empty() && !host.contains(char::is_whitespace) && !host.starts_with('-')
}

/// The SSH location the form describes, or what to fix. `existing` are the project's locations.
pub fn ssh_location(host: &str, path: &str, existing: &[Location]) -> Result<Location, String> {
    let (host, path) = (host.trim(), path.trim());
    if !valid_host(host) {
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

pub fn config_file(name: &str) -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")))?;
    Some(config.join("quay").join(name))
}

pub fn load() -> Vec<Project> {
    config_file("projects.json").map_or_else(Vec::new, |file| load_from(&file))
}

static ISSUED: AtomicU64 = AtomicU64::new(0);
static WRITTEN: Mutex<u64> = Mutex::new(0);

/// Numbers a save in call order; saves run on background threads and can finish out of order.
pub fn save_ticket() -> u64 {
    ISSUED.fetch_add(1, Ordering::SeqCst) + 1
}

/// Saves run one at a time, and one numbered before a save already written is dropped, so the
/// file holds the newest list and its temp file is never shared.
pub fn save(ticket: u64, projects: &[Project]) -> io::Result<()> {
    let file =
        config_file("projects.json").ok_or_else(|| io::Error::other("no config directory"))?;
    save_newest(&WRITTEN, &file, ticket, projects)
}

fn save_newest<T: Serialize + ?Sized>(
    written: &Mutex<u64>,
    file: &Path,
    ticket: u64,
    value: &T,
) -> io::Result<()> {
    let mut newest = written.lock().unwrap_or_else(PoisonError::into_inner);
    if ticket < *newest {
        return Ok(());
    }
    *newest = ticket;
    save_to(file, value)
}

/// The selected worktree and the location that lists it, kept across restarts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    pub location: Location,
    pub worktree: Location,
}

pub fn load_selection() -> Option<Selection> {
    config_file("selected.json").and_then(|file| load_from(&file))
}

pub fn save_selection(selection: Option<&Selection>) -> io::Result<()> {
    let file =
        config_file("selected.json").ok_or_else(|| io::Error::other("no config directory"))?;
    save_to(&file, &selection)
}

pub fn load_from<T: DeserializeOwned + Default>(file: &Path) -> T {
    let Ok(text) = std::fs::read_to_string(file) else {
        return T::default();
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
        T::default()
    })
}

pub fn save_to<T: Serialize + ?Sized>(file: &Path, value: &T) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Write then rename, so a crash mid-write never leaves a truncated list.
    let tmp = file.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(value).map_err(io::Error::other)?,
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
        assert!(load_from::<Vec<Project>>(&file).is_empty());

        let mut remote = Project::local("/srv/app".into());
        remote.locations.push(Location {
            host: Host::Ssh("box".into()),
            path: "/home/me/app".into(),
        });
        save_to(&file, &[remote]).unwrap();
        let loaded: Vec<Project> = load_from(&file);
        assert_eq!(loaded[0].name, "app");
        assert_eq!(loaded[0].locations[1].host, Host::Ssh("box".into()));

        std::fs::write(&file, "not json").unwrap();
        assert!(load_from::<Vec<Project>>(&file).is_empty());
        assert!(!file.exists() && file.with_extension("json.bak").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_newest_should_keep_the_newest_list_when_saves_finish_out_of_order() {
        let dir = std::env::temp_dir().join(format!("quay-newest-{}", std::process::id()));
        let file = dir.join("quay/projects.json");
        let written = Mutex::new(0);
        let list = |name: &str| vec![Project::local(format!("/srv/{name}").into())];
        save_newest(&written, &file, 2, &list("new")).unwrap();
        save_newest(&written, &file, 1, &list("old")).unwrap();
        let loaded: Vec<Project> = load_from(&file);
        assert_eq!(loaded[0].name, "new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_newest_should_never_leave_a_torn_file_when_saves_overlap() {
        let dir = std::env::temp_dir().join(format!("quay-overlap-{}", std::process::id()));
        let file = dir.join("quay/projects.json");
        let written = Mutex::new(0);
        let big: Vec<Project> = (0..400)
            .map(|i| Project::local(format!("/srv/project-{i}").into()))
            .collect();
        std::thread::scope(|scope| {
            for ticket in 1..=8 {
                let (written, file, big) = (&written, &file, &big);
                scope.spawn(move || save_newest(written, file, ticket, big).unwrap());
            }
        });
        let loaded: Vec<Project> = load_from(&file);
        assert_eq!(loaded.len(), 400);
        assert!(!file.with_extension("json.bak").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn selection_should_round_trip_and_default_to_none() {
        let dir = std::env::temp_dir().join(format!("quay-selected-{}", std::process::id()));
        let file = dir.join("quay/selected.json");
        assert_eq!(load_from::<Option<Selection>>(&file), None);
        let selection = Selection {
            location: at(Host::Ssh("box".into()), "~/app"),
            worktree: at(Host::Ssh("box".into()), "/home/me/app-wt"),
        };
        save_to(&file, &Some(&selection)).unwrap();
        assert_eq!(load_from::<Option<Selection>>(&file), Some(selection));
        save_to(&file, &None::<&Selection>).unwrap();
        assert_eq!(load_from::<Option<Selection>>(&file), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn at(host: Host, path: &str) -> Location {
        Location {
            host,
            path: path.into(),
        }
    }

    #[test]
    fn aliases_should_persist_and_old_files_without_them_should_load() {
        let dir = std::env::temp_dir().join(format!("quay-aliases-{}", std::process::id()));
        let file = dir.join("quay/projects.json");
        let mut project = Project::local("/srv/app".into());
        let folder = project.locations[0].clone();
        project.aliases.push((folder.clone(), "prod app".into()));
        save_to(&file, &[project]).unwrap();
        let mut loaded: Vec<Project> = load_from(&file);
        assert_eq!(display_name(&loaded[0].aliases, &folder), "prod app");

        set_alias(&mut loaded[0].aliases, &folder, "");
        save_to(&file, &loaded).unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains("aliases"));
        let cleared: Vec<Project> = load_from(&file);
        assert_eq!(display_name(&cleared[0].aliases, &folder), "app");

        std::fs::write(
            &file,
            r#"[{"name":"app","locations":[{"host":"Local","path":"/srv/app"}]}]"#,
        )
        .unwrap();
        let old: Vec<Project> = load_from(&file);
        assert_eq!(old[0].name, "app");
        assert_eq!(display_name(&old[0].aliases, &folder), "app");
        assert!(!file.with_extension("json.bak").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clearing_an_alias_should_restore_the_folder_name() {
        let folder = at(Host::Local, "/srv/app");
        let other = at(Host::Ssh("box".into()), "/srv/app");
        let mut aliases = Vec::new();
        set_alias(&mut aliases, &folder, "  prod  ");
        set_alias(&mut aliases, &other, "staging");
        assert_eq!(display_name(&aliases, &folder), "prod");
        set_alias(&mut aliases, &folder, "prod 2");
        assert_eq!(aliases.len(), 2);
        assert_eq!(display_name(&aliases, &folder), "prod 2");
        set_alias(&mut aliases, &folder, " ");
        assert_eq!(display_name(&aliases, &folder), "app");
        assert_eq!(display_name(&aliases, &other), "staging");
    }

    #[test]
    fn an_alias_equal_to_the_folder_name_should_not_be_kept() {
        let folder = at(Host::Local, "/srv/app");
        let mut aliases = vec![(folder.clone(), "prod".into())];
        set_alias(&mut aliases, &folder, "app");
        assert!(aliases.is_empty());
    }

    #[test]
    fn project_name_should_default_to_the_first_folder_when_cleared() {
        let first = at(Host::Local, "/srv/app");
        assert_eq!(project_name(" Work ", &first), "Work");
        assert_eq!(project_name("", &first), "app");
    }

    #[test]
    fn folder_name_should_fall_back_to_the_host_for_a_home_directory() {
        assert_eq!(at(Host::Local, "/home/me/app").folder_name(), "app");
        assert_eq!(at(Host::Local, "/").folder_name(), "/");
        assert_eq!(at(Host::Ssh("box".into()), "~").folder_name(), "box");
    }

    #[test]
    fn tooltip_should_name_the_host_and_what_ssh_resolves() {
        let ssh = Host::Ssh("devbox".into());
        assert_eq!(
            ssh.tooltip(Some("joel@devbox.lan")),
            "SSH · devbox (joel@devbox.lan)"
        );
        assert_eq!(ssh.tooltip(Some("devbox")), "SSH · devbox");
        assert_eq!(ssh.tooltip(None), "SSH · devbox");
        assert_eq!(
            Host::Local.tooltip(None),
            format!("Local · {}", HOSTNAME.clone())
        );
    }

    #[test]
    fn parse_ssh_target_should_join_user_and_hostname() {
        let out = "host devbox\nuser joel\nhostname devbox.lan\nport 22\n";
        assert_eq!(parse_ssh_target(out), Some("joel@devbox.lan".into()));
        assert_eq!(parse_ssh_target("port 22\n"), None);
    }

    #[test]
    fn ssh_aliases_should_follow_includes_one_level_deep() {
        let ssh = std::env::temp_dir().join(format!("quay-ssh-{}", std::process::id()));
        std::fs::create_dir_all(ssh.join("config.d")).unwrap();
        std::fs::write(
            ssh.join("config"),
            "Include config.d/*.conf extra\nHost main\n",
        )
        .unwrap();
        std::fs::write(
            ssh.join("config.d/work.conf"),
            "Host work-box\nInclude deeper\n",
        )
        .unwrap();
        std::fs::write(ssh.join("config.d/notes.txt"), "Host skipped\n").unwrap();
        std::fs::write(ssh.join("extra"), "Host extra-box\n").unwrap();
        std::fs::write(ssh.join("deeper"), "Host too-deep\n").unwrap();
        let aliases = aliases_in(&ssh.join("config"), &ssh, 1);
        assert_eq!(aliases, ["main", "work-box", "extra-box"]);
        assert!(
            wildcard("*.conf", "a.conf")
                && !wildcard("*.conf", "a.txt")
                && wildcard("h?st", "host")
        );
        std::fs::remove_dir_all(ssh).unwrap();
    }

    #[test]
    fn ssh_aliases_should_skip_patterns_and_hostname_lines() {
        let config = "Host *\n  User me\nhost box  dev # note\n\tHostName 1.2.3.4\nHost=eq !not ?x web*\nHost box\n";
        assert_eq!(parse_ssh_aliases(config), ["box", "dev", "eq"]);
    }

    #[test]
    fn host_choices_should_list_aliases_then_used_hosts_once() {
        let aliases = vec!["work".to_owned(), "box".to_owned()];
        let chosen = host_choices(aliases, ["me@box", "box", "work", "me@box"]);
        assert_eq!(chosen, ["work", "box", "me@box"]);
        assert!(host_choices(Vec::new(), []).is_empty());
    }

    #[test]
    fn has_folder_should_match_a_home_path_with_its_absolute_one() {
        let ssh = |host: &str, path: &str| at(Host::Ssh(host.into()), path);
        let home = Path::new("/home/me");
        let saved = [ssh("box", "~/app"), ssh("box", "~"), ssh("other", "/srv/x")];
        assert!(has_folder(&saved, &ssh("box", "/home/me/app"), home));
        assert!(has_folder(&saved, &ssh("box", "~/app"), home));
        assert!(has_folder(&saved, &ssh("box", "/home/me"), home));
        assert!(has_folder(
            &[ssh("box", "/home/me/app")],
            &ssh("box", "~/app"),
            home
        ));
        assert!(!has_folder(&saved, &ssh("box", "/home/me/app2"), home));
        assert!(!has_folder(&saved, &ssh("other", "/home/me/app"), home));
        assert!(!has_folder(&saved, &at(Host::Local, "/home/me/app"), home));
        assert!(has_folder(&saved, &ssh("other", "/srv/x/"), home));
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
