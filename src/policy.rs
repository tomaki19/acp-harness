//! Containment rules: which paths a tool may touch and which operations need
//! human approval.
//!
//! Every filesystem tool routes through [`Workspace::resolve`]. It rejects
//! traversal, absolute paths outside the roots, and symlinks that escape. This
//! is the single choke point — do not add filesystem access that bypasses it.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::ApprovalPolicy;

/// The set of directories a session is allowed to read and write.
#[derive(Debug, Clone)]
pub struct Workspace {
    roots: Vec<PathBuf>,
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
        Ok(Self { roots })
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

    /// The device and inode of `path`, without following a final symlink.
    /// `None` means the entry does not exist, which is expected for a create.
    fn identity(path: &Path) -> Result<Option<(u64, u64)>> {
        use std::os::unix::fs::MetadataExt;
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Some((metadata.dev(), metadata.ino()))),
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
    pub fn verify_unchanged(&self, path: &Path, expected: Option<(u64, u64)>) -> Result<()> {
        match Self::identity(path)? {
            Some(actual) if Some(actual) == expected => {}
            Some(_) => bail!(
                "{} changed after it was approved; refusing to continue",
                path.display()
            ),
            None if expected.is_none() => {}
            None => bail!("{} disappeared after it was approved", path.display()),
        }
        // The entry that will be written is a real file or directory now, so
        // canonicalising it validates every component the write will traverse.
        let parent = match path.parent() {
            Some(parent) => parent,
            None => path,
        };
        let real_parent = if parent.exists() {
            parent
                .canonicalize()
                .with_context(|| format!("resolving {}", parent.display()))?
        } else {
            // The parent is created by the tool itself; validate the root side.
            path.ancestors()
                .find(|candidate| candidate.exists())
                .and_then(|existing| existing.canonicalize().ok())
                .ok_or_else(|| anyhow::anyhow!("no existing ancestor for {}", path.display()))?
        };
        self.ensure_inside(&real_parent)?;
        self.ensure_inside(path)
    }

    pub fn snapshot(&self, path: &Path) -> Result<Option<(u64, u64)>> {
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

impl Action {
    /// Whether this action mutates or executes anything outside the process.
    pub fn is_mutating(self) -> bool {
        matches!(self, Action::Write | Action::Delete | Action::Execute)
    }

    pub fn is_execute(self) -> bool {
        matches!(self, Action::Execute)
    }
}

/// Decides whether an action must be confirmed by the user.
pub fn needs_approval(policy: ApprovalPolicy, action: Action, allowlisted: bool) -> bool {
    match policy {
        ApprovalPolicy::Never => false,
        ApprovalPolicy::Always => true,
        ApprovalPolicy::OnWriteOrExecute => {
            if action.is_execute() && allowlisted {
                return false;
            }
            action.is_mutating()
        }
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
        assert!(!needs_approval(ApprovalPolicy::OnWriteOrExecute, Action::Read, false));
        assert!(!needs_approval(ApprovalPolicy::OnWriteOrExecute, Action::Search, false));
        assert!(!needs_approval(ApprovalPolicy::OnWriteOrExecute, Action::Fetch, false));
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
        assert!(error.to_string().contains("changed"), "{error}");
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
