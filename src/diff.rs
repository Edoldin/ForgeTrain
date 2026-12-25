//! What a piece of work changed, read from git for people: the files first, then the lines of one file
//! at a time, so that a huge change opens as fast as a small one.

use crate::gitops;
use anyhow::{Result, bail};
use serde::Serialize;
use std::path::{Path, PathBuf};

/// `git diff` as ForgeTrain reads it, whatever the user's git settings say.
pub const DIFF: &[&str] = &[
    "-c",
    "core.quotePath=false",
    "diff",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--submodule=short",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "-M",
];

/// Files listed at most; the rest is only counted.
const FILES_MAX: usize = 1000;
/// New files not yet known to git that are looked at in a worktree.
const NEW_FILES_MAX: usize = 2000;
/// What is read of a list and of the diff of one file.
const LIST_BYTES: usize = 16 << 20;
const FILE_BYTES: usize = 8 << 20;
/// Lines of one file answered unless more are asked for, and at most.
pub const LINES: usize = 1000;
const LINES_MAX: usize = 20_000;
/// Longer lines are cut: minified code would freeze a phone.
const LINE_CHARS: usize = 1000;

/// The two sides to compare.
#[derive(Debug, Clone)]
pub struct Range {
    /// Repository or worktree git runs in.
    pub dir: PathBuf,
    pub from: String,
    /// None: the files of the worktree `dir` as they are, committed or not.
    pub to: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct FileChange {
    pub path: String,
    /// Its path before, if it was renamed.
    pub old_path: Option<String>,
    /// `added`, `deleted`, `renamed` or `modified`.
    pub status: &'static str,
    pub additions: u64,
    pub deletions: u64,
    pub binary: bool,
    /// Its permissions or kind changed, as `100644 -> 100755`.
    pub mode: Option<String>,
    /// Written by a tool (lock files, minified code): seldom worth reading.
    pub generated: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Files {
    pub files: Vec<FileChange>,
    /// Also counts those left out of `files`.
    pub total: usize,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Line {
    /// `+`, `-`, a space, or `\` for a remark of git.
    pub kind: char,
    pub old: Option<u64>,
    pub new: Option<u64>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Hunk {
    /// Where it is: the enclosing function, as far as git can tell.
    pub section: String,
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Patch {
    pub hunks: Vec<Hunk>,
    /// Some of it was left out.
    pub more: bool,
}

/// A copy of a worktree's index that also knows its new files, removed when dropped. The agent working
/// there goes on with the real one.
struct Index(PathBuf);

impl Drop for Index {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Index {
    fn of(ws: &Path) -> Result<Self> {
        let (own, _) = gitops::read(ws, &["rev-parse", "--git-path", "index"], None, b"", 4096)?;
        let own = ws.join(String::from_utf8_lossy(&own).trim());
        let copy = Index(std::env::temp_dir().join(format!("forgetrain-{}.index", uuid::Uuid::new_v4())));
        if own.exists() {
            std::fs::copy(&own, &copy.0)?;
        }
        let list = ["ls-files", "--others", "--exclude-standard", "-z"];
        let (new, _) = gitops::read(ws, &list, None, b"", LIST_BYTES)?;
        // Repositories inside (listed with a slash at the end) are not part of the work.
        let paths: Vec<&[u8]> = new
            .split_inclusive(|b| *b == 0)
            .filter(|p| p.ends_with(&[0]) && !p.ends_with(b"/\0"))
            .take(NEW_FILES_MAX)
            .collect();
        if !paths.is_empty() {
            let add = [
                "--literal-pathspecs",
                "add",
                "-N",
                "--ignore-errors",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ];
            // One may be gone by now; the others still show.
            let _ = gitops::read(ws, &add, Some(&copy.0), &paths.concat(), 4096);
        }
        Ok(copy)
    }
}

impl Range {
    fn read(&self, args: &[&str], paths: &[&str], max: usize) -> Result<(Vec<u8>, bool)> {
        let index = match self.to {
            None => Some(Index::of(&self.dir)?),
            Some(_) => None,
        };
        let mut all = vec!["--literal-pathspecs"];
        all.extend(DIFF);
        all.extend(args);
        all.push(&self.from);
        all.extend(self.to.as_deref());
        all.push("--");
        all.extend(paths);
        gitops::read(&self.dir, &all, index.as_ref().map(|i| i.0.as_path()), b"", max)
    }

    /// The files that changed, in git's order.
    pub fn files(&self) -> Result<Files> {
        let (out, _) = self.read(&["--raw", "--numstat", "-z"], &[], LIST_BYTES)?;
        Ok(list(&out))
    }

    /// The changed lines of one file, at most `lines` of them.
    pub fn file(&self, path: &str, old_path: Option<&str>, lines: Option<usize>) -> Result<Patch> {
        if path.is_empty() {
            bail!("pass the path of a file");
        }
        let paths: Vec<&str> = old_path.into_iter().chain([path]).filter(|p| !p.is_empty()).collect();
        let (out, more) = self.read(&["-U3"], &paths, FILE_BYTES)?;
        let mut patch = hunks(&out, lines.unwrap_or(LINES).min(LINES_MAX));
        patch.more |= more;
        Ok(patch)
    }

    /// The whole diff as text, at most `max` bytes, and whether there was more.
    pub fn text(&self, args: &[&str], path: Option<&str>, max: usize) -> Result<(String, bool)> {
        let (out, more) = self.read(args, path.as_slice(), max)?;
        Ok((String::from_utf8_lossy(&out).into_owned(), more))
    }
}

fn is_generated(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let ends = |ends: &[&str]| ends.iter().any(|e| name.ends_with(e));
    ends(&[".lock", ".lockb", ".min.js", ".min.css", ".map", ".snap"])
        || matches!(
            name.as_str(),
            "package-lock.json"
                | "npm-shrinkwrap.json"
                | "pnpm-lock.yaml"
                | "go.sum"
                | "packages.lock.json"
                | ".terraform.lock.hcl"
        )
}

/// Reads the output of `git diff --raw --numstat -z`.
fn list(out: &[u8]) -> Files {
    let text = String::from_utf8_lossy(out);
    let mut fields = text.split('\0');
    let mut all = Files::default();
    let mut raw: Vec<FileChange> = vec![];
    let mut at = 0;
    while let Some(field) = fields.next() {
        if let Some(meta) = field.strip_prefix(':') {
            // ":<old mode> <new mode> <old id> <new id> <status>", then one path or two.
            let mut meta = meta.split(' ');
            let (old, new) = (meta.next().unwrap_or_default(), meta.next().unwrap_or_default());
            let kind = meta.nth(2).unwrap_or_default().chars().next().unwrap_or('M');
            let mut f = FileChange { path: fields.next().unwrap_or_default().to_string(), ..Default::default() };
            if matches!(kind, 'R' | 'C') {
                f.old_path = Some(std::mem::replace(&mut f.path, fields.next().unwrap_or_default().to_string()));
            }
            f.status = match kind {
                'A' | 'C' => "added",
                'D' => "deleted",
                'R' => "renamed",
                _ => "modified",
            };
            f.mode = (kind != 'A' && kind != 'D' && old != new).then(|| format!("{old} -> {new}"));
            f.generated = is_generated(&f.path);
            raw.push(f);
        } else {
            // "<added>\t<deleted>\t<path>"; the paths of a rename come after it instead.
            let mut stat = field.splitn(3, '\t');
            let (Some(added), Some(deleted), Some(path)) = (stat.next(), stat.next(), stat.next()) else { continue };
            let path = if path.is_empty() { fields.nth(1).unwrap_or_default() } else { path };
            // Both lists have the same order, but an unmerged file is in the first one twice.
            let Some(skip) = raw[at..].iter().position(|f| f.path == path) else { continue };
            at += skip;
            let f = &mut raw[at];
            f.binary = added == "-";
            (f.additions, f.deletions) = (added.parse().unwrap_or(0), deleted.parse().unwrap_or(0));
            all.additions += f.additions;
            all.deletions += f.deletions;
            at += 1;
        }
    }
    raw.dedup_by(|a, b| a.path == b.path);
    all.total = raw.len();
    raw.truncate(FILES_MAX);
    all.files = raw;
    all
}

/// "-12,3" or "+12" of a hunk header, as (start, count).
fn span(text: &str) -> Option<(u64, u64)> {
    let (start, count) = text.get(1..)?.split_once(',').unwrap_or((text.get(1..)?, "1"));
    Some((start.parse().ok()?, count.parse().ok()?))
}

/// The hunks of a patch, at most `max` lines of them.
fn hunks(patch: &[u8], max: usize) -> Patch {
    let mut out = Patch::default();
    let (mut old, mut new) = ((0, 0), (0, 0));
    let mut taken = 0;
    let mut lines = patch.split(|b| *b == b'\n').peekable();
    while let Some(line) = lines.next() {
        // What follows the last line break.
        if line.is_empty() && lines.peek().is_none() {
            break;
        }
        let inside = old.1 > 0 || new.1 > 0;
        // Counted, as a changed line may look like a header.
        if !inside && line.starts_with(b"@@ ") {
            let header = String::from_utf8_lossy(line);
            let mut parts = header.splitn(5, ' ').skip(1);
            let spans = (parts.next().and_then(span), parts.next().and_then(span));
            let (Some(o), Some(n)) = spans else { continue };
            (old, new) = (o, n);
            out.hunks.push(Hunk { section: clip(parts.nth(1).unwrap_or_default()), lines: vec![] });
            continue;
        }
        let Some(hunk) = out.hunks.last_mut() else { continue };
        let (kind, text) = match line.split_first() {
            Some((k @ (b'+' | b'-' | b' '), text)) if inside => (*k as char, text),
            Some((b'\\', text)) => ('\\', text.trim_ascii_start()),
            _ => continue,
        };
        if taken == max {
            out.more = true;
            break;
        }
        taken += 1;
        let step = |on: bool, side: &mut (u64, u64)| {
            on.then(|| {
                *side = (side.0 + 1, side.1.saturating_sub(1));
                side.0 - 1
            })
        };
        let line = Line {
            kind,
            old: step(matches!(kind, '-' | ' '), &mut old),
            new: step(matches!(kind, '+' | ' '), &mut new),
            text: clip(&String::from_utf8_lossy(text)),
        };
        hunk.lines.push(line);
    }
    out
}

fn clip(line: &str) -> String {
    match line.char_indices().nth(LINE_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, impl Fn(&[&str]) -> String) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let git = move |args: &[&str]| gitops::git_with_identity(&root, args).unwrap();
        git(&["init", "-q"]);
        (dir, git)
    }

    #[test]
    fn lists_every_kind_of_change_in_commits_and_worktrees() {
        let (dir, git) = repo();
        let write = |name: &str, text: &[u8]| std::fs::write(dir.path().join(name), text).unwrap();
        write("moved.txt", b"1\n2\n3\n4\n5\n6\n7\n8\n");
        write("gone.txt", b"x\n");
        write("image", b"\0\x01");
        write("Cargo.lock", b"a\n");
        git(&["add", "-A"]);
        git(&["commit", "-qm", "one"]);
        let from = git(&["rev-parse", "HEAD"]);
        git(&["mv", "moved.txt", "ñ a.txt"]);
        std::fs::remove_file(dir.path().join("gone.txt")).unwrap();
        write("image", b"\0\x02");
        write("Cargo.lock", b"b\n");
        // Never added to git, with a name that looks like an option or a pattern.
        write("-new[1].txt", b"-- old\n++ new\nlast");
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        gitops::git(&dir.path().join("nested"), &["init", "-q"]).unwrap();
        let before = git(&["status", "--porcelain"]);

        let check = |range: &Range| {
            let all = range.files().unwrap();
            let get = |p: &str| all.files.iter().find(|f| f.path == p).unwrap_or_else(|| panic!("{p}: {all:?}"));
            assert_eq!((all.total, all.additions, all.deletions), (5, 4, 2));
            let moved = get("ñ a.txt");
            assert_eq!((moved.status, moved.old_path.as_deref()), ("renamed", Some("moved.txt")));
            assert_eq!(get("gone.txt").status, "deleted");
            assert!(get("image").binary && get("Cargo.lock").generated);
            assert_eq!((get("-new[1].txt").status, get("-new[1].txt").additions), ("added", 3));
            assert!(range.file("image", None, None).unwrap().hunks.is_empty());
            assert!(range.file("ñ a.txt", Some("moved.txt"), None).unwrap().hunks.is_empty());
            let new = range.file("-new[1].txt", None, None).unwrap();
            let lines: Vec<_> = new.hunks[0].lines.iter().map(|l| (l.kind, l.new, l.text.as_str())).collect();
            assert_eq!(lines[..3], [('+', Some(1), "-- old"), ('+', Some(2), "++ new"), ('+', Some(3), "last")]);
            assert_eq!(lines[3], ('\\', None, "No newline at end of file"));
            assert!(range.file("../outside", None, None).is_err());
        };
        check(&Range { dir: dir.path().into(), from: from.clone(), to: None });
        assert_eq!(git(&["status", "--porcelain"]), before, "looking changes nothing");
        std::fs::remove_dir_all(dir.path().join("nested")).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "two"]);
        check(&Range { dir: dir.path().into(), from, to: Some("HEAD".into()) });
    }

    #[test]
    fn numbers_lines_and_cuts_what_is_too_long() {
        let patch = format!(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -9,3 +9,3 @@ fn main() {{\n same\n--- gone\n+++ {}\n end\r\n@@ -30 +30,0 @@\n-tail\n",
            "é".repeat(LINE_CHARS + 5)
        );
        let p = hunks(patch.as_bytes(), LINES);
        assert_eq!((p.hunks.len(), p.more, p.hunks[0].section.as_str()), (2, false, "fn main() {"));
        let l = &p.hunks[0].lines;
        assert_eq!((l[0].old, l[0].new), (Some(9), Some(9)));
        assert_eq!((l[1].kind, l[1].old, l[1].new, l[1].text.as_str()), ('-', Some(10), None, "-- gone"));
        assert_eq!((l[2].kind, l[2].new, l[2].text.chars().count()), ('+', Some(10), LINE_CHARS + 1));
        assert_eq!((l[3].old, l[3].new, l[3].text.as_str()), (Some(11), Some(11), "end\r"));
        assert_eq!(p.hunks[1].lines[0].old, Some(30));
        let cut = hunks(patch.as_bytes(), 2);
        assert!(cut.more && cut.hunks[0].lines.len() == 2);
    }

    #[test]
    fn a_huge_file_is_read_in_part() {
        let (dir, git) = repo();
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        std::fs::write(dir.path().join("big.txt"), "line of text\n".repeat(1_000_000)).unwrap();
        let range = Range { dir: dir.path().into(), from: "HEAD".into(), to: None };
        assert_eq!(range.files().unwrap().additions, 1_000_000);
        let p = range.file("big.txt", None, None).unwrap();
        assert!(p.more && p.hunks[0].lines.len() == LINES);
    }
}
