use super::{
    Host, Load, Location, LocationState, Worktree, WorktreeStatus, first_selection, location_status,
};
use std::collections::HashMap;

fn worktree(path: &str) -> Worktree {
    Worktree {
        path: path.into(),
        branch: None,
        head: String::new(),
    }
}

fn state(worktrees: Load) -> LocationState {
    LocationState {
        worktrees,
        ..LocationState::new(Location {
            host: Host::Ssh("box".into()),
            path: "~/repo".into(),
        })
    }
}

#[test]
fn first_selection_should_take_the_first_worktree_when_the_location_is_listed_canonically() {
    let location = Location {
        host: Host::Ssh("box".into()),
        path: "~/repo".into(),
    };
    let listed = Ok(vec![worktree("/home/u/repo"), worktree("/home/u/repo-wt")]);
    assert_eq!(
        first_selection(&location, &listed).map(|l| l.path),
        Some("/home/u/repo".into())
    );
}

#[test]
fn first_selection_should_take_a_local_folder_that_isnt_a_checkout() {
    let location = Location {
        host: Host::Local,
        path: "/home/u".into(),
    };
    assert_eq!(
        first_selection(&location, &Err("not a git repository".into())),
        Some(location)
    );
}

#[test]
fn first_selection_should_skip_an_unreachable_host() {
    let location = Location {
        host: Host::Ssh("box".into()),
        path: "/srv".into(),
    };
    assert_eq!(first_selection(&location, &Err("timeout".into())), None);
}

#[test]
fn location_should_be_selectable_when_its_listing_failed() {
    assert!(state(Load::Failed("down".into())).selectable(false, 0));
}

fn failed_after(known: Vec<Worktree>) -> LocationState {
    LocationState {
        known,
        ..state(Load::Failed("down".into()))
    }
}

#[test]
fn rows_should_keep_the_last_listing_when_a_reload_failed() {
    let failed = failed_after(vec![worktree("/home/u/repo")]);
    assert_eq!(failed.rows().len(), 1);
}

#[test]
fn location_should_not_be_selectable_after_a_failed_reload_when_a_known_row_is_the_location() {
    assert!(!failed_after(vec![worktree("~/repo")]).selectable(true, 2));
}

#[test]
fn location_should_stay_selectable_after_a_failed_reload_only_while_selected_or_with_tabs() {
    let failed = failed_after(vec![worktree("/home/u/repo")]);
    assert!(
        failed.selectable(false, 2) && failed.selectable(true, 0) && !failed.selectable(false, 0)
    );
}

#[test]
fn location_should_stay_selectable_while_it_has_tabs_after_listing_other_paths() {
    let listed = state(Load::Loaded(vec![worktree("/home/u/repo")]));
    assert!(listed.selectable(false, 2) && !listed.selectable(false, 0));
}

#[test]
fn location_should_not_be_selectable_when_a_worktree_row_is_the_location() {
    let listed = state(Load::Loaded(vec![worktree("~/repo")]));
    assert!(!listed.selectable(true, 2));
}

#[test]
fn location_status_should_count_a_location_that_is_its_own_main_worktree_once() {
    let at = |path: &str| Location {
        host: Host::Local,
        path: path.into(),
    };
    let tabs = |tabs| WorktreeStatus {
        tabs,
        ..WorktreeStatus::default()
    };

    let status = HashMap::from([
        (at("/repo"), tabs(2)),
        (at("/repo-wt"), tabs(1)),
        (at("/other"), tabs(5)),
    ]);
    let listed = [worktree("/repo"), worktree("/repo-wt")];
    let total: usize = location_status(&status, &at("/repo"), &listed)
        .map(|s| s.tabs)
        .sum();
    assert_eq!(total, 3);
}
