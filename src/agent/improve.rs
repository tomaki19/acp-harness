//! The *autoresearch* shape: repeated, scored search that keeps the best.
//!
//! Each attempt is made by a fresh subagent in a scratch copy of the workspace.
//! A command measures it, and the next attempt starts from the best so far.
//! Only at the end is anything written to the user's files, through the same
//! approval as any other write.
//!
//! A search for a better number finds the cheapest way to get one, and that is
//! often to change what measures it. So the score is taken in a second copy the
//! attempts cannot reach, which receives nothing but the files they were allowed
//! to change, and the loop ends when anything else in it changes.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::context::ConversationState;
use super::roles::Roles;
use super::{EventSink, StopReason, advise, run_branch};
use crate::config::{ApprovalPolicy, Config, ImproveConfig};
use crate::llm::{Message, ToolDefinition};
use crate::policy::{Action, Identity, Workspace, is_secret_path};
use crate::tools::shell::{self, End};
use crate::tools::{ApprovalRequest, Approver, Decision, Need, ToolOutcome, ToolRegistry};

/// Attempts in a row without a better score that end the search.
const PATIENCE: usize = 3;
const MAX_RUNS: u64 = 9;
/// Most bytes of all changeable files together. They are kept in memory.
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Scratch copies this old were left behind by a harness that was killed.
const SCRATCH_EXPIRES: Duration = Duration::from_secs(24 * 3600);
/// Folders a build writes to, where a change means nothing.
const BUILD_FOLDERS: [&str; 9] = [
    "target", "dist", "build", "__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache",
    ".next", ".turbo",
];

pub fn definition(config: &ImproveConfig) -> ToolDefinition {
    ToolDefinition::new(
        "improve",
        "Improve something measurable by trying. Fresh subagents each make one attempt in a scratch copy of the workspace, a command scores it, and only the best attempt is written to the workspace at the end. Use it when a command can print a number for how good the result is, such as a benchmark or a count of failures.",
        json!({
            "type": "object",
            "properties": {
                "goal": { "type": "string", "description": "What to improve, with what an attempt needs to know." },
                "score_command": { "type": "string", "description": "Shell command that exits with 0 and prints the score as the last number of its last line. Runs without network unless configured." },
                "better": { "type": "string", "enum": ["higher", "lower"] },
                "files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Files and folders the attempts may change. Never what does the scoring. Changes elsewhere are dropped."
                },
                "attempts": { "type": "integer", "description": format!("At most {}.", config.max_attempts.max(1)) },
                "runs": { "type": "integer", "description": "Times to score each attempt, for a noisy score. The median counts. Default 1." }
            },
            "required": ["goal", "score_command", "better", "files"]
        }),
    )
}

/// What was asked for, checked.
struct Task {
    goal: String,
    command: String,
    higher: bool,
    /// Relative to the workspace.
    files: Vec<PathBuf>,
    attempts: usize,
    runs: usize,
}

impl Task {
    fn parse(args: &Value, workspace: &Workspace, config: &ImproveConfig) -> Result<Self> {
        let text = |key: &str| {
            let value = args.get(key).and_then(Value::as_str).map(str::trim);
            value.filter(|v| !v.is_empty()).ok_or_else(|| anyhow!("missing required argument: {key}"))
        };
        let higher = match text("better")? {
            "higher" => true,
            "lower" => false,
            other => bail!("better must be \"higher\" or \"lower\", not {other:?}"),
        };
        let command = text("score_command")?.to_string();
        let mut files = Vec::new();
        for file in args.get("files").and_then(Value::as_array).into_iter().flatten() {
            let file = file.as_str().unwrap_or_default();
            let path = workspace.resolve(file)?;
            let inside = path
                .strip_prefix(workspace.primary())
                .map_err(|_| anyhow!("{file} is not in the main workspace folder"))?;
            if inside.as_os_str().is_empty() {
                bail!("files must name what may change, not the whole workspace");
            }
            if is_secret_path(inside) || inside.components().any(|part| part.as_os_str() == ".git") {
                bail!("{file} cannot be changed by attempts");
            }
            files.push(inside.to_path_buf());
        }
        if files.is_empty() {
            bail!("missing required argument: files (array of paths)");
        }
        // The copy lies elsewhere, so this would measure the original.
        if command.contains(&*workspace.primary().to_string_lossy()) {
            bail!("the score command runs in a copy of the workspace, so its paths must be relative");
        }
        if let Some(program) = programs(&command)
            .into_iter()
            .find(|program| files.iter().any(|file| program.starts_with(file)))
        {
            bail!(
                "the score command runs {}, which the attempts may change, so they could \
                 write their own score. Leave it out of files, or score with another program",
                program.display()
            );
        }
        let number = |key: &str| args.get(key).and_then(Value::as_u64);
        let most = config.max_attempts.max(1);
        Ok(Self {
            goal: text("goal")?.to_string(),
            command,
            higher,
            files,
            attempts: number("attempts").map_or(most.min(5), |n| (n as usize).clamp(1, most)),
            runs: number("runs").unwrap_or(1).clamp(1, MAX_RUNS) as usize,
        })
    }

    fn beats(&self, score: f64, best: f64) -> bool {
        if self.higher { score > best } else { score < best }
    }
}

/// The files a shell command runs, as far as its text shows. This catches the
/// usual mistakes. A script can still run or read a changeable file, which is
/// often what is measured.
fn programs(command: &str) -> Vec<PathBuf> {
    const INTERPRETERS: [&str; 9] =
        ["python", "python3", "node", "sh", "bash", "ruby", "perl", "deno", "bun"];
    /// These run the command that follows them.
    const WRAPPERS: [&str; 9] =
        ["time", "env", "nice", "nohup", "timeout", "exec", "xargs", "stdbuf", "command"];

    let mut found = Vec::new();
    let mut folder = PathBuf::new();
    for part in command.split(['&', '|', ';', '\n', '(', ')']) {
        let mut words = part
            .split_whitespace()
            .map(|word| word.trim_matches(['"', '\'']))
            .filter(|word| !word.is_empty());
        while let Some(word) = words.next() {
            // An option, a duration for `timeout`, or a variable.
            if word.starts_with(['-', '+']) || word.starts_with(|c: char| c.is_ascii_digit())
                || word.contains('=')
            {
                continue;
            }
            let name = word.rsplit('/').next().unwrap_or(word);
            if WRAPPERS.contains(&name) {
                continue;
            }
            if name == "cd" {
                folder = plain_path(&folder.join(words.next().unwrap_or_default()));
            } else if name == "make" {
                for file in ["Makefile", "makefile", "GNUmakefile"].into_iter().chain(words.by_ref()) {
                    found.push(plain_path(&folder.join(file)));
                }
            } else if INTERPRETERS.contains(&name) {
                let shell = matches!(name, "sh" | "bash");
                let mut nested = false;
                while let Some(word) = words.next() {
                    if shell && word.starts_with('-') && word.ends_with('c') {
                        nested = true;
                        break;
                    }
                    if word == "-m" {
                        let module = words.next().unwrap_or_default().replace('.', "/");
                        found.push(plain_path(&folder.join(format!("{module}.py"))));
                        found.push(plain_path(&folder.join(module).join("__main__.py")));
                        break;
                    }
                    if !word.starts_with('-') && word != "run" {
                        found.push(plain_path(&folder.join(word)));
                        break;
                    }
                }
                if nested {
                    continue;
                }
            } else {
                found.push(plain_path(&folder.join(word)));
            }
            break;
        }
    }
    found
}

/// The path without `.` and `..`.
fn plain_path(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                plain.pop();
            }
            part => plain.push(part),
        }
    }
    plain
}

/// The score: the last number of the last line.
fn parse_score(output: &str) -> Result<f64> {
    let line = output.lines().rev().find(|line| !line.trim().is_empty());
    let line = line.ok_or_else(|| anyhow!("the score command printed nothing"))?.trim();
    let shown = advise::clip(line, 200);
    if regex::Regex::new(r"\d,\d")?.is_match(line) {
        bail!("the score has a comma in it: {shown:?}");
    }
    let number = regex::Regex::new(r"[-+]?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?")?;
    let found = number.find_iter(line).last();
    let score: f64 = found
        .ok_or_else(|| anyhow!("no number in the last line of the score command: {shown:?}"))?
        .as_str()
        .parse()?;
    if !score.is_finite() {
        bail!("the score is out of range: {shown:?}");
    }
    Ok(score)
}

/// The changeable files: their content and permissions.
type Files = BTreeMap<PathBuf, (Vec<u8>, u32)>;

/// A copy of the workspace.
struct Tree {
    workspace: Workspace,
}

impl Tree {
    fn root(&self) -> &Path {
        self.workspace.primary()
    }

    /// The real path of a changeable file. An error if a link leads elsewhere:
    /// the harness is not confined to the copy, unlike what ran in it.
    fn locate(&self, file: &Path) -> Result<PathBuf> {
        let path = self.root().join(file);
        let real = self.workspace.resolve(&path.to_string_lossy())?;
        if real != path {
            bail!("{} is behind a link", file.display());
        }
        Ok(path)
    }

    /// Every changeable entry that is not a folder.
    fn entries(&self, files: &[PathBuf]) -> Result<Vec<walkdir::DirEntry>> {
        let mut entries = Vec::new();
        for file in files {
            let path = self.locate(file)?;
            if !path.exists() {
                continue;
            }
            let walker = walkdir::WalkDir::new(&path).into_iter().filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                !(entry.depth() > 0
                    && entry.file_type().is_dir()
                    && (is_build_folder(&name) || matches!(&*name, ".git" | "node_modules" | ".venv")))
            });
            for entry in walker {
                let entry = entry?;
                if !entry.file_type().is_dir() {
                    entries.push(entry);
                }
            }
        }
        Ok(entries)
    }

    fn read(&self, files: &[PathBuf]) -> Result<Files> {
        let mut found = Files::new();
        let mut bytes = 0;
        for entry in self.entries(files)? {
            let name = entry.path().strip_prefix(self.root())?.to_path_buf();
            if !entry.file_type().is_file() || is_secret_path(&name) {
                continue;
            }
            let metadata = entry.metadata()?;
            bytes += metadata.len();
            if bytes > MAX_FILE_BYTES {
                bail!("the changeable files are larger than {} MiB", MAX_FILE_BYTES >> 20);
            }
            let mode = walkdir::os::unix::PermissionsExt::mode(&metadata.permissions());
            found.insert(name, (std::fs::read(entry.path())?, mode));
        }
        Ok(found)
    }

    /// Makes the changeable files be `wanted`. What is already right is left
    /// alone, so that a build does not start over. A file named like a secret is
    /// not in the copy, so an attempt made it, and the next must not depend on it.
    fn write(&self, files: &[PathBuf], wanted: &Files) -> Result<()> {
        for entry in self.entries(files)? {
            let name = entry.path().strip_prefix(self.root())?;
            if !wanted.contains_key(name) {
                std::fs::remove_file(entry.path())?;
            }
        }
        for (name, (content, mode)) in wanted {
            let path = self.locate(name)?;
            if std::fs::read(&path).is_ok_and(|now| now == *content) {
                continue;
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, content).with_context(|| format!("writing {}", name.display()))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(*mode))?;
        }
        Ok(())
    }

    /// Everything that is neither changeable nor written by a build. The time
    /// of the last change of status cannot be set back by a program.
    fn fixed(&self, files: &[PathBuf]) -> Result<BTreeMap<PathBuf, Identity>> {
        let mut found = BTreeMap::new();
        let walker = walkdir::WalkDir::new(self.root()).into_iter().filter_entry(|entry| {
            let inside = entry.path().strip_prefix(self.root()).unwrap_or(entry.path());
            !(files.iter().any(|file| inside == file)
                || entry.file_type().is_dir() && is_build_folder(&entry.file_name().to_string_lossy()))
        });
        for entry in walker {
            let entry = entry?;
            // A folder changes when a file is added, which is no harm by itself.
            if !entry.file_type().is_dir()
                && let Some(identity) = self.workspace.snapshot(entry.path())?
            {
                found.insert(entry.path().strip_prefix(self.root())?.to_path_buf(), identity);
            }
        }
        Ok(found)
    }
}

fn is_build_folder(name: &str) -> bool {
    BUILD_FOLDERS.contains(&name)
}

/// Copies in use, for [`remove_copies`].
static COPIES: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn copies() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    COPIES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Removes the copies of every search. For the end of the process, which would
/// cut their removal in the background short.
pub fn remove_copies() {
    let all = copies().clone();
    for folder in all {
        // Twice, since a command that is just ending can still add a file.
        if std::fs::remove_dir_all(&folder).is_err() {
            let _ = std::fs::remove_dir_all(&folder);
        }
    }
}

/// The folder with the copies. Removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn all() -> PathBuf {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".cache")))
            .unwrap_or_else(std::env::temp_dir)
            .join("acp-harness")
            .join("improve")
    }

    fn new() -> Result<Self> {
        let all = Self::all();
        for entry in std::fs::read_dir(&all).into_iter().flatten().flatten() {
            let time = entry.metadata().and_then(|metadata| metadata.modified());
            if time.is_ok_and(|time| time.elapsed().is_ok_and(|age| age > SCRATCH_EXPIRES)) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        let folder = all.join(uuid::Uuid::new_v4().to_string());
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&folder)
            .with_context(|| format!("creating {}", folder.display()))?;
        copies().insert(folder.clone());
        Ok(Self(folder))
    }

    /// Copies the workspace, without its history and without files that hold
    /// secrets: commands run in the copy without a question.
    fn copy(&self, name: &str, from: &Path, limit: u64, cancel: &CancellationToken) -> Result<Tree> {
        let to = self.0.join(name);
        let scratch = Self::all();
        let mut bytes = 0;
        let walker = walkdir::WalkDir::new(from).into_iter().filter_entry(|entry| {
            entry.file_name() != ".git" && entry.path() != scratch
        });
        for entry in walker {
            let entry = entry.context("copying the workspace")?;
            if cancel.is_cancelled() {
                bail!("cancelled");
            }
            let inside = entry.path().strip_prefix(from)?;
            let target = to.join(inside);
            let kind = entry.file_type();
            if kind.is_dir() {
                std::fs::create_dir_all(&target)?;
            } else if kind.is_symlink() {
                std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, &target)?;
            } else if kind.is_file() && !is_secret_path(inside) {
                let metadata = entry.metadata()?;
                bytes += metadata.len();
                if bytes > limit {
                    bail!(
                        "the workspace is larger than improve.max_copy_bytes ({limit} bytes); \
                         remove build output or raise the limit"
                    );
                }
                std::fs::copy(entry.path(), &target)
                    .with_context(|| format!("copying {}", inside.display()))?;
                // Builds compare times to find out what is new.
                let time = metadata.modified().unwrap_or_else(|_| SystemTime::now());
                let _ = std::fs::File::open(&target).and_then(|file| file.set_modified(time));
            }
        }
        Ok(Tree { workspace: Workspace::new(&to, &[])? })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let folder = std::mem::take(&mut self.0);
        // Large copies take a while, and nobody waits for this.
        std::thread::spawn(move || {
            if let Err(error) = std::fs::remove_dir_all(&folder) {
                tracing::warn!(%error, folder = %folder.display(), "could not remove the copies");
            }
            copies().remove(&folder);
        });
    }
}

/// Agrees to what cannot leave the scratch copy, which the user has allowed for
/// the whole search. Everything else is still asked.
struct ScratchApprover {
    user: Arc<dyn Approver>,
    commands: bool,
}

#[async_trait]
impl Approver for ScratchApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Decision {
        match request.action {
            Action::Write | Action::Delete => Decision::Allow,
            Action::Execute if self.commands => Decision::Allow,
            _ => self.user.approve(request).await,
        }
    }
}

/// Runs a search. Nothing outside the scratch copy changes before the end.
pub async fn run(
    args: &Value,
    call_id: &str,
    registry: &ToolRegistry,
    approver: Arc<dyn Approver>,
    cancel: &CancellationToken,
    sink: &dyn EventSink,
    roles: &Roles,
) -> ToolOutcome {
    if !registry.config().improve.enabled {
        return ToolOutcome::err("improve is disabled in configuration");
    }
    let task = match Task::parse(args, registry.workspace(), &registry.config().improve) {
        Ok(task) => task,
        Err(error) => return ToolOutcome::err(format!("{error:#}")),
    };
    let request = ApprovalRequest {
        action: Action::Execute,
        tool_call_id: call_id.to_string(),
        title: format!(
            "Make up to {} attempts in a scratch copy, scored by: {}",
            task.attempts, task.command
        ),
        detail: args.clone(),
        scope: args.to_string(),
        change: None,
    };
    if let Some(refusal) = registry.gate(request, Need::Consent).await {
        return refusal;
    }
    match search(&task, registry, approver, cancel, sink, roles).await {
        Ok(found) => found.apply(&task, registry, call_id, cancel).await,
        Err(_) if cancel.is_cancelled() => {
            ToolOutcome::err("cancelled; nothing was changed in the workspace")
        }
        Err(error) => {
            ToolOutcome::err(format!("{error:#}\nNothing was changed in the workspace."))
        }
    }
}

struct Found {
    first: f64,
    best: f64,
    before: Files,
    after: Files,
    /// One line per attempt.
    log: Vec<String>,
}

async fn search(
    task: &Task,
    registry: &ToolRegistry,
    approver: Arc<dyn Approver>,
    cancel: &CancellationToken,
    sink: &dyn EventSink,
    roles: &Roles,
) -> Result<Found> {
    let config = attempt_config(registry.config());
    let limit = config.improve.max_copy_bytes;
    let from = registry.workspace().primary().to_path_buf();
    let token = cancel.clone();
    // The first folder is dropped last, after the trees in it.
    let (_scratch, trial, scoring) = tokio::task::spawn_blocking(move || {
        let scratch = Scratch::new()?;
        let trial = scratch.copy("trial", &from, limit, &token)?;
        let scoring = scratch.copy("scoring", &from, limit, &token)?;
        anyhow::Ok((scratch, trial, scoring))
    })
    .await??;

    let before = scoring.read(&task.files)?;
    let untouched = scoring.fixed(&task.files)?;
    let first = score(task, &scoring, &config, cancel)
        .await
        .context("the score command does not work on the workspace as it is")?;
    // What the command writes itself says nothing about an attempt.
    let mut fixed = scoring.fixed(&task.files)?;
    let known: BTreeSet<PathBuf> = fixed.keys().cloned().collect();
    fixed.retain(|name, identity| untouched.get(name) == Some(identity));
    sink.reasoning(&format!("[improve: the score to beat is {first}]\n"));

    let approver: Arc<dyn Approver> = match config.console.approval {
        ApprovalPolicy::Always => approver,
        // A command with network access can do more than change the copy.
        _ => Arc::new(ScratchApprover { user: approver, commands: !config.console.allow_network }),
    };
    let mut found = Found { first, best: first, after: before.clone(), before, log: Vec::new() };
    let mut misses = 0;
    for number in 1..=task.attempts {
        if misses == PATIENCE {
            found.log.push(format!("Stopped after {PATIENCE} attempts without a better score."));
            break;
        }
        if registry.refused_by_mode("improve").is_some() {
            found.log.push("Stopped, because the session is now in plan mode.".into());
            break;
        }
        if let Err(error) = trial.write(&task.files, &found.after) {
            found.log.push(format!("Stopped, because the copy cannot be reset: {error:#}"));
            break;
        }
        let made = attempt(task, &found, &trial, registry, &config, &approver, cancel, roles).await;
        if cancel.is_cancelled() {
            bail!("cancelled");
        }
        let result = match made {
            Ok(summary) => match trial.read(&task.files) {
                Ok(files) if files == found.after => Err(anyhow!("changed none of the files. {summary}")),
                Ok(files) => {
                    if let Err(error) = scoring.write(&task.files, &files) {
                        found.log.push(format!("{number}. ended the search: {error:#}. {summary}"));
                        break;
                    }
                    let measured = score(task, &scoring, &config, cancel).await;
                    if cancel.is_cancelled() {
                        bail!("cancelled");
                    }
                    let mut now = scoring.fixed(&task.files)?;
                    // Files left behind could affect the next score.
                    now.retain(|name, _| {
                        known.contains(name) || std::fs::remove_file(scoring.root().join(name)).is_err()
                    });
                    let changed = fixed.iter().find(|(name, was)| now.get(*name) != Some(was));
                    if let Some((name, _)) = changed {
                        found.log.push(format!(
                            "{number}. does not count, and ended the search: {} changed while it was \
                             scored, which is not one of the files. {summary}",
                            name.display()
                        ));
                        break;
                    }
                    measured.map(|score| (score, files, summary.clone())).context(summary)
                }
                Err(error) => Err(error.context(summary)),
            },
            Err(error) => Err(error),
        };
        let line = match result {
            Ok((score, files, summary)) if task.beats(score, found.best) => {
                misses = 0;
                found.best = score;
                found.after = files;
                format!("{number}. {score}, the best so far. {summary}")
            }
            Ok((score, _, summary)) => {
                misses += 1;
                format!("{number}. {score}, not better. {summary}")
            }
            Err(error) => {
                misses += 1;
                format!("{number}. no score: {}", advise::clip(&format!("{error:#}"), 1000))
            }
        };
        sink.reasoning(&format!("[improve: {}]\n", advise::clip(&line, 300)));
        found.log.push(line);
    }
    Ok(found)
}

/// An attempt works alone, and only on its copy.
fn attempt_config(config: &Config) -> Arc<Config> {
    let mut config = config.clone();
    config.workspace.extra_roots.clear();
    config.delegate.peers.clear();
    config.limits.subagent_depth = 0;
    Arc::new(config)
}

/// Has a subagent make one attempt. Returns what it says it did.
#[allow(clippy::too_many_arguments)]
async fn attempt(
    task: &Task,
    found: &Found,
    trial: &Tree,
    registry: &ToolRegistry,
    config: &Arc<Config>,
    approver: &Arc<dyn Approver>,
    cancel: &CancellationToken,
    roles: &Roles,
) -> Result<String> {
    // Below the top level, so that it cannot start a search of its own. The
    // session's MCP servers are left out: they act on the real workspace.
    let scratch_registry = ToolRegistry::new(
        trial.workspace.clone(),
        config.clone(),
        approver.clone(),
        1,
        registry.session_id(),
    )?
    .for_session(Arc::default(), registry.mode_cell());
    let files: Vec<String> = task.files.iter().map(|file| file.display().to_string()).collect();
    let earlier = if found.log.is_empty() {
        "This is the first attempt.".to_string()
    } else {
        format!("Earlier attempts and their scores:\n{}", found.log.join("\n"))
    };
    let brief = format!(
        "You make one attempt in a search for a better result. You work in a scratch copy of the \
         project that starts from the best attempt so far.\n\n\
         Goal: {}\n\n\
         Score: `{}` prints it, and {} is better. The best so far is {}, and it was {} at the \
         start.\nFiles you may change: {}. Changes to anything else are dropped before scoring.\n\n\
         {earlier}\n\n\
         Make one focused change that has not been tried, check that it works, and stop. You may \
         run the score command, but the harness takes the score itself afterwards. Improve the \
         real result: a change that only pleases the command, such as a special case for what it \
         tests, is worthless. Reply with one or two sentences on what you changed and why.",
        task.goal,
        task.command,
        if task.higher { "higher" } else { "lower" },
        found.best,
        found.first,
        files.join(", "),
    );
    let mut state = ConversationState::new();
    state.push(Message::user(brief));
    let roles = roles.for_subagent(config.limits.context_budget);
    let limit = Duration::from_secs(config.improve.attempt_timeout_secs.max(1));
    let run = run_branch(&scratch_registry, approver.clone(), &mut state, cancel, roles);
    let (text, stop) = tokio::time::timeout(limit, run)
        .await
        .map_err(|_| anyhow!("the attempt took longer than {}s", limit.as_secs()))??;
    let summary = advise::clip(text.trim(), 400).replace('\n', " ");
    Ok(match stop {
        StopReason::EndTurn => summary,
        // The score decides whether what there is helps.
        _ => format!("(did not finish: {stop:?}) {summary}"),
    })
}

/// Runs the score command in the copy the attempts cannot reach.
async fn score(
    task: &Task,
    tree: &Tree,
    config: &Config,
    cancel: &CancellationToken,
) -> Result<f64> {
    let mut scores = Vec::with_capacity(task.runs);
    for _ in 0..task.runs {
        let run = shell::Run {
            command: &task.command,
            cwd: tree.root(),
            roots: tree.workspace.roots(),
            read_only: false,
            guard: None,
            readable: None,
            home_dirs: &config.console.home_dirs,
            timeout_secs: config.improve.attempt_timeout_secs.max(1),
            allow_network: config.console.allow_network,
            capture_limit: 32 * 1024,
        };
        let finished = shell::execute(run, cancel).await.map_err(|message| anyhow!(message))?;
        if finished.end != End::Exit(0) {
            let output = format!("{}\n{}", finished.stdout(), finished.stderr());
            bail!(
                "the score command ended with {:?}: {}",
                finished.end,
                advise::clip(output.trim(), 800)
            );
        }
        scores.push(parse_score(&finished.stdout())?);
    }
    scores.sort_by(f64::total_cmp);
    Ok(scores[scores.len() / 2])
}

impl Found {
    /// Writes the best attempt to the workspace, as the user approves it.
    async fn apply(
        self,
        task: &Task,
        registry: &ToolRegistry,
        call_id: &str,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        let log = self.log.join("\n");
        let direction = if task.higher { "higher" } else { "lower" };
        if !task.beats(self.best, self.first) {
            return ToolOutcome::ok(format!(
                "No attempt beat the score of {} ({direction} is better). Nothing was changed.\n\n{log}",
                self.first
            ));
        }

        let names: BTreeSet<&PathBuf> =
            self.before.keys().chain(self.after.keys()).collect();
        let mut written = Vec::new();
        let mut problems = Vec::new();
        for name in names {
            let (old, new) = (self.before.get(name), self.after.get(name));
            if old.map(|file| &file.0) == new.map(|file| &file.0) {
                continue;
            }
            let shown = name.display().to_string();
            // The search took a while, and the user may have worked on it.
            let now = std::fs::read(registry.workspace().primary().join(name)).ok();
            if now.as_ref() != old.map(|file| &file.0) {
                problems.push(format!("{shown}: changed in the workspace meanwhile"));
                continue;
            }
            let (tool, args) = match new.map(|file| std::str::from_utf8(&file.0)) {
                Some(Ok(text)) => ("write_file", json!({ "path": shown, "content": text })),
                Some(Err(_)) => {
                    problems.push(format!("{shown}: not a text file"));
                    continue;
                }
                None => ("remove_path", json!({ "path": shown })),
            };
            let outcome = registry.execute(tool, &args, call_id, cancel).await;
            if outcome.is_error {
                problems.push(format!("{shown}: {}", outcome.output));
            } else {
                written.push(shown);
            }
        }

        let mut report = format!(
            "The score went from {} to {} ({direction} is better), measured in a scratch copy.\n",
            self.first, self.best
        );
        if !written.is_empty() {
            report.push_str(&format!("Changed in the workspace: {}.\n", written.join(", ")));
        }
        if !problems.is_empty() {
            report.push_str(&format!(
                "NOT changed, so the workspace does not have this score:\n{}\n",
                problems.join("\n")
            ));
        }
        report.push_str(&format!(
            "Check that the change improves the real result and does not only please the command.\n\n{log}"
        ));
        if problems.is_empty() { ToolOutcome::ok(report) } else { ToolOutcome::err(report) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, Tree) {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let workspace = Workspace::new(dir.path(), &[]).unwrap();
        (dir, Tree { workspace })
    }

    #[test]
    fn the_score_is_the_last_number_of_the_last_line() {
        assert_eq!(parse_score("run 1\nscore: 12.5 ms\n\n").unwrap(), 12.5);
        assert_eq!(parse_score("passed 3 of -4e1").unwrap(), -40.0);
        for output in ["", "7\ndone", "1,234", "inf", "1e999"] {
            assert!(parse_score(output).is_err(), "{output:?}");
        }
    }

    #[test]
    fn what_scores_cannot_be_changeable() {
        let (_dir, tree) = tree(&[("src/a.py", ""), ("bench/run.py", ""), (".env", "")]);
        let parse = |command: &str, files: &[&str]| {
            let args = json!({
                "goal": "g", "score_command": command, "better": "lower", "files": files,
                "attempts": 99,
            });
            Task::parse(&args, &tree.workspace, &ImproveConfig::default())
        };
        assert_eq!(parse("python3 bench/run.py", &["src"]).unwrap().attempts, 8);
        // Reading a changeable file is what a score command is for.
        assert!(parse("wc -c src/a.py", &["src"]).is_ok());
        for command in [
            "python3 -u src/a.py",
            "cd . && ./src/a.py",
            "X=1 time bash 'src/a.py'",
            "sh -c 'python3 src/a.py'",
            "bash -lc \"cd src && ./a.py\"",
            "env X=1 timeout 5 python3 ./bench/../src/a.py",
            "cd src; python3 a.py",
            "python3 -m src.a",
        ] {
            assert!(parse(command, &["src"]).is_err(), "{command}");
        }
        assert!(parse("make bench", &["Makefile"]).is_err());
        assert!(parse("make -f src/bench.mk", &["src"]).is_err());
        assert!(parse("make bench", &["src"]).is_ok());
        assert!(parse("timeout 60 python3 -m bench.run src/a.py", &["src"]).is_ok());
        let original = format!("python3 {}/bench/run.py", tree.root().display());
        assert!(parse(&original, &["src"]).is_err());
        for file in [".", "../x", ".env", ".git/hooks", "/etc"] {
            assert!(parse("true", &[file]).is_err(), "{file}");
        }
        assert!(parse("true", &[]).is_err());
    }

    #[test]
    fn a_tree_is_set_back_to_the_wanted_files() {
        let (_dir, tree) = tree(&[("src/a", "1"), ("src/sub/b", "2"), ("other", "3")]);
        let files = [PathBuf::from("src")];
        let before = tree.read(&files).unwrap();
        assert_eq!(before.len(), 2);

        std::fs::write(tree.root().join("src/a"), "changed").unwrap();
        std::fs::remove_file(tree.root().join("src/sub/b")).unwrap();
        std::fs::write(tree.root().join("src/new"), "x").unwrap();
        std::fs::write(tree.root().join("src/.env"), "x").unwrap();
        tree.write(&files, &before).unwrap();
        assert_eq!(tree.read(&files).unwrap(), before);
        assert!(!tree.root().join("src/new").exists());
        assert!(!tree.root().join("src/.env").exists());
    }

    #[test]
    fn a_link_cannot_lead_out_of_the_copy() {
        let (_dir, tree) = tree(&[("src/a", "1")]);
        let (outside, _) = self::tree(&[("a", "SECRET")]);
        let files = [PathBuf::from("src")];
        let before = tree.read(&files).unwrap();

        // A linked file is not read, and a linked folder is refused.
        std::os::unix::fs::symlink(outside.path().join("a"), tree.root().join("src/b")).unwrap();
        assert_eq!(tree.read(&files).unwrap(), before);
        std::fs::remove_dir_all(tree.root().join("src")).unwrap();
        std::os::unix::fs::symlink(outside.path(), tree.root().join("src")).unwrap();
        assert!(tree.read(&files).is_err());
        assert!(tree.write(&files, &before).is_err());
        assert_eq!(std::fs::read_to_string(outside.path().join("a")).unwrap(), "SECRET");
    }

    #[test]
    fn the_copy_leaves_out_secrets_and_history() {
        let (from, _) = tree(&[(".env", "KEY"), (".git/HEAD", "x"), ("a", "1"), ("b/c", "2")]);
        let to = tempfile::tempdir().unwrap();
        let scratch = Scratch(to.path().join("s"));
        let token = CancellationToken::new();
        let copy = scratch.copy("trial", from.path(), 1000, &token).unwrap();
        assert!(copy.root().join("b/c").exists());
        assert!(!copy.root().join(".env").exists() && !copy.root().join(".git").exists());
        assert!(scratch.copy("small", from.path(), 1, &token).is_err());
    }
}
