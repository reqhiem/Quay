use std::path::{Path, PathBuf};

use super::git::{parse_branch, parse_status};
use super::watch::relevant;

#[test]
fn drops_git_and_ignored_noise_only() {
    let root = Path::new("/w/app");
    let ignored = [PathBuf::from("/w/app/target")];
    let keep = |p: &str| relevant(Path::new(p), root, &ignored);
    assert!(keep("/w/app/src/main.rs"));
    assert!(keep("/w/app/.gitignore"));
    assert!(keep("/w/app/.git/index"));
    assert!(keep("/w/app/.git/HEAD"));
    assert!(keep("/w/app/.git/refs/heads/feat/x"));
    assert!(keep("/main/.git/worktrees/w/index"));
    assert!(!keep("/w/app/.git"));
    assert!(!keep("/w/app/.git/objects/ab/cdef"));
    assert!(!keep("/w/app/.git/logs/HEAD"));
    assert!(!keep("/w/app/.git/index.lock"));
    assert!(!keep("/w/app/.git/FETCH_HEAD"));
    assert!(!keep("/w/app/target/debug/quay"));
    assert!(keep("/w/app/targets/a"));
}

#[test]
fn parses_status_branch_and_changes() {
    let out = "## main...origin/main [ahead 1]\0 M src/a.rs\0A  b.rs\0R  new.rs\0old.rs\0?? c.rs\0 D d.rs\0";
    let (branch, changes) = parse_status(out);
    assert_eq!(branch.as_deref(), Some("main"));
    let got: Vec<_> = changes
        .iter()
        .map(|c| (c.status, c.path.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ('M', "src/a.rs"),
            ('A', "b.rs"),
            ('R', "new.rs"),
            ('?', "c.rs"),
            ('D', "d.rs")
        ]
    );
    assert_eq!(
        parse_branch("No commits yet on main").as_deref(),
        Some("main")
    );
    assert_eq!(parse_branch("HEAD (no branch)"), None);
}
