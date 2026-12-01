use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use gpui_kit::component::tree::TreeItem;
use gpui_kit::*;

use super::{Change, Kind, Snapshot};
use crate::project::{Host, Location};
use crate::worktree;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DirEntries {
    pub(super) files: Vec<String>,
    pub(super) dirs: Vec<String>,
}

pub(super) fn snapshot(location: &Location, show_ignored: bool) -> Result<Snapshot, String> {
    let git = |args: &[&str]| worktree::run(location, args).map_err(|e| e.to_string());
    let status = match git(&[
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "-z",
        "-b",
        "--untracked-files=all",
    ]) {
        Err(e) if e == worktree::NOT_A_REPO => return plain_snapshot(location, show_ignored),
        status => status?,
    };
    let (branch, changes) = parse_status(&status);
    let listed = git(&[
        "--no-optional-locks",
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
    ])?;
    // Nested repos are listed as `dir/`; skip them.
    let mut files: Vec<String> = listed
        .split('\0')
        .filter(|p| !p.is_empty() && !p.ends_with('/'))
        .map(str::to_owned)
        .collect();
    files.sort();
    files.dedup();
    // Directories whose churn (a build in `target/`, a nested repo) the watcher drops.
    let mut skip: Vec<String> = listed
        .split('\0')
        .filter(|p| p.ends_with('/'))
        .map(str::to_owned)
        .collect();
    let (ignored_files, ignored_dirs) = if location.host == Host::Local || show_ignored {
        let ignored = git(&[
            "--no-optional-locks",
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ])?;
        if location.host == Host::Local {
            skip.extend(
                ignored
                    .split('\0')
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned),
            );
        }
        if show_ignored {
            parse_ignored(&ignored)
        } else {
            (Vec::new(), Vec::new())
        }
    } else {
        (Vec::new(), Vec::new())
    };
    Ok(Snapshot {
        git: true,
        branch,
        files,
        ignored_files,
        ignored_dirs,
        changes,
        skip,
    })
}

/// Repo-relative directories whose changes the watcher ignores and doesn't watch: ignored ones
/// and nested repos. Empty outside a checkout.
pub(super) fn skip_dirs(location: &Location) -> Vec<String> {
    let ls = |args: &[&str]| {
        let mut all = vec!["--no-optional-locks", "ls-files", "-z"];
        all.extend(args);
        worktree::run(location, &all).unwrap_or_default()
    };
    let nested = ls(&["--cached", "--others", "--exclude-standard"]);
    let ignored = ls(&["--others", "--ignored", "--exclude-standard", "--directory"]);
    nested
        .split('\0')
        .chain(ignored.split('\0'))
        .filter(|p| p.ends_with('/'))
        .map(str::to_owned)
        .collect()
}

/// Most files a plain folder lists, so a stray home directory can't stall the panel.
/// ponytail: truncated silently (the remote listing at 4 MB); list folders lazily if that bites.
pub(super) const PLAIN_LIMIT: usize = 20_000;

/// Directories a plain folder's listing skips, so the cut-off at [`PLAIN_LIMIT`] isn't arbitrary.
pub(super) const HEAVY_DIRS: [&str; 5] = [".git", "node_modules", "target", ".venv", "__pycache__"];

/// A folder that isn't a checkout: every file, no git state. `hidden` includes dotfiles.
fn plain_snapshot(location: &Location, hidden: bool) -> Result<Snapshot, String> {
    let mut files = match &location.host {
        Host::Local => {
            let mut files = Vec::new();
            walk(&location.path, "", hidden, &mut files).map_err(|e| e.to_string())?;
            files
        }
        Host::Ssh(dest) => {
            let path = worktree::remote_path(&location.path.to_string_lossy());
            let out = worktree::ssh(dest, &find_command(&path, hidden))
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
            }
            parse_find(&String::from_utf8_lossy(&out.stdout))
        }
    };
    files.sort();
    Ok(Snapshot {
        git: false,
        branch: None,
        files,
        ignored_files: Vec::new(),
        ignored_dirs: Vec::new(),
        changes: Vec::new(),
        skip: Vec::new(),
    })
}

/// The shell command listing a remote plain folder's files, NUL-separated.
pub(super) fn find_command(path: &str, hidden: bool) -> String {
    let heavy = HEAVY_DIRS.map(|d| format!("-name '{d}'")).join(" -o ");
    let dotfiles = if hidden {
        ""
    } else {
        "! -name . -name '.*' -prune -o"
    };
    format!(
        r"cd {path} && find . {dotfiles} -type d \( {heavy} \) -prune -o \( -type f -o -type l \) -print0 | head -c 4000000"
    )
}

pub(super) fn parse_find(out: &str) -> Vec<String> {
    let mut paths: Vec<String> = out
        .split('\0')
        .map(|p| p.strip_prefix("./").unwrap_or(p).to_owned())
        .collect();
    // The last field is empty, or a path `head` cut short.
    paths.pop();
    paths
}

fn walk(root: &Path, rel: &str, hidden: bool, files: &mut Vec<String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root.join(rel))? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if files.len() >= PLAIN_LIMIT {
            break;
        }
        if !hidden && name.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type()?.is_dir();
        if is_dir && HEAVY_DIRS.contains(&name.as_str()) {
            continue;
        }
        let path = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        if is_dir {
            // An unreadable subfolder shouldn't hide the rest.
            let _ = walk(root, &path, hidden, files);
        } else {
            files.push(path);
        }
    }
    Ok(())
}

pub(super) fn parse_ignored(out: &str) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for entry in out.split('\0').filter(|p| !p.is_empty()) {
        if let Some(dir) = entry.strip_suffix('/') {
            dirs.push(dir.to_owned());
        } else {
            files.push(entry.to_owned());
        }
    }
    files.sort();
    files.dedup();
    dirs.sort();
    dirs.dedup();
    (files, dirs)
}

pub(super) fn parse_ls(rel_dir: &str, out: &str) -> DirEntries {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for line in out
        .lines()
        .filter(|l| !l.is_empty() && !matches!(*l, "." | ".." | "./" | "../"))
    {
        if let Some(name) = line.strip_suffix('/') {
            dirs.push(format!("{rel_dir}/{name}"));
        } else {
            files.push(format!("{rel_dir}/{line}"));
        }
    }
    files.sort();
    dirs.sort();
    DirEntries { files, dirs }
}

pub(super) fn list_dir(location: &Location, rel_dir: &str) -> Result<DirEntries, String> {
    match &location.host {
        Host::Local => {
            let mut files = Vec::new();
            let mut dirs = Vec::new();
            for entry in
                std::fs::read_dir(location.path.join(rel_dir)).map_err(|e| e.to_string())?
            {
                let entry = entry.map_err(|e| e.to_string())?;
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let path = format!("{rel_dir}/{name}");
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    dirs.push(path);
                } else {
                    files.push(path);
                }
            }
            files.sort();
            dirs.sort();
            Ok(DirEntries { files, dirs })
        }
        Host::Ssh(dest) => {
            let path = worktree::remote_path(&location.path.join(rel_dir).to_string_lossy());
            let out = worktree::ssh(dest, &format!("LC_ALL=C ls -1Ap -- {path}"))
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
            }
            Ok(parse_ls(rel_dir, &String::from_utf8_lossy(&out.stdout)))
        }
    }
}

pub(super) fn parse_branch(line: &str) -> Option<String> {
    if line.starts_with("HEAD (no branch)") {
        return None;
    }
    let line = line
        .strip_prefix("No commits yet on ")
        .or_else(|| line.strip_prefix("Initial commit on "))
        .unwrap_or(line);
    line.split("...")
        .next()?
        .split(' ')
        .next()
        .map(str::to_owned)
}

/// One side of a porcelain `XY` pair: its letter and what it means there.
fn side(letter: char, index: bool) -> Option<(char, Kind)> {
    let kind = match letter {
        ' ' => return None,
        'A' => Kind::Added,
        'R' | 'C' => Kind::Renamed,
        'D' => Kind::Deleted,
        _ if index => Kind::Staged,
        _ => Kind::Modified,
    };
    Some((letter, kind))
}

/// The change shown on every changed file, and on each folder above it: the strongest below.
pub(super) fn marks(changes: &[Change]) -> HashMap<String, Kind> {
    let mut marks: HashMap<String, Kind> = HashMap::new();
    for change in changes {
        let mut at = Some(change.path.as_str());
        while let Some(path) = at {
            let kind = marks.entry(path.to_owned()).or_insert(change.kind);
            *kind = (*kind).max(change.kind);
            at = path.rsplit_once('/').map(|(dir, _)| dir);
        }
    }
    marks
}

/// Parses `git status --porcelain=v1 -z -b`.
pub(super) fn parse_status(out: &str) -> (Option<String>, Vec<Change>) {
    let mut branch = None;
    let mut changes = Vec::new();
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    while let Some(f) = fields.next() {
        if let Some(b) = f.strip_prefix("## ") {
            branch = parse_branch(b);
            continue;
        }
        let (Some(xy), Some(path)) = (f.get(..2), f.get(3..)) else {
            continue;
        };
        let (x, y) = (xy.as_bytes()[0] as char, xy.as_bytes()[1] as char);
        let (status, kind) = if xy == "??" {
            ('?', Kind::Untracked)
        } else if xy.contains('U') || matches!(xy, "AA" | "DD") {
            ('U', Kind::Conflict)
        } else {
            // Changed on both sides, the stronger one shows (`MM` is a worktree `M`).
            [side(x, true), side(y, false)]
                .into_iter()
                .flatten()
                .max_by_key(|&(_, kind)| kind)
                .unwrap_or(('M', Kind::Modified))
        };
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            fields.next(); // the original path of a rename or copy
        }
        changes.push(Change {
            status,
            kind,
            path: path.to_owned(),
        });
    }
    (branch, changes)
}

#[derive(Default)]
struct Dir {
    dirs: BTreeMap<String, Dir>,
    files: Vec<String>,
    lazy: bool,
}

/// Folders first, then files; ids are repo-relative paths. Also returns the set of ignored ids.
pub(super) fn tree_items(
    files: &[String],
    ignored_files: &[String],
    ignored_dirs: &[String],
    ignored_children: &HashMap<String, DirEntries>,
    expanded: &HashSet<SharedString>,
) -> (Vec<TreeItem>, HashSet<String>) {
    fn insert_dir<'a>(root: &'a mut Dir, path: &str) -> &'a mut Dir {
        let mut dir = root;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            dir = dir.dirs.entry(part.to_owned()).or_default();
        }
        dir
    }

    fn insert_file(root: &mut Dir, path: &str) {
        let mut dir = root;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            dir = dir.dirs.entry(part.to_owned()).or_default();
        }
        dir.files.push(path.to_owned());
    }

    fn populate_lazy(
        dir: &mut Dir,
        path: &str,
        ignored_children: &HashMap<String, DirEntries>,
        dimmed: &mut HashSet<String>,
    ) {
        let Some(children) = ignored_children.get(path) else {
            return;
        };
        dir.lazy = false;
        for f in &children.files {
            dir.files.push(f.clone());
            dimmed.insert(f.clone());
        }
        for d in &children.dirs {
            let name = d.rsplit('/').next().unwrap_or(d);
            let sub = dir.dirs.entry(name.to_owned()).or_default();
            sub.lazy = true;
            dimmed.insert(d.clone());
            populate_lazy(sub, d, ignored_children, dimmed);
        }
    }

    fn items(dir: &Dir, prefix: &str, expanded: &HashSet<SharedString>) -> Vec<TreeItem> {
        let dirs = dir.dirs.iter().map(|(name, d)| {
            let id = format!("{prefix}{name}");
            let mut children = items(d, &format!("{id}/"), expanded);
            if d.lazy {
                // gpui-base treats items without children as leaves, so keep a placeholder child.
                children.push(TreeItem::new(format!("{id}/"), "Loading…").disabled(true));
            } else if children.is_empty() {
                children.push(TreeItem::new(format!("{id}/"), "(empty)").disabled(true));
            }
            TreeItem::new(id.clone(), name.clone())
                .expanded(expanded.contains(id.as_str()))
                .children(children)
        });
        let mut files = dir.files.clone();
        files.sort();
        files.dedup();
        let files = files.into_iter().map(|f| {
            let label = f.rsplit('/').next().unwrap_or(&f).to_owned();
            TreeItem::new(f, label)
        });
        dirs.chain(files).collect()
    }

    let mut root = Dir::default();
    let mut dimmed = HashSet::new();
    for file in files {
        insert_file(&mut root, file);
    }
    for file in ignored_files {
        insert_file(&mut root, file);
        dimmed.insert(file.clone());
    }
    for dir_path in ignored_dirs {
        let node = insert_dir(&mut root, dir_path);
        node.lazy = true;
        dimmed.insert(dir_path.clone());
        populate_lazy(node, dir_path, ignored_children, &mut dimmed);
    }
    (items(&root, "", expanded), dimmed)
}
