use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub fn check_rename(path: &Path, new_name: &str) -> Result<(), String> {
    if new_name.trim().is_empty() || path.file_name().is_some_and(|n| n == new_name) {
        Err(String::new())
    } else if new_name.contains('/') {
        Err("Names can't contain \"/\".".into())
    } else if new_name == "." || new_name == ".." {
        Err(format!("\"{new_name}\" isn't a valid name."))
    } else if exists(&path.with_file_name(new_name)) {
        Err(format!("\"{new_name}\" already exists."))
    } else {
        Ok(())
    }
}

pub fn stem_len(name: &str, is_dir: bool) -> usize {
    match name.rfind('.') {
        Some(dot) if dot > 0 && !is_dir => dot,
        _ => name.len(),
    }
}

pub fn copy_name(name: &str, is_dir: bool, taken: impl Fn(&str) -> bool) -> String {
    let (stem, ext) = name.split_at(stem_len(name, is_dir));
    let first = format!("{stem} copy{ext}");
    if !taken(&first) {
        return first;
    }
    (2..)
        .map(|n| format!("{stem} copy {n}{ext}"))
        .find(|candidate| !taken(candidate))
        .expect("an unbounded range always yields a free name")
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub fn rename(path: &Path, new_name: &str) -> Result<PathBuf, String> {
    check_rename(path, new_name)?;
    let target = path.with_file_name(new_name);
    fs::rename(path, &target).map_err(|e| e.to_string())?;
    Ok(target)
}

pub fn duplicate(path: &Path) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .ok_or("Can't copy the root.")?
        .to_string_lossy();
    let is_dir = fs::metadata(path).map_err(|e| e.to_string())?.is_dir();
    let target = path.with_file_name(copy_name(&name, is_dir, |n| {
        exists(&path.with_file_name(n))
    }));
    copy(path, &target).map_err(|e| e.to_string())?;
    Ok(target)
}

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let kind = fs::symlink_metadata(from)?.file_type();
    if kind.is_dir() {
        fs::create_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy(&entry.path(), &to.join(entry.file_name()))?;
        }
        return Ok(());
    }
    #[cfg(unix)]
    if kind.is_symlink() {
        return std::os::unix::fs::symlink(fs::read_link(from)?, to);
    }
    fs::copy(from, to).map(drop)
}

pub fn delete(path: &Path) -> Result<(), String> {
    let result = if fs::symlink_metadata(path)
        .map_err(|e| e.to_string())?
        .is_dir()
    {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    result.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn names(taken: &[&str]) -> impl Fn(&str) -> bool {
        let taken: HashSet<String> = taken.iter().map(|s| s.to_string()).collect();
        move |n| taken.contains(n)
    }

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("quay-ops-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copy_name_should_put_copy_before_the_extension() {
        assert_eq!(copy_name("a.txt", false, names(&[])), "a copy.txt");
    }

    #[test]
    fn copy_name_should_count_up_when_copies_exist() {
        let taken = names(&["a copy.txt", "a copy 2.txt"]);
        assert_eq!(copy_name("a.txt", false, taken), "a copy 3.txt");
    }

    #[test]
    fn copy_name_should_keep_dotfiles_whole() {
        assert_eq!(
            copy_name(".gitignore", false, names(&[])),
            ".gitignore copy"
        );
    }

    #[test]
    fn copy_name_should_split_only_at_the_last_dot() {
        assert_eq!(copy_name("a.tar.gz", false, names(&[])), "a.tar copy.gz");
    }

    #[test]
    fn copy_name_should_treat_a_dotted_folder_as_all_stem() {
        assert_eq!(copy_name("v1.2", true, names(&[])), "v1.2 copy");
    }

    #[test]
    fn stem_len_should_stop_at_the_last_dot() {
        assert_eq!(stem_len("main.rs", false), 4);
        assert_eq!(stem_len(".env", false), 4);
        assert_eq!(stem_len("v1.2", true), 4);
    }

    #[test]
    fn check_rename_should_reject_names_that_leave_the_folder() {
        let path = Path::new("/nonexistent/a.txt");
        assert_eq!(
            check_rename(path, "a/b").unwrap_err(),
            "Names can't contain \"/\"."
        );
        assert_eq!(
            check_rename(path, "..").unwrap_err(),
            "\"..\" isn't a valid name."
        );
        assert!(check_rename(path, "ok.txt").is_ok());
    }

    #[test]
    fn check_rename_should_stay_silent_for_blank_and_unchanged_names() {
        let path = Path::new("/nonexistent/a.txt");
        for quiet in ["", "  ", "a.txt"] {
            assert_eq!(check_rename(path, quiet), Err(String::new()), "{quiet:?}");
        }
    }

    #[test]
    fn rename_should_move_the_entry() {
        let dir = scratch("rename");
        fs::write(dir.join("a.txt"), "a").unwrap();
        let to = rename(&dir.join("a.txt"), "b.txt").unwrap();
        assert_eq!(to, dir.join("b.txt"));
        assert!(!dir.join("a.txt").exists() && to.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rename_should_refuse_to_replace_an_existing_entry() {
        let dir = scratch("collide");
        fs::write(dir.join("a.txt"), "a").unwrap();
        fs::write(dir.join("b.txt"), "b").unwrap();
        let err = rename(&dir.join("a.txt"), "b.txt").unwrap_err();
        assert_eq!(err, "\"b.txt\" already exists.");
        assert_eq!(fs::read_to_string(dir.join("b.txt")).unwrap(), "b");
        assert!(dir.join("a.txt").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn duplicate_should_copy_a_folder_recursively_and_pick_a_free_name() {
        let dir = scratch("dup");
        let src = dir.join("pkg");
        fs::create_dir_all(src.join("inner")).unwrap();
        fs::write(src.join("inner/f.txt"), "x").unwrap();
        fs::create_dir(dir.join("pkg copy")).unwrap();
        let copy = duplicate(&src).unwrap();
        assert_eq!(copy, dir.join("pkg copy 2"));
        assert_eq!(fs::read_to_string(copy.join("inner/f.txt")).unwrap(), "x");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn delete_should_remove_a_folder_with_its_contents() {
        let dir = scratch("delete");
        fs::create_dir_all(dir.join("d/e")).unwrap();
        fs::write(dir.join("d/e/f"), "x").unwrap();
        delete(&dir.join("d")).unwrap();
        assert!(!dir.join("d").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
