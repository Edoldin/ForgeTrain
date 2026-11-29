//! Documents the agent of a conversation writes with the `artifact_write` tool: plans, specs,
//! previews, diagrams, snippets. Every change is a new version, kept in the project database and
//! under `.forgetrain/artifacts/<conversation>/`. Saving one to the repository goes through a task.

use super::{ChatError, mermaid};
use crate::engine::{Engine, state_dir};
use crate::store::{Store, Task, now, short_id};
use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use std::path::{Component, Path, PathBuf};

pub const KINDS: [&str; 7] = ["markdown", "plan", "spec", "html", "mermaid", "svg", "code"];
/// Longest content of a version, in bytes.
const CONTENT_MAX: usize = 1_000_000;
const TITLE_MAX: usize = 120;

/// What a preview may load: nothing but what it carries itself. It is shown in an iframe with an
/// empty `sandbox`, so it also runs no script and cannot reach the dashboard.
const PREVIEW_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; \
    media-src data:; form-action 'none'; base-uri 'none'";

#[derive(Debug, Clone, Serialize)]
pub struct Artifact {
    pub id: String,
    pub conversation_id: String,
    pub title: String,
    /// Kind of the latest version.
    pub kind: String,
    pub updated_at: String,
    /// Oldest first.
    pub versions: Vec<Version>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Version {
    pub version: i64,
    pub kind: String,
    pub language: Option<String>,
    /// The answer that wrote it.
    pub message_id: Option<i64>,
    pub created_at: String,
}

/// One version with what it says.
#[derive(Debug, Clone, Serialize)]
pub struct Shown {
    pub artifact: Artifact,
    pub version: i64,
    pub kind: String,
    pub language: Option<String>,
    pub content: String,
    /// Document for a sandboxed iframe (HTML, SVG and the Mermaid diagrams that can be drawn).
    pub preview: Option<String>,
    /// Suggested name of the downloaded or saved file.
    pub filename: String,
}

fn extension(kind: &str, language: Option<&str>) -> String {
    match kind {
        "html" => "html".into(),
        "svg" => "svg".into(),
        "mermaid" => "mmd".into(),
        "code" => match language.map(str::to_ascii_lowercase).as_deref() {
            Some("rust") => "rs".into(),
            Some("python") => "py".into(),
            Some("javascript") => "js".into(),
            Some("typescript") => "ts".into(),
            Some("shell" | "bash") => "sh".into(),
            Some(l) if (1..=10).contains(&l.len()) && l.chars().all(|c| c.is_ascii_alphanumeric()) => l.into(),
            _ => "txt".into(),
        },
        _ => "md".into(),
    }
}

fn slug(title: &str) -> String {
    let words: Vec<String> = title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let name: String = words.join("-").chars().take(60).collect();
    if name.is_empty() { "artifact".into() } else { name }
}

/// `content` as the document of a sandboxed preview. The policy comes first, so that it covers all
/// of it, and `<link>` elements (which can reach the network past it) are disarmed.
pub fn sandbox_document(content: &str) -> String {
    let lower = content.to_ascii_lowercase();
    let mut safe = String::with_capacity(content.len());
    let mut at = 0;
    for (found, _) in lower.match_indices("<link") {
        safe.push_str(&content[at..found]);
        safe.push_str("<x-link");
        at = found + "<link".len();
    }
    safe.push_str(&content[at..]);
    format!(
        "<!doctype html><meta http-equiv=\"Content-Security-Policy\" content=\"{PREVIEW_CSP}\">\
         <meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\">\n{safe}"
    )
}

fn preview(kind: &str, content: &str) -> Option<String> {
    match kind {
        "html" | "svg" => Some(sandbox_document(content)),
        "mermaid" => mermaid::to_svg(content).map(|svg| sandbox_document(&svg)),
        _ => None,
    }
}

/// `path` as a file of the repository a task may write: relative, inside it, and not in the
/// directories of git or ForgeTrain.
fn repo_path(path: &str) -> Result<String> {
    let path = path.trim();
    let inside = !path.is_empty()
        && path.len() <= 200
        && !path.ends_with('/')
        && !path.contains(|c: char| c.is_control() || c == '\\' || c == ':')
        && Path::new(path).components().all(|c| match c {
            Component::Normal(name) => {
                let name = name.to_string_lossy().to_ascii_lowercase();
                name != ".git" && name != ".forgetrain"
            }
            _ => false,
        });
    if !inside {
        bail!("'{path}' is not a file path inside the repository (relative, outside .git and .forgetrain)");
    }
    Ok(path.to_string())
}

/// Write the file `source` as `path` of the worktree `ws`, never through a symbolic link.
pub(crate) fn write_saved(source: &Path, ws: &Path, path: &str) -> Result<()> {
    let path = repo_path(path)?;
    let content = std::fs::read(source).context("the content to save is gone; save the artifact again")?;
    let mut target = ws.to_path_buf();
    for part in Path::new(&path).components() {
        target.push(part);
        if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
            bail!("{path} goes through a symbolic link");
        }
    }
    std::fs::create_dir_all(target.parent().context("no parent directory")?)?;
    std::fs::write(&target, content).with_context(|| format!("writing {path}"))
}

impl Store {
    /// The artifacts of a conversation, in the order they were first written.
    pub fn artifacts(&self, conversation: &str) -> Result<Vec<Artifact>> {
        let c = self.conn()?;
        let mut q = c.prepare(
            "SELECT a.id,a.title,a.updated_at,v.version,v.kind,v.language,v.message_id,v.created_at
             FROM artifacts a JOIN artifact_versions v ON v.artifact_id=a.id
             WHERE a.conversation_id=?1 ORDER BY a.rowid, v.version",
        )?;
        let mut rows = q.query([conversation])?;
        let mut list: Vec<Artifact> = vec![];
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let version = Version {
                version: r.get(3)?,
                kind: r.get(4)?,
                language: r.get(5)?,
                message_id: r.get(6)?,
                created_at: r.get(7)?,
            };
            match list.last_mut().filter(|a| a.id == id) {
                Some(a) => {
                    a.kind.clone_from(&version.kind);
                    a.versions.push(version);
                }
                None => list.push(Artifact {
                    id,
                    conversation_id: conversation.into(),
                    title: r.get(1)?,
                    kind: version.kind.clone(),
                    updated_at: r.get(2)?,
                    versions: vec![version],
                }),
            }
        }
        Ok(list)
    }

    /// An artifact of a conversation, by id or title.
    pub fn artifact(&self, conversation: &str, which: &str) -> Result<Artifact> {
        let mut all = self.artifacts(conversation)?;
        let at = all.iter().position(|a| a.id == which).or_else(|| all.iter().position(|a| a.title == which));
        match at {
            Some(at) => Ok(all.swap_remove(at)),
            None => Err(ChatError::NotFound(format!("unknown artifact '{which}'")).into()),
        }
    }

    fn artifact_content(&self, id: &str, version: i64) -> Result<Option<String>> {
        let sql = "SELECT content FROM artifact_versions WHERE artifact_id=?1 AND version=?2";
        Ok(self.conn()?.query_row(sql, params![id, version], |r| r.get(0)).optional()?)
    }
}

impl Engine {
    fn artifact_dir(&self, conversation: &str) -> PathBuf {
        state_dir(&self.root).join("artifacts").join(conversation)
    }

    /// Create the artifact `title` of a conversation, or give it a new version. Writing what its
    /// latest version already says changes nothing. Returns the artifact and the version.
    pub fn artifact_write(
        &self,
        conversation: &str,
        title: &str,
        kind: &str,
        content: &str,
        language: Option<&str>,
    ) -> Result<(Artifact, i64)> {
        self.store.conversation(conversation)?;
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if title.is_empty() || title.chars().count() > TITLE_MAX {
            bail!("the title must have 1 to {TITLE_MAX} characters");
        }
        if !KINDS.contains(&kind) {
            bail!("unknown kind '{kind}' ({})", KINDS.join(", "));
        }
        if content.trim().is_empty() || content.len() > CONTENT_MAX {
            bail!("the content must have 1 to {CONTENT_MAX} bytes");
        }
        let language = language.map(str::trim).filter(|l| !l.is_empty() && l.len() <= 30);
        let stamp = now();
        let mut c = self.store.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let message: Option<i64> = tx
            .query_row(
                "SELECT id FROM messages WHERE conversation_id=?1 AND status='running' ORDER BY id DESC LIMIT 1",
                [conversation],
                |r| r.get(0),
            )
            .optional()?;
        let found: Option<String> = tx
            .query_row(
                "SELECT id FROM artifacts WHERE conversation_id=?1 AND title=?2",
                params![conversation, title],
                |r| r.get(0),
            )
            .optional()?;
        let id = match found {
            Some(id) => id,
            None => {
                let id = short_id();
                tx.execute(
                    "INSERT INTO artifacts(id,conversation_id,title,created_at,updated_at) VALUES(?1,?2,?3,?4,?4)",
                    params![id, conversation, title, stamp],
                )?;
                id
            }
        };
        let latest: Option<(i64, String, String)> = tx
            .query_row(
                "SELECT version,kind,content FROM artifact_versions WHERE artifact_id=?1 ORDER BY version DESC LIMIT 1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let version = match latest {
            Some((v, k, old)) if k == kind && old == content => v,
            latest => {
                let version = latest.map_or(1, |l| l.0 + 1);
                // Written before the version is recorded: a recorded one always has its file.
                let dir = self.artifact_dir(conversation).join(&id);
                std::fs::create_dir_all(&dir)?;
                std::fs::write(dir.join(format!("v{version}.{}", extension(kind, language))), content)?;
                tx.execute(
                    "INSERT INTO artifact_versions(artifact_id,version,kind,language,content,message_id,created_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    params![id, version, kind, language, content, message, stamp],
                )?;
                tx.execute("UPDATE artifacts SET updated_at=?2 WHERE id=?1", params![id, stamp])?;
                version
            }
        };
        tx.commit()?;
        Ok((self.store.artifact(conversation, &id)?, version))
    }

    /// A version of an artifact (None: the latest) with its content and preview.
    pub fn artifact_show(&self, conversation: &str, which: &str, version: Option<i64>) -> Result<Shown> {
        self.store.conversation(conversation)?;
        let artifact = self.store.artifact(conversation, which)?;
        let v = match version {
            Some(n) => artifact.versions.iter().find(|v| v.version == n),
            None => artifact.versions.last(),
        };
        let missing = || ChatError::NotFound(format!("artifact '{which}' has no such version"));
        let v = v.cloned().ok_or_else(missing)?;
        let content = self.store.artifact_content(&artifact.id, v.version)?.ok_or_else(missing)?;
        Ok(Shown {
            filename: format!("{}.{}", slug(&artifact.title), extension(&v.kind, v.language.as_deref())),
            preview: preview(&v.kind, &content),
            version: v.version,
            kind: v.kind,
            language: v.language,
            content,
            artifact,
        })
    }

    /// Where the content a "save to repository" task writes is kept.
    pub(crate) fn saved_file(&self, task: &str) -> PathBuf {
        state_dir(&self.root).join("saves").join(task)
    }

    /// Queue a task that writes a version of an artifact to `path`: ForgeTrain writes the file on
    /// the task's branch without an agent, checks it and integrates it like any other work.
    pub fn artifact_save(&self, conversation: &str, which: &str, version: Option<i64>, path: &str) -> Result<Task> {
        let path = repo_path(path)?;
        let shown = self.artifact_show(conversation, which, version)?;
        let title = format!("Save “{}” to {path}", shown.artifact.title);
        let description = format!(
            "Save version {} of the chat artifact “{}” (conversation {conversation}) as `{path}`. ForgeTrain writes \
             the file itself, without an agent.",
            shown.version, shown.artifact.title
        );
        let task = self.store.create_task(&title, &description, false, None, &[])?;
        let source = self.saved_file(&task.id);
        std::fs::create_dir_all(source.parent().context("no state directory")?)?;
        std::fs::write(&source, &shown.content)?;
        // Queued only now: a scheduler must never take it for a task of an agent.
        self.store.update_recovery(&task.id, |r| r.save = Some(path.clone()))?;
        let task = self.store.transition(&task.id, "ready", None)?;
        self.chat_action_saved(conversation, &shown.artifact.title, &path, &task)?;
        Ok(task)
    }

    pub(super) fn delete_artifacts(&self, conversation: &str) {
        let _ = std::fs::remove_dir_all(self.artifact_dir(conversation));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_are_sandboxed_documents_without_network() {
        let doc = sandbox_document("<LINK rel=preconnect href=//evil><h1>Hi</h1>");
        assert!(doc.starts_with("<!doctype html><meta http-equiv=\"Content-Security-Policy\""), "{doc}");
        assert!(doc.contains("default-src 'none'") && !doc.contains("script-src"), "{doc}");
        assert!(doc.contains("<x-link rel=preconnect") && doc.ends_with("<h1>Hi</h1>"), "{doc}");
        assert!(preview("markdown", "# x").is_none());
        assert!(preview("mermaid", "graph TD\n A-->B").unwrap().contains("<svg"));
    }

    #[test]
    fn saves_only_inside_the_repository() {
        assert_eq!(repo_path(" docs/plan.md ").unwrap(), "docs/plan.md");
        for bad in ["", "/etc/x", "../x", "a/../../x", ".git/config", "a/.GIT/x", ".forgetrain/x", "dir/", "c:\\x"] {
            assert!(repo_path(bad).is_err(), "{bad}");
        }
        assert_eq!(extension("code", Some("Rust")), "rs");
        assert_eq!(extension("code", Some("../x")), "txt");
        assert_eq!(slug("My plan: v2!"), "my-plan-v2");
    }
}
