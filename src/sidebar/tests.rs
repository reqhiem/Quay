use super::avatar::{AVATAR_SLOTS, color, letter};
use super::host::{self, HostStatus, INTERVAL, Shown};
use super::remove::{Confirmed, LocationDialog, RemoveDialog};
use super::state::{first_selection, reorder};
use super::{
    Host, Load, Location, LocationState, ProjectState, Selection, Worktree, WorktreeStatus,
    clicked_selection, connected, due_hosts, listing_selects, location_status, start_selection,
};
use crate::theme::palette;
use crate::worktree::{SshError, SshFailure};
use gpui_kit::{AppContext as _, TestAppContext, WindowOptions};
use std::cell::Cell;
use std::collections::HashMap;
use std::io;
use std::rc::Rc;
use std::time::{Duration, Instant};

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

fn ssh_error(failure: SshFailure, message: &str) -> SshError {
    SshError {
        failure,
        message: message.into(),
    }
}

fn unreachable() -> Result<(), SshError> {
    Err(ssh_error(
        SshFailure::Unreachable,
        "ssh: connect to host box port 22: Connection timed out",
    ))
}

#[test]
fn failed_probe_should_show_unreachable_with_ssh_last_words() {
    let (mut status, start) = (HostStatus::default(), Instant::now());
    assert!(status.start(start, false));
    assert_eq!(status.shown(), Shown::Checking);
    status.finish(unreachable(), start + Duration::from_secs(10));
    assert_eq!(status.shown(), Shown::Failed(SshFailure::Unreachable));
    let (title, detail, words) = status.describe("box", start + Duration::from_secs(22));
    assert_eq!(title, "Unreachable · box");
    assert_eq!(detail, "Last check 12 s ago · click to check now");
    assert_eq!(
        words.as_deref(),
        Some("ssh: connect to host box port 22: Connection timed out")
    );
}

#[test]
fn probe_that_answers_after_a_failure_should_show_connected() {
    let (mut status, start) = (HostStatus::default(), Instant::now());
    status.record(unreachable(), start);
    status.start(start + INTERVAL, false);
    // A background re-check keeps the last answer on screen.
    assert_eq!(status.shown(), Shown::Failed(SshFailure::Unreachable));
    assert!(status.finish(Ok(()), start + INTERVAL));
    assert_eq!(status.shown(), Shown::Connected);
    // Only the first answer after the failure lists the unreached locations again.
    assert!(!status.record(Ok(()), start + INTERVAL));
    assert_eq!(
        status.describe("box", start + INTERVAL).0,
        "Connected · box"
    );
}

#[test]
fn click_during_a_background_probe_should_show_checking_without_a_second_probe() {
    let (mut status, start) = (HostStatus::default(), Instant::now());
    status.record(Ok(()), start);
    assert!(status.start(start, false));
    assert!(!status.start(start, true));
    assert_eq!(status.shown(), Shown::Checking);
}

#[test]
fn host_should_be_due_after_the_interval_unless_a_probe_runs() {
    let (mut status, start) = (HostStatus::default(), Instant::now());
    assert!(status.due(start));
    status.record(Ok(()), start);
    assert!(!status.due(start + INTERVAL - Duration::from_secs(1)));
    assert!(status.due(start + INTERVAL));
    status.start(start + INTERVAL, false);
    assert!(!status.due(start + INTERVAL * 2));
}

#[test]
fn host_key_failure_should_say_how_to_confirm_it() {
    let mut status = HostStatus::default();
    let message = "No ED25519 host key is known for box.\nHost key verification failed.";
    status.record(Err(ssh_error(SshFailure::HostKey, message)), Instant::now());
    let (title, detail, words) = status.describe("box", Instant::now());
    assert_eq!(title, "Host key not confirmed · box");
    assert_eq!(detail, "Run ssh box in a terminal to confirm it.");
    assert_eq!(words.as_deref(), Some("Host key verification failed."));
}

#[test]
fn listing_that_failed_after_ssh_ran_should_say_nothing_about_the_host() {
    let git: io::Result<()> = Err(io::Error::other("fatal: not a git repository"));
    assert!(host::evidence(&git).is_none());
    let ssh: io::Result<()> = Err(io::Error::other(ssh_error(SshFailure::AuthFailed, "")));
    assert!(matches!(
        host::evidence(&ssh),
        Some(Err(SshError {
            failure: SshFailure::AuthFailed,
            ..
        }))
    ));
    assert!(matches!(host::evidence(&Ok(())), Some(Ok(()))));
}

#[test]
fn ssh_hosts_should_be_distinct_in_location_order_and_none_for_local() {
    let at = |host: Host| {
        LocationState::new(Location {
            host,
            path: "/r".into(),
        })
    };
    let project = |locations| ProjectState {
        id: 0,
        name: "app".into(),
        expanded: true,
        locations,
        aliases: Vec::new(),
    };
    let ssh = |dest: &str| Host::Ssh(dest.into());
    let mixed = project(vec![
        at(ssh("staging")),
        at(Host::Local),
        at(ssh("prod")),
        at(ssh("staging")),
    ]);
    assert_eq!(mixed.ssh_hosts(), ["staging", "prod"]);
    assert!(project(vec![at(Host::Local)]).ssh_hosts().is_empty());
}

fn project_on(hosts: &[&str], expanded: bool) -> ProjectState {
    ProjectState {
        id: 0,
        name: "app".into(),
        expanded,
        locations: hosts
            .iter()
            .map(|dest| {
                LocationState::new(Location {
                    host: Host::Ssh((*dest).into()),
                    path: "/r".into(),
                })
            })
            .collect(),
        aliases: Vec::new(),
    }
}

fn statuses(failing: &str, answering: &str) -> HashMap<String, HostStatus> {
    let (mut down, mut up) = (HostStatus::default(), HostStatus::default());
    down.record(unreachable(), Instant::now());
    up.record(Ok(()), Instant::now());
    HashMap::from([(failing.into(), down), (answering.into(), up)])
}

#[test]
fn shown_hosts_should_be_none_on_an_expanded_project() {
    let hosts = statuses("staging", "prod");
    assert!(
        project_on(&["staging", "prod"], true)
            .shown_hosts(&hosts)
            .is_empty()
    );
}

#[test]
fn shown_hosts_should_be_only_the_failing_ones_on_a_collapsed_project() {
    let hosts = statuses("staging", "prod");
    let project = project_on(&["prod", "staging", "dev"], false);
    assert_eq!(project.shown_hosts(&hosts), ["staging"]);
}

#[test]
fn shown_hosts_should_keep_a_failing_host_while_a_click_rechecks_it() {
    let mut hosts = statuses("staging", "prod");
    if let Some(status) = hosts.get_mut("staging") {
        status.start(Instant::now(), true);
    }
    let project = project_on(&["staging"], false);
    assert_eq!(project.shown_hosts(&hosts), ["staging"]);
}

#[test]
fn host_of_should_give_a_local_card_no_status() {
    let hosts = statuses("staging", "prod");
    assert!(host::of(&hosts, &Host::Local).is_none());
}

#[test]
fn host_of_should_give_an_ssh_card_its_host_status() {
    let hosts = statuses("staging", "prod");
    let staging = Host::Ssh("staging".into());
    let shown = host::of(&hosts, &staging).map(|(dest, status)| (dest, status.shown()));
    assert_eq!(
        shown,
        Some(("staging", Shown::Failed(SshFailure::Unreachable)))
    );
}

fn ssh_at(dest: &str, path: &str) -> Location {
    Location {
        host: Host::Ssh(dest.into()),
        path: path.into(),
    }
}

fn on(dest: &str, path: &str, worktrees: Load) -> LocationState {
    LocationState {
        worktrees,
        ..LocationState::new(ssh_at(dest, path))
    }
}

fn one_project(locations: Vec<LocationState>) -> Vec<ProjectState> {
    vec![ProjectState {
        id: 0,
        name: "app".into(),
        expanded: true,
        locations,
        aliases: Vec::new(),
    }]
}

#[test]
fn at_start_should_list_a_local_location() {
    let local = Location {
        host: Host::Local,
        path: "/repo".into(),
    };
    assert!(LocationState::at_start(local, None).opened());
}

#[test]
fn at_start_should_list_the_saved_selections_ssh_location() {
    let location = ssh_at("box", "/repo");
    let saved = Selection {
        location: location.clone(),
        worktree: location.clone(),
    };
    assert!(LocationState::at_start(location, Some(&saved)).opened());
}

#[test]
fn at_start_should_leave_other_ssh_locations_unopened() {
    let saved = Selection {
        location: ssh_at("box", "/other"),
        worktree: ssh_at("box", "/other"),
    };
    let state = LocationState::at_start(ssh_at("box", "/repo"), Some(&saved));
    assert!(matches!(state.worktrees, Load::Unopened));
}

#[test]
fn open_should_list_an_unopened_location_once() {
    let mut state = on("box", "/repo", Load::Unopened);
    let first = state.open();
    let listing = matches!(state.worktrees, Load::Loading);
    assert_eq!((first, listing, state.open()), (true, true, false));
}

#[test]
fn due_hosts_should_skip_a_host_with_no_opened_location() {
    let projects = one_project(vec![
        on("staging", "/a", Load::Unopened),
        on("prod", "/a", Load::Loaded(Vec::new())),
    ]);
    assert_eq!(
        due_hosts(&projects, &HashMap::new(), Instant::now()),
        ["prod"]
    );
}

#[test]
fn due_hosts_should_probe_a_host_once_one_of_its_locations_is_opened() {
    let projects = one_project(vec![
        on("staging", "/a", Load::Unopened),
        on("staging", "/b", failed()),
    ]);
    assert_eq!(
        due_hosts(&projects, &HashMap::new(), Instant::now()),
        ["staging"]
    );
}

#[test]
fn due_hosts_should_skip_a_host_still_being_listed() {
    let projects = one_project(vec![
        on("staging", "/a", Load::Loaded(Vec::new())),
        on("staging", "/b", Load::Loading),
    ]);
    assert!(due_hosts(&projects, &HashMap::new(), Instant::now()).is_empty());
}

#[test]
fn connected_should_need_an_opened_location_on_the_host() {
    let unopened = one_project(vec![on("staging", "/a", Load::Unopened)]);
    let sibling = one_project(vec![
        on("staging", "/a", Load::Unopened),
        on("staging", "/b", Load::Loading),
    ]);
    assert_eq!(
        (
            connected(&unopened, "staging"),
            connected(&sibling, "staging")
        ),
        (false, true)
    );
}

#[test]
fn clicked_selection_should_select_the_clicked_location_once_listed() {
    let location = ssh_at("box", "~/repo");
    let listed = Ok(vec![worktree("/home/u/repo"), worktree("/home/u/repo-wt")]);
    assert_eq!(
        clicked_selection(Some(&location), &location, &listed),
        Some(Some(ssh_at("box", "/home/u/repo")))
    );
}

#[test]
fn clicked_selection_should_leave_the_selection_to_another_pick() {
    let location = ssh_at("box", "~/repo");
    let listed = Ok(vec![worktree("/home/u/repo")]);
    assert_eq!(clicked_selection(None, &location, &listed), None);
}

#[test]
fn clicked_selection_should_select_nothing_on_an_unreachable_host() {
    let location = ssh_at("box", "~/repo");
    assert_eq!(
        clicked_selection(Some(&location), &location, &Err("timeout".into())),
        Some(None)
    );
}

#[test]
fn describe_should_say_only_not_connected_for_a_host_never_opened() {
    assert_eq!(
        host::describe(None, "box", Instant::now()),
        ("Not connected · box".into(), None, None)
    );
}

#[test]
fn a_listing_should_not_select_after_the_runs_first_selection() {
    // The selected folder went to sleep: a retry or a host coming back must not wake another.
    assert!(!listing_selects(true, None, None, false));
}

#[test]
fn a_listing_should_be_dropped_when_its_location_disconnected_meanwhile() {
    let mut state = on("box", "/repo", Load::Loading);
    state.disconnect();
    let taken = state.listed(&Ok(vec![worktree("/repo")]), false);
    assert!(!taken && matches!(state.worktrees, Load::Unopened));
}

#[gpui_kit::test]
fn removal_should_wait_until_the_tabs_are_closed(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let (window, worktree) = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
            cx.new(|cx| RemoveDialog {
                focus: cx.focus_handle(),
                tabs: 1,
                host: String::new(),
                location: Location {
                    host: Host::Local,
                    path: "/nonexistent/quay".into(),
                },
                path: "/nonexistent/quay/wt".into(),
                branch: None,
                changes: 0,
                force: false,
                delete_branch: false,
                error: None,
                busy: false,
            })
        })
        .unwrap()
    });
    let folder = cx.new(|cx| LocationDialog {
        focus: cx.focus_handle(),
        body: "".into(),
        tabs: 1,
    });
    let confirmed = Rc::new(Cell::new(false));
    cx.update(|cx| {
        let confirmed = confirmed.clone();
        cx.subscribe(&folder, move |_, _: &Confirmed, _| confirmed.set(true))
            .detach();
    });
    cx.update_window(window, |_, window, cx| {
        worktree.update(cx, |dialog, cx| dialog.remove(window, cx));
        folder.update(cx, |dialog, cx| dialog.confirm(window, cx));
    })
    .unwrap();
    assert!(!worktree.read_with(cx, |dialog, _| dialog.busy));
    assert!(!confirmed.get());
}

fn named(ids: &[usize]) -> Vec<ProjectState> {
    ids.iter()
        .map(|&id| ProjectState {
            id,
            ..project_on(&["box"], true)
        })
        .collect()
}

fn order(projects: &[ProjectState]) -> Vec<usize> {
    projects.iter().map(|p| p.id).collect()
}

#[test]
fn reorder_should_move_forward_to_the_slot_before() {
    let mut projects = named(&[10, 11, 12, 13]);
    assert!(reorder(&mut projects, 10, 4));
    assert_eq!(order(&projects), [11, 12, 13, 10]);
}

#[test]
fn reorder_should_move_backward_to_the_slot() {
    let mut projects = named(&[10, 11, 12, 13]);
    assert!(reorder(&mut projects, 13, 0));
    assert_eq!(order(&projects), [13, 10, 11, 12]);
}

#[test]
fn reorder_should_move_across_projects() {
    let mut projects = named(&[10, 11, 12, 13]);
    assert!(reorder(&mut projects, 11, 3));
    assert_eq!(order(&projects), [10, 12, 11, 13]);
}

#[test]
fn reorder_should_ignore_the_two_slots_around_the_project() {
    let mut projects = named(&[10, 11, 12]);
    assert!(!reorder(&mut projects, 11, 1) && !reorder(&mut projects, 11, 2));
    assert_eq!(order(&projects), [10, 11, 12]);
}

#[test]
fn reorder_should_do_nothing_for_one_project_or_an_unknown_id_or_a_slot_past_the_end() {
    let mut one = named(&[10]);
    assert!(!reorder(&mut one, 10, 0) && !reorder(&mut one, 10, 1));
    let mut projects = named(&[10, 11]);
    assert!(!reorder(&mut projects, 99, 0) && !reorder(&mut projects, 10, 3));
    assert_eq!(order(&projects), [10, 11]);
}

#[test]
fn reorder_should_follow_the_id_when_projects_share_a_key() {
    let mut projects = named(&[10, 11]);
    assert_eq!(projects[0].key(), projects[1].key());
    assert!(reorder(&mut projects, 11, 0));
    assert_eq!(order(&projects), [11, 10]);
}
