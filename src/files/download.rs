use std::path::Path;
use std::process::Command;

use crate::worktree::{SSH_OPTIONS, remote_path};

fn scp_args(dest: &str, remote: &str, is_dir: bool, local: &Path) -> Vec<String> {
    let mut args = vec!["-O".to_owned()];
    args.extend(is_dir.then(|| "-r".to_owned()));
    args.extend(SSH_OPTIONS.map(str::to_owned));
    args.extend([
        "--".to_owned(),
        format!("{dest}:{}", remote_path(remote)),
        local.to_string_lossy().into_owned(),
    ]);
    args
}

pub fn download(dest: &str, remote: &str, is_dir: bool, local: &Path) -> Result<(), String> {
    let out = Command::new("scp")
        .args(scp_args(dest, remote, is_dir, local))
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tail(args: &[String]) -> &[String] {
        &args[args.len() - 3..]
    }

    #[test]
    fn scp_args_should_quote_spaces_and_quotes_in_the_remote_path() {
        let args = scp_args(
            "me@box",
            "/srv/my logs/it's.log",
            false,
            Path::new("/tmp/x"),
        );
        assert_eq!(
            tail(&args),
            ["--", r"me@box:'/srv/my logs/it'\''s.log'", "/tmp/x"]
        );
    }

    #[test]
    fn scp_args_should_expand_a_home_relative_path_remotely() {
        let args = scp_args("box", "~/build out/a.zip", false, Path::new("/tmp/a.zip"));
        assert_eq!(tail(&args)[1], r#"box:"$HOME"'/build out/a.zip'"#);
    }

    #[test]
    fn scp_args_should_recurse_only_for_folders() {
        let file = scp_args("box", "/a", false, Path::new("/tmp/a"));
        let folder = scp_args("box", "/a", true, Path::new("/tmp/a"));
        assert!(!file.contains(&"-r".to_owned()));
        assert!(folder.contains(&"-r".to_owned()));
    }

    #[test]
    fn scp_args_should_never_prompt() {
        let args = scp_args("box", "/a", false, Path::new("/tmp/a"));
        assert!(args.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
    }

    #[test]
    fn scp_args_should_end_options_before_a_dash_leading_local_path() {
        let args = scp_args("box", "/a", false, Path::new("-weird"));
        assert_eq!(tail(&args)[0], "--");
    }
}
