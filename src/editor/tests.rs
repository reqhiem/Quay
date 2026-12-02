use super::csv::parse_csv;
use super::io::{SaveError, conflicts, decode, identity, remote_read, save_file, write_atomic};
use super::{FileView, Fingerprint, Kind, kind};
use crate::files::FilesPanel;
use crate::project::{Host, Location};
use gpui_kit::{AppContext as _, TestAppContext, WindowOptions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

#[test]
fn kind_should_follow_the_extension() {
    assert_eq!(kind(Path::new("src/main.rs")), Kind::Text);
    assert_eq!(kind(Path::new("README.MD")), Kind::Markdown);
    assert_eq!(kind(Path::new("data.csv")), Kind::Csv);
    assert_eq!(kind(Path::new("logo.svg")), Kind::Image);
    assert_eq!(kind(Path::new("Makefile")), Kind::Text);
}

#[test]
fn decode_should_refuse_binary_and_non_utf8() {
    assert!(decode(b"a\0b".to_vec()).is_err());
    assert!(decode(vec![0xff, 0xfe]).is_err());
    assert_eq!(decode(b"a\r\nb".to_vec()).unwrap(), "a\r\nb");
}

#[test]
fn fingerprint_should_match_only_the_same_text() {
    let saved = Fingerprint::of("fn main() {}\n");
    assert_eq!(saved, Fingerprint::of("fn main() {}\n"));
    assert_ne!(saved, Fingerprint::of("fn main() {}"));
    assert_ne!(saved, Fingerprint::of("fn main() {}\r\n"));
    assert_ne!(Fingerprint::of("ab"), Fingerprint::of("ba"));
}

#[test]
fn identity_should_change_with_the_file_and_vanish_with_it() {
    let dir = std::env::temp_dir().join(format!("quay-identity-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, "a").unwrap();
    let loaded = identity(&file);
    assert!(loaded.is_some());
    assert_eq!(identity(&file), loaded);
    std::fs::write(&file, "bb").unwrap();
    assert_ne!(identity(&file), loaded);
    std::fs::remove_file(&file).unwrap();
    assert_eq!(identity(&file), None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn conflicts_should_ignore_deleted_files() {
    let dir = std::env::temp_dir().join(format!("quay-conflict-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, "a").unwrap();
    let known = identity(&file);
    assert!(!conflicts(known, known));
    std::fs::write(&file, "bb").unwrap();
    assert!(conflicts(known, identity(&file)));
    assert!(!conflicts(known, None));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn save_file_should_refuse_a_changed_file_unless_told_to_overwrite() {
    let dir = std::env::temp_dir().join(format!("quay-guard-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, "a").unwrap();
    let known = identity(&file);

    // Someone else writes a different length in between.
    std::fs::write(&file, "theirs").unwrap();
    let refused = save_file(&file, b"mine", known, false);
    assert!(matches!(refused, Err(SaveError::Changed)));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs");

    let saved = save_file(&file, b"mine", known, true).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
    assert_eq!(saved, identity(&file));
    // Saved: the new identity is the baseline, so the next save goes through.
    assert!(save_file(&file, b"again", saved, false).is_ok());

    // A deleted file is recreated without asking.
    std::fs::remove_file(&file).unwrap();
    assert!(save_file(&file, b"back", saved, false).is_ok());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "back");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn parse_csv_should_handle_quotes_and_newlines() {
    let rows = parse_csv("a,\"b,c\"\r\n\"say \"\"hi\"\"\",\"two\nlines\"\n,last");
    assert_eq!(
        rows,
        [
            vec!["a", "b,c"],
            vec!["say \"hi\"", "two\nlines"],
            vec!["", "last"]
        ]
    );
}

#[test]
fn remote_read_should_print_a_quoted_path_through_a_shell() {
    let dir = std::env::temp_dir().join(format!("quay-read-{}'s", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a b.txt");
    std::fs::write(&file, "hi").unwrap();
    let out = std::process::Command::new("sh")
        .args(["-c", &remote_read(&file)])
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"hi");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn write_atomic_should_keep_permissions_and_symlinks() {
    let dir = std::env::temp_dir().join(format!("quay-save-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("run.sh");
    std::fs::write(&file, "old").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o750)).unwrap();
    let link = dir.join("link.sh");
    std::os::unix::fs::symlink(&file, &link).unwrap();

    write_atomic(&link, b"new").unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
    assert!(link.symlink_metadata().unwrap().is_symlink());
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o750);
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        2,
        "temp file left behind"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui_kit::test]
fn write_should_not_create_a_local_file_for_a_read_only_one(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let dir = std::env::temp_dir().join(format!("quay-readonly-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("remote.txt");
    let (window, view) = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            let files = cx.new(|cx| FilesPanel::new(window, cx));
            let location = Location {
                host: Host::Ssh("quay-test.invalid".into()),
                path: path.clone(),
            };
            cx.new(|cx| FileView::new(location, dir.clone(), files, window, cx))
        })
        .unwrap()
    });
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.loaded(Ok("remote".into()), None, true, window, cx);
            assert!(view.write(false, cx).is_ok());
        })
    })
    .unwrap();
    assert!(!path.exists());
    std::fs::remove_dir_all(dir).unwrap();
}
