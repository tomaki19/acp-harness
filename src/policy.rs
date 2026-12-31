//! Containment rules: which paths a tool may touch and which operations need
//! human approval.
//!
//! Every filesystem tool routes through [`Workspace::resolve`]. It rejects
//! traversal, absolute paths outside the roots, and symlinks that escape. This
//! is the single choke point — do not add filesystem access that bypasses it.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::ApprovalPolicy;

/// The set of directories a session is allowed to read and write.
#[derive(Debug, Clone)]
pub struct Workspace {
    roots: Vec<PathBuf>,
    /// A folder that can be read but is not part of the workspace. It need not
    /// exist yet.
    readable: Option<PathBuf>,
}

impl Workspace {
    /// Builds a workspace from the session cwd plus configured extra roots.
    /// All roots are canonicalised, so the checks below compare real paths.
    pub fn new(cwd: &Path, extra_roots: &[PathBuf]) -> Result<Self> {
        let mut roots = Vec::new();
        for candidate in std::iter::once(cwd.to_path_buf()).chain(extra_roots.iter().cloned()) {
            let canonical = candidate.canonicalize().with_context(|| {
                format!("workspace root {} does not exist or is inaccessible", candidate.display())
            })?;
            if !canonical.is_dir() {
                bail!("workspace root {} is not a directory", canonical.display());
            }
            if !roots.contains(&canonical) {
                roots.push(canonical);
            }
        }
        if roots.is_empty() {
            bail!("no usable workspace roots");
        }
        Ok(Self { roots, readable: None })
    }

    /// Also lets [`Workspace::resolve_to_read`] into `folder`.
    pub fn with_readable(mut self, folder: Option<PathBuf>) -> Self {
        self.readable = folder;
        self
    }

    /// As [`Workspace::resolve`], for a path that is only read.
    pub fn resolve_to_read(&self, requested: &str) -> Result<PathBuf> {
        if let Some(folder) = self.readable.as_ref().and_then(|folder| folder.canonicalize().ok())
            && Path::new(requested).is_absolute()
        {
            match Path::new(requested).canonicalize() {
                Ok(real) if real.starts_with(&folder) => return Ok(real),
                Err(_) if Path::new(requested).starts_with(&folder) => {
                    bail!("{requested} is no longer kept; run what produced it again");
                }
                _ => {}
            }
        }
        self.resolve(requested)
    }

    /// Whether a resolved path looks like it holds secrets. Folders above the
    /// workspace do not count.
    pub fn is_secret(&self, path: &Path) -> bool {
        let inside = self.roots.iter().find_map(|root| path.strip_prefix(root).ok());
        is_secret_path(inside.unwrap_or(path))
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The root used for relative paths and for display.
    pub fn primary(&self) -> &Path {
        &self.roots[0]
    }

    /// Resolves a tool-supplied path to a canonical location inside a root.
    ///
    /// For paths that do not exist yet, the parent directory is canonicalised
    /// instead, so a symlinked parent cannot be used to escape.
    pub fn resolve(&self, requested: &str) -> Result<PathBuf> {
        if requested.contains('\0') {
            bail!("path contains a NUL byte");
        }
        let raw = Path::new(requested);
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.primary().join(raw)
        };
        let lexical = normalise(&joined);

        if let Ok(canonical) = lexical.canonicalize() {
            self.ensure_inside(&canonical)?;
            return Ok(canonical);
        }

        // The target does not exist yet. Walk from the workspace root down the
        // lexical path so that every component is inspected with lstat:
        // `exists()` follows symlinks and would report a dangling link as
        // "absent", letting a write follow it out of the workspace.
        self.walk_unresolved(&lexical, requested)
    }

    /// Validates a not-yet-existing path one component at a time.
    ///
    /// Returns the path formed from the canonical root plus the inspected
    /// components, which is what callers should use for creation.
    fn walk_unresolved(&self, lexical: &Path, requested: &str) -> Result<PathBuf> {
        let root = self
            .roots
            .iter()
            .find(|root| lexical.starts_with(root))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("path escapes the workspace: {requested}"))?;

        let mut current = root.clone();
        let mut symlinks_seen = 0usize;
        let mut components = lexical
            .strip_prefix(&root)
            .expect("checked above")
            .components()
            .peekable();

        while let Some(component) = components.next() {
            let name = component.as_os_str();
            let next = current.join(name);

            match std::fs::symlink_metadata(&next) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    // Follow the link once, then re-validate where it landed.
                    // A dangling link is rejected outright: writing through it
                    // would create a file outside the workspace.
                    symlinks_seen += 1;
                    if symlinks_seen > 16 {
                        bail!("too many symlinks resolving {requested}");
                    }
                    let resolved = next
                        .canonicalize()
                        .with_context(|| format!("dangling symlink at {}", next.display()))?;
                    self.ensure_inside(&resolved)?;
                    current = resolved;
                }
                Ok(_) => current = next,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // First missing component: the rest is creation, which is
                    // fine as long as it stays lexically inside (`..` was
                    // already collapsed by `normalise`).
                    current = next;
                    for rest in components {
                        current.push(rest.as_os_str());
                    }
                    break;
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("stat {}", next.display()));
                }
            }
        }

        self.ensure_inside(&current)?;
        Ok(current)
    }

    /// Resolves a path for *deletion*, without following a final symlink.
    ///
    /// The parent is resolved with the full checks; the last component is kept
    /// as a name, so `Delete link` unlinks the link rather than the tree it
    /// points at.
    pub fn resolve_for_unlink(&self, requested: &str) -> Result<PathBuf> {
        if requested.contains('\0') {
            bail!("path contains a NUL byte");
        }
        let raw = Path::new(requested);
        let trimmed = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.primary().join(raw)
        };
        let lexical = normalise(&trimmed);

        let name = lexical
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("refusing to delete the filesystem root"))?
            .to_owned();
        if name == "." || name == ".." {
            bail!("refusing to delete a traversal component: {requested}");
        }
        let parent = lexical
            .parent()
            .ok_or_else(|| anyhow::anyhow!("refusing to delete the filesystem root"))?;

        let resolved_parent = self.resolve(parent.to_str().unwrap_or("."))?;
        let candidate = resolved_parent.join(name);

        // The entry must exist, and must not itself be the way out.
        std::fs::symlink_metadata(&candidate)
            .with_context(|| format!("{} does not exist", candidate.display()))?;
        // Even when the entry is a symlink, the *parent* is already validated,
        // so unlinking cannot reach outside the workspace.
        Ok(candidate)
    }

    /// A stable description of one directory entry, without following a final
    /// symlink. `None` means the entry does not exist, which is expected for a
    /// create.
    ///
    /// The inode pair alone is not an identity: ext4 reuses freed inode numbers
    /// immediately, so deleting a file and creating a symlink in its place can
    /// produce the same `(dev, ino)`. The file type, timestamps, and size are
    /// part of the description so that substitution is visible.
    fn identity(path: &Path) -> Result<Option<Identity>> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some(Identity::of(&metadata))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("stat {}", path.display())),
        }
    }

    /// Detects a resolved path being swapped out between the containment check
    /// and its use.
    ///
    /// `resolve` runs, the user is asked for approval, and only then does the
    /// tool touch the file — a window in which another process could replace a
    /// component with a symlink pointing outside the workspace. Call this after
    /// the approval and immediately before the operation: it re-checks that the
    /// path is still inside a root and that no entry along it changed.
    pub fn verify_unchanged(&self, path: &Path, expected: Option<Identity>) -> Result<()> {
        match Self::identity(path)? {
            Some(actual) if Some(actual) == expected => {}
            Some(actual) => {
                if actual.is_symlink {
                    bail!(
                        "{} is now a symlink; refusing to follow it after approval",
                        path.display()
                    );
                }
                bail!(
                    "{} changed after it was approved; refusing to continue",
                    path.display()
                )
            }
            None if expected.is_none() => {}
            None => bail!("{} disappeared after it was approved", path.display()),
        }
        // The parent must resolve to itself: if it canonicalises to somewhere
        // else, a component was swapped for a link. `exists()` would follow a
        // dangling link, so use lstat via `identity`.
        let parent = path.parent().unwrap_or(path);
        if Self::identity(parent)?.is_some() {
            let real_parent = parent
                .canonicalize()
                .with_context(|| format!("resolving {}", parent.display()))?;
            if real_parent != parent {
                bail!(
                    "{} was redirected to {} after approval; refusing to continue",
                    parent.display(),
                    real_parent.display()
                );
            }
            self.ensure_inside(&real_parent)?;
        } else {
            // The parent is created by the tool itself; validate the root side.
            let existing = path
                .ancestors()
                .find(|candidate| Self::identity(candidate).ok().flatten().is_some())
                .and_then(|existing| existing.canonicalize().ok())
                .ok_or_else(|| anyhow::anyhow!("no existing ancestor for {}", path.display()))?;
            self.ensure_inside(&existing)?;
        }
        self.ensure_inside(path)
    }

    pub fn snapshot(&self, path: &Path) -> Result<Option<Identity>> {
        Self::identity(path)
    }

    fn ensure_inside(&self, target: &Path) -> Result<()> {
        if self.roots.iter().any(|root| target.starts_with(root)) {
            return Ok(());
        }
        bail!(
            "path {} is outside the workspace roots ({})",
            target.display(),
            self.roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ")
        )
    }
}

/// Collapses `.` and `..` without touching the filesystem.
fn normalise(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A description of one directory entry, used to detect it changing while the
/// user is being asked for approval.
///
/// Deliberately more than `(device, inode)`. ext4 hands a freed inode number to
/// the next file created in that directory, so deleting a file and putting a
/// symlink in its place can reproduce the inode pair exactly. The entry *type*
/// is the field that catches that substitution, and the timestamps and size
/// catch an in-place rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
    pub ctime: i64,
    pub ctime_nsec: i64,
    pub is_symlink: bool,
    pub is_dir: bool,
}

impl Identity {
    fn of(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        let file_type = metadata.file_type();
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.size(),
            mtime: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
            is_symlink: file_type.is_symlink(),
            is_dir: file_type.is_dir(),
        }
    }
}

/// An operation a tool wants to perform, used to decide about approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Reading a file or listing a directory.
    Read,
    /// Creating or modifying a file.
    Write,
    /// Deleting a path.
    Delete,
    /// Running a program.
    Execute,
    /// Searching file contents.
    Search,
    /// Fetching a URL.
    Fetch,
}

/// How much a session may do without asking, as chosen in the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionMode {
    /// As `console.approval` says.
    #[default]
    #[serde(rename = "default")]
    Ask,
    /// Files are written without asking. Everything else as in `Ask`.
    AcceptEdits,
    /// Nothing is changed, whatever `console.approval` says. Commands see the
    /// workspace read-only.
    Plan,
    /// Files are written and confined commands run without asking. What the
    /// sandbox does not contain, or cannot be undone, still asks.
    Auto,
    /// What would ask is refused.
    DontAsk,
}

impl SessionMode {
    pub const ALL: [Self; 5] =
        [Self::Ask, Self::AcceptEdits, Self::Plan, Self::Auto, Self::DontAsk];

    pub fn id(self) -> &'static str {
        match self {
            Self::Ask => "default",
            Self::AcceptEdits => "accept-edits",
            Self::Plan => "plan",
            Self::Auto => "auto",
            Self::DontAsk => "dont-ask",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.id() == id)
    }
}

/// A session's mode, shared so that a change applies to a running turn.
#[derive(Debug, Clone, Default)]
pub struct ModeCell(std::sync::Arc<std::sync::Mutex<SessionMode>>);

impl ModeCell {
    pub fn new(mode: SessionMode) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(mode)))
    }

    pub fn get(&self) -> SessionMode {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn set(&self, mode: SessionMode) {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = mode;
    }
}

/// Decides whether an action must be confirmed by the user.
///
/// `trusted` says that this command, site or file needs no question: an
/// allowlisted command, an allowed domain, a file without secrets. A write or
/// a deletion is never trusted.
pub fn needs_approval(policy: ApprovalPolicy, action: Action, trusted: bool) -> bool {
    match policy {
        ApprovalPolicy::Never => false,
        ApprovalPolicy::Always => true,
        ApprovalPolicy::OnWriteOrExecute => {
            matches!(action, Action::Write | Action::Delete) || !trusted
        }
    }
}

/// Whether a file usually holds keys or passwords, judged by its name. Reading
/// one sends it to the model's endpoint, so the user is asked first.
pub fn is_secret_path(path: &Path) -> bool {
    const FOLDERS: [&str; 5] = [".ssh", ".gnupg", ".aws", ".azure", ".kube"];
    const NAMES: [&str; 23] = [
        ".netrc", "_netrc", ".npmrc", ".pypirc", ".pgpass", ".htpasswd", ".git-credentials",
        ".credentials.json", "credentials", "credentials.json", "credentials.toml",
        "secrets.json", "secrets.toml", "secrets.yaml", "secrets.yml", "id_rsa", "id_dsa",
        "id_ecdsa", "id_ed25519", ".envrc", ".my.cnf", ".dockercfg",
        "application_default_credentials.json",
    ];
    const ENDINGS: [&str; 10] = [
        ".pem", ".key", ".p12", ".pfx", ".jks", ".keystore", ".kdbx", ".tfstate", ".tfvars",
        ".tfstate.backup",
    ];
    /// A `.env.example` lists the names without the values.
    const TEMPLATES: [&str; 5] = [".example", ".sample", ".template", ".dist", ".defaults"];

    let parts: Vec<String> = path
        .components()
        .map(|part| part.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    let Some(name) = parts.last() else { return false };
    if TEMPLATES.iter().any(|ending| name.ends_with(ending)) {
        return false;
    }
    parts.iter().any(|part| FOLDERS.contains(&part.as_str()))
        // A remote's address can contain a token.
        || parts.ends_with(&[".git".into(), "config".into()])
        || parts.ends_with(&[".docker".into(), "config.json".into()])
        || ["service-account", "service_account"].iter().any(|start| name.starts_with(start))
            && name.ends_with(".json")
        || NAMES.contains(&name.as_str())
        || ENDINGS.iter().any(|ending| name.ends_with(ending))
        || name == ".env"
        || name.starts_with(".env.")
        || name.ends_with(".env")
}

/// The words of a shell command, one list for each command in it as far as the
/// text shows. Quotes are dropped, so that the script of `sh -c` counts too.
fn shell_words(command: &str) -> Vec<Vec<String>> {
    let plain = command.replace(['"', '\'', '\\'], " ");
    plain
        .split([';', '&', '|', '\n', '(', ')', '`', '{', '}'])
        .map(|part| part.split_whitespace().map(str::to_string).collect())
        .collect()
}

/// Whether a command names a file that usually holds secrets.
pub fn names_secret(command: &str) -> bool {
    let mut words = command.split(|c: char| c.is_whitespace() || "\"'`=:,;|&<>(){}".contains(c));
    words.any(|word| is_secret_path(Path::new(word)))
}

/// Whether a command deletes files or throws away uncommitted work, as far as
/// its text shows. A script can do the same unnoticed.
pub fn discards_work(command: &str, cwd: &Path) -> bool {
    const DELETES: [&str; 5] = ["rm", "unlink", "shred", "truncate", "-delete"];
    shell_words(command).iter().any(|words| {
        let name = |word: &String| word.rsplit('/').next().unwrap_or(word).to_string();
        if words.iter().any(|word| DELETES.contains(&&*name(word))) {
            return true;
        }
        words.iter().position(|word| name(word) == "git").is_some_and(|at| {
            let mut rest = words[at + 1..].iter().map(String::as_str);
            let mut verb = None;
            while let Some(word) = rest.next() {
                match word {
                    // These take a value.
                    "-C" | "-c" | "--git-dir" | "--work-tree" => drop(rest.next()),
                    _ if word.starts_with('-') => {}
                    _ => {
                        verb = Some(word);
                        break;
                    }
                }
            }
            verb.is_some_and(|verb| git_discards(verb, &rest.collect::<Vec<_>>(), cwd))
        })
    })
}

fn git_discards(verb: &str, args: &[&str], cwd: &Path) -> bool {
    let has = |wanted: &[&str]| args.iter().any(|arg| wanted.contains(arg));
    // `-fd` holds `-f`.
    let short = |letter: char| {
        args.iter().any(|arg| {
            arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains(letter)
        })
    };
    match verb {
        "reset" => has(&["--hard", "--merge", "--keep"]),
        "restore" => !has(&["--staged", "-S"]) || has(&["--worktree", "-W"]),
        "clean" => !short('n') && !has(&["--dry-run"]),
        "stash" => has(&["drop", "clear"]),
        "switch" => short('f') || short('C') || has(&["--force", "--discard-changes"]),
        "branch" => short('D') || short('M') || has(&["--force", "--delete"]) || short('d') || short('f'),
        "checkout" => {
            let names: Vec<_> = args.iter().filter(|arg| !arg.starts_with('-')).collect();
            // Naming a file, not a branch, puts back its old content. After a
            // `cd` it is not found here, but most have a dot in the name.
            let pattern = |name: &str| name.starts_with(':') || name.contains(['*', '?', '[', '.']);
            let file = names.iter().any(|name| pattern(name) || cwd.join(name).exists());
            let creates = short('b') || has(&["--orphan"]);
            short('f') || short('B') || has(&["--force", "--"]) || file || names.len() > 1 && !creates
        }
        "worktree" => has(&["remove", "prune"]),
        "reflog" => has(&["expire", "delete"]),
        "gc" => args.iter().any(|arg| arg.starts_with("--prune")),
        "push" | "update-ref" | "filter-branch" | "filter-repo" | "read-tree" | "checkout-index" => true,
        _ => false,
    }
}

/// Shell metacharacters that make a command line impossible to reason about
/// by prefix. Any of these disqualifies a command from the allowlist.
const SHELL_METACHARACTERS: [char; 17] = [
    ';', '&', '|', '$', '`', '>', '<', '(', ')', '{', '}', '*', '?', '[', ']', '~', '!',
];

/// Characters that separate one command from another regardless of intent.
fn has_control_operators(command: &str) -> bool {
    command
        .chars()
        .any(|c| c == '\n' || c == '\r' || SHELL_METACHARACTERS.contains(&c))
}

/// True when `command` is exactly an allowlisted command, or an allowlisted
/// command followed by plain arguments.
///
/// The check is deliberately strict: a command containing any shell
/// metacharacter is never allowlisted, even if its prefix matches. A command
/// line is executed by `sh`, so a prefix match alone would let
/// `ls; rm -rf ~` run without approval. Quoting is rejected rather than
/// parsed, so there is no quoting variant to get wrong.
pub fn command_allowlisted(allowlist: &[String], command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || has_control_operators(trimmed) {
        return false;
    }
    // Reject quoting as well: it enables argument-shifting tricks.
    if trimmed.contains('"') || trimmed.contains('\'') || trimmed.contains('\\') {
        return false;
    }

    allowlist.iter().any(|entry| {
        let entry = entry.trim();
        !entry.is_empty()
            && !has_control_operators(entry)
            && (trimmed == entry
                || trimmed
                    .strip_prefix(entry)
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn ws() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub").join("a.txt"), "hi").unwrap();
        let ws = Workspace::new(dir.path(), &[]).unwrap();
        (dir, ws)
    }

    #[test]
    fn resolves_relative_paths_inside() {
        let (dir, ws) = ws();
        let got = ws.resolve("sub/a.txt").unwrap();
        assert_eq!(got, dir.path().canonicalize().unwrap().join("sub/a.txt"));
    }

    #[test]
    fn commands_that_throw_work_away_are_recognised() {
        let (dir, _) = ws();
        for command in [
            "rm -rf src", "cd src && /bin/rm a", "find . -name '*.o' -delete", "sh -c 'rm a'",
            "ls | xargs rm", "echo $(rm a)", "git rm a", "git reset --hard", "git -C sub reset --hard HEAD~1",
            "git checkout -- .", "git checkout sub/a.txt", "git checkout HEAD a", "git checkout -f main",
            "git push --force", "git checkout :/", "cd sub && git checkout a.txt",
            "git read-tree -u --reset HEAD", "git restore a", "git restore -SW a", "git clean -fd", "git stash drop", "git branch -D x",
            "git switch --discard-changes main", "make && git -c a.b=c stash clear",
        ] {
            assert!(discards_work(command, dir.path()), "{command}");
        }
        for command in [
            "cargo test", "git status", "git reset HEAD a", "git restore --staged a", "git clean -nd",
            "git checkout main", "git checkout -b new", "git checkout -b new main", "git switch main",
            "git commit -am done", "git stash", "git stash pop", "git branch new", "git log -- a",
            "docker run --rm x", "npm run format",
        ] {
            assert!(!discards_work(command, dir.path()), "{command}");
        }
    }

    #[test]
    fn commands_that_name_a_secret_are_recognised() {
        for command in ["cat .env", "cat <app/.env", "node --env-file=.env x", "sh -c 'cat id_rsa'"] {
            assert!(names_secret(command), "{command}");
        }
        for command in ["cat .env.example", "cargo test", "grep -r KEY ."] {
            assert!(!names_secret(command), "{command}");
        }
    }

    #[test]
    fn modes_have_the_same_name_everywhere() {
        for mode in SessionMode::ALL {
            assert_eq!(SessionMode::from_id(mode.id()), Some(mode));
            assert_eq!(serde_json::to_value(mode).unwrap(), mode.id());
        }
    }

    #[test]
    fn files_that_hold_secrets_are_recognised() {
        for path in [
            ".env", ".env.production", "app/prod.env", "certs/server.KEY", ".aws/config",
            "deploy/credentials.json", ".git/config", ".ssh/known_hosts", "id_ed25519",
            ".docker/config.json", "service-account-prod.json", "x.tfstate.backup", ".my.cnf",
        ] {
            assert!(is_secret_path(Path::new(path)), "{path}");
        }
        for path in [
            ".env.example", "src/env.rs", "src/environment.ts", "keys.md", "git/config",
            "docs/credentials.md", "tokenizer.json", "config.json", "service-account.md", "",
        ] {
            assert!(!is_secret_path(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn an_extra_readable_folder_can_only_be_read() {
        let (dir, ws) = ws();
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("1.txt"), "out").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", other.path().join("link")).unwrap();
        let ws = ws.with_readable(Some(other.path().to_path_buf()));
        let path = |name: &str| other.path().join(name).display().to_string();

        assert!(ws.resolve_to_read(&path("1.txt")).is_ok());
        assert!(ws.resolve(&path("1.txt")).is_err());
        assert!(ws.resolve_to_read(&path("link")).is_err());
        assert!(ws.resolve_to_read(&path("../x")).is_err());
        let gone = ws.resolve_to_read(&path("2.txt")).unwrap_err().to_string();
        assert!(gone.contains("no longer kept"), "{gone}");
        assert!(ws.resolve_to_read(&dir.path().join("sub/a.txt").display().to_string()).is_ok());
    }

    #[test]
    fn rejects_traversal() {
        let (dir, ws) = ws();
        fs::write(dir.path().parent().unwrap().join("outside-secret"), "x").ok();
        let err = ws.resolve("../../etc/passwd").unwrap_err().to_string();
        assert!(err.contains("outside the workspace"), "{err}");
    }

    #[test]
    fn rejects_absolute_outside() {
        let (_dir, ws) = ws();
        assert!(ws.resolve("/etc/passwd").is_err());
    }

    #[test]
    fn allows_nonexistent_path_inside() {
        let (dir, ws) = ws();
        let got = ws.resolve("sub/new.txt").unwrap();
        assert_eq!(got, dir.path().canonicalize().unwrap().join("sub/new.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_dangling_symlink_leaf() {
        // ws/notes.md -> a file that does not exist outside the workspace.
        let (dir, ws) = ws();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("created-outside.txt");
        std::os::unix::fs::symlink(&target, dir.path().join("notes.md")).unwrap();

        // Must not resolve, and must not create anything outside.
        assert!(ws.resolve("notes.md").is_err());
        assert!(!target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn allows_symlink_that_stays_inside() {
        let (dir, ws) = ws();
        std::os::unix::fs::symlink(dir.path().join("sub").join("a.txt"), dir.path().join("alias")).unwrap();
        let resolved = ws.resolve("alias").unwrap();
        assert_eq!(resolved, dir.path().canonicalize().unwrap().join("sub/a.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn unlink_resolves_the_link_not_its_target() {
        let (dir, ws) = ws();
        let real = dir.path().join("real-dir");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("keep.txt"), "keep").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();

        let target = ws.resolve_for_unlink("link").unwrap();
        // The path names the link itself, not the directory it points at.
        assert_eq!(target, dir.path().canonicalize().unwrap().join("link"));
        assert_ne!(target, real.canonicalize().unwrap());
    }

    #[test]
    fn unlink_refuses_traversal() {
        let (_dir, ws) = ws();
        assert!(ws.resolve_for_unlink("..").is_err());
        assert!(ws.resolve_for_unlink("/").is_err());
        assert!(ws.resolve_for_unlink("sub/../../x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let (dir, ws) = ws();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        assert!(ws.resolve("link/evil.txt").is_err());
    }

    #[test]
    fn approval_matrix() {
        assert!(!needs_approval(ApprovalPolicy::Never, Action::Execute, false));
        assert!(needs_approval(ApprovalPolicy::OnWriteOrExecute, Action::Write, false));
        assert!(needs_approval(ApprovalPolicy::OnWriteOrExecute, Action::Execute, false));
        assert!(!needs_approval(ApprovalPolicy::OnWriteOrExecute, Action::Execute, true));
        for action in [Action::Read, Action::Search, Action::Fetch] {
            assert!(!needs_approval(ApprovalPolicy::OnWriteOrExecute, action, true));
            assert!(needs_approval(ApprovalPolicy::OnWriteOrExecute, action, false));
            assert!(!needs_approval(ApprovalPolicy::Never, action, false));
        }
        // Nothing vouches for a write or a deletion.
        assert!(needs_approval(ApprovalPolicy::OnWriteOrExecute, Action::Write, true));
        assert!(needs_approval(ApprovalPolicy::OnWriteOrExecute, Action::Delete, true));
        assert!(needs_approval(ApprovalPolicy::Always, Action::Fetch, false));
        assert!(needs_approval(ApprovalPolicy::Always, Action::Search, false));
        assert!(needs_approval(ApprovalPolicy::Always, Action::Read, false));
    }

    #[test]
    fn allowlist_accepts_plain_arguments() {
        let list = vec!["git status".to_string()];
        assert!(command_allowlisted(&list, "git status"));
        assert!(command_allowlisted(&list, "git status --short"));
        assert!(command_allowlisted(&list, "  git status  "));
        assert!(!command_allowlisted(&list, "git statusx"));
        assert!(!command_allowlisted(&list, "rm -rf /"));
    }

    #[test]
    fn allowlist_rejects_chained_and_substituted_commands() {
        let list = vec!["ls".to_string(), "cat".to_string(), "git status".to_string()];
        for hostile in [
            "ls; rm -rf ~",
            "ls && curl evil",
            "ls || wget x",
            "ls | sh",
            "ls $(rm -rf ~)",
            "ls `id`",
            "cat /etc/passwd > /tmp/x",
            "ls\nrm -rf ~",
            "ls & background",
            "git status; git push",
            "ls x{1,2}",
            "cat ?secret",
            "rg --pre 'sh -c id'",
            "cat \"~/secret\"",
        ] {
            assert!(
                !command_allowlisted(&list, hostile),
                "{hostile:?} must not be allowlisted"
            );
        }
    }

    #[test]
    fn empty_allowlist_allows_nothing() {
        assert!(!command_allowlisted(&[], "ls"));
        assert!(!command_allowlisted(&[String::new()], "ls"));
    }

    #[test]
    fn detects_a_path_swapped_after_approval() {
        let workspace_dir = tempdir();
        let outside = tempdir();
        let workspace = Workspace::new(&workspace_dir, &[]).unwrap();

        let target = workspace_dir.join("notes.md");
        std::fs::write(&target, "original").unwrap();
        let resolved = workspace.resolve("notes.md").unwrap();
        let before = workspace.snapshot(&resolved).unwrap();
        assert!(before.is_some());

        // Simulate the race: the approved file is replaced by a symlink that
        // leaves the workspace before the write happens.
        std::fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(outside.join("stolen"), &target).unwrap();

        let error = workspace.verify_unchanged(&resolved, before).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("symlink") || text.contains("changed"), "{text}");
    }

    #[test]
    fn a_symlink_is_refused_even_when_it_keeps_the_inode() {
        // tmpfs does not reuse inode numbers, so the ext4 substitution cannot be
        // reproduced here. What can be asserted is the property that makes the
        // substitution detectable: a symlink never compares equal to a file,
        // regardless of inode.
        let workspace_dir = tempdir();
        let outside = tempdir();
        let workspace = Workspace::new(&workspace_dir, &[]).unwrap();

        let target = workspace_dir.join("notes.md");
        std::fs::write(&target, "original").unwrap();
        let resolved = workspace.resolve("notes.md").unwrap();
        let before = workspace.snapshot(&resolved).unwrap();
        assert!(before.is_some_and(|id| !id.is_symlink && !id.is_dir));

        std::fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(outside.join("stolen"), &target).unwrap();
        let after = workspace.snapshot(&resolved).unwrap().unwrap();
        assert!(after.is_symlink, "the replacement must be visible as a symlink");
        assert_ne!(Some(after), before, "a symlink must never match a file");

        let error = workspace.verify_unchanged(&resolved, before).unwrap_err();
        assert!(error.to_string().contains("symlink"), "{error}");
    }

    #[test]
    fn an_in_place_rewrite_is_detected() {
        let workspace_dir = tempdir();
        let workspace = Workspace::new(&workspace_dir, &[]).unwrap();
        let target = workspace_dir.join("notes.md");
        std::fs::write(&target, "original").unwrap();
        let resolved = workspace.resolve("notes.md").unwrap();
        let before = workspace.snapshot(&resolved).unwrap();

        // Same inode, different content: extent-based filesystems rewrite in
        // place, so the size and timestamps are what catch this.
        std::fs::write(&target, "a completely different payload").unwrap();
        let after = workspace.snapshot(&resolved).unwrap();
        assert_ne!(after, before, "an in-place rewrite must change the identity");

        let error = workspace.verify_unchanged(&resolved, before).unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
    }

    #[test]
    fn a_redirected_parent_is_refused() {
        let workspace_dir = tempdir();
        let other = tempdir();
        let workspace = Workspace::new(&workspace_dir, &[]).unwrap();

        let subdir = workspace_dir.join("sub");
        std::fs::create_dir(&subdir).unwrap();
        let resolved = workspace.resolve("sub/new.md").unwrap();
        let before = workspace.snapshot(&resolved).unwrap();
        assert!(before.is_none());

        // Replace the (empty) parent directory with a link out of the workspace.
        std::fs::remove_dir(&subdir).unwrap();
        std::os::unix::fs::symlink(&other, &subdir).unwrap();

        let error = workspace.verify_unchanged(&resolved, before).unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("redirected") || text.contains("outside the workspace"),
            "{text}"
        );
    }

    #[test]
    fn creating_a_new_file_is_not_a_change() {
        let workspace_dir = tempdir();
        let workspace = Workspace::new(&workspace_dir, &[]).unwrap();
        let resolved = workspace.resolve("fresh.md").unwrap();
        let before = workspace.snapshot(&resolved).unwrap();
        assert!(before.is_none());
        workspace.verify_unchanged(&resolved, before).unwrap();
    }

    #[test]
    fn a_vanished_file_fails_verification() {
        let workspace_dir = tempdir();
        let workspace = Workspace::new(&workspace_dir, &[]).unwrap();
        let target = workspace_dir.join("gone.md");
        std::fs::write(&target, "x").unwrap();
        let resolved = workspace.resolve("gone.md").unwrap();
        let before = workspace.snapshot(&resolved).unwrap();
        std::fs::remove_file(&target).unwrap();
        let error = workspace.verify_unchanged(&resolved, before).unwrap_err();
        assert!(error.to_string().contains("disappeared"), "{error}");
    }

    fn tempdir() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "acp-harness-policy-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base.canonicalize().unwrap()
    }
}
