//! Console tool.
//!
//! Two containments matter here:
//!
//! * **Environment**: the child gets a scrubbed environment, never the
//!   harness's own (no inherited API keys).
//! * **Network**: when `allow_network` is false the command runs inside an
//!   isolated network namespace via `unshare --net`, so it has no route out.
//!   If that cannot be established the command is refused rather than silently
//!   run with network access — a sandbox that only appears to be one is worse
//!   than none.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::ToolOutcome;
use super::guard::Guard;
use crate::agent::session::SessionStore;
use crate::config::Config;

/// Variables the child inherits. Everything else is dropped.
const ENV_KEEP: [&str; 4] = ["LANG", "LC_ALL", "TERM", "TMPDIR"];

/// A command and what it may touch.
#[derive(Debug, Clone, Copy)]
pub struct Run<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    /// Writable, unless `read_only`.
    pub roots: &'a [PathBuf],
    pub read_only: bool,
    /// What is out of reach in them.
    pub guard: Option<&'a Guard>,
    /// A folder to read besides them, if it exists.
    pub readable: Option<&'a Path>,
    /// Readable places in the home directory besides [`READABLE_IN_HOME`].
    pub home_dirs: &'a [PathBuf],
    pub timeout_secs: u64,
    pub allow_network: bool,
    /// Bytes kept of the start and of the end of each output stream.
    pub capture_limit: usize,
}

/// The sandbox a command will be run inside.
enum Sandbox {
    /// Arguments to pass to `bwrap` before the command itself.
    Bubblewrap(Vec<String>),
    /// `bwrap` is not installed, so no command may run.
    BubblewrapMissing,
}

/// Builds the bubblewrap invocation that contains a command.
///
/// The mount plan is the security boundary: system paths are read-only, the
/// workspace roots are the only writable host content, `$HOME` is empty but for
/// toolchains, bound **read-only** (see [`READABLE_IN_HOME`]), and `/tmp` and `/run` are fresh tmpfs mounts so host
/// sockets (Docker, the session D-Bus bus) are unreachable. `--unshare-all`
/// drops the network unless the configuration allows it. Commands are confined
/// to the workspace because nothing else writable exists.
///
/// Order matters: `$HOME` is set up before the workspace roots, because a later
/// mount over a path wins and would hide a workspace that lies in the home.
async fn sandbox_prefix(run: &Run<'_>) -> Sandbox {
    if !bwrap_available().await {
        return Sandbox::BubblewrapMissing;
    }
    Sandbox::Bubblewrap(mount_plan(run))
}

/// The full bwrap argument list. Shared by the availability probe and the real
/// invocation so the two can never disagree about what is mounted.
fn mount_plan(run: &Run<'_>) -> Vec<String> {
    // Real directories to bind read-only. `/bin`, `/sbin`, `/lib*` are NOT here:
    // they are created as symlinks below, and mounting over a symlink fails.
    const SYSTEM_PATHS: [&str; 3] = ["/usr", "/etc", "/opt"];
    let mut args: Vec<String> = Vec::new();

    // A minimal root: the usual symlinks for the loader and coreutils.
    for (name, target) in [("/bin", "/usr/bin"), ("/sbin", "/usr/sbin"), ("/lib", "/usr/lib")] {
        args.push("--symlink".into());
        args.push(target.into());
        args.push(name.into());
    }
    for (name, target) in [("/lib64", "/usr/lib64"), ("/lib32", "/usr/lib32")] {
        if Path::new(target).exists() {
            args.push("--symlink".into());
            args.push(target.into());
            args.push(name.into());
        }
    }

    // Read-only system directories. Only bind the ones that exist, since bwrap
    // fails on a missing source.
    for path in SYSTEM_PATHS {
        let source = Path::new(path);
        if source.is_dir() {
            args.extend(["--ro-bind".into(), path.into(), path.into()]);
        }
    }

    // `--dev` provides /dev/null and friends; `--proc` a private process table.
    args.extend(["--proc".into(), "/proc".into()]);
    args.extend(["--dev".into(), "/dev".into()]);

    // Fresh /tmp and /run: no host sockets, no temp-file leakage.
    args.extend(["--tmpfs".into(), "/tmp".into()]);
    args.extend(["--tmpfs".into(), "/run".into()]);
    args.extend(["--tmpfs".into(), "/var/tmp".into()]);

    let home = home_dir();
    let mut home_dirs = run.home_dirs.to_vec();
    for (_, folder) in toolchain_homes(run.allow_network) {
        if home.as_ref().is_some_and(|home| folder.starts_with(home)) {
            home_dirs.push(folder);
        } else {
            args.extend(bind("--ro-bind", &folder));
            for name in ["credentials", "credentials.toml"] {
                let file = folder.join(name);
                if file.exists() {
                    args.extend(["--ro-bind".into(), "/dev/null".into(), file.to_string_lossy().into()]);
                }
            }
        }
    }
    let readable = run.readable.filter(|folder| folder.is_dir());
    let mut roots = RootMounts { roots: run.roots, flag: "--bind", covers: Vec::new() };
    if run.read_only {
        roots.flag = "--ro-bind";
    }
    if let Some(guard) = run.guard {
        roots.covers = guard.mounts();
        if run.read_only {
            // Nothing is writable, so only the secrets are left to cover.
            roots.covers = Guard { secrets: guard.secrets.clone(), ..Guard::default() }.mounts();
        }
    }
    args.extend(home_and_root_mounts(home.as_deref(), &home_dirs, roots, readable));

    if !run.allow_network {
        // Unshare every namespace, including the network.
        args.push("--unshare-all".into());
    } else {
        // Still isolate user, PID, IPC and UTS; keep networking.
        args.extend(
            ["--unshare-user", "--unshare-pid", "--unshare-ipc", "--unshare-uts"]
                .into_iter()
                .map(str::to_string),
        );
    }
    args.push("--die-with-parent".into());
    // A new session detaches from the controlling terminal.
    args.push("--new-session".into());
    args.extend(["--chdir".into(), run.cwd.to_string_lossy().to_string()]);

    args
}

/// What a command may read in the home directory: toolchains. Everything else
/// is hidden, because whatever a command prints is sent to the model endpoint,
/// and a list of secrets to hide is never complete.
const READABLE_IN_HOME: [&str; 25] = [
    ".cargo",
    ".rustup",
    ".local/bin",
    ".local/lib",
    ".local/share/uv",
    ".local/share/pipx",
    ".local/share/mise",
    ".local/share/pnpm",
    ".local/share/fnm",
    ".nvm",
    ".pyenv",
    ".rbenv",
    ".asdf",
    ".volta",
    ".bun",
    ".deno",
    ".sdkman",
    ".ghcup",
    ".opam",
    ".juliaup",
    "go/bin",
    "go/pkg",
    ".m2/repository",
    ".gradle/caches",
    ".gradle/wrapper",
];

/// Credentials that stay hidden even in a readable place, or when the home
/// directory itself is the workspace.
const HIDDEN_IN_HOME: [&str; 31] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".password-store",
    ".config/gcloud",
    ".config/gh",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".git-credentials",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".claude.json",
    ".claude/.credentials.json",
    ".codex/auth.json",
    ".paseo/config.json",
    ".local/share/keyrings",
    ".local/share/kwalletd",
    ".mozilla",
    ".thunderbird",
    ".config/Code",
    ".config/chromium",
    ".config/google-chrome",
    ".bash_history",
    ".zsh_history",
    ".python_history",
    ".local/share/fish/fish_history",
];

fn bind(flag: &str, path: &Path) -> [String; 3] {
    let path = path.to_string_lossy().to_string();
    [flag.to_string(), path.clone(), path]
}

/// The home directory by its real path. `/` is none: it cannot be hidden.
fn home_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?).canonicalize().ok()?;
    (home.is_dir() && home.parent().is_some()).then_some(home)
}

/// Where Rust's tools live, for commands whose `HOME` is the workspace: rustup
/// finds no toolchain without it. With a network, cargo has crates to download
/// and gets no `CARGO_HOME`, since this one is read-only.
fn toolchain_homes(allow_network: bool) -> Vec<(&'static str, PathBuf)> {
    [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")]
        .into_iter()
        .filter(|(name, _)| !(allow_network && *name == "CARGO_HOME"))
        .filter_map(|(name, folder)| {
            let path = match std::env::var_os(name) {
                Some(path) => PathBuf::from(path),
                None => home_dir()?.join(folder),
            };
            path.canonicalize().ok().filter(|path| path.is_dir()).map(|path| (name, path))
        })
        .collect()
}

/// How the workspace is mounted.
struct RootMounts<'a> {
    roots: &'a [PathBuf],
    flag: &'a str,
    /// Mounts over parts of it.
    covers: Vec<String>,
}

/// The home directory and the workspace roots, which are the only writable host
/// content. The home is an empty folder with the toolchains in it, unless a
/// root contains it; credentials are covered either way. Any other root comes
/// last: it was named as a workspace, so it is visible wherever it lies.
fn home_and_root_mounts(
    home: Option<&Path>,
    home_dirs: &[PathBuf],
    workspace: RootMounts<'_>,
    readable: Option<&Path>,
) -> Vec<String> {
    let RootMounts { roots, flag, covers } = workspace;
    let (around_home, other): (Vec<&PathBuf>, Vec<&PathBuf>) =
        roots.iter().partition(|root| home.is_some_and(|home| home.starts_with(root)));

    let mut args: Vec<String> =
        around_home.iter().flat_map(|root| bind(flag, root)).collect();
    let hidden_home = home.filter(|_| around_home.is_empty());
    let mut visible = Vec::new();
    if let Some(home) = hidden_home {
        args.extend(["--tmpfs".into(), home.to_string_lossy().to_string()]);
        let added = home_dirs.iter().map(|path| path.strip_prefix("~").unwrap_or(path));
        for path in READABLE_IN_HOME.iter().map(Path::new).chain(added) {
            let path = home.join(path);
            // Anything else would go over the private /tmp or a system folder.
            if path.starts_with(home) && path != home && path.exists() {
                args.extend(bind("--ro-bind", &path));
                visible.push(path);
            }
        }
    }
    if let Some(home) = home {
        args.extend(credential_covers(home, hidden_home.map(|_| visible.as_slice())));
    }
    args.extend(other.iter().flat_map(|root| bind(flag, root)));
    args.extend(covers);
    args.extend(readable.into_iter().flat_map(|folder| bind("--ro-bind", folder)));
    if let Some(home) = hidden_home {
        // Last, since the mounts above need their mount points. A file written
        // here would be gone after the command, so writing has to fail.
        args.extend(["--remount-ro".into(), home.to_string_lossy().to_string()]);
    }
    args
}

/// Covers for the credentials under the home directory: an empty folder over a
/// folder, an unreadable file over a file. The harness's own configuration and
/// transcripts are covered too, since they hold keys and other projects' code.
/// If only the `visible` places can be seen, there is nothing to cover elsewhere,
/// and a place that was itself asked for by name stays open.
fn credential_covers(home: &Path, visible: Option<&[PathBuf]>) -> Vec<String> {
    let mut args = Vec::new();
    let Ok(real_home) = home.canonicalize() else { return args };

    let mut hidden: Vec<PathBuf> = HIDDEN_IN_HOME.iter().map(|path| home.join(path)).collect();
    if let Some(folder) = Config::default_path().as_deref().and_then(Path::parent) {
        // Each file as well: it may be a link to a place outside the folder.
        let files = std::fs::read_dir(folder).into_iter().flatten().flatten();
        hidden.push(folder.to_path_buf());
        hidden.extend(files.map(|file| file.path()));
    }
    hidden.push(SessionStore::default_root());
    if let Some(cargo) = std::env::var_os("CARGO_HOME").map(PathBuf::from) {
        hidden.extend([cargo.join("credentials"), cargo.join("credentials.toml")]);
    }
    for path in hidden {
        // Through links, as dotfile managers use them: covering the link itself
        // would leave the real folder open. A target outside the home is not
        // mounted in the first place.
        let Ok(real) = path.canonicalize() else { continue };
        let Ok(inside) = real.strip_prefix(&real_home) else { continue };
        if inside.as_os_str().is_empty() {
            continue;
        }
        let covered = home.join(inside);
        let within = |place: &PathBuf| covered.starts_with(place) && covered != *place;
        if visible.is_some_and(|visible| !visible.iter().any(within)) {
            continue;
        }
        let covered = covered.to_string_lossy().to_string();
        if real.is_dir() {
            args.extend(["--tmpfs".into(), covered]);
        } else {
            args.extend(["--ro-bind".into(), "/dev/null".into(), covered]);
        }
    }
    args
}

/// Whether `bwrap` exists and can actually build a sandbox here.
///
/// The probe runs the same namespace flags the real invocation uses, because a
/// kernel without unprivileged user namespaces will refuse them — in which case
/// commands must not run at all.
async fn bwrap_available() -> bool {
    // Not `temp_dir()`: under `cargo test` TMPDIR points at cargo's own scratch
    // directory, which the mount plan does not bind, so the probe would fail
    // for a reason that has nothing to do with the sandbox.
    let probe_dir = PathBuf::from("/tmp");
    let args = mount_plan(&Run {
        command: "",
        cwd: &probe_dir,
        roots: std::slice::from_ref(&probe_dir),
        read_only: false,
        guard: None,
        readable: None,
        home_dirs: &[],
        timeout_secs: 0,
        allow_network: false,
        capture_limit: 0,
    });
    let status = Command::new("bwrap")
        .args(&args)
        .args(["--", "/bin/sh", "-c", "exit 0"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await;
    match status {
        Ok(output) if !output.status.success() => {
            tracing::warn!(
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "bwrap cannot build a sandbox here; the console is disabled"
            );
            false
        }
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%error, "bwrap probe could not start");
            false
        }
    }
}

/// How a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Exit(i32),
    Signal,
    TimedOut,
    Cancelled,
}

/// A command that ran, and what is left of its output.
#[derive(Debug)]
pub struct Finished {
    pub end: End,
    stdout: Captured,
    stderr: Captured,
}

impl Finished {
    pub fn stdout(&self) -> String {
        self.stdout.text()
    }

    pub fn stderr(&self) -> String {
        self.stderr.text()
    }
}

/// Runs a command and reports it to the model.
pub async fn run_command(run: Run<'_>, cancel: &CancellationToken) -> ToolOutcome {
    let finished = match execute(run, cancel).await {
        Ok(finished) => finished,
        Err(message) => return ToolOutcome::err(message),
    };
    // Stated up front, where trimming the report cannot remove it.
    let mut cut = String::new();
    for (name, captured) in [("stdout", &finished.stdout), ("stderr", &finished.stderr)] {
        if captured.dropped() > 0 {
            cut.push_str(&format!(
                "[{name} was {} bytes; only its start and end were kept]\n",
                captured.total
            ));
        }
    }
    let (stdout, stderr) = (finished.stdout(), finished.stderr());

    let mut report = match finished.end {
        End::Exit(code) => format!("exit code {code}\n"),
        End::Signal => "terminated by signal\n".to_string(),
        End::TimedOut | End::Cancelled => {
            let reason = if finished.end == End::Cancelled { "cancelled" } else { "timed out" };
            return ToolOutcome::err(format!(
                "command {reason} after {}s\n{cut}--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
                run.timeout_secs
            ));
        }
    };
    report.push_str(&cut);
    for (name, text) in [("stdout", &stdout), ("stderr", &stderr)] {
        if !text.is_empty() {
            report.push_str(&format!("--- {name} ---\n{text}"));
            if !text.ends_with('\n') {
                report.push('\n');
            }
        }
    }
    if stdout.is_empty() && stderr.is_empty() {
        report.push_str("(no output)\n");
    }

    if finished.end == End::Exit(0) {
        ToolOutcome::ok(report)
    } else {
        ToolOutcome::err(report)
    }
}

/// Runs a command in the sandbox. An error means that it did not run.
pub async fn execute(run: Run<'_>, cancel: &CancellationToken) -> Result<Finished, String> {
    let cwd = run.cwd;
    let mut child_cmd = match sandbox_prefix(&run).await {
        Sandbox::Bubblewrap(args) => {
            let mut c = Command::new("bwrap");
            c.args(&args).arg("sh").arg("-c").arg(run.command);
            c
        }
        Sandbox::BubblewrapMissing => {
            return Err("command sandbox unavailable: `bwrap` (bubblewrap) is not installed. \
                 The console refuses to run commands without it rather than executing \
                 them unsandboxed. Install bubblewrap to enable run_command."
                .into());
        }
    };

    child_cmd
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear()
        .env("PATH", default_path())
        .env("HOME", cwd)
        .env("TERM", "dumb")
        .env("PWD", cwd)
        .envs(toolchain_homes(run.allow_network));

    for name in ENV_KEEP {
        if let Ok(value) = std::env::var(name) {
            child_cmd.env(name, value);
        }
    }

    // Own process group, so a timeout can kill children spawned by the shell.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        child_cmd.as_std_mut().process_group(0);
    }

    let mut child = child_cmd.spawn().map_err(|e| format!("spawning command: {e}"))?;
    let pid = child.id();

    let stdout_pipe = child.stdout.take().expect("stdout was piped");
    let stderr_pipe = child.stderr.take().expect("stderr was piped");

    // Drain both pipes concurrently or a chatty child deadlocks on a full pipe.
    let stdout_task = tokio::spawn(capture(stdout_pipe, run.capture_limit));
    let stderr_task = tokio::spawn(capture(stderr_pipe, run.capture_limit));

    let deadline = Duration::from_secs(run.timeout_secs);
    let ended = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(End::Cancelled),
        result = tokio::time::timeout(deadline, child.wait()) => result.map_err(|_| End::TimedOut),
    };
    let end = match ended {
        Ok(Ok(status)) => status.code().map_or(End::Signal, End::Exit),
        Ok(Err(e)) => return Err(format!("waiting for command: {e}")),
        Err(end) => {
            // Take down the whole group.
            kill_group(pid, &mut child).await;
            end
        }
    };

    Ok(Finished {
        end,
        stdout: stdout_task.await.unwrap_or_default(),
        stderr: stderr_task.await.unwrap_or_default(),
    })
}

/// The start and the end of a stream, and how long it was. A command can print
/// faster than memory lasts, and only this much is ever shown.
#[derive(Debug, Default)]
struct Captured {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
}

impl Captured {
    fn dropped(&self) -> usize {
        self.total - self.head.len() - self.tail.len()
    }

    fn text(&self) -> String {
        if self.dropped() == 0 {
            return String::from_utf8_lossy(&[&self.head[..], &self.tail].concat()).into_owned();
        }
        // The cuts can fall inside a character; its remains are left out.
        let head = match std::str::from_utf8(&self.head) {
            Err(error) if error.error_len().is_none() => &self.head[..error.valid_up_to()],
            _ => &self.head,
        };
        let remains = self.tail.iter().take(3).take_while(|byte| *byte & 0xC0 == 0x80).count();
        [String::from_utf8_lossy(head), "\n…\n".into(), String::from_utf8_lossy(&self.tail[remains..])]
            .concat()
    }
}

/// Reads a pipe to its end, keeping at least the first and last `limit` bytes.
async fn capture(mut pipe: impl AsyncRead + Unpin, limit: usize) -> Captured {
    let mut captured = Captured::default();
    let mut chunk = vec![0u8; 64 * 1024];
    while let Ok(read) = pipe.read(&mut chunk).await {
        if read == 0 {
            break;
        }
        captured.total += read;
        let to_head = read.min(limit - captured.head.len());
        captured.head.extend_from_slice(&chunk[..to_head]);
        captured.tail.extend_from_slice(&chunk[to_head..read]);
        // Trimmed only now and then, so that each byte is moved about once.
        if captured.tail.len() > 2 * limit + chunk.len() {
            let excess = captured.tail.len() - limit;
            captured.tail.drain(..excess);
        }
    }
    captured
}

async fn kill_group(pid: Option<u32>, child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // Negative pid targets the process group created above.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    // Belt and braces: kill the direct child too.
    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// The harness's own search path. A client started from the desktop often lacks
/// the folders that only a login shell adds.
fn default_path() -> String {
    let mut path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    for folder in [".cargo/bin", ".local/bin", "go/bin"] {
        let Some(folder) = home_dir().map(|home| home.join(folder)) else { break };
        let folder = folder.to_string_lossy();
        if Path::new(folder.as_ref()).is_dir() && !path.split(':').any(|entry| entry == folder) {
            path = format!("{path}:{folder}");
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command with the settings most tests want.
    pub(super) fn plain<'a>(command: &'a str, root: &'a PathBuf) -> Run<'a> {
        Run {
            command,
            cwd: root,
            roots: std::slice::from_ref(root),
            read_only: false,
            guard: None,
            readable: None,
            home_dirs: &[],
            timeout_secs: 20,
            allow_network: false,
            capture_limit: 32 * 1024,
        }
    }

    /// Runs a command in a throwaway workspace with full containment.
    async fn run(command: &str) -> ToolOutcome {
        let _guard = super::path_lock().lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().canonicalize().expect("canonical");
        run_command(plain(command, &root), &CancellationToken::new()).await
    }

    #[tokio::test]
    async fn captures_stdout_and_exit_code() {
        let out = run("echo hello").await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("exit code 0"));
        assert!(out.output.contains("hello"));
    }

    #[tokio::test]
    async fn non_zero_exit_is_an_error() {
        let out = run("exit 3").await;
        assert!(out.is_error);
        assert!(out.output.contains("exit code 3"));
    }

    #[tokio::test]
    async fn stderr_is_captured() {
        let out = run("echo oops >&2; exit 1").await;
        assert!(out.output.contains("oops"));
        assert!(out.output.contains("--- stderr ---"));
    }

    #[tokio::test]
    async fn scrubbed_environment_hides_secrets() {
        // SAFETY: test-only variable, read by the child in the same process tree.
        unsafe { std::env::set_var("HARNESS_TEST_SECRET", "leak-me") };
        let out = run("echo \"[${HARNESS_TEST_SECRET:-absent}]\"").await;
        assert!(out.output.contains("[absent]"), "{}", out.output);
    }

    #[tokio::test]
    async fn writes_land_in_the_workspace() {
        let _guard = super::path_lock().lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().canonicalize().expect("canonical");
        let out = run_command(
            Run { timeout_secs: 20, ..plain("echo created > made.txt && ls", &root) },
            &CancellationToken::new(),
        )
        .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(root.join("made.txt").exists(), "write did not reach the workspace");
    }

    #[tokio::test]
    async fn the_real_home_is_visible_but_read_only() {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_dir()) else {
            return;
        };
        let home = home.display();
        let out = run(&format!(
            "test -d '{home}' && echo visible; echo x > '{home}/.harness-probe' || echo refused"
        ))
        .await;
        assert!(out.output.contains("visible"), "{}", out.output);
        assert!(out.output.contains("refused"), "{}", out.output);
        assert!(!Path::new(&format!("{home}/.harness-probe")).exists());
    }

    /// Runs a script with `home` as the home directory.
    async fn run_with_home(home: &Path, home_dirs: &[PathBuf], root: &PathBuf, script: &str) -> String {
        let mut args = mount_plan(&plain("", root));
        let roots =
            RootMounts { roots: std::slice::from_ref(root), flag: "--bind", covers: Vec::new() };
        args.extend(home_and_root_mounts(Some(home), home_dirs, roots, None));
        let out = Command::new("bwrap").args(&args).args(["sh", "-c", script]).output().await.unwrap();
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    }

    #[tokio::test]
    async fn a_guarded_command_cannot_reach_secrets_or_hooks() {
        let _guard = super::path_lock().lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().canonicalize().expect("canonical");
        for (path, text) in [(".git/hooks/x", "HOOK"), (".env", "SECRET"), ("a", "A")] {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), text).unwrap();
        }
        let guard = Guard::of(std::slice::from_ref(&root));
        let script = "cat .env a .git/hooks/x; echo; echo new > b; echo ok > .git/index; \
                      echo bad > .git/hooks/x; mv .git away; rm -f .env; true";
        let run = Run { guard: Some(&guard), ..plain(script, &root) };
        let out = run_command(run, &CancellationToken::new()).await;
        assert!(out.output.contains("\nAHOOK\n"), "{}", out.output);
        let text = |path: &str| std::fs::read_to_string(root.join(path)).unwrap_or_default();
        assert_eq!((text(".env"), text(".git/hooks/x")), ("SECRET".into(), "HOOK".into()));
        assert_eq!((text("b"), text(".git/index")), ("new\n".into(), "ok\n".into()));

        let run = Run { read_only: true, guard: Some(&guard), ..plain("cat .env a; echo x > c", &root) };
        let out = run_command(run, &CancellationToken::new()).await;
        assert!(out.is_error && out.output.contains("---\nA"), "{}", out.output);
        assert!(!root.join("c").exists());
    }

    #[tokio::test]
    async fn only_toolchains_are_visible_in_the_home() {
        let _guard = super::path_lock().lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().canonicalize().expect("canonical");
        let (home, root) = (base.join("home"), base.join("home/code/project"));
        for (path, text) in [
            (".cargo/bin/tool", "TOOL "),
            (".cargo/credentials.toml", "KEY-1"),
            (".some-agent/token", "KEY-2"),
            (".bash_history", "KEY-3"),
            ("code/other/x", "KEY-4"),
            ("sdk/lib", "SDK "),
            ("code/project/x", "MINE"),
            ("../other/x", "KEY-5"),
        ] {
            std::fs::create_dir_all(home.join(path).parent().unwrap()).unwrap();
            std::fs::write(home.join(path), text).unwrap();
        }
        let script = format!(
            "cd {}; cat .cargo/bin/tool .cargo/credentials.toml .some-agent/token .bash_history \
             code/other/x ../other/x sdk/lib code/project/x 2>/dev/null; echo; ls -A; \
             touch new .cargo/new 2>/dev/null || echo read-only; touch code/project/y && echo written",
            home.display()
        );
        let out = run_with_home(&home, &["~/sdk".into(), base.join("other"), "~".into()], &root, &script).await;
        assert_eq!(out, "TOOL SDK MINE\n.cargo\ncode\nsdk\nread-only\nwritten\n");
    }

    #[tokio::test]
    async fn credentials_are_covered_when_the_home_is_the_workspace() {
        let _guard = super::path_lock().lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().canonicalize().expect("canonical");
        let home = base.join("home");
        std::fs::create_dir_all(home.join("dotfiles/ssh")).unwrap();
        std::fs::write(home.join("dotfiles/ssh/id"), "KEY-1").unwrap();
        std::os::unix::fs::symlink("dotfiles/ssh", home.join(".ssh")).unwrap();
        std::fs::write(home.join(".netrc"), "KEY-2").unwrap();
        std::fs::write(home.join("tool"), "TOOL").unwrap();

        let script = format!(
            "cd {} && cat .ssh/id dotfiles/ssh/id .netrc tool 2>/dev/null",
            home.display()
        );
        for root in [&home, &base] {
            assert_eq!(run_with_home(&home, &[], root, &script).await, "TOOL", "{root:?}");
        }
        // A workspace inside a covered folder was asked for by name.
        let inside = home.join("dotfiles/ssh");
        let script = format!("cat {}/id", inside.display());
        assert_eq!(run_with_home(&home, &[], &inside, &script).await, "KEY-1");
    }

    #[tokio::test]
    async fn a_rustup_toolchain_works() {
        // Only where one is installed in the usual place.
        let Some(home) = home_dir().filter(|home| home.join(".cargo/bin/cargo").exists()) else {
            return;
        };
        let out = run("cargo --version").await;
        assert!(out.output.contains("cargo 1."), "{}: {}", home.display(), out.output);
    }

    #[tokio::test]
    async fn endless_output_is_not_kept_in_memory() {
        let mut stream = std::io::Cursor::new([vec![b'a'; 1_000_000], b"THE END".to_vec()].concat());
        let captured = capture(&mut stream, 1000).await;
        assert_eq!(captured.total, 1_000_007);
        assert!(captured.head.len() + captured.tail.len() < 80_000);
        assert!(captured.dropped() > 0);
        assert!(captured.text().starts_with("aaa") && captured.text().ends_with("THE END"));

        let out = run("head -c 2000000 /dev/zero | tr '\\0' x; echo THE END").await;
        assert!(out.output.contains("stdout was 2000008 bytes"), "{}", &out.output[..200]);
        assert!(out.output.contains("THE END"));

        // Neither cut falls between two of these three-byte characters.
        let wide = "€".repeat(100_000);
        let captured = capture(&mut std::io::Cursor::new(wide.as_bytes()), 1000).await;
        assert!(captured.dropped() > 0 && !captured.text().contains('\u{FFFD}'));

        let short = capture(&mut std::io::Cursor::new(b"short"), 1000).await;
        assert_eq!((short.dropped(), short.text().as_str()), (0, "short"));
    }

    #[tokio::test]
    async fn host_sockets_are_not_present() {
        // A fresh /run means the Docker and session bus sockets are gone.
        let out = run("test -e /run/docker.sock && echo exposed || echo absent").await;
        assert!(out.output.contains("absent"), "{}", out.output);
    }

    #[tokio::test]
    async fn outside_the_workspace_is_not_writable() {
        // /tmp is a private tmpfs, so writes there never touch host /tmp.
        let out = run("echo x > /tmp/harness-escape-probe && echo wrote").await;
        if out.output.contains("wrote") {
            assert!(
                !std::path::Path::new("/tmp/harness-escape-probe").exists(),
                "write escaped into host /tmp"
            );
        }
    }

    #[tokio::test]
    async fn network_is_unavailable_by_default() {
        let out = run(
            "cat /proc/net/route 2>/dev/null | wc -l; ip addr 2>/dev/null | grep -c 'inet ' || true",
        )
        .await;
        // No interface addresses inside the sandbox.
        assert!(
            out.output.contains("0") || out.output.contains("[error]"),
            "network may be reachable: {}",
            out.output
        );
    }

    #[tokio::test]
    async fn timeout_kills_the_command() {
        let _guard = super::path_lock().lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().canonicalize().expect("canonical");
        let started = std::time::Instant::now();
        let out = run_command(
            Run { timeout_secs: 1, ..plain("sleep 30", &root) },
            &CancellationToken::new(),
        )
        .await;
        assert!(out.is_error);
        assert!(out.output.contains("timed out"), "{}", out.output);
        assert!(started.elapsed() < Duration::from_secs(15));
    }
}

/// Serialises tests that depend on the process-global PATH.
///
/// Async-aware, because the tests hold it across `await`; a `std::sync::Mutex`
/// guard there would be a deadlock waiting to happen.
#[cfg(test)]
fn path_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(test)]
mod fail_closed_tests {
    use super::tests::plain;
    use super::*;

    /// With `bwrap` unreachable the console must refuse, never fall back to an
    /// unsandboxed shell. This drives the real code path by clearing PATH so the
    /// probe cannot find the binary.
    #[tokio::test]
    async fn missing_bwrap_refuses_to_run() {
        let dir = tempfile::tempdir().expect("temp dir");
        // Taken inside the blocking task, so the lock is not held across await.
        let root = dir.path().canonicalize().expect("canonical");

        // PATH is process-global, so keep this off the multi-threaded scheduler
        // and restore it before anything else observes it.
        let outcome = tokio::task::spawn_blocking({
            let root = root.clone();
            move || {
                let saved = std::env::var_os("PATH");
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                rt.block_on(async {
                    let _guard = super::path_lock().lock().await;
                    // SAFETY: scoped to this blocking task; PATH is restored below.
                    unsafe { std::env::set_var("PATH", "/nonexistent-harness-path") };
                    let out = run_command(
            Run { timeout_secs: 5, ..plain("echo should-not-run", &root) },
            &CancellationToken::new(),
        )
                    .await;
                    match saved {
                        Some(value) => unsafe { std::env::set_var("PATH", value) },
                        None => unsafe { std::env::remove_var("PATH") },
                    }
                    out
                })
            }
        })
        .await
        .expect("blocking task");

        assert!(outcome.is_error, "{}", outcome.output);
        assert!(
            outcome.output.contains("refuses to run"),
            "console ran without a sandbox: {}",
            outcome.output
        );
        assert!(outcome.output.contains("bubblewrap"));
    }

    #[test]
    fn mount_plan_denies_home_and_sockets() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().canonicalize().expect("canonical");
        let plan = mount_plan(&plain("", &root));
        // /run is replaced by an empty tmpfs, so host sockets are gone.
        assert!(plan.windows(2).any(|w| w == ["--tmpfs", "/run"]));
        // The workspace is the only writable bind.
        let binds: Vec<_> = plan
            .windows(3)
            .filter(|w| w[0] == "--bind")
            .map(|w| w[2].clone())
            .collect();
        assert_eq!(binds, vec![root.to_string_lossy().to_string()]);
        // Home, when present, is read-only.
        for window in plan.windows(3) {
            if window[0] == "--ro-bind" && window[1].starts_with("/home") {
                assert_eq!(window[1], window[2]);
            }
        }
        assert!(plan.contains(&"--die-with-parent".to_string()));
    }

    #[test]
    fn a_workspace_under_home_stays_writable() {
        // Ordering cannot be checked by inspecting flags alone: the plan looks
        // correct either way and only the outcome differs. A read-only `$HOME`
        // bind emitted after the workspace bind shadows it, and every write
        // fails with "Read-only file system".
        let home = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME set"));
        if !home.is_dir() {
            return;
        }
        let Ok(dir) = tempfile::tempdir_in(&home) else {
            return; // home not writable for this user; nothing to assert
        };
        let root = dir.path().canonicalize().expect("canonical");
        let plan = mount_plan(&plain("", &root));

        // The read-only home must be bound before the workspace.
        let find = |needle: &str| plan.iter().position(|arg| arg == needle);
        if let Some(home_index) = find(home.to_string_lossy().as_ref()) {
            let is_ro_bind = plan.get(home_index.wrapping_sub(1)).is_some_and(|a| a == "--ro-bind");
            if is_ro_bind {
                let workspace_index = plan
                    .windows(3)
                    .position(|w| w[0] == "--bind" && w[2] == root.to_string_lossy())
                    .expect("workspace bind present");
                assert!(
                    workspace_index > home_index,
                    "the read-only home bind shadows the workspace"
                );
            }
        }
    }
}
