//! What a command that runs without a question must not reach.
//!
//! The sandbox confines a command to the workspace. That is not enough when
//! nobody looks at the command first: the workspace holds keys, which would be
//! sent to the model's endpoint, and files that programs outside the sandbox
//! obey, such as git hooks.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use super::fs::SKIP_DIRS;
use crate::policy::is_secret_path;

/// Files and folders that configure programs outside the sandbox.
const CONFIGURES: [&str; 17] = [
    ".vscode",
    ".idea",
    ".husky",
    ".cargo",
    ".devcontainer",
    ".yarn",
    ".mvn",
    ".claude",
    ".agents",
    ".github",
    ".githooks",
    ".gitmodules",
    ".mcp.json",
    ".yarnrc",
    ".yarnrc.yml",
    ".pre-commit-config.yaml",
    ".bazelrc",
];
/// The same inside `.git`, where everything else has to stay writable.
const CONFIGURES_GIT: [&str; 4] = ["hooks", "config", "config.worktree", "info"];
/// Parts of a repository's data without configuration, and with many files.
const SKIP_IN_GIT: [&str; 5] = ["objects", "refs", "logs", "lfs", "worktrees"];

#[derive(Debug, Default)]
pub struct Guard {
    /// Shown as empty.
    pub secrets: Vec<PathBuf>,
    pub read_only: Vec<PathBuf>,
    /// Folders that must not be moved away, with what is protected in them.
    pub fixed: Vec<PathBuf>,
    /// What each protected name is, by device and inode.
    pub(super) identities: BTreeMap<PathBuf, (u64, u64)>,
}

impl Guard {
    pub fn of(roots: &[PathBuf]) -> Self {
        let mut guard = Self::default();
        for root in roots {
            guard.protect_repository(roots, root);
            let walker = walkdir::WalkDir::new(root).min_depth(1).max_depth(24).into_iter();
            let walker = walker.filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                // Its `modules` holds the repositories of submodules.
                let in_git = entry.path().parent().is_some_and(is_repository);
                name == ".git"
                    || !entry.file_type().is_dir()
                    || !(SKIP_DIRS.contains(&&*name) || in_git && SKIP_IN_GIT.contains(&&*name))
            });
            for entry in walker {
                // What cannot be listed here cannot be read by the command either.
                let Ok(entry) = entry else { continue };
                let (name, path) = (entry.file_name().to_string_lossy(), entry.path());
                if entry.file_type().is_dir() && is_repository(path) {
                    guard.fixed.push(path.to_path_buf());
                    guard.protect_repository(roots, path);
                } else if name == ".git" || CONFIGURES.contains(&&*name) {
                    guard.protect(roots, path);
                } else if !entry.file_type().is_dir()
                    // Without its config, git does not work.
                    && !path.parent().is_some_and(is_repository)
                    && is_secret_path(path.strip_prefix(root).unwrap_or(path))
                    && let Some(real) = inside(roots, path)
                    && real.is_file()
                {
                    guard.secrets.push(real);
                }
            }
        }
        guard
    }

    /// `path` may be a `.git`, that of a submodule, or a bare repository.
    fn protect_repository(&mut self, roots: &[PathBuf], path: &Path) {
        if is_repository(path) {
            CONFIGURES_GIT.iter().for_each(|name| self.protect(roots, &path.join(name)));
        }
    }

    fn protect(&mut self, roots: &[PathBuf], path: &Path) {
        let Ok(metadata) = std::fs::symlink_metadata(path) else { return };
        self.identities.insert(path.to_path_buf(), (metadata.dev(), metadata.ino()));
        if let Some(real) = inside(roots, path) {
            self.read_only.push(real);
        }
    }

    /// Protected names that are new in `after`, or no longer the same file. A
    /// mount can only protect what exists.
    pub fn changed(&self, after: &Self) -> Vec<PathBuf> {
        let same = |path: &PathBuf, id| self.identities.get(path) == Some(id);
        let changed = after.identities.iter().filter(|(path, id)| !same(path, id));
        changed.map(|(path, _)| path.clone()).collect()
    }

    pub fn had(&self, path: &Path) -> bool {
        self.identities.contains_key(path)
    }

    /// Mounts, to come after those of the workspace.
    pub fn mounts(&self) -> Vec<String> {
        let mut args = Vec::new();
        let mut mount = |flag: &str, from: &Path, to: &Path| {
            let text = |path: &Path| path.to_string_lossy().to_string();
            args.extend([flag.to_string(), text(from), text(to)]);
        };
        // A folder that is a mount of its own cannot be renamed.
        self.fixed.iter().for_each(|path| mount("--bind", path, path));
        self.read_only.iter().for_each(|path| mount("--ro-bind", path, path));
        self.secrets.iter().for_each(|path| mount("--ro-bind", Path::new("/dev/null"), path));
        args
    }

    /// For a command that failed, maybe because of the guard.
    pub fn explain(&self, roots: &[PathBuf]) -> String {
        const SHOWN: usize = 8;
        let list = |paths: &[PathBuf]| {
            let shown = paths.iter().take(SHOWN).map(|path| {
                let inside = roots.iter().find_map(|root| path.strip_prefix(root).ok());
                inside.unwrap_or(path).display().to_string()
            });
            let more = if paths.len() > SHOWN { ", …" } else { "" };
            shown.collect::<Vec<_>>().join(", ") + more
        };
        let mut text = String::new();
        if !self.read_only.is_empty() {
            text.push_str(&format!(
                " Read-only: {}. Change one with write_file or edit_file, which asks the user.",
                list(&self.read_only)
            ));
        }
        if !self.secrets.is_empty() {
            text.push_str(&format!(
                " Shown as empty, since they may hold secrets: {}. A command that names one asks \
                 the user, and then sees them all.",
                list(&self.secrets)
            ));
        }
        text
    }
}

/// Whether git would take a folder for a repository's data, now or once a
/// command completed it.
fn is_repository(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == ".git") && path.is_dir()
        || path.join("HEAD").symlink_metadata().is_ok() && path.join("objects").is_dir()
}

/// The real path, if it is in the workspace. Nothing else can be reached.
fn inside(roots: &[PathBuf], path: &Path) -> Option<PathBuf> {
    let real = path.canonicalize().ok()?;
    roots.iter().any(|root| real.starts_with(root)).then_some(real)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_a_command_must_not_reach() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for file in [
            ".git/hooks/x", ".git/config", ".git/index", ".git/HEAD", ".git/objects/a",
            ".git/modules/sub/HEAD", ".git/modules/sub/objects/a", ".git/modules/sub/config",
            "app/.env", "app/.vscode/tasks.json",
            "src/a.rs", "node_modules/p/.env", ".env.example",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        std::os::unix::fs::symlink("app/.env", root.join("link.env")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", root.join("other.env")).unwrap();

        let roots = [root.clone()];
        let guard = Guard::of(&roots);
        assert!(guard.secrets.iter().all(|path| *path == root.join("app/.env")), "{:?}", guard.secrets);
        assert_eq!(guard.secrets.len(), 2, "{:?}", guard.secrets);
        let mut read_only = guard.read_only.clone();
        read_only.sort();
        let expected = [".git/config", ".git/hooks", ".git/modules/sub/config", "app/.vscode"]
            .map(|path| root.join(path));
        assert_eq!(read_only, expected);
        assert_eq!(guard.fixed, [root.join(".git"), root.join(".git/modules/sub")]);

        assert!(guard.changed(&Guard::of(&roots)).is_empty());
        std::fs::write(root.join(".mcp.json"), "x").unwrap();
        std::fs::rename(root.join("app/.vscode"), root.join("old")).unwrap();
        std::fs::create_dir(root.join("app/.vscode")).unwrap();
        let changed = guard.changed(&Guard::of(&roots));
        assert_eq!(changed, [root.join(".mcp.json"), root.join("app/.vscode")]);
        assert!(guard.had(&changed[1]) && !guard.had(&changed[0]));
    }
}
