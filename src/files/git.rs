use std::collections::{BTreeMap, HashSet};

use gpui_kit::component::tree::TreeItem;
use gpui_kit::*;

use super::{Change, Snapshot};
use crate::project::{Host, Location};
use crate::worktree;

pub(super) fn snapshot(location: &Location) -> Result<Snapshot, String> {
    let git = |args: &[&str]| worktree::run(location, args).map_err(|e| e.to_string());
    let status = git(&[
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "-z",
        "-b",
        "--untracked-files=all",
    ])?;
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
    if location.host == Host::Local {
        let ignored = git(&[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ])?;
        skip.extend(
            ignored
                .split('\0')
                .filter(|p| !p.is_empty())
                .map(str::to_owned),
        );
    }
    Ok(Snapshot {
        branch,
        files,
        changes,
        skip,
    })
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
        let status = if xy == "??" {
            '?'
        } else if xy.contains('U') || matches!(xy, "AA" | "DD") {
            'U'
        } else if y != ' ' {
            y
        } else {
            x
        };
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            fields.next(); // the original path of a rename or copy
        }
        changes.push(Change {
            status,
            path: path.to_owned(),
        });
    }
    (branch, changes)
}

#[derive(Default)]
struct Dir {
    dirs: BTreeMap<String, Dir>,
    files: Vec<String>,
}

/// Folders first, then files; ids are repo-relative paths.
pub(super) fn tree_items(files: &[String], expanded: &HashSet<SharedString>) -> Vec<TreeItem> {
    fn items(dir: &Dir, prefix: &str, expanded: &HashSet<SharedString>) -> Vec<TreeItem> {
        let dirs = dir.dirs.iter().map(|(name, d)| {
            let id = format!("{prefix}{name}");
            TreeItem::new(id.clone(), name.clone())
                .expanded(expanded.contains(id.as_str()))
                .children(items(d, &format!("{id}/"), expanded))
        });
        let files = dir
            .files
            .iter()
            .map(|f| TreeItem::new(f.clone(), f.rsplit('/').next().unwrap_or(f).to_owned()));
        dirs.chain(files).collect()
    }

    let mut root = Dir::default();
    for file in files {
        let mut dir = &mut root;
        let mut parts: Vec<&str> = file.split('/').collect();
        parts.pop();
        for part in parts {
            dir = dir.dirs.entry(part.to_owned()).or_default();
        }
        dir.files.push(file.clone());
    }
    items(&root, "", expanded)
}
