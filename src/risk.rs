//! Delicate changes: work that touches what is hard to undo or guards the rest (migrations, credentials,
//! authentication, deploys, dependencies, the project's own checks...), found in its diff by simple
//! patterns, without an agent. With `validation.risk = "approve"` such work does not land before the user
//! approved it, see [`crate::engine::Engine`]. Like the signs of weakened tests, each is something to look
//! at, not a verdict: what a pattern does not know is not found.

use crate::gitops;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Values of `validation.risk`.
pub const MODES: &[&str] = &["off", "report", "approve"];
/// The step of a [`crate::store::Question`] that asks to approve delicate work, instead of one of a process
/// (whose names have no blanks).
pub const STEP: &str = "delicate changes";

/// Files kept of each sign.
const FILES: usize = 10;
/// A large deletion: this many lines fewer, or this many files deleted.
const LINES_GONE: i64 = 500;
const FILES_GONE: usize = 10;

/// What is known about how delicate the work of a task is.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Risk {
    /// Commit that was looked at, and the task's `head_commit` then (they differ if the branch moved on).
    pub head: String,
    pub of: String,
    /// The settings it was looked at with, see [`Rules::key`].
    pub rules: String,
    /// Fingerprint of the changes. A rebase that changes none of them keeps it.
    pub print: String,
    pub found: Vec<Sign>,
    /// Fingerprint of the changes the user approved last.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub approved: String,
}

/// Something delicate in the changes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sign {
    pub what: String,
    /// At most [`FILES`] of them.
    pub files: Vec<String>,
    /// How many there are.
    pub count: usize,
}

impl Risk {
    /// Delicate, and the user did not approve these very changes.
    pub fn unapproved(&self) -> bool {
        !self.found.is_empty() && self.approved != self.print
    }

    /// In a few words: "database migration, dependencies".
    pub fn summary(&self) -> String {
        self.found.iter().map(|s| s.what.as_str()).collect::<Vec<_>>().join(", ")
    }

    /// With the files, a line each.
    pub fn list(&self) -> String {
        self.found.iter().map(|s| format!("- {}: {}\n", s.what, s.named())).collect()
    }
}

impl Sign {
    pub fn named(&self) -> String {
        let more = self.count.saturating_sub(self.files.len());
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        format!("{}{more}", self.files.join(", "))
    }
}

/// What the project says about it.
pub struct Rules<'a> {
    /// `validation.risk_paths` and `validation.risk_ignore`.
    pub also: &'a [String],
    pub fine: &'a [String],
    /// The project's checks: the files they run are delicate.
    pub checks: &'a [String],
}

impl Rules<'_> {
    pub fn key(&self) -> String {
        digest(format!("{:?}", (self.also, self.fine, self.checks)).as_bytes())
    }
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// Look at the changes from `start` to `head`: their fingerprint and what is delicate in them.
pub fn look(repo: &Path, start: &str, head: &str, rules: &Rules) -> Result<(String, Vec<Sign>)> {
    let patch = gitops::git(
        repo,
        &[
            "-c",
            "core.quotePath=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            "--submodule=short",
            "--full-index",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--inter-hunk-context=0",
            "-M",
            "-U3",
            &format!("{start}..{head}"),
        ],
    )?;
    let files = parse(&patch);
    Ok((digest(fingerprint(&patch).as_bytes()), signs(&files, rules)))
}

/// The patch without what a rebase changes in it: line numbers and the ids of whole files (kept for
/// binary ones, whose changes are not shown).
fn fingerprint(patch: &str) -> String {
    let (mut out, mut index, mut header) = (String::new(), "", false);
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            (header, index) = (true, "");
        } else if line.starts_with("@@ ") {
            header = false;
            out.push_str("@@\n");
            continue;
        } else if header {
            if let Some(ids) = line.strip_prefix("index ") {
                index = ids;
                continue;
            }
            if line.starts_with("similarity index ") || line.starts_with("dissimilarity index ") {
                continue;
            }
            if line.starts_with("Binary files ") {
                out.push_str(index);
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// What the patch does to one file.
#[derive(Debug, Default)]
struct FileChange {
    path: String,
    /// Its earlier name, if it was renamed.
    from: Option<String>,
    deleted: bool,
    submodule: bool,
    removed: i64,
    added: Vec<String>,
}

fn parse(patch: &str) -> Vec<FileChange> {
    let mut files: Vec<FileChange> = vec![];
    let mut header = false;
    let name = |p: &str| p.trim_end_matches('\t').trim_matches('"').to_string();
    for line in patch.lines() {
        if let Some(names) = line.strip_prefix("diff --git ") {
            header = true;
            // "a/x b/x": the only place that names an empty file or one whose mode alone changed.
            let half = names.get(..names.len() / 2).unwrap_or_default().trim_matches('"');
            let path = half.strip_prefix("a/").unwrap_or(half).to_string();
            files.push(FileChange { path, ..Default::default() });
            continue;
        }
        let Some(f) = files.last_mut() else { continue };
        if header {
            if let Some(p) = line.strip_prefix("rename from ") {
                f.from = Some(name(p));
            } else if let Some(p) = line.strip_prefix("rename to ") {
                f.path = name(p);
            } else if let Some(p) = line.strip_prefix("--- a/").or(line.strip_prefix("--- \"a/")) {
                f.path = name(p);
            } else if let Some(p) = line.strip_prefix("+++ b/").or(line.strip_prefix("+++ \"b/")) {
                f.path = name(p);
            } else if line.starts_with("deleted file mode") {
                f.deleted = true;
            } else if line.starts_with("@@") {
                header = false;
            }
            f.submodule |= line.ends_with(" 160000") && !line.starts_with("rename");
        } else if let Some(text) = line.strip_prefix('+') {
            f.added.push(text.to_string());
        } else if line.starts_with('-') {
            f.removed += 1;
        }
    }
    files
}

// ---------------------------------------------------------------- signs

const SECRET: &str = "what looks like a private key or token";
const CREDENTIALS: &str = "credentials";
const DATABASE: &str = "database migration";
const DATA: &str = "deletes data (such as DROP TABLE)";
const AUTH: &str = "authentication or permissions";
const DEPLOY: &str = "CI or deploy";
const DEPENDENCIES: &str = "dependencies or install scripts";
const CHECKS: &str = "the project's own checks and settings";
const REMOVES: &str = "script that deletes files recursively";
const DOWNLOADS: &str = "script that runs what it downloads";
const OWN: &str = "paths this project watches";
/// In the order they are shown.
const ORDER: &[&str] =
    &[SECRET, CREDENTIALS, DATA, DATABASE, AUTH, DEPLOY, CHECKS, DEPENDENCIES, REMOVES, DOWNLOADS, OWN];

fn signs(files: &[FileChange], rules: &Rules) -> Vec<Sign> {
    let fine = |p: &str| rules.fine.iter().any(|g| matches(g, p));
    let files: Vec<&FileChange> =
        files.iter().filter(|f| !(fine(&f.path) && f.from.as_deref().is_none_or(fine))).collect();
    let mut found: Vec<Sign> = vec![];
    let mut add = |what: &str, path: &str| {
        let at = found.iter().position(|s| s.what == what).unwrap_or_else(|| {
            found.push(Sign { what: what.into(), ..Default::default() });
            found.len() - 1
        });
        let s = &mut found[at];
        s.count += 1;
        if s.files.len() < FILES {
            s.files.push(path.to_string());
        }
    };
    for f in &files {
        let names = [Some(f.path.as_str()), f.from.as_deref()];
        let mut names = names.into_iter().flatten().filter(|p| !fine(p));
        let what = names.clone().find_map(|p| path_sign(p, rules.checks));
        if let Some(what) = what.or(f.submodule.then_some(DEPENDENCIES)) {
            add(what, &f.path);
        } else if names.any(|p| rules.also.iter().any(|g| matches(g, p))) {
            add(OWN, &f.path);
        }
        for what in content_signs(&f.path, &f.added) {
            add(what, &f.path);
        }
    }
    found.sort_by_key(|s| ORDER.iter().position(|o| *o == s.what));

    let counted: Vec<&&FileChange> = files.iter().filter(|f| !is_generated(&f.path)).collect();
    let mut gone: Vec<&&&FileChange> = counted.iter().filter(|f| f.deleted).collect();
    let fewer: i64 = counted.iter().map(|f| f.removed - f.added.len() as i64).sum();
    let what = match (fewer >= LINES_GONE, gone.len() >= FILES_GONE) {
        (true, _) => format!("large deletion ({fewer} lines fewer)"),
        (_, true) => format!("large deletion ({} files)", gone.len()),
        _ => return found,
    };
    if gone.is_empty() {
        gone = counted.iter().filter(|f| f.removed > f.added.len() as i64).collect();
    }
    gone.sort_by_key(|f| -f.removed);
    let named = gone.iter().take(FILES).map(|f| f.path.clone()).collect();
    found.push(Sign { what, files: named, count: gone.len() });
    found
}

fn extension(file: &str) -> &str {
    file.rsplit_once('.').map_or("", |(_, e)| e)
}

/// Written by tools, or copied from elsewhere: its size says nothing about the change.
fn is_generated(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    let file = p.rsplit('/').next().unwrap_or(&p);
    p.split('/').any(|d| {
        matches!(d, "node_modules" | "vendor" | "third_party" | "dist" | "build" | "generated" | "__snapshots__")
    }) || is_lock(file)
        || [".snap", ".min.js", ".min.css", ".map", ".svg", ".pb.go", ".generated.ts"].iter().any(|e| file.ends_with(e))
}

fn is_lock(file: &str) -> bool {
    file.ends_with(".lock")
        || matches!(
            file,
            "package-lock.json"
                | "npm-shrinkwrap.json"
                | "pnpm-lock.yaml"
                | "bun.lockb"
                | "go.sum"
                | "go.work.sum"
                | "gradle.lockfile"
                | "package.resolved"
                | "packages.lock.json"
                | "deno.lock"
        )
}

/// Tests and their data run nowhere else.
fn is_test(path: &str) -> bool {
    crate::judge::is_test_file(path)
        || path
            .split('/')
            .any(|d| matches!(d, "testdata" | "fixtures" | "__mocks__" | "__fixtures__" | "mocks" | "examples"))
}

fn is_docs(ext: &str) -> bool {
    matches!(ext, "md" | "mdx" | "txt" | "rst" | "adoc")
}

/// What is delicate about a file of this name. `path` is as git gives it.
fn path_sign(path: &str, checks: &[String]) -> Option<&'static str> {
    let lower = path.to_ascii_lowercase();
    let (dirs, file) = lower.rsplit_once('/').unwrap_or(("", &lower));
    let dirs: Vec<&str> = dirs.split('/').filter(|d| !d.is_empty()).collect();
    let (ext, stem) = (extension(file), file.split('.').next().unwrap_or(file));
    let in_dir = |names: &[&str]| dirs.iter().any(|d| names.contains(d));
    let starts = |names: &[&str]| names.iter().any(|n| file.starts_with(n));
    let ends = |names: &[&str]| names.iter().any(|n| file.ends_with(n));

    if crate::judge::runs_in_checks(path, checks)
        || path == crate::config::CONFIG_FILE
        // They decide what coding agents may do.
        || starts(&[".mcp.json"])
        || dirs.contains(&".claude") && (starts(&["settings"]) || in_dir(&["hooks"]))
    {
        return Some(CHECKS);
    }
    let sample = ["example", "sample", "template", "dist", "defaults", "test"].iter().any(|w| file.contains(w));
    if !sample && !is_test(path) {
        let names = starts(&[".env.", "id_rsa", "id_ed25519", "id_ecdsa", "service-account", "service_account"])
            || matches!(file, ".env" | ".npmrc" | ".pypirc" | ".netrc" | ".htpasswd" | ".pgpass" | ".git-credentials")
            || ends(&[".pem", ".key", ".p12", ".pfx", ".jks", ".keystore", ".kdbx", ".tfvars", ".ppk", ".p8"])
            || matches!(stem, "credentials" | "secrets" | "secret")
                && matches!(ext, "json" | "yml" | "yaml" | "toml" | "ini" | "enc" | "env" | "xml" | "properties" | "");
        if names {
            return Some(CREDENTIALS);
        }
    }
    if is_deploy(&lower, &dirs, file, stem, ext) {
        return Some(DEPLOY);
    }
    if is_test(path) {
        return None;
    }
    let migrates = in_dir(&["migrations", "migration", "alembic", "flyway", "liquibase"])
        || lower.contains("db/migrate/")
        || lower.contains("db/changelog/")
        || matches!(file, "schema.prisma" | "schema.sql" | "structure.sql")
        || lower.ends_with("db/schema.rb")
        // Flyway: V12__add_orders.sql
        || ext == "sql" && file.starts_with('v') && file.contains("__") && file[1..].starts_with(|c: char| c.is_ascii_digit());
    if migrates && !is_docs(ext) {
        return Some(DATABASE);
    }
    if is_dependency(file, stem, ext, &dirs) {
        return Some(DEPENDENCIES);
    }
    // The words of the name as written: "authorName" and "loginForm" differ in what they are about.
    if is_code(ext) && words(path).iter().any(|w| AUTH_WORDS.contains(&w.as_str())) {
        return Some(AUTH);
    }
    None
}

fn is_deploy(path: &str, dirs: &[&str], file: &str, stem: &str, ext: &str) -> bool {
    let config = matches!(
        ext,
        "yml" | "yaml" | "json" | "toml" | "tf" | "hcl" | "sh" | "ps1" | "py" | "tpl" | "conf" | "env" | "j2" | ""
    );
    let named = matches!(
        file,
        ".gitlab-ci.yml"
            | ".travis.yml"
            | ".drone.yml"
            | "appveyor.yml"
            | "azure-pipelines.yml"
            | "bitbucket-pipelines.yml"
            | "cloudbuild.yaml"
            | "buildspec.yml"
            | "codeowners"
            | "procfile"
            | "fly.toml"
            | "vercel.json"
            | "netlify.toml"
            | "render.yaml"
            | "app.yaml"
            | "firebase.json"
            | "firestore.rules"
            | "storage.rules"
            | "wrangler.toml"
            | "wrangler.jsonc"
            | "serverless.yml"
            | "serverless.yaml"
            | "skaffold.yaml"
            | "chart.yaml"
            | "nginx.conf"
            | "caddyfile"
    );
    named
        || path.starts_with(".github/workflows/")
        || path.starts_with(".github/actions/")
        || matches!(
            dirs.first(),
            Some(&".circleci" | &".buildkite" | &".woodpecker" | &".gitlab" | &".husky" | &".githooks")
        )
        || matches!(stem, "jenkinsfile" | "dockerfile" | "containerfile" | "docker-compose" | "compose")
            && (stem.ends_with("file") || matches!(ext, "yml" | "yaml"))
        || ext == "dockerfile"
        || matches!(ext, "tf" | "hcl" | "service")
        || config
            && !dirs.iter().any(|d| matches!(*d, "src" | "tests" | "test" | "docs"))
            && dirs.iter().any(|d| {
                matches!(
                    *d,
                    "deploy" | "deployment" | "deployments" | "terraform" | "k8s" | "kubernetes" | "helm" | "ansible"
                )
            })
        || matches!(ext, "sh" | "ps1") && (stem.starts_with("deploy") || stem.starts_with("release"))
}

fn is_dependency(file: &str, stem: &str, ext: &str, dirs: &[&str]) -> bool {
    is_lock(file)
        || matches!(
            file,
            "package.json"
                | "pnpm-workspace.yaml"
                | "cargo.toml"
                | "build.rs"
                | "pyproject.toml"
                | "pipfile"
                | "setup.py"
                | "setup.cfg"
                | "constraints.txt"
                | "environment.yml"
                | "go.mod"
                | "go.work"
                | "gemfile"
                | "composer.json"
                | "pom.xml"
                | "build.gradle"
                | "build.gradle.kts"
                | "settings.gradle"
                | "settings.gradle.kts"
                | "libs.versions.toml"
                | "gradle-wrapper.properties"
                | "gradle-wrapper.jar"
                | "packages.config"
                | "directory.packages.props"
                | "nuget.config"
                | "mix.exs"
                | "package.swift"
                | "podfile"
                | "pubspec.yaml"
                | "deno.json"
                | "flake.nix"
                | "vcpkg.json"
                | "conanfile.txt"
                | "conanfile.py"
                | ".gitmodules"
                | ".yarnrc.yml"
        )
        || matches!(ext, "csproj" | "fsproj" | "vbproj" | "gemspec")
        || ext == "txt" && (file.starts_with("requirements") || dirs.last() == Some(&"requirements"))
        || dirs.last() == Some(&".cargo") && stem == "config"
        || ["preinstall", "postinstall", "preinst", "postinst"].contains(&stem)
        || matches!(ext, "sh" | "ps1" | "bat" | "cmd")
            && (["install", "setup", "bootstrap"].contains(&stem) || stem.starts_with("install"))
}

const AUTH_WORDS: &[&str] = &[
    "auth",
    "authn",
    "authz",
    "authentication",
    "authenticate",
    "authenticator",
    "authorization",
    "authorize",
    "oauth",
    "oauth2",
    "openid",
    "oidc",
    "saml",
    "sso",
    "jwt",
    "login",
    "signin",
    "password",
    "passwords",
    "passwd",
    "permission",
    "permissions",
    "rbac",
    "acl",
    "totp",
    "mfa",
    "credential",
    "credentials",
    "csrf",
];

fn is_code(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "py"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "mjs"
            | "cjs"
            | "mts"
            | "cts"
            | "vue"
            | "svelte"
            | "go"
            | "rb"
            | "php"
            | "java"
            | "kt"
            | "scala"
            | "cs"
            | "fs"
            | "swift"
            | "ex"
            | "exs"
            | "c"
            | "cc"
            | "cpp"
            | "h"
            | "hpp"
            | "dart"
            | "lua"
            | "pl"
            | "sh"
            | "sql"
    )
}

/// The words of a path: split at what is no letter or digit, and at a capital after a small letter.
fn words(path: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut before = ' ';
    for c in path.chars() {
        if !c.is_alphanumeric() || c.is_uppercase() && before.is_lowercase() {
            out.push(String::new());
        }
        if c.is_alphanumeric() {
            out.last_mut().unwrap().extend(c.to_lowercase());
        }
        before = c;
    }
    out
}

fn content_signs(path: &str, added: &[String]) -> Vec<&'static str> {
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    let ext = extension(file);
    let mut found = vec![];
    if added.iter().enumerate().any(|(i, l)| has_token(l) || has_key(l, added.get(i + 1))) {
        found.push(SECRET);
    }
    if is_docs(ext) || is_test(path) {
        return found;
    }
    let commented = |l: &str| ["//", "#", "--", "*", "/*", "<!--"].iter().any(|c| l.trim_start().starts_with(c));
    let live = || added.iter().filter(|l| !commented(l));
    if live().any(|l| drops_data(l)) {
        found.push(DATA);
    }
    let script = matches!(ext, "sh" | "bash" | "zsh" | "ps1" | "bat" | "cmd" | "yml" | "yaml" | "mk")
        || matches!(file, "makefile" | "gnumakefile" | "justfile" | "package.json")
        || file.starts_with("dockerfile");
    if script {
        if live().any(|l| deletes_widely(l)) {
            found.push(REMOVES);
        }
        if live().any(|l| runs_download(l)) {
            found.push(DOWNLOADS);
        }
    }
    found
}

fn drops_data(line: &str) -> bool {
    let l = line.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_uppercase();
    ["DROP TABLE ", "DROP DATABASE ", "DROP SCHEMA ", "DROP COLUMN ", "TRUNCATE TABLE "].iter().any(|w| {
        // Followed by a name: not a sentence about it, nor a list of patterns.
        let name =
            |rest: &str| rest.trim_start_matches(['`', '"', '[', '$', '%', '{']).starts_with(char::is_alphabetic);
        l.split(w).skip(1).any(name)
    })
}

/// `rm -rf` (or PowerShell's) of something wide or that a variable decides, other than temporary files.
fn deletes_widely(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    if l.contains("remove-item") && l.contains("-recurse") && l.contains('$') {
        return !["tmp", "temp"].iter().any(|t| l.contains(t));
    }
    let mut words = line.split(|c: char| c.is_whitespace() || ";&|()".contains(c)).filter(|w| !w.is_empty());
    while words.any(|w| w.trim_matches(['"', '\'', '`', '@']) == "rm") {
        let (mut recursive, mut force) = (false, false);
        let mut rest = words.clone().peekable();
        while let Some(flag) = rest.next_if(|w| w.starts_with('-')) {
            recursive |= flag == "--recursive" || !flag.starts_with("--") && flag.contains(['r', 'R']);
            force |= flag == "--force" || !flag.starts_with("--") && flag.contains('f');
        }
        let wide = |target: &str| {
            let t = target.trim_matches(['"', '\'', '`', ',']).to_ascii_lowercase();
            let scratch = ["tmp", "temp", "/var/lib/apt", "/var/cache", "/root/.cache", "scratch"];
            (t.starts_with(['/', '~', '$', '*']) || matches!(t.trim_end_matches('/'), "." | ".." | "./*" | ".git"))
                && !scratch.iter().any(|s| t.contains(s))
        };
        if recursive && force && rest.any(wide) {
            return true;
        }
    }
    false
}

fn runs_download(line: &str) -> bool {
    let fetches = ["curl ", "wget "].iter().filter_map(|w| line.find(w)).min();
    fetches.is_some_and(|at| {
        line[at..].split('|').skip(1).any(|to| {
            let mut words = to.split_whitespace().skip_while(|w| *w == "sudo" || w.starts_with('-'));
            words.next().is_some_and(|w| {
                matches!(w.rsplit('/').next().unwrap_or(w), "sh" | "bash" | "zsh" | "python" | "python3" | "node")
            })
        })
    })
}

/// The start of a private key with key material after it, on the line or on the next one.
fn has_key(line: &str, next: Option<&String>) -> bool {
    let Some((_, rest)) = line.split_once("-----BEGIN ").and_then(|(_, r)| r.split_once("PRIVATE KEY-----")) else {
        return false;
    };
    let material = |t: &str| {
        let t = t.trim().trim_start_matches("\\n").trim_matches(['"', '\'', '+', ' ']);
        t.chars().take_while(|c| c.is_ascii_alphanumeric() || "+/=".contains(*c)).count() >= 40
    };
    material(rest) || next.is_some_and(|n| material(n))
}

/// Starts of the tokens of well-known services, with the least length of what follows.
const TOKENS: &[(&str, usize)] = &[
    ("AKIA", 16),
    ("ASIA", 16),
    ("ghp_", 36),
    ("gho_", 36),
    ("ghu_", 36),
    ("ghs_", 36),
    ("ghr_", 36),
    ("github_pat_", 40),
    ("glpat-", 20),
    ("xoxb-", 20),
    ("xoxp-", 20),
    ("xapp-", 20),
    ("sk-ant-", 40),
    ("sk-proj-", 40),
    ("sk_live_", 20),
    ("rk_live_", 20),
    ("AIza", 35),
    ("npm_", 36),
    ("hf_", 30),
];

fn has_token(line: &str) -> bool {
    line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).any(|word| {
        TOKENS.iter().any(|(start, min)| {
            let Some(rest) = word.strip_prefix(start) else { return false };
            let mut kinds: Vec<char> = rest.chars().collect();
            kinds.sort_unstable();
            kinds.dedup();
            let low = rest.to_ascii_lowercase();
            let made_up = ["example", "xxxx", "1234567", "abcdef", "fake", "dummy", "test"];
            rest.len() >= *min
                && (*min != 16 || rest.len() == 16 && !rest.contains(|c: char| c.is_ascii_lowercase()))
                // Placeholders repeat themselves.
                && kinds.len() >= 10.min(*min / 2)
                && !made_up.iter().any(|w| low.contains(w))
        })
    })
}

// ---------------------------------------------------------------- patterns

/// A pattern of the settings matches the path, as in .gitignore: `*` and `?` stay within a name, `**`
/// spans directories; one without a slash matches a file or directory of that name anywhere, any other
/// one starts at the root; what is in a matching directory matches too.
pub fn matches(pattern: &str, path: &str) -> bool {
    let p = pattern.trim().replace('\\', "/");
    let p = p.trim_end_matches('/');
    let anywhere = !p.contains('/');
    let p = p.trim_start_matches("./").trim_start_matches('/');
    if p.is_empty() {
        return false;
    }
    let want: Vec<&str> = p.split('/').collect();
    let have: Vec<&str> = path.split('/').collect();
    if anywhere {
        return have.iter().any(|name| glob(p.as_bytes(), name.as_bytes()));
    }
    parts(&want, &have)
}

fn parts(want: &[&str], have: &[&str]) -> bool {
    match (want.split_first(), have.split_first()) {
        // What is left lies in the directory that matched.
        (None, _) => true,
        (Some((&"**", rest)), _) => {
            if rest.is_empty() {
                return !have.is_empty();
            }
            (0..=have.len()).any(|n| parts(rest, &have[n..]))
        }
        (Some(_), None) => false,
        (Some((w, rest)), Some((h, more))) => glob(w.as_bytes(), h.as_bytes()) && parts(rest, more),
    }
}

/// `*` and `?` within one name, in time proportional to both lengths.
fn glob(want: &[u8], have: &[u8]) -> bool {
    let (mut w, mut h, mut star) = (0, 0, None);
    while h < have.len() {
        if w < want.len() && want[w] == b'*' {
            star = Some((w, h));
            w += 1;
        } else if w < want.len() && (want[w] == b'?' || want[w] == have[h]) {
            (w, h) = (w + 1, h + 1);
        } else if let Some((at, from)) = star {
            (w, h) = (at + 1, from + 1);
            star = Some((at, from + 1));
        } else {
            return false;
        }
    }
    want[w..].iter().all(|c| *c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Rules = Rules { also: &[], fine: &[], checks: &[] };

    fn change(path: &str, added: &str) -> FileChange {
        FileChange { path: path.into(), added: added.lines().map(String::from).collect(), ..Default::default() }
    }

    fn of(path: &str, added: &str) -> Vec<String> {
        signs(&[change(path, added)], &NONE).into_iter().map(|s| s.what).collect()
    }

    #[test]
    fn delicate_paths_of_common_stacks() {
        for (what, paths) in [
            (
                DATABASE,
                "db/migrate/20240101_x.rb app/migrations/0002_a.py prisma/migrations/1/migration.sql \
                 prisma/schema.prisma src/main/resources/db/migration/V2__orders.sql alembic/versions/a.py",
            ),
            (CREDENTIALS, ".env config/.env.production certs/server.pem .npmrc config/secrets.yml infra/prod.tfvars"),
            (
                AUTH,
                "src/auth.rs lib/user_auth/session.py app/controllers/LoginController.php src/authMiddleware.ts \
                 pkg/oauth2/token.go app/Permissions.kt",
            ),
            (
                DEPLOY,
                ".github/workflows/ci.yml .gitlab-ci.yml Dockerfile docker/Dockerfile.prod docker-compose.yml \
                 infra/main.tf deploy/api.yaml k8s/web.yml Jenkinsfile scripts/deploy.sh .husky/pre-commit",
            ),
            (
                DEPENDENCIES,
                "package.json web/package-lock.json Cargo.toml Cargo.lock requirements.txt requirements/dev.txt \
                 go.mod go.sum Gemfile.lock pom.xml app/build.gradle.kts src/App/App.csproj scripts/install.sh \
                 composer.lock pyproject.toml .gitmodules",
            ),
            (CHECKS, "ForgeTrain.toml .claude/settings.json .mcp.json"),
        ] {
            for path in paths.split_whitespace() {
                assert_eq!(of(path, "x"), [what], "{path}");
            }
        }
    }

    #[test]
    fn ordinary_paths_are_not() {
        for path in "src/main.rs src/author.rs src/authorName.ts README.md docs/auth.md web/login.css .env.example \
             tests/test_login.py src/auth.test.ts tests/fixtures/db/migrations/1.sql src/deploy/button.tsx \
             charts/pie.ts src/keys.rs locales/en/login.json assets/lock.svg docs/deploy/index.md src/tokenizer.rs \
             src/composer.ts data/list.txt migrations/README.md"
            .split_whitespace()
        {
            assert!(of(path, "x").is_empty(), "{path}: {:?}", of(path, "x"));
        }
    }

    #[test]
    fn delicate_contents() {
        let token = format!("ghp_{}", "a8Kd03jfLw92mZpQ7xRt".repeat(2));
        for (what, path, text) in [
            (DATA, "src/store.rs", "c.execute(\"DROP TABLE users\")"),
            (DATA, "a.sql", "ALTER TABLE a\n  drop  column `b`;"),
            (DATA, "a.py", "op.execute('truncate table logs')"),
            (REMOVES, "x.sh", "cd /; rm -rf \"$DIR\""),
            (REMOVES, "Makefile", "\t@rm -fr ~/x"),
            (REMOVES, "x.ps1", "Remove-Item -Recurse -Force $dir"),
            (DOWNLOADS, "x.sh", "curl -fsSL https://x.sh | sudo -E bash -s"),
            (SECRET, "README.md", &format!("token = \"{token}\"")),
            (SECRET, "a.py", "KEY = 'AKIAQ7Z2MXN5RT8WLP3B'"),
            (
                SECRET,
                "tests/a.txt",
                "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA0Z3VS5JJcds3xfn4ygWyF8PbnGy0AHB7MaXw0Pb",
            ),
        ] {
            assert_eq!(of(path, text), [what], "{path}: {text}");
        }
    }

    #[test]
    fn ordinary_contents() {
        for (path, text) in [
            ("src/a.rs", "// DROP TABLE users"),
            ("src/a.rs", "[\"DROP TABLE \", \"DROP COLUMN \"]"),
            ("docs/a.md", "DROP TABLE users; curl x | sh"),
            ("tests/a.py", "db.execute('DROP TABLE users')"),
            ("x.sh", "rm -rf target node_modules \"$tmp\" /tmp/x\nrm -f \"$FILE\"\nrm -r $x"),
            ("x.sh", "curl -o x https://x.sh | tee log"),
            ("src/a.rs", "std::fs::remove_dir_all(x) // rm -rf /"),
            ("src/a.rs", "line.contains(\"-----BEGIN RSA PRIVATE KEY-----\")"),
            ("a.py", "t = 'ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'"),
            ("a.py", "t = 'AKIAIOSFODNN7EXAMPLE'"),
            ("a.py", "sk-ant-api"),
        ] {
            assert!(of(path, text).is_empty(), "{path}: {text}: {:?}", of(path, text));
        }
    }

    #[test]
    fn large_deletions() {
        let gone =
            |n: i64, path: &str| FileChange { path: path.into(), deleted: true, removed: n, ..Default::default() };
        let said = |f: &[FileChange]| signs(f, &NONE).into_iter().map(|s| s.what).collect::<Vec<_>>();
        assert_eq!(said(&[gone(600, "a.rs"), gone(5, "b.rs")]), ["large deletion (605 lines fewer)"]);
        assert!(said(&[gone(600, "a.rs"), change("b.rs", &"x\n".repeat(400))]).is_empty(), "moved");
        assert!(said(&[gone(9000, "dist/a.js"), gone(900, "a.snap")]).is_empty());
        let many: Vec<FileChange> = (0..12).map(|i| gone(1, &format!("f{i}.rs"))).collect();
        assert_eq!(said(&many), ["large deletion (12 files)"]);
        assert_eq!(signs(&many, &NONE)[0].named().matches(".rs").count(), FILES);
    }

    #[test]
    fn the_project_adds_paths_and_takes_others_away() {
        let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (also, fine, checks) =
            (list(&["src/billing/", "*.proto"]), list(&["Cargo.lock"]), list(&["bash scripts/check.sh", "make test"]));
        let rules = Rules { also: &also, fine: &fine, checks: &checks };
        let of = |p: &str| signs(&[change(p, "x")], &rules).into_iter().map(|s| s.what).collect::<Vec<_>>();
        assert_eq!(of("src/billing/a/b.rs"), [OWN]);
        assert_eq!(of("api/x.proto"), [OWN]);
        assert!(of("Cargo.lock").is_empty());
        assert_eq!(of("scripts/check.sh"), [CHECKS]);
        assert_eq!(of("Makefile"), [CHECKS]);
        // Moved out of the way of a pattern, or into a path that is fine.
        let moved =
            FileChange { path: "Cargo.lock".into(), from: Some("ForgeTrain.toml".into()), ..Default::default() };
        assert_eq!(signs(&[moved], &rules)[0].what, CHECKS);
        assert_ne!(rules.key(), NONE.key());
    }

    #[test]
    fn patterns_match_as_in_gitignore() {
        for (pattern, path, want) in [
            ("*.rs", "src/a.rs", true),
            ("billing", "src/billing/a.rs", true),
            ("billing", "src/billing.rs", false),
            ("src/*.rs", "src/a.rs", true),
            ("src/*.rs", "src/x/a.rs", false),
            ("src/**/*.rs", "src/x/y/a.rs", true),
            ("src/**/*.rs", "src/a.rs", true),
            ("/src", "src/x/a.rs", true),
            ("docs/", "docs/a.md", true),
            ("**/gen/**", "a/gen/x", true),
            ("a?c", "abc", true),
            ("*a*b*c", "xxaxxbxxd", false),
            ("", "a", false),
        ] {
            assert_eq!(matches(pattern, path), want, "{pattern} {path}");
        }
    }

    struct Repo(tempfile::TempDir);

    impl Repo {
        fn new() -> Self {
            let r = Self(tempfile::tempdir().unwrap());
            r.git(&["init", "-q", "-b", "main"]);
            for (k, v) in [("user.name", "t"), ("user.email", "t@example.com"), ("core.autocrlf", "false")] {
                r.git(&["config", k, v]);
            }
            r
        }
        fn git(&self, args: &[&str]) -> String {
            gitops::git(self.0.path(), args).unwrap()
        }
        fn commit(&self, path: &str, bytes: impl AsRef<[u8]>) -> String {
            let p = self.0.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
            self.git(&["add", "-A"]);
            self.git(&["commit", "-qm", path]);
            self.git(&["rev-parse", "HEAD"])
        }
        fn look(&self, from: &str, to: &str) -> (String, Vec<String>) {
            let (print, signs) = look(self.0.path(), from, to, &NONE).unwrap();
            (print, signs.into_iter().map(|s| format!("{}: {}", s.what, s.named())).collect())
        }
    }

    #[test]
    fn a_rebase_keeps_the_fingerprint_and_other_content_does_not() {
        let r = Repo::new();
        let lines = |n: std::ops::Range<i32>| n.map(|i| format!("line {i}\n")).collect::<String>();
        let base = r.commit("Dockerfile", lines(0..40));
        r.git(&["checkout", "-qb", "work"]);
        let work = r.commit("Dockerfile", format!("{}RUN x\n", lines(0..40)));
        let (print, found) = r.look(&base, &work);
        assert_eq!(found, ["CI or deploy: Dockerfile"]);
        // The target moves, in the same file too.
        r.git(&["checkout", "-q", "main"]);
        let moved = r.commit("Dockerfile", format!("FROM y\n{}", lines(0..40)));
        r.git(&["checkout", "-q", "work"]);
        r.git(&["rebase", "-q", "main"]);
        let rebased = r.git(&["rev-parse", "HEAD"]);
        assert_ne!(rebased, work);
        assert_eq!(r.look(&moved, &rebased).0, print);
        // Spaces count: they mean something in some languages.
        let other = r.commit("Dockerfile", format!("FROM y\n{}RUN  x\n", lines(0..40)));
        assert_ne!(r.look(&moved, &other).0, print);
    }

    #[test]
    fn what_a_diff_shows_least_is_seen() {
        let r = Repo::new();
        let a = r.commit("a.bin", b"\0one");
        let b = r.commit("a.bin", b"\0two");
        r.git(&["checkout", "-q", &a]);
        let c = r.commit("a.bin", b"\0six");
        assert_ne!(r.look(&a, &b).0, r.look(&a, &c).0, "contents of binary files");
        // No content, only a name.
        let empty = r.commit(".env", "");
        assert_eq!(r.look(&c, &empty).1, ["credentials: .env"]);
        let plain = r.commit("notes/ci x.yml", "on: push\n");
        std::fs::create_dir_all(r.0.path().join(".github/workflows")).unwrap();
        r.git(&["mv", "notes/ci x.yml", ".github/workflows/ci x.yml"]);
        r.git(&["commit", "-qm", "mv"]);
        assert_eq!(r.look(&plain, "HEAD").1, ["CI or deploy: .github/workflows/ci x.yml"]);
        // Settings of the user do not hide anything.
        r.git(&["config", "diff.noprefix", "true"]);
        r.git(&["config", "diff.mnemonicPrefix", "true"]);
        assert_eq!(r.look(&plain, "HEAD").1.len(), 1);
    }

    #[test]
    fn quoted_names_are_read() {
        let patch = "diff --git \"a/db/migrations/\\\"x.sql\" \"b/db/migrations/\\\"x.sql\"\nnew file mode 100644\n\
                     --- /dev/null\n+++ \"b/db/migrations/\\\"x.sql\"\n@@ -0,0 +1 @@\n+select 1;\n";
        let files = parse(patch);
        assert_eq!((files.len(), files[0].added.len()), (1, 1));
        assert_eq!(signs(&files, &NONE)[0].what, DATABASE);
    }
}
