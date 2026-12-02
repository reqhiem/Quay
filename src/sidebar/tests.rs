use super::avatar::{AVATAR_SLOTS, color, letter};
use super::state::first_selection;
use super::{
    Host, Load, Location, LocationState, Selection, Worktree, WorktreeStatus, location_status,
    start_selection,
};
use crate::theme::palette;
use std::collections::HashMap;

fn worktree(path: &str) -> Worktree {
    Worktree {
        path: path.into(),
        branch: None,
        head: String::new(),
    }
}

fn failed() -> Load {
    Load::Failed {
        error: "down".into(),
        ssh: true,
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
    assert!(state(failed()).selectable(false, 0));
}

fn failed_after(known: Vec<Worktree>) -> LocationState {
    LocationState {
        known,
        ..state(failed())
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

#[test]
fn letter_should_uppercase_the_first_character() {
    assert_eq!(letter("quay"), 'Q');
}

#[test]
fn letter_should_skip_leading_punctuation() {
    assert_eq!(letter("._-my-app"), 'M');
}

#[test]
fn letter_should_handle_non_ascii() {
    assert_eq!(letter("épure"), 'É');
    assert_eq!(letter("日本語メモ"), '日');
    assert_eq!(letter("2026-notes"), '2');
    assert_eq!(letter("_scratch"), 'S');
}

#[test]
fn letter_should_fall_back_when_no_alphanumeric() {
    assert_eq!(letter("..."), '#');
    assert_eq!(letter(""), '#');
}

#[test]
fn color_should_be_stable_across_runs() {
    assert_eq!(color("a"), palette().ansi[4]);
    assert_eq!(color("quay"), color("quay"));
}

#[test]
fn color_should_use_only_avatar_slots() {
    let allowed: Vec<u32> = AVATAR_SLOTS.iter().map(|&s| palette().ansi[s]).collect();
    for name in ["quay", "api", "web", "docs", "infra", "mobile", "cli", "ui"] {
        assert!(allowed.contains(&color(name)));
    }
}

#[test]
fn color_should_differ_between_most_names() {
    let names = ["quay", "api", "web", "docs", "infra", "mobile", "cli", "ui"];
    let distinct: std::collections::HashSet<_> = names.iter().map(|n| color(n)).collect();
    assert!(distinct.len() >= 3);
}

#[test]
fn first_selection_should_take_a_remote_folder_that_isnt_a_checkout() {
    let location = Location {
        host: Host::Ssh("box".into()),
        path: "~/notes".into(),
    };
    assert_eq!(first_selection(&location, &Ok(Vec::new())), Some(location));
}

fn saved(host: Host) -> (Location, Selection) {
    let location = Location {
        host: host.clone(),
        path: "/repo".into(),
    };
    let worktree = Location {
        host,
        path: "/repo-wt".into(),
    };
    (location.clone(), Selection { location, worktree })
}

#[test]
fn start_selection_should_restore_the_saved_worktree_once_listed() {
    let (location, saved) = saved(Host::Local);
    let listed = Ok(vec![worktree("/repo"), worktree("/repo-wt")]);
    assert_eq!(
        start_selection(Some(&saved), &location, &listed),
        Some(saved.worktree)
    );
}

#[test]
fn start_selection_should_fall_back_when_the_saved_worktree_is_gone() {
    let (location, saved) = saved(Host::Local);
    let listed = Ok(vec![worktree("/repo")]);
    assert_eq!(
        start_selection(Some(&saved), &location, &listed).map(|l| l.path),
        Some("/repo".into())
    );
}

#[test]
fn start_selection_should_keep_the_saved_worktree_while_its_host_is_unreachable() {
    let (location, saved) = saved(Host::Ssh("box".into()));
    assert_eq!(
        start_selection(Some(&saved), &location, &Err("timeout".into())),
        Some(saved.worktree)
    );
}

#[test]
fn start_selection_should_ignore_a_selection_saved_for_another_location() {
    let (_, saved) = saved(Host::Local);
    let other = Location {
        host: Host::Local,
        path: "/other".into(),
    };
    let listed = Ok(vec![worktree("/other"), worktree("/repo-wt")]);
    assert_eq!(start_selection(Some(&saved), &other, &listed), Some(other));
}

#[test]
fn start_selection_should_take_the_first_listing_without_a_saved_selection() {
    let (location, _) = saved(Host::Local);
    let listed = Ok(vec![worktree("/repo"), worktree("/repo-wt")]);
    assert_eq!(start_selection(None, &location, &listed), Some(location));
}

#[test]
fn start_selection_should_fall_back_to_a_local_location_that_cant_be_listed() {
    let (location, saved) = saved(Host::Local);
    assert_eq!(
        start_selection(Some(&saved), &location, &Err("gone".into())),
        Some(location)
    );
}
