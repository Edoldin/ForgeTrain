//! Conflict-aware scheduling: which files a task is expected to touch, and whether two tasks would
//! touch the same ones. Everything here is pure; [`crate::engine::Engine::tick`] feeds it.

/// A file a task changed or is expected to change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    /// Path relative to the repository root, with '/' separators.
    pub path: String,
    /// Taken from the task's text, so it may leave out leading directories ("engine.rs").
    pub mention: bool,
}

impl FileRef {
    /// A file git reported as changed.
    pub fn changed(path: &str) -> Self {
        Self { path: path.to_string(), mention: false }
    }

    pub fn mentioned(path: &str) -> Self {
        Self { path: path.to_string(), mention: true }
    }

    fn matches(&self, other: &FileRef) -> bool {
        // Only a mention may be shorter than the path it stands for.
        let shortens = |short: &FileRef, long: &FileRef| {
            short.mention && long.path.strip_suffix(&short.path).is_some_and(|dir| dir.ends_with('/'))
        };
        self.path == other.path || shortens(self, other) || shortens(other, self)
    }
}

/// The first file in both lists, preferring the path git reported over a mention of it.
pub fn first_overlap<'a>(a: &'a [FileRef], b: &'a [FileRef]) -> Option<&'a str> {
    a.iter().find_map(|x| {
        let y = b.iter().find(|y| x.matches(y))?;
        let full = match (x.mention, y.mention) {
            (false, _) => x,
            (_, false) => y,
            _ if x.path.len() >= y.path.len() => x,
            _ => y,
        };
        Some(full.path.as_str())
    })
}

/// Paths of files named in free text, such as a task description: words with a file extension,
/// e.g. `src/engine.rs`, `engine.rs:42` or `docs/connectors.md`.
pub fn mentioned_paths(text: &str) -> Vec<String> {
    let separator = |c: char| c.is_whitespace() || "`'\"()[]{}<>,;|*=!?".contains(c);
    let mut paths: Vec<String> = vec![];
    for word in text.split(separator) {
        // URLs are not files of the repository.
        if word.contains("://") {
            continue;
        }
        let word = word.replace('\\', "/");
        // Drop a ":line[:column]" suffix and the punctuation ending a sentence.
        let mut path = word.split(':').next().unwrap_or_default().trim_end_matches(['.', '-']);
        while let Some(rest) = path.strip_prefix("./").or_else(|| path.strip_prefix('/')) {
            path = rest;
        }
        if is_file_path(path) && !paths.iter().any(|p| p == path) {
            paths.push(path.to_string());
        }
    }
    paths
}

fn is_file_path(path: &str) -> bool {
    if !path.chars().all(|c| c.is_alphanumeric() || "_-./@+".contains(c)) || path.split('/').any(|part| part == "..") {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or_default();
    let Some((stem, extension)) = name.rsplit_once('.') else { return false };
    // A bare name needs two characters before the dot, which rules out "e.g" and "i.e".
    (path.contains('/') || stem.chars().count() >= 2)
        && (1..=8).contains(&extension.len())
        && extension.chars().all(|c| c.is_ascii_alphanumeric())
        && extension.chars().any(|c| c.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_paths_in_text() {
        let text = "Fix `src/engine.rs:42` and (docs/connectors.md), e.g. ./Cargo.toml. See \
                    https://example.com/a.html, version 0.2.0, scheduler.avoid_overlap, and/or src/engine.rs.";
        assert_eq!(mentioned_paths(text), ["src/engine.rs", "docs/connectors.md", "Cargo.toml"]);
        assert_eq!(
            mentioned_paths("src\\store.rs, .github/workflows/ci.yml"),
            ["src/store.rs", ".github/workflows/ci.yml"]
        );
    }

    #[test]
    fn ignores_paths_leaving_the_repository() {
        assert!(mentioned_paths("../outside.rs and src/../../x.rs").is_empty());
    }

    #[test]
    fn matches_mentions_by_suffix_and_changed_files_exactly() {
        let changed = [FileRef::changed("src/engine.rs"), FileRef::changed("docs/README.md")];
        let overlap = |r: FileRef| first_overlap(&[r], &changed).map(str::to_string);
        assert_eq!(overlap(FileRef::mentioned("engine.rs")).as_deref(), Some("src/engine.rs"));
        assert_eq!(overlap(FileRef::changed("src/engine.rs")).as_deref(), Some("src/engine.rs"));
        assert_eq!(overlap(FileRef::changed("README.md")), None);
        assert_eq!(overlap(FileRef::mentioned("gine.rs")), None);
        assert_eq!(overlap(FileRef::mentioned("tests/engine.rs")), None);
    }
}
