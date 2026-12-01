use std::ops::Range;

/// Most results shown; a short query in a big tree matches thousands.
pub(super) const LIMIT: usize = 200;

#[derive(Debug, PartialEq)]
pub(super) struct Hit {
    pub(super) path: String,
    /// Where the file name starts in `path`.
    pub(super) name: usize,
    /// The match, as a byte range of the file name.
    pub(super) matched: Range<usize>,
}

impl Hit {
    pub(super) fn name(&self) -> &str {
        &self.path[self.name..]
    }

    /// The folder relative to the root, empty at the root.
    pub(super) fn folder(&self) -> &str {
        self.path[..self.name].trim_end_matches('/')
    }
}

/// Files whose name contains `query`, ignoring ASCII case; names that start with it come first.
pub(super) fn search(files: &[String], query: &str) -> Vec<Hit> {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<Hit> = files
        .iter()
        .filter_map(|path| {
            let name = path.rfind('/').map_or(0, |slash| slash + 1);
            let at = path[name..].to_ascii_lowercase().find(&query)?;
            Some(Hit {
                path: path.clone(),
                name,
                matched: at..at + query.len(),
            })
        })
        .collect();
    hits.sort_by_key(|hit| hit.matched.start != 0);
    hits.truncate(LIMIT);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(hits: &[Hit]) -> Vec<&str> {
        hits.iter().map(|h| h.path.as_str()).collect()
    }

    #[test]
    fn search_should_match_names_not_folders() {
        let files = ["status/a.rs", "src/status_bar.rs", "git_status.rs"].map(String::from);
        let hits = search(&files, "Status");
        assert_eq!(paths(&hits), ["src/status_bar.rs", "git_status.rs"]);
        assert_eq!(hits[0].name(), "status_bar.rs");
        assert_eq!(hits[0].folder(), "src");
        assert_eq!(hits[0].matched, 0..6);
        assert_eq!(hits[1].matched, 4..10);
        assert_eq!(hits[1].folder(), "");
    }

    #[test]
    fn search_should_be_empty_for_a_blank_query() {
        assert!(search(&["a".into()], "  ").is_empty());
    }

    #[test]
    fn search_should_stop_at_the_limit() {
        let files: Vec<String> = (0..LIMIT + 5).map(|i| format!("f{i}")).collect();
        assert_eq!(search(&files, "f").len(), LIMIT);
    }
}
