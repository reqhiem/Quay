use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gpui_kit::assets::IconName;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AppContext as _, Bounds, SharedString, TestAppContext, Window, WindowBounds, WindowOptions,
    point, px, size,
};

use super::git::{
    DirEntries, commit, diff, discard, find_command, list_dir, marks, parse_branch, parse_find,
    parse_ignored, parse_ls, parse_numstat, parse_pull_request, parse_status, snapshot, stage,
    tree_items, unstage,
};
use super::watch::{
    Inbox, Unwatched, Watches, limit_note, on_event, relevant, rewatch, start_watching, watch_tree,
};
use super::{Change, FilesPanel, Kind, Load, Snapshot};
use crate::project::{Host, Location};
use crate::worktree::git_cmd;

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

#[test]
fn icon_for_folders_follow_expansion() {
    assert_eq!(super::icon_for("src", true, false), IconName::Folder);
    assert_eq!(super::icon_for("src", true, true), IconName::FolderOpen);
}

#[test]
fn icon_for_picks_by_extension_or_name() {
    let icon = |n| super::icon_for(n, false, false);
    assert_eq!(icon("main.rs"), IconName::FileCode);
    assert_eq!(icon("run.sh"), IconName::FileTerminal);
    assert_eq!(icon("Cargo.toml"), IconName::FileBraces);
    assert_eq!(icon(".eslintrc.json"), IconName::FileBraces);
    assert_eq!(icon(".env"), IconName::FileCog);
    assert_eq!(icon(".editorconfig"), IconName::FileCog);
    assert_eq!(icon("README.MD"), IconName::FileText);
    assert_eq!(icon("logo.png"), IconName::FileImage);
    assert_eq!(icon("data.csv"), IconName::FileSpreadsheet);
    assert_eq!(icon("Cargo.lock"), IconName::FileLock);
    assert_eq!(icon("yarn.lock"), IconName::FileLock);
    assert_eq!(icon("package-lock.json"), IconName::FileLock);
    assert_eq!(icon("x.tar.gz"), IconName::FileArchive);
}

#[test]
fn icon_for_dot_folder_is_a_folder() {
    assert_eq!(super::icon_for(".github", true, false), IconName::Folder);
}

#[test]
fn icon_for_unknown_falls_back_to_file() {
    assert_eq!(super::icon_for("Makefile", false, false), IconName::File);
    assert_eq!(super::icon_for("x.weird", false, false), IconName::File);
}

#[test]
fn parse_ignored_splits_files_and_dirs() {
    let out = "target/\0.env\0logs/app.log\0.claude/\0.env\0";
    let (files, dirs) = parse_ignored(out);
    assert_eq!(files, [".env", "logs/app.log"]);
    assert_eq!(dirs, [".claude", "target"]);
}

#[test]
fn parse_ls_splits_immediate_files_and_dirs() {
    let entries = parse_ls(".claude", ".\n..\n./\ncommands/\nsettings.json\n");
    assert_eq!(entries.files, [".claude/settings.json"]);
    assert_eq!(entries.dirs, [".claude/commands"]);
}

#[test]
fn tree_items_merges_ignored_and_marks_dimmed() {
    let files = vec![
        "Cargo.toml".into(),
        "logs/keep.txt".into(),
        "src/main.rs".into(),
    ];
    let ignored_files = vec![".env".into(), "logs/app.log".into()];
    let ignored_dirs = vec![".claude".into(), "target".into()];
    let mut ignored_children = HashMap::new();
    ignored_children.insert(
        ".claude".into(),
        DirEntries {
            files: vec![".claude/settings.json".into()],
            dirs: vec![".claude/empty".into()],
        },
    );
    ignored_children.insert(".claude/empty".into(), DirEntries::default());
    let expanded = HashSet::from([
        SharedString::from(".claude"),
        SharedString::from(".claude/empty"),
    ]);

    let (items, dimmed) = tree_items(
        &files,
        &ignored_files,
        &ignored_dirs,
        &ignored_children,
        &expanded,
    );

    let root_ids: Vec<&str> = items.iter().map(|i| i.id.as_ref()).collect();
    assert_eq!(
        root_ids,
        [".claude", "logs", "src", "target", ".env", "Cargo.toml"]
    );

    assert!(dimmed.contains(".env"));
    assert!(dimmed.contains("logs/app.log"));
    assert!(dimmed.contains(".claude"));
    assert!(dimmed.contains(".claude/settings.json"));
    assert!(dimmed.contains(".claude/empty"));
    assert!(dimmed.contains("target"));
    assert!(!dimmed.contains("Cargo.toml"));
    assert!(!dimmed.contains("logs"));
    assert!(!dimmed.contains("logs/keep.txt"));
    assert!(!dimmed.contains("src"));

    let target = &items[3];
    assert!(target.is_folder());
    assert!(!target.is_expanded());
    assert_eq!(target.children.len(), 1);
    assert!(target.children[0].is_disabled());

    let claude = &items[0];
    assert!(claude.is_expanded());
    assert_eq!(claude.children.len(), 2);
    assert_eq!(claude.children[0].id.as_ref(), ".claude/empty");
    assert!(claude.children[0].is_folder());
    assert_eq!(claude.children[0].children[0].label.as_ref(), "(empty)");
    assert!(claude.children[0].children[0].is_disabled());
    assert_eq!(claude.children[1].id.as_ref(), ".claude/settings.json");
}

#[test]
fn snapshot_and_list_dir_handle_ignored_entries() {
    let dir = std::env::temp_dir().join(format!("quay-files-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("target/debug")).unwrap();
    fs::create_dir_all(dir.join(".claude/sub")).unwrap();
    fs::write(dir.join(".gitignore"), ".env\ntarget/\n.claude/\n").unwrap();
    fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
    fs::write(dir.join(".env"), "KEY=1\n").unwrap();
    fs::write(dir.join("target/debug/bin"), "bin").unwrap();
    fs::write(dir.join(".claude/settings.json"), "{}").unwrap();
    fs::write(dir.join(".claude/sub/a.md"), "hi").unwrap();

    let git = |args: &[&str]| {
        let status = git_cmd().arg("-C").arg(&dir).args(args).status().unwrap();
        assert!(status.success());
    };
    git(&["init", "-q"]);
    git(&["add", ".gitignore", "main.rs"]);

    let loc = Location {
        host: Host::Local,
        path: dir.clone(),
    };

    let hidden = snapshot(&loc, false).unwrap();
    assert_eq!(hidden.files, [".gitignore", "main.rs"]);
    assert!(hidden.ignored_files.is_empty());
    assert!(hidden.ignored_dirs.is_empty());
    assert!(hidden.skip.iter().any(|s| s == "target/"));

    let shown = snapshot(&loc, true).unwrap();
    assert_eq!(shown.files, [".gitignore", "main.rs"]);
    assert_eq!(shown.ignored_files, [".env"]);
    assert_eq!(shown.ignored_dirs, [".claude", "target"]);
    assert!(shown.skip.iter().any(|s| s == "target/"));

    let claude = list_dir(&loc, ".claude").unwrap();
    assert_eq!(claude.files, [".claude/settings.json"]);
    assert_eq!(claude.dirs, [".claude/sub"]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn snapshot_lists_a_folder_that_isnt_a_checkout() {
    let dir = std::env::temp_dir().join(format!("quay-files-plain-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("notes/.drafts")).unwrap();
    fs::write(dir.join("a.md"), "").unwrap();
    fs::write(dir.join(".env"), "").unwrap();
    fs::write(dir.join("notes/b.md"), "").unwrap();
    fs::write(dir.join("notes/.drafts/c.md"), "").unwrap();
    fs::create_dir_all(dir.join("notes/node_modules")).unwrap();
    fs::write(dir.join("notes/node_modules/x.js"), "").unwrap();
    let loc = Location {
        host: Host::Local,
        path: dir.clone(),
    };

    let plain = snapshot(&loc, false).unwrap();
    assert!(!plain.git && plain.branch.is_none() && plain.changes.is_empty());
    assert_eq!(plain.files, ["a.md", "notes/b.md"]);
    assert_eq!(
        snapshot(&loc, true).unwrap().files,
        [".env", "a.md", "notes/.drafts/c.md", "notes/b.md"]
    );

    // the command ssh would send, run through a local shell
    for hidden in [false, true] {
        let cmd = find_command(
            &crate::worktree::remote_path(&dir.to_string_lossy()),
            hidden,
        );
        let out = Command::new("sh").args(["-c", &cmd]).output().unwrap();
        let mut remote = parse_find(&String::from_utf8_lossy(&out.stdout));
        remote.sort();
        assert_eq!(remote, snapshot(&loc, hidden).unwrap().files);
    }

    // `git init` later turns it into a checkout on the next read.
    let mut init = git_cmd();
    init.arg("-C").arg(&dir).args(["init", "-q"]);
    assert!(init.status().unwrap().success());
    assert!(snapshot(&loc, false).unwrap().git);

    let _ = fs::remove_dir_all(&dir);
}

fn event(kind: notify::EventKind, path: &str) -> notify::Result<notify::Event> {
    Ok(notify::Event::new(kind).add_path(path.into()))
}

fn inbox_after(
    event: notify::Result<notify::Event>,
    skip: &[PathBuf],
) -> std::sync::Arc<std::sync::Mutex<Inbox>> {
    let inbox = std::sync::Arc::default();
    on_event(
        event,
        Path::new("/w/app"),
        &std::sync::Mutex::new(skip.to_vec()),
        &inbox,
    );
    inbox
}

#[test]
fn events_in_skipped_dirs_and_reads_wake_nothing() {
    let skip = [PathBuf::from("/w/app/target")];
    let write = notify::EventKind::Modify(notify::event::ModifyKind::Any);
    assert!(
        !inbox_after(event(write, "/w/app/target/debug/quay"), &skip)
            .lock()
            .unwrap()
            .pending
    );
    let read = notify::EventKind::Access(notify::event::AccessKind::Any);
    assert!(
        !inbox_after(event(read, "/w/app/src/main.rs"), &skip)
            .lock()
            .unwrap()
            .pending
    );
    assert!(
        inbox_after(event(write, "/w/app/src/main.rs"), &skip)
            .lock()
            .unwrap()
            .pending
    );
}

#[test]
fn a_skipped_entry_should_wake_only_when_it_comes_or_goes() {
    use notify::EventKind::{Create, Modify, Remove};
    use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind, RenameMode};
    // As a snapshot fills it: `target/` keeps git's trailing slash.
    let skip = [
        PathBuf::from("/w/app/target/"),
        PathBuf::from("/w/app/app.log"),
    ];
    let wakes = |kind, path| {
        inbox_after(event(kind, path), &skip)
            .lock()
            .unwrap()
            .pending
    };
    for kind in [
        Remove(RemoveKind::Folder),
        Modify(ModifyKind::Name(RenameMode::From)),
        Create(CreateKind::Folder),
    ] {
        assert!(wakes(kind, "/w/app/target"), "{kind:?}");
        assert!(!wakes(kind, "/w/app/target/debug"), "{kind:?}");
    }
    assert!(wakes(Remove(RemoveKind::File), "/w/app/app.log"));
    assert!(!wakes(
        Modify(ModifyKind::Data(DataChange::Any)),
        "/w/app/app.log"
    ));
}

#[test]
fn only_relevant_folder_removals_and_moves_should_be_kept_for_the_budget() {
    use notify::event::{ModifyKind, RemoveKind, RenameMode};
    let skip = [PathBuf::from("/w/app/target")];
    let moved = notify::EventKind::Modify(ModifyKind::Name(RenameMode::From));
    for (kind, path) in [
        (
            notify::EventKind::Remove(RemoveKind::File),
            "/w/app/src/a.rs",
        ),
        (moved, "/w/app/target/debug"),
        (moved, "/w/app/.git/index.lock"),
    ] {
        assert!(
            inbox_after(event(kind, path), &skip)
                .lock()
                .unwrap()
                .gone
                .is_empty(),
            "{path}"
        );
    }
    for (kind, path) in [
        (
            notify::EventKind::Remove(RemoveKind::Folder),
            "/w/app/src/old",
        ),
        (moved, "/w/app/src/new"),
    ] {
        let gone = inbox_after(event(kind, path), &skip)
            .lock()
            .unwrap()
            .gone
            .clone();
        assert_eq!(gone, [PathBuf::from(path)]);
    }
}

#[test]
fn lost_events_ask_for_a_rescan() {
    let flagged =
        notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
    for lost in [Ok(flagged), Err(notify::Error::generic("overflow"))] {
        let inbox = inbox_after(lost, &[]);
        let inbox = inbox.lock().unwrap();
        assert!(inbox.pending && inbox.rescan);
    }
}

#[test]
fn watch_tree_skips_ignored_dirs_and_git_objects() {
    let dir = std::env::temp_dir().join(format!("quay-watch-tree-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for sub in [
        "src/a",
        "target/debug/deps",
        ".git/objects/ab",
        ".git/refs/heads",
    ] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let mut seen = Vec::new();
    watch_tree(&dir, &mut vec![dir.join("target")], false, &mut |d| {
        seen.push(d.strip_prefix(&dir).unwrap().to_owned());
        Ok(())
    })
    .unwrap();
    seen.sort();
    let want = ["", ".git", ".git/refs", ".git/refs/heads", "src", "src/a"];
    assert_eq!(seen, want.map(PathBuf::from));

    // outside a checkout, heavy dirs go unwatched wherever they sit
    fs::create_dir_all(dir.join("src/node_modules/x")).unwrap();
    let mut plain = Vec::new();
    watch_tree(&dir, &mut Vec::new(), true, &mut |d| {
        plain.push(d.strip_prefix(&dir).unwrap().to_owned());
        Ok(())
    })
    .unwrap();
    assert!(plain.iter().all(|d| {
        !["target", ".git", "node_modules"]
            .iter()
            .any(|h| d.components().any(|c| c.as_os_str() == *h))
    }));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_deep_subtree_cannot_spend_the_cap_before_its_shallow_siblings() {
    let dir = std::env::temp_dir().join(format!("quay-watch-bfs-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("deep/1/2/3/4/5/6")).unwrap();
    for sib in ["a/x", "b/x", "c/x"] {
        fs::create_dir_all(dir.join(sib)).unwrap();
    }
    let mut seen = Vec::new();
    let walked = watch_tree(&dir, &mut Vec::new(), true, &mut |d| {
        if seen.len() == 5 {
            return Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch));
        }
        seen.push(d.strip_prefix(&dir).unwrap().to_owned());
        Ok(())
    });
    assert!(walked.is_err_and(|e| matches!(e.kind, notify::ErrorKind::MaxFilesWatch)));
    seen.sort();
    assert_eq!(seen, ["", "a", "b", "c", "deep"].map(PathBuf::from));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn watch_tree_skips_a_child_that_fails_but_returns_a_root_failure() {
    let dir = std::env::temp_dir().join(format!("quay-watch-err-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for sub in ["bad/inner", "a", "b"] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let mut seen = Vec::new();
    watch_tree(&dir, &mut Vec::new(), true, &mut |d| {
        if d.ends_with("bad") {
            return Err(notify::Error::generic("gone"));
        }
        seen.push(d.strip_prefix(&dir).unwrap().to_owned());
        Ok(())
    })
    .unwrap();
    seen.sort();
    assert_eq!(seen, ["", "a", "b"].map(PathBuf::from));

    let root = watch_tree(&dir, &mut Vec::new(), true, &mut |_| {
        Err(notify::Error::generic("root"))
    });
    assert!(root.is_err());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn new_folders_are_watched_unless_git_ignores_them() {
    let dir = std::env::temp_dir().join(format!("quay-watch-live-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut init = git_cmd();
    init.arg("-C").arg(&dir).args(["init", "-q"]);
    assert!(init.status().unwrap().success());
    fs::write(dir.join(".gitignore"), "target/\n").unwrap();

    let inbox = std::sync::Arc::<std::sync::Mutex<Inbox>>::default();
    let skip = std::sync::Arc::<std::sync::Mutex<Vec<PathBuf>>>::default();
    let (watcher, partial) = start_watching(&dir, inbox.clone(), skip.clone()).unwrap();
    assert_eq!(partial, None);
    let wait = |until: &dyn Fn(&Inbox) -> bool| {
        for _ in 0..40 {
            if until(&inbox.lock().unwrap()) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    };

    // A build creates an ignored folder the skip list doesn't know yet, next to a real one.
    fs::create_dir_all(dir.join("target/debug")).unwrap();
    fs::create_dir_all(dir.join("new/nested")).unwrap();
    assert!(wait(&|i| i.new_dirs.iter().any(|d| d.ends_with("new"))));
    rewatch(&watcher, &dir, &inbox, &skip, false).unwrap();
    assert!(skip.lock().unwrap().contains(&dir.join("target")));
    inbox.lock().unwrap().pending = false;
    fs::write(dir.join("new/nested/f.txt"), "x").unwrap();
    assert!(wait(&|i| i.pending));

    // Events were lost: a rescan finds the folder whose event never arrived.
    fs::create_dir_all(dir.join("lost/deep")).unwrap();
    {
        let mut inbox = inbox.lock().unwrap();
        inbox.new_dirs.clear();
        inbox.rescan = true;
        inbox.pending = false;
    }
    rewatch(&watcher, &dir, &inbox, &skip, false).unwrap();
    assert!(!inbox.lock().unwrap().rescan);
    fs::write(dir.join("lost/deep/f.txt"), "x").unwrap();
    assert!(wait(&|i| i.pending));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_checkout_should_watch_a_new_dir_git_no_longer_ignores() {
    let dir = std::env::temp_dir().join(format!("quay-watch-unignored-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut init = git_cmd();
    init.arg("-C").arg(&dir).args(["init", "-q"]);
    assert!(init.status().unwrap().success());
    let (inbox, skip) = (Shared::default(), Shared::default());
    let (watches, _) = start_watching(&dir, Shared::clone(&inbox), Shared::clone(&skip)).unwrap();

    // `gen/` was ignored before a branch switch, and the list from then still has it.
    let generated = dir.join("gen");
    *skip.lock().unwrap() = vec![generated.clone()];
    fs::create_dir(&generated).unwrap();
    inbox.lock().unwrap().new_dirs = vec![generated.clone()];
    rewatch(&watches, &dir, &inbox, &skip, false).unwrap();
    assert!(watches.lock().unwrap().dirs.contains(&generated));
    assert!(!skip.lock().unwrap().contains(&generated));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_ignored_dir_deleted_and_made_again_wakes_but_stays_unwatched() {
    let dir = std::env::temp_dir().join(format!("quay-watch-rebuilt-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("target/debug")).unwrap();
    let mut init = git_cmd();
    init.arg("-C").arg(&dir).args(["init", "-q"]);
    assert!(init.status().unwrap().success());
    fs::write(dir.join(".gitignore"), "target/\n").unwrap();
    let (inbox, skip) = (Shared::default(), Shared::default());
    let (watches, _) = start_watching(&dir, Shared::clone(&inbox), Shared::clone(&skip)).unwrap();
    let before = watches.lock().unwrap().dirs.clone();
    let wait = |until: &dyn Fn(&Inbox) -> bool| {
        (0..40).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            until(&inbox.lock().unwrap())
        })
    };

    // `cargo clean`, then `cargo build`.
    fs::remove_dir_all(dir.join("target")).unwrap();
    assert!(wait(&|i| i.gone.iter().any(|d| d.ends_with("target"))));
    rewatch(&watches, &dir, &inbox, &skip, false).unwrap();
    fs::create_dir_all(dir.join("target/debug")).unwrap();
    assert!(wait(&|i| i.new_dirs.iter().any(|d| d.ends_with("target"))));
    rewatch(&watches, &dir, &inbox, &skip, false).unwrap();
    assert_eq!(watches.lock().unwrap().dirs, before);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_plain_folder_keeps_its_watches_once_its_budget_is_spent() {
    let dir = std::env::temp_dir().join(format!("quay-watch-plain-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("a")).unwrap();

    let inbox = std::sync::Arc::<std::sync::Mutex<Inbox>>::default();
    let skip = std::sync::Arc::<std::sync::Mutex<Vec<PathBuf>>>::default();
    let (watcher, partial) = start_watching(&dir, inbox.clone(), skip.clone()).unwrap();
    assert_eq!(partial, None);
    // a checkout has no cap at all
    assert!(watcher.lock().unwrap().cap.is_some());

    fs::create_dir_all(dir.join("b/c")).unwrap();
    {
        let mut watches = watcher.lock().unwrap();
        watches.cap = Some(watches.dirs.len() + 1);
    }
    inbox.lock().unwrap().new_dirs = vec![dir.join("b")];
    let Err(Unwatched::Limit(note)) = rewatch(&watcher, &dir, &inbox, &skip, false) else {
        panic!("expected a limit");
    };
    // our own cap, not the system's limit
    assert!(note.starts_with("Over "), "{note}");
    let watches = watcher.lock().unwrap();
    assert_eq!(Some(watches.dirs.len()), watches.cap);
    drop(watches);

    // what was watched before the cap still reports changes
    inbox.lock().unwrap().pending = false;
    fs::write(dir.join("a/f.txt"), "x").unwrap();
    let mut seen = false;
    for _ in 0..40 {
        seen = inbox.lock().unwrap().pending;
        if seen {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(seen);
    let _ = fs::remove_dir_all(&dir);
}

type Shared<T> = std::sync::Arc<std::sync::Mutex<T>>;

/// A fresh folder `name` under the temp dir holding `dirs`, and its watcher.
fn watched_folder(
    name: &str,
    dirs: &[&str],
) -> (
    PathBuf,
    Shared<Watches>,
    Shared<Inbox>,
    Shared<Vec<PathBuf>>,
) {
    let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for sub in dirs {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let (inbox, skip) = (Shared::default(), Shared::default());
    let (watches, partial) =
        start_watching(&dir, Shared::clone(&inbox), Shared::clone(&skip)).unwrap();
    assert_eq!(partial, None);
    (dir, watches, inbox, skip)
}

fn wait(inbox: &std::sync::Mutex<Inbox>, until: impl Fn(&Inbox) -> bool) -> bool {
    for _ in 0..40 {
        if until(&inbox.lock().unwrap()) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

fn arrived(name: &'static str) -> impl Fn(&Inbox) -> bool {
    move |i| i.new_dirs.iter().any(|d| d.ends_with(name))
}

#[test]
fn a_plain_folder_should_not_watch_what_its_nested_repos_ignore() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-nested", &[]);
    for sub in ["app/src", "app/dist/assets"] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let mut init = git_cmd();
    init.arg("-C").arg(dir.join("app")).args(["init", "-q"]);
    assert!(init.status().unwrap().success());
    fs::write(dir.join("app/.gitignore"), "dist/\nout/\n").unwrap();
    inbox.lock().unwrap().rescan = true;
    rewatch(&watches, &dir, &inbox, &skip, false).unwrap();
    let watched = |d: &str| watches.lock().unwrap().dirs.contains(&dir.join(d));
    assert!(watched("app/src"));
    assert!(!watched("app/dist") && !watched("app/dist/assets"));

    // A build makes another ignored folder: no watch, and its churn wakes nothing.
    fs::create_dir_all(dir.join("app/out/chunks")).unwrap();
    assert!(wait(&inbox, arrived("out")));
    rewatch(&watches, &dir, &inbox, &skip, false).unwrap();
    assert!(!watched("app/out"));
    assert!(skip.lock().unwrap().contains(&dir.join("app/out")));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_walk_cut_short_should_keep_what_it_did_not_reach_in_the_skip_list() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-cut", &["app/dist"]);
    let mut init = git_cmd();
    init.arg("-C").arg(dir.join("app")).args(["init", "-q"]);
    assert!(init.status().unwrap().success());
    fs::write(dir.join("app/.gitignore"), "dist/\n").unwrap();
    inbox.lock().unwrap().rescan = true;
    rewatch(&watches, &dir, &inbox, &skip, false).unwrap();
    assert!(skip.lock().unwrap().contains(&dir.join("app/dist")));

    // Room for the root alone: the walk stops before reaching `app`.
    watches.lock().unwrap().cap = Some(1);
    inbox.lock().unwrap().rescan = true;
    assert!(matches!(
        rewatch(&watches, &dir, &inbox, &skip, false),
        Err(Unwatched::Limit(_))
    ));
    assert!(skip.lock().unwrap().contains(&dir.join("app/dist")));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn deleted_and_renamed_folders_should_give_their_watches_back() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-refund", &["a"]);
    // room for one more folder
    watches.lock().unwrap().cap = Some(3);
    fs::create_dir(dir.join("b")).unwrap();
    assert!(wait(&inbox, arrived("b")));
    rewatch(&watches, &dir, &inbox, &skip, false).unwrap();

    // Renamed, it's the same folder.
    fs::rename(dir.join("b"), dir.join("c")).unwrap();
    assert!(wait(&inbox, arrived("c")));
    rewatch(&watches, &dir, &inbox, &skip, false).unwrap();

    // Deleted, its watch pays for the next one.
    fs::remove_dir(dir.join("c")).unwrap();
    fs::create_dir(dir.join("d")).unwrap();
    assert!(wait(&inbox, arrived("d")));
    rewatch(&watches, &dir, &inbox, &skip, false).unwrap();
    assert_eq!(
        watches.lock().unwrap().dirs,
        HashSet::from([dir.clone(), dir.join("a"), dir.join("d")])
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn moving_the_root_away_should_drop_its_watches() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-root-move", &["a"]);
    let moved = dir.with_extension("moved");
    let _ = fs::remove_dir_all(&moved);
    fs::create_dir(dir.join("a/live")).unwrap();
    assert!(wait(&inbox, arrived("live")));

    // Nothing watches the root's parent, so notify sees only the root's own move.
    fs::rename(&dir, &moved).unwrap();
    assert!(wait(&inbox, |i| i.gone.contains(&dir)));
    let lost = rewatch(&watches, &dir, &inbox, &skip, false);
    assert!(matches!(lost, Err(Unwatched::Root(_))), "{lost:?}");
    inbox.lock().unwrap().pending = false;
    fs::create_dir(moved.join("a/x")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!inbox.lock().unwrap().pending);
    let _ = fs::remove_dir_all(&moved);
}

#[test]
fn a_root_swapped_for_another_should_be_lost_then_watched_anew() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-swap", &["a"]);
    let (old, new) = (dir.with_extension("old"), dir.with_extension("new"));
    let _ = fs::remove_dir_all(&old);
    fs::create_dir_all(new.join("b")).unwrap();
    fs::rename(&dir, &old).unwrap();
    fs::rename(&new, &dir).unwrap();
    assert!(wait(&inbox, |i| i.gone.contains(&dir)));
    let lost = rewatch(&watches, &dir, &inbox, &skip, false);
    assert!(matches!(lost, Err(Unwatched::Root(_))), "{lost:?}");

    // The panel drops that watcher and starts one, with a fresh inbox, on what's there now.
    let (inbox, skip) = (Shared::default(), Shared::default());
    let (_watches, partial) = start_watching(&dir, Shared::clone(&inbox), skip).unwrap();
    assert_eq!(partial, None);
    fs::create_dir(dir.join("b/x")).unwrap();
    assert!(wait(&inbox, arrived("x")));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&old);
}

#[test]
fn a_retry_should_lose_a_root_deleted_unseen() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-unseen", &["a"]);
    fs::remove_dir_all(&dir).unwrap();
    assert!(wait(&inbox, |i| i.gone.contains(&dir)));
    // As if those events were lost: the root is still counted as watched.
    inbox.lock().unwrap().gone.clear();
    let lost = rewatch(&watches, &dir, &inbox, &skip, true);
    assert!(matches!(lost, Err(Unwatched::Root(_))), "{lost:?}");
}

#[test]
fn a_rescan_should_drop_the_watches_over_the_cap() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-rescan", &["a", "b"]);
    watches.lock().unwrap().cap = Some(2);
    inbox.lock().unwrap().rescan = true;
    let Err(Unwatched::Limit(note)) = rewatch(&watches, &dir, &inbox, &skip, false) else {
        panic!("expected a limit");
    };
    assert!(note.starts_with("Over 2 "), "{note}");
    let dirs = watches.lock().unwrap().dirs.clone();
    assert_eq!(dirs.len(), 2);
    let (kept, dropped) = if dirs.contains(&dir.join("a")) {
        (dir.join("a"), dir.join("b"))
    } else {
        (dir.join("b"), dir.join("a"))
    };

    // One inotify queue: once the kept folder's event is in, the dropped one's would be too.
    fs::create_dir(dropped.join("x")).unwrap();
    fs::create_dir(kept.join("x")).unwrap();
    assert!(wait(&inbox, |i| i
        .new_dirs
        .iter()
        .any(|d| d.starts_with(&kept))));
    let new_dirs = inbox.lock().unwrap().new_dirs.clone();
    assert!(!new_dirs.iter().any(|d| d.starts_with(&dropped)));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_rescan_should_keep_watching_a_folder_renamed_while_events_were_lost() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-lost-rename", &["a"]);
    let queue: usize = fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    {
        // Holding the inbox stalls notify's thread, so the kernel drops what doesn't fit,
        // the rename included. Each write queues three events.
        let _stalled = inbox.lock().unwrap();
        for _ in 0..queue / 2 {
            fs::write(dir.join("churn"), "x").unwrap();
        }
        fs::rename(dir.join("a"), dir.join("b")).unwrap();
    }
    assert!(wait(&inbox, |i| i.rescan));
    assert!(inbox.lock().unwrap().gone.is_empty());
    rewatch(&watches, &dir, &inbox, &skip, false).unwrap();
    fs::create_dir(dir.join("b/x")).unwrap();
    assert!(wait(&inbox, arrived("x")));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_full_walk_should_watch_the_root_whatever_its_name_and_fail_without_it() {
    let (base, ..) = watched_folder("quay-watch-root", &["target"]);
    let dir = base.join("target");
    let (inbox, skip) = (Shared::default(), Shared::default());
    let (watches, _) = start_watching(&dir, Shared::clone(&inbox), Shared::clone(&skip)).unwrap();
    inbox.lock().unwrap().rescan = true;
    assert_eq!(rewatch(&watches, &dir, &inbox, &skip, false), Ok(true));
    assert!(watches.lock().unwrap().dirs.contains(&dir));

    fs::remove_dir_all(&dir).unwrap();
    inbox.lock().unwrap().rescan = true;
    let lost = rewatch(&watches, &dir, &inbox, &skip, false);
    assert!(matches!(lost, Err(Unwatched::Root(_))), "{lost:?}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn a_retry_should_watch_the_folders_a_spent_cap_left_out() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-retry", &["a"]);
    watches.lock().unwrap().cap = Some(2);
    fs::create_dir(dir.join("b")).unwrap();
    assert!(wait(&inbox, arrived("b")));
    assert!(matches!(
        rewatch(&watches, &dir, &inbox, &skip, false),
        Err(Unwatched::Limit(_))
    ));

    fs::remove_dir(dir.join("a")).unwrap();
    assert!(wait(&inbox, |i| i.gone.iter().any(|p| p.ends_with("a"))));
    // Nothing new arrived, so only a retry finds `b`.
    assert_eq!(rewatch(&watches, &dir, &inbox, &skip, false), Ok(false));
    assert!(!watches.lock().unwrap().dirs.contains(&dir.join("b")));
    rewatch(&watches, &dir, &inbox, &skip, true).unwrap();
    fs::create_dir(dir.join("b/x")).unwrap();
    assert!(wait(&inbox, arrived("x")));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn git_dirs_a_limit_left_out_should_be_retried_by_a_full_walk() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-git-dirs", &[]);
    let git_dir = dir.with_extension("git");
    let _ = fs::remove_dir_all(&git_dir);
    // As if the limit hit on a linked worktree's git dir outside it at the start.
    watches
        .lock()
        .unwrap()
        .git_dirs
        .push((git_dir.clone(), notify::RecursiveMode::NonRecursive));
    fs::create_dir(dir.join("a")).unwrap();
    assert!(wait(&inbox, arrived("a")));
    assert!(matches!(
        rewatch(&watches, &dir, &inbox, &skip, false),
        Err(Unwatched::Limit(_))
    ));
    // Missing for now, which isn't a limit: it stays pending all the same.
    assert!(matches!(
        rewatch(&watches, &dir, &inbox, &skip, true),
        Err(Unwatched::Limit(_))
    ));

    fs::create_dir(&git_dir).unwrap();
    assert_eq!(rewatch(&watches, &dir, &inbox, &skip, true), Ok(true));
    fs::create_dir(git_dir.join("refs")).unwrap();
    assert!(wait(&inbox, arrived("refs")));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&git_dir);
}

#[test]
fn rewatch_should_tell_when_the_whole_tree_is_watched_again() {
    let (dir, watches, inbox, skip) = watched_folder("quay-watch-whole", &["a"]);
    watches.lock().unwrap().cap = Some(2);
    fs::create_dir(dir.join("b")).unwrap();
    assert!(wait(&inbox, arrived("b")));
    assert!(matches!(
        rewatch(&watches, &dir, &inbox, &skip, false),
        Err(Unwatched::Limit(_))
    ));

    // Watching a new folder says nothing about the ones left out.
    watches.lock().unwrap().cap = Some(10);
    fs::create_dir(dir.join("c")).unwrap();
    assert!(wait(&inbox, arrived("c")));
    assert_eq!(rewatch(&watches, &dir, &inbox, &skip, false), Ok(false));
    inbox.lock().unwrap().rescan = true;
    assert_eq!(rewatch(&watches, &dir, &inbox, &skip, false), Ok(true));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn status_pairs_map_to_a_kind_and_the_stronger_side_wins() {
    let out = "?? a\0A  b\0 M c\0M  d\0R  e\0old\0 D f\0UU g\0MM h\0AM i\0AD j\0";
    let (_, changes) = parse_status(out);
    let got: Vec<_> = changes.iter().map(|c| (c.status, c.kind)).collect();
    assert_eq!(
        got,
        [
            ('?', Kind::Untracked),
            ('A', Kind::Added),
            ('M', Kind::Modified),
            ('M', Kind::Staged),
            ('R', Kind::Renamed),
            ('D', Kind::Deleted),
            ('U', Kind::Conflict),
            ('M', Kind::Modified),
            ('M', Kind::Modified),
            ('D', Kind::Deleted),
        ]
    );
}

#[test]
fn folders_take_the_strongest_change_below_them() {
    let change = |status, kind, path: &str| Change {
        status,
        kind,
        path: path.into(),
        index: ' ',
        worktree: status,
        from: None,
        stat: [None; 2],
    };
    let marks = marks(&[
        change('?', Kind::Untracked, "src/new.rs"),
        change('M', Kind::Staged, "src/ports.rs"),
        change('M', Kind::Modified, "src/files/main.rs"),
        change('D', Kind::Deleted, "docs/old/a.md"),
        change('?', Kind::Untracked, "top.txt"),
    ]);
    let kind = |id: &str| marks.get(id).copied();
    assert_eq!(kind("src"), Some(Kind::Modified));
    assert_eq!(kind("src/files"), Some(Kind::Modified));
    assert_eq!(kind("src/new.rs"), Some(Kind::Untracked));
    assert_eq!(kind("docs"), Some(Kind::Deleted));
    assert_eq!(kind("docs/old"), Some(Kind::Deleted));
    assert_eq!(kind("top.txt"), Some(Kind::Untracked));
    assert_eq!(kind("target"), None);
}

#[test]
fn kinds_rank_conflict_over_deleted_over_modified_over_staged_over_renamed_over_added_over_untracked()
 {
    use Kind::*;
    let ranked = [
        Conflict, Deleted, Modified, Staged, Renamed, Added, Untracked,
    ];
    assert!(ranked.windows(2).all(|w| w[0] > w[1]));
}

#[test]
fn limit_note_should_blame_the_system_only_when_our_cap_is_not_spent() {
    assert!(limit_note(Some(8)).starts_with("Over 8 "));
    assert!(limit_note(None).contains("max_user_watches"));
}

#[test]
fn a_new_symlink_to_a_dir_should_not_be_walked_for_watches() {
    let dir = std::env::temp_dir().join(format!("quay-watch-link-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("real")).unwrap();
    std::os::unix::fs::symlink("/", dir.join("root-link")).unwrap();
    let created = notify::EventKind::Create(notify::event::CreateKind::Any);
    let inbox = std::sync::Arc::default();
    for name in ["real", "root-link"] {
        let path = dir.join(name);
        on_event(
            event(created, path.to_str().unwrap()),
            &dir,
            &std::sync::Mutex::new(Vec::new()),
            &inbox,
        );
    }
    assert_eq!(inbox.lock().unwrap().new_dirs, [dir.join("real")]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn parse_status_should_keep_both_sides_and_the_renamed_path() {
    let (_, changes) = parse_status("## main\0MM a.rs\0R  new.rs\0old.rs\0?? c.rs\0UU d.rs\0");
    let sides: Vec<_> = changes
        .iter()
        .map(|c| (c.index, c.worktree, c.staged(), c.unstaged()))
        .collect();
    assert_eq!(
        sides,
        [
            ('M', 'M', true, true),
            ('R', ' ', true, false),
            ('?', '?', false, true),
            ('U', 'U', false, true),
        ]
    );
    assert_eq!(changes[1].from.as_deref(), Some("old.rs"));
    assert_eq!(changes[0].side(true), ('M', Kind::Staged));
    assert_eq!(changes[0].side(false), ('M', Kind::Modified));
}

#[test]
fn parse_numstat_should_read_renames_and_skip_binaries() {
    let stats = parse_numstat("3\t1\ta.rs\0-\t-\tlogo.png\x0010\t0\t\0old.rs\0new.rs\0");
    assert_eq!(stats.get("a.rs"), Some(&(3, 1)));
    assert_eq!(stats.get("new.rs"), Some(&(10, 0)));
    assert_eq!(stats.len(), 2);
}

#[test]
fn parse_pull_request_should_keep_only_open_ones() {
    let open = r#"{"number":45,"url":"https://x/pull/45","state":"OPEN"}"#;
    assert_eq!(
        parse_pull_request(open),
        Some((45, "https://x/pull/45".into()))
    );
    assert_eq!(parse_pull_request(&open.replace("OPEN", "MERGED")), None);
    assert_eq!(parse_pull_request("not json"), None);
}

#[test]
fn source_control_round_trip_should_stage_unstage_discard_and_commit() {
    let dir = std::env::temp_dir().join(format!("quay-sc-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let run = |args: &[&str]| {
        let ok = git_cmd()
            .arg("-C")
            .arg(&dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "{args:?}");
    };
    run(&["init", "-q"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "user.email", "t@t"]);
    let loc = Location {
        host: Host::Local,
        path: dir.clone(),
    };
    let change = |path: &str| {
        snapshot(&loc, false)
            .unwrap()
            .changes
            .into_iter()
            .find(|c| c.path == path)
    };

    fs::write(dir.join("a.txt"), "one\n").unwrap();
    stage(&loc, &["a.txt".into()]).unwrap();
    assert!(change("a.txt").unwrap().staged());
    unstage(&loc, &["a.txt".into()]).unwrap();
    assert_eq!(change("a.txt").unwrap().kind, Kind::Untracked);
    let patch = diff(&loc, &change("a.txt").unwrap(), false).unwrap();
    assert!(patch.contains("+one"), "{patch}");

    stage(&loc, &[]).unwrap();
    assert!(commit(&loc, "   ").is_err());
    commit(&loc, "first").unwrap();
    assert!(change("a.txt").is_none());

    fs::write(dir.join("a.txt"), "two\n").unwrap();
    stage(&loc, &["a.txt".into()]).unwrap();
    fs::write(dir.join("a.txt"), "three\n").unwrap();
    let both = change("a.txt").unwrap();
    assert_eq!((both.index, both.worktree), ('M', 'M'));
    assert_eq!(both.stat, [Some((1, 1)), Some((1, 1))]);
    assert!(diff(&loc, &both, true).unwrap().contains("+two"));
    assert!(diff(&loc, &both, false).unwrap().contains("+three"));

    discard(&loc, "a.txt", false).unwrap();
    assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "two\n");
    fs::write(dir.join("new.txt"), "x").unwrap();
    discard(&loc, "new.txt", true).unwrap();
    assert!(!dir.join("new.txt").exists());

    run(&["checkout", "-q", "--detach"]);
    let detached = snapshot(&loc, false).unwrap();
    assert_eq!(detached.branch, None);
    assert!(detached.detached.is_some_and(|sha| sha.len() >= 7));

    let _ = fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn hovering_a_change_row_shows_its_actions(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (window, panel) = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(320.), px(480.)),
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    let mut panel = FilesPanel::new(window, cx);
                    panel.state = Load::Loaded;
                    panel.source_control = true;
                    panel.changes = parse_status("## main\0 M a.rs\0?? b.rs\0").1;
                    panel.selected = Some((false, "a.rs".into()));
                    panel
                })
            },
        )
        .unwrap()
    });
    let shown =
        |window: &Window, id: &'static str| window.try_find(id).is_some_and(|e| e.visible());
    let open = |source_control: bool, cx: &mut TestAppContext| {
        panel.update(cx, |panel, cx| {
            panel.source_control = source_control;
            cx.notify();
        })
    };

    let (row_a, row_b) = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(shown(window, "stage:a.rs"));
            assert!(!shown(window, "stage:b.rs"));
            // b.rs is the row under the selected a.rs: rows are 1.625rem tall, 1px apart.
            let a = window.find("stage:a.rs").bounds().center();
            (a, point(a.x, a.y + px(27.)))
        })
        .unwrap();

    // The list opens under a pointer resting where b.rs lands.
    open(false, cx);
    cx.update_window(window, |_, window, cx| {
        window.simulate_mouse_move(row_b, cx)
    })
    .unwrap();
    open(true, cx);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
        assert!(shown(window, "stage:b.rs"));
    })
    .unwrap();

    cx.update_window(window, |_, window, cx| {
        window.simulate_mouse_move(row_a, cx);
        window.render_frame(cx);
        assert!(!shown(window, "stage:b.rs"));
        window.simulate_mouse_move(row_b, cx);
        window.render_frame(cx);
        assert!(shown(window, "stage:b.rs"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_round_should_reread_opened_ignored_folders_even_when_git_saw_no_change(
    cx: &mut TestAppContext,
) {
    let dir = std::env::temp_dir().join(format!("quay-ignored-reread-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for sub in ["build/x/deep", "build/y"] {
        fs::create_dir_all(dir.join(sub)).unwrap();
    }
    cx.update(gpui_kit::init);
    let (_, panel) = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            cx.new(|cx| {
                let mut panel = FilesPanel::new(window, cx);
                panel.worktree = Location {
                    host: Host::Local,
                    path: dir.clone(),
                };
                panel.state = Load::Loaded;
                panel.show_ignored = true;
                panel.ignored_dirs = vec!["build".into()];
                for id in ["build", "build/x"] {
                    panel.expanded.insert(id.into());
                    panel.load_ignored_dir(id.into(), cx);
                }
                panel
            })
        })
        .unwrap()
    });
    cx.run_until_parked();
    let round = |cx: &mut TestAppContext| {
        panel.update(cx, |panel, cx| {
            let unchanged = Snapshot {
                git: true,
                branch: None,
                detached: None,
                files: Vec::new(),
                ignored_files: Vec::new(),
                ignored_dirs: vec!["build".into()],
                changes: Vec::new(),
                skip: Vec::new(),
            };
            panel.apply(Ok(unchanged), cx);
        });
        cx.run_until_parked();
    };
    let listed = |id: &str, cx: &mut TestAppContext| {
        panel.read_with(cx, |panel, _| {
            panel.ignored_children.get(id).map(|e| e.dirs.clone())
        })
    };
    let open = |id: &str, cx: &mut TestAppContext| {
        panel.read_with(cx, |panel, _| panel.expanded.contains(id))
    };
    assert_eq!(
        listed("build", cx),
        Some(vec!["build/x".into(), "build/y".into()])
    );

    fs::remove_dir_all(dir.join("build/y")).unwrap();
    round(cx);
    assert_eq!(listed("build", cx), Some(vec!["build/x".into()]));

    // `rm -rf build && mkdir -p build/z`: new children, and the old ones forgotten.
    fs::remove_dir_all(dir.join("build")).unwrap();
    fs::create_dir_all(dir.join("build/z")).unwrap();
    round(cx);
    assert_eq!(listed("build", cx), Some(vec!["build/z".into()]));
    assert_eq!(listed("build/x", cx), None);
    assert!(!open("build/x", cx));

    fs::remove_dir_all(dir.join("build")).unwrap();
    round(cx);
    assert_eq!(listed("build", cx), None);
    assert!(!open("build", cx));
    let _ = fs::remove_dir_all(&dir);
}
