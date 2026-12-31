//! Session persistence: the *continual harness* shape.
//!
//! A session survives process exit. Each session has a directory under the
//! configured store, holding the transcript as JSON. Writes are atomic
//! (temporary file, then rename) so a crash mid-write cannot leave a session
//! that later fails to load.
//!
//! What is stored is deliberately the same structure the loop uses in memory —
//! [`ConversationState`] — rather than a rendering of it. Anything the harness
//! needs to continue (notes, the compaction summary, the message list) round
//! trips without translation.

use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::agent::context::ConversationState;

/// On-disk format version. Bumped when the stored shape changes; loading a
/// version this build does not understand is an error rather than a silent
/// misinterpretation.
const FORMAT_VERSION: u32 = 1;

/// The persisted form of a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub version: u32,
    /// Session id as the client knows it.
    pub session_id: String,
    /// Workspace the session was created in, so a resume in the wrong
    /// directory can be refused rather than silently run elsewhere.
    pub cwd: PathBuf,
    /// Unix seconds, for humans reading the store.
    pub updated_at: u64,
    /// Number of prompt turns served across the session's whole life.
    pub turns: usize,
    #[serde(flatten)]
    pub state: PersistedState,
}

/// [`ConversationState`], as stored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedState {
    pub messages: Vec<crate::llm::Message>,
    pub notes: Option<String>,
    pub summary: Option<String>,
    /// Absent from sessions stored before project instructions existed.
    #[serde(default)]
    pub instruction_dirs: Vec<PathBuf>,
    /// Stored so that a restart does not reset the session's limit.
    #[serde(default)]
    pub advice_calls: usize,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
}

impl From<&ConversationState> for PersistedState {
    fn from(state: &ConversationState) -> Self {
        Self {
            messages: state.messages.clone(),
            notes: state.notes.clone(),
            summary: state.summary.clone(),
            instruction_dirs: state.instruction_dirs.clone(),
            advice_calls: state.advice_calls,
            model: state.model.clone(),
            reasoning_effort: state.reasoning_effort.clone(),
            mode: state.mode.clone(),
        }
    }
}

impl From<PersistedState> for ConversationState {
    fn from(persisted: PersistedState) -> Self {
        ConversationState {
            messages: persisted.messages,
            // A resumed session starts without a cache to protect.
            shown_notes: persisted.notes.clone(),
            notes: persisted.notes,
            summary: persisted.summary,
            instruction_dirs: persisted.instruction_dirs,
            advice_calls: persisted.advice_calls,
            decision_failures: 0,
            turns: 0,
            model: persisted.model,
            reasoning_effort: persisted.reasoning_effort,
            mode: persisted.mode,
        }
    }
}

/// A directory of sessions.
#[derive(Debug, Clone)]
pub struct SessionStore {
    root: PathBuf,
}

impl SessionStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The default store: `$XDG_STATE_HOME/acp-harness/sessions`, falling back
    /// to `~/.local/state/acp-harness/sessions`. State, not config: it is
    /// variable data that should survive but need not be backed up.
    pub fn default_root() -> PathBuf {
        if let Some(state_home) = std::env::var_os("XDG_STATE_HOME") {
            return PathBuf::from(state_home).join("acp-harness").join("sessions");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("acp-harness")
                .join("sessions");
        }
        std::env::temp_dir().join("acp-harness-sessions")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path of a session's transcript.
    ///
    /// The id is used as a single filename component and validated, so a client
    /// cannot supply `../` and write outside the store.
    fn path_for(&self, session_id: &str) -> Result<PathBuf> {
        if session_id.is_empty() {
            anyhow::bail!("session id is empty");
        }
        if session_id.len() > 128 {
            anyhow::bail!("session id is too long");
        }
        let safe = session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
        if !safe || session_id.contains("..") || session_id.starts_with('.') {
            anyhow::bail!("session id contains unsafe characters: {session_id:?}");
        }
        Ok(self.root.join(format!("{session_id}.json")))
    }

    /// The folder for a session's tool output that was too long to show.
    pub fn outputs(&self, session_id: &str) -> Option<PathBuf> {
        self.path_for(session_id).ok()?;
        Some(self.root.join("outputs").join(session_id))
    }

    /// Writes the session. Atomic: a partial write cannot be observed.
    pub async fn save(&self, session_id: &str, cwd: &Path, state: &ConversationState) -> Result<()> {
        let path = self.path_for(session_id)?;
        let record = SessionRecord {
            version: FORMAT_VERSION,
            session_id: session_id.to_string(),
            cwd: cwd.to_path_buf(),
            updated_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default(),
            turns: state.turns,
            state: PersistedState::from(state),
        };
        let json = serde_json::to_vec_pretty(&record).context("serialising session")?;

        let dir = self.root.clone();
        let path_for_write = path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            // Transcripts hold source code and command output, so only the
            // owner may read them. A folder that exists keeps its mode.
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .with_context(|| format!("creating {}", dir.display()))?;
            // Write beside the target, then rename: rename is atomic within a
            // filesystem, so a reader sees either the old or the new file.
            let temporary = path_for_write.with_extension("json.tmp");
            write_private(&temporary, &json)
                .with_context(|| format!("writing {}", temporary.display()))?;
            std::fs::rename(&temporary, &path_for_write)
                .with_context(|| format!("replacing {}", path_for_write.display()))?;
            Ok(())
        })
        .await
        .context("session save task")??;
        Ok(())
    }

    /// Loads a session, returning its state and the workspace it belongs to.
    pub async fn load(&self, session_id: &str) -> Result<(ConversationState, PathBuf, usize)> {
        let path = self.path_for(session_id)?;
        let raw = tokio::fs::read(&path)
            .await
            .with_context(|| format!("no stored session at {}", path.display()))?;
        let record: SessionRecord = serde_json::from_slice(&raw)
            .with_context(|| format!("parsing {}", path.display()))?;
        if record.version != FORMAT_VERSION {
            anyhow::bail!(
                "session {} was written in format version {}, this build reads version {}",
                session_id,
                record.version,
                FORMAT_VERSION
            );
        }
        let turns = record.turns;
        let cwd = record.cwd;
        let mut state = ConversationState::from(record.state);
        state.turns = turns;
        Ok((state, cwd, turns))
    }

    /// Whether a session is stored.
    pub fn exists(&self, session_id: &str) -> bool {
        self.path_for(session_id).map(|p| p.exists()).unwrap_or(false)
    }

    /// Stored sessions, newest first.
    pub async fn list(&self) -> Result<Vec<SessionSummary>> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || -> Result<Vec<SessionSummary>> {
            let mut summaries = Vec::new();
            let entries = match std::fs::read_dir(&root) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(summaries),
                Err(error) => return Err(error).with_context(|| format!("reading {}", root.display())),
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Ok(raw) = std::fs::read(&path) else { continue };
                let Ok(record) = serde_json::from_slice::<SessionRecord>(&raw) else {
                    // A corrupt file must not hide the healthy ones.
                    continue;
                };
                summaries.push(SessionSummary {
                    session_id: record.session_id,
                    cwd: record.cwd,
                    updated_at: record.updated_at,
                    turns: record.turns,
                });
            }
            summaries.sort_by_key(|summary| std::cmp::Reverse(summary.updated_at));
            Ok(summaries)
        })
        .await
        .context("session list task")?
    }
}

/// Most files kept per session. The oldest is dropped for a new one.
const MAX_OUTPUTS: usize = 40;
/// Folders not written to for this long are removed.
const OUTPUTS_EXPIRE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// Saves a tool's output as the next numbered file in `folder`.
pub fn save_output(folder: &Path, text: &str) -> std::io::Result<PathBuf> {
    // Subagents share the folder.
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = WRITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
    let mut numbers: Vec<u64> = std::fs::read_dir(folder)?
        .flatten()
        .filter_map(|entry| entry.path().file_stem()?.to_str()?.parse().ok())
        .collect();
    numbers.sort_unstable();
    let next = numbers.last().map_or(1, |last| last + 1);
    let file = |number: u64| folder.join(format!("{number}.txt"));
    let surplus = (numbers.len() + 1).saturating_sub(MAX_OUTPUTS);
    for number in numbers.into_iter().take(surplus) {
        std::fs::remove_file(file(number))?;
    }
    // `read_file` takes a NUL byte as a sign of binary content.
    write_private(&file(next), text.replace('\0', "\u{FFFD}").as_bytes())?;
    if next == 1 {
        expire_outputs(folder);
    }
    Ok(file(next))
}

/// Removes the output folders of sessions that ended long ago.
fn expire_outputs(folder: &Path) {
    let Some(entries) = folder.parent().and_then(|all| std::fs::read_dir(all).ok()) else { return };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|time| time.elapsed().is_ok_and(|age| age > OUTPUTS_EXPIRE));
        if old && entry.path() != folder {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Writes a file only its owner can read, even over a leftover with wider
/// permissions.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)
}

/// One row of [`SessionStore::list`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub cwd: PathBuf,
    pub updated_at: u64,
    pub turns: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Message;

    fn populated() -> ConversationState {
        let mut state = ConversationState::new();
        state.push(Message::user("do the thing"));
        state.push(Message::assistant("done"));
        state.notes = Some("remember the flag".into());
        state.summary = Some("earlier: setup".into());
        state.turns = 4;
        state
    }

    #[test]
    fn saved_output_is_numbered_private_and_limited() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        assert!(store.outputs("../x").is_none());
        let old = store.outputs("old").unwrap();
        save_output(&old, "x").unwrap();
        let long_ago = std::time::SystemTime::now() - 2 * OUTPUTS_EXPIRE;
        std::fs::File::open(&old).unwrap().set_modified(long_ago).unwrap();

        let folder = store.outputs("new").unwrap();
        for _ in 0..MAX_OUTPUTS + 2 {
            save_output(&folder, "a\0b").unwrap();
        }
        assert!(!old.exists());
        assert!(!folder.join("2.txt").exists() && folder.join("3.txt").exists());
        let last = folder.join(format!("{}.txt", MAX_OUTPUTS + 2));
        assert_eq!(std::fs::read_to_string(&last).unwrap(), "a\u{FFFD}b");
        assert_eq!(std::fs::metadata(&last).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn round_trips_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let cwd = Path::new("/work/project");

        store.save("sess-1", cwd, &populated()).await.unwrap();
        let (state, loaded_cwd, turns) = store.load("sess-1").await.unwrap();

        assert_eq!(loaded_cwd, cwd);
        assert_eq!(turns, 4);
        assert_eq!(state.turns, 4);
        assert_eq!(state.messages.len(), 2);
        assert_eq!(state.messages[0].content.as_deref(), Some("do the thing"));
        assert_eq!(state.notes.as_deref(), Some("remember the flag"));
        assert_eq!(state.summary.as_deref(), Some("earlier: setup"));
    }

    #[tokio::test]
    async fn load_missing_session_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        assert!(store.load("nope").await.is_err());
        assert!(!store.exists("nope"));
    }

    #[tokio::test]
    async fn save_overwrites_atomically_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        let mut state = populated();
        store.save("s", Path::new("/a"), &state).await.unwrap();
        state.push(Message::user("second"));
        store.save("s", Path::new("/a"), &state).await.unwrap();

        let (loaded, _, _) = store.load("s").await.unwrap();
        assert_eq!(loaded.messages.len(), 3);
        // No leftover .tmp files in the store.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[tokio::test]
    async fn rejects_path_traversal_in_session_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        for hostile in ["../escape", "/etc/passwd", "..", ".hidden", "a/b", ""] {
            let result = store.save(hostile, Path::new("/w"), &ConversationState::new()).await;
            assert!(result.is_err(), "{hostile:?} must be rejected");
        }
    }

    #[tokio::test]
    async fn rejects_an_unknown_format_version() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        store.save("s", Path::new("/w"), &populated()).await.unwrap();

        // Rewrite the version to something from the future.
        let path = dir.path().join("s.json");
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        record["version"] = serde_json::json!(99);
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

        let error = store.load("s").await.unwrap_err().to_string();
        assert!(error.contains("format version"), "{error}");
    }

    #[tokio::test]
    async fn lists_sessions_newest_first_and_skips_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path());
        store.save("old", Path::new("/w"), &populated()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        store.save("new", Path::new("/w"), &populated()).await.unwrap();
        std::fs::write(dir.path().join("broken.json"), b"{not json").unwrap();

        let listed = store.list().await.unwrap();
        let ids: Vec<_> = listed.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, vec!["new", "old"], "{ids:?}");
    }

    #[tokio::test]
    async fn transcripts_are_private_and_remember_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let store = SessionStore::new(&root);

        let mut state = populated();
        state.model = Some("remote/m".into());
        state.reasoning_effort = Some("high".into());
        store.save("s", Path::new("/w"), &state).await.unwrap();

        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&root), mode(&root.join("s.json"))), (0o700, 0o600));

        // A leftover with wide permissions must not pass them on.
        std::fs::write(root.join("s.json.tmp"), "").unwrap();
        let wide = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(root.join("s.json.tmp"), wide).unwrap();
        store.save("s", Path::new("/w"), &state).await.unwrap();
        assert_eq!(mode(&root.join("s.json")), 0o600);

        let (loaded, _, _) = store.load("s").await.unwrap();
        assert_eq!(loaded.model.as_deref(), Some("remote/m"));
        assert_eq!(loaded.reasoning_effort.as_deref(), Some("high"));
    }
}
