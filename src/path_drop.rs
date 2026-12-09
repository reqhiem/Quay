use std::any::Any;
use std::path::Path;

use gpui_kit::component::{Icon, ThemeStyled as _, h_flex};
use gpui_kit::*;

use crate::files::{icon_color, icon_for};
use crate::project::{Host, Location};

pub struct DraggedPath(pub Location);

pub struct DragLabel(pub SharedString, pub bool);

impl Render for DragLabel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let icon = icon_for(&self.0, self.1, false);
        drag_label(cx)
            .child(Icon::new(icon).size_4().text_color(icon_color(icon, cx)))
            .child(self.0.clone())
    }
}

pub fn drag_label(cx: &App) -> Div {
    h_flex()
        .h(rems(1.625))
        .px_2()
        .gap_1p5()
        .popover_style(cx)
        .text_size(rems(0.8125))
}

/// Whether a terminal on `host` takes `dragged`: files from its own host, or the OS's when local.
pub fn accepts(dragged: &dyn Any, host: &Host) -> bool {
    match dragged.downcast_ref::<DraggedPath>() {
        Some(d) => d.0.host == *host,
        None => *host == Host::Local && dragged.is::<ExternalPaths>(),
    }
}

pub fn path_text<'a>(paths: impl IntoIterator<Item = &'a Path>, root: &Path) -> String {
    paths
        .into_iter()
        .map(|path| match path.strip_prefix(root) {
            Ok(relative) if relative.as_os_str().is_empty() => ".".to_owned(),
            Ok(relative) => quote(&relative.to_string_lossy()),
            Err(_) => quote(&path.to_string_lossy()),
        })
        .fold(String::new(), |text, word| text + &word + " ")
}

fn quote(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use gpui_kit::ExternalPaths;

    use super::{DraggedPath, accepts, path_text};
    use crate::project::{Host, Location};

    fn dragged(host: Host) -> DraggedPath {
        DraggedPath(Location {
            host,
            path: "/w/a".into(),
        })
    }

    fn ssh(dest: &str) -> Host {
        Host::Ssh(dest.into())
    }

    fn text(paths: &[&str], root: &str) -> String {
        path_text(paths.iter().map(Path::new), Path::new(root))
    }

    #[test]
    fn path_inside_root_is_relative() {
        assert_eq!(text(&["/w/src/main.rs"], "/w"), "src/main.rs ");
    }

    #[test]
    fn sibling_sharing_a_name_prefix_is_not_inside_root() {
        assert_eq!(text(&["/work/a"], "/w"), "/work/a ");
    }

    #[test]
    fn empty_root_keeps_paths_absolute() {
        assert_eq!(
            text(&["/run/user/1/quay/a.png"], ""),
            "/run/user/1/quay/a.png "
        );
    }

    #[test]
    fn root_itself_is_a_dot() {
        assert_eq!(text(&["/w"], "/w"), ". ");
    }

    #[test]
    fn several_paths_are_space_separated_with_trailing_space() {
        assert_eq!(text(&["/w/a", "/w/b", "/x/c"], "/w"), "a b /x/c ");
    }

    #[test]
    fn no_paths_give_no_text() {
        assert_eq!(text(&[], "/w"), "");
    }

    #[test]
    fn spaces_are_single_quoted() {
        assert_eq!(text(&["/w/my file.txt"], "/w"), "'my file.txt' ");
    }

    #[test]
    fn single_quote_is_closed_escaped_and_reopened() {
        assert_eq!(text(&["/w/it's"], "/w"), r"'it'\''s' ");
    }

    #[test]
    fn dollar_backslash_and_newline_stay_literal_in_single_quotes() {
        assert_eq!(text(&["/w/$HOME\\x\ny"], "/w"), "'$HOME\\x\ny' ");
    }

    #[test]
    fn shell_metacharacters_are_quoted() {
        for name in [
            "a;b", "a&b", "a|b", "(a)", "a*", "a?", "~a", "#a", "!a", "a\"b", "a`b",
        ] {
            assert_eq!(text(&[&format!("/w/{name}")], "/w"), format!("'{name}' "));
        }
    }

    #[test]
    fn safe_punctuation_is_left_bare() {
        assert_eq!(text(&["/w/a-b_c.d+e@f"], "/w"), "a-b_c.d+e@f ");
    }

    #[test]
    fn non_utf8_paths_do_not_panic() {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_vec(b"/w/\xff".to_vec()));
        assert_eq!(path_text([path.as_path()], Path::new("/w")), "'\u{fffd}' ");
    }

    #[test]
    fn files_panel_drag_is_accepted_on_its_own_host() {
        assert!(accepts(&dragged(Host::Local), &Host::Local));
        assert!(accepts(&dragged(ssh("box")), &ssh("box")));
    }

    #[test]
    fn files_panel_drag_from_another_host_is_refused() {
        assert!(!accepts(&dragged(Host::Local), &ssh("box")));
        assert!(!accepts(&dragged(ssh("box")), &Host::Local));
        assert!(!accepts(&dragged(ssh("box")), &ssh("other")));
    }

    #[test]
    fn os_files_are_accepted_only_on_a_local_terminal() {
        let os = ExternalPaths(["/tmp/a".into()].into_iter().collect());
        assert!(accepts(&os, &Host::Local));
        assert!(!accepts(&os, &ssh("box")));
    }

    #[test]
    fn other_drags_are_refused() {
        assert!(!accepts(&"text", &Host::Local));
    }
}
