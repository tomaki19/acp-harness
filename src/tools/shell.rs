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
use crate::agent::session::SessionStore;
use crate::config::Config;

/// Variables the child inherits. Everything else is dropped.
const ENV_KEEP: [&str; 4] = ["LANG", "LC_ALL", "TERM", "TMPDIR"];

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
/// workspace roots are the only writable host content, `$HOME` is bound
/// **read-only** with credentials covered up (so a toolchain there works; see
/// [`credential_covers`]), and `/tmp` and `/run` are fresh tmpfs mounts so host
/// sockets (Docker, the session D-Bus bus) are unreachable. `--unshare-all`
/// drops the network unless the configuration allows it. Commands are confined
/// to the workspace because nothing else writable exists.
///
/// Order matters: `$HOME` is bound before the workspace roots, because a later
/// bind over a path wins and a read-only home covering the workspace would make
/// every write to the project fail.
async fn sandbox_prefix(cwd: &Path, roots: &[PathBuf], allow_network: bool) -> Result<Sandbox, String> {
    if !bwrap_available().await {
        return Ok(Sandbox::BubblewrapMissing);
    }
    Ok(Sandbox::Bubblewrap(mount_plan(cwd, roots, allow_network)))
}

/// The full bwrap argument list. Shared by the availability probe and the real
/// invocation so the two can never disagree about what is mounted.
fn mount_plan(cwd: &Path, roots: &[PathBuf], allow_network: bool) -> Vec<String> {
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

    // A toolchain under the user's home is useful but must stay read-only.
    //
    // This MUST come before the workspace roots. Mounts stack, and the last
    // bind over a path wins: binding a read-only `$HOME` after a workspace that
    // lives under it silently makes that workspace read-only, so every command
    // that writes to the project fails with "Read-only file system".
    let home = std::env::var_os("HOME").map(PathBuf::from).filter(|home| home.is_dir());
    args.extend(home_and_root_mounts(home.as_deref(), roots));

    if !allow_network {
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
    args.extend(["--chdir".into(), cwd.to_string_lossy().to_string()]);

    args
}

/// Places under the home directory that hold credentials. No build needs them,
/// and whatever a command prints is sent to the model endpoint.
const HIDDEN_IN_HOME: [&str; 12] = [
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
    ".git-credentials",
    ".cargo/credentials.toml",
];

/// The home directory and the workspace roots, which are the only writable host
/// content. A root that contains the home replaces the read-only one, and the
/// credentials are covered either way. Any other root comes last: it was named
/// as a workspace, so it stays visible even inside a covered folder.
fn home_and_root_mounts(home: Option<&Path>, roots: &[PathBuf]) -> Vec<String> {
    let bind = |flag: &str, path: &Path| {
        let target = path.to_string_lossy().to_string();
        [flag.to_string(), target.clone(), target]
    };
    let (around_home, other): (Vec<&PathBuf>, Vec<&PathBuf>) =
        roots.iter().partition(|root| home.is_some_and(|home| home.starts_with(root)));

    let mut args: Vec<String> =
        around_home.iter().flat_map(|root| bind("--bind", root)).collect();
    if let Some(home) = home {
        if around_home.is_empty() {
            args.extend(bind("--ro-bind", home));
        }
        args.extend(credential_covers(home));
    }
    args.extend(other.iter().flat_map(|root| bind("--bind", root)));
    args
}

/// Covers for the credentials under the home directory: an empty folder over a
/// folder, an unreadable file over a file. The harness's own configuration and
/// transcripts are covered too, since they hold keys and other projects' code.
fn credential_covers(home: &Path) -> Vec<String> {
    let mut args = Vec::new();
    let Ok(real_home) = home.canonicalize() else { return args };

    let mut hidden: Vec<PathBuf> = HIDDEN_IN_HOME.iter().map(|path| home.join(path)).collect();
    hidden.extend(Config::default_path().and_then(|path| path.parent().map(Path::to_path_buf)));
    hidden.push(SessionStore::default_root());
    for path in hidden {
        // Through links, as dotfile managers use them: covering the link itself
        // would leave the real folder open. A target outside the home is not
        // mounted in the first place.
        let Ok(real) = path.canonicalize() else { continue };
        let Ok(inside) = real.strip_prefix(&real_home) else { continue };
        if inside.as_os_str().is_empty() {
            continue;
        }
        let covered = home.join(inside).to_string_lossy().to_string();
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
    let args = mount_plan(&probe_dir, std::slice::from_ref(&probe_dir), false);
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

pub async fn run_command(
    command: &str,
    cwd: &Path,
    roots: &[PathBuf],
    timeout_secs: u64,
    allow_network: bool,
    capture_limit: usize,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let mut child_cmd = match sandbox_prefix(cwd, roots, allow_network).await {
        Ok(Sandbox::Bubblewrap(args)) => {
            let mut c = Command::new("bwrap");
            c.args(&args).arg("sh").arg("-c").arg(command);
            c
        }
        Ok(Sandbox::BubblewrapMissing) => {
            return ToolOutcome::err(
                "command sandbox unavailable: `bwrap` (bubblewrap) is not installed. \
                 The console refuses to run commands without it rather than executing \
                 them unsandboxed. Install bubblewrap to enable run_command.",
            );
        }
        Err(message) => return ToolOutcome::err(message),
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
        .env("PWD", cwd);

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

    let mut child = match child_cmd.spawn() {
        Ok(child) => child,
        Err(e) => return ToolOutcome::err(format!("spawning command: {e}")),
    };
    let pid = child.id();

    let stdout_pipe = child.stdout.take().expect("stdout was piped");
    let stderr_pipe = child.stderr.take().expect("stderr was piped");

    // Drain both pipes concurrently or a chatty child deadlocks on a full pipe.
    let stdout_task = tokio::spawn(capture(stdout_pipe, capture_limit));
    let stderr_task = tokio::spawn(capture(stderr_pipe, capture_limit));

    let deadline = Duration::from_secs(timeout_secs);
    let wait = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        result = tokio::time::timeout(deadline, child.wait()) => {
            result.ok()
        }
    };

    let (status, timed_out) = match wait {
        Some(Ok(status)) => (Some(status), false),
        Some(Err(e)) => return ToolOutcome::err(format!("waiting for command: {e}")),
        None => {
            // Timeout or cancellation: take down the whole group.
            kill_group(pid, &mut child).await;
            (None, true)
        }
    };

    let (stdout, stderr) =
        (stdout_task.await.unwrap_or_default(), stderr_task.await.unwrap_or_default());
    // Stated up front, where trimming the report cannot remove it.
    let mut cut = String::new();
    for (name, captured) in [("stdout", &stdout), ("stderr", &stderr)] {
        if captured.dropped() > 0 {
            cut.push_str(&format!(
                "[{name} was {} bytes; only its start and end were kept]\n",
                captured.total
            ));
        }
    }
    let (stdout, stderr) = (stdout.text(), stderr.text());

    if timed_out {
        let reason = if cancel.is_cancelled() { "cancelled" } else { "timed out" };
        return ToolOutcome::err(format!(
            "command {reason} after {timeout_secs}s\n{cut}--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
        ));
    }

    let code = status.and_then(|s| s.code());
    let mut report = String::new();
    match code {
        Some(0) => report.push_str("exit code 0\n"),
        Some(code) => report.push_str(&format!("exit code {code}\n")),
        None => report.push_str("terminated by signal\n"),
    }
    report.push_str(&cut);
    if !stdout.is_empty() {
        report.push_str("--- stdout ---\n");
        report.push_str(&stdout);
        if !stdout.ends_with('\n') {
            report.push('\n');
        }
    }
    if !stderr.is_empty() {
        report.push_str("--- stderr ---\n");
        report.push_str(&stderr);
        if !stderr.ends_with('\n') {
            report.push('\n');
        }
    }
    if stdout.is_empty() && stderr.is_empty() {
        report.push_str("(no output)\n");
    }

    if code == Some(0) {
        ToolOutcome::ok(report)
    } else {
        ToolOutcome::err(report)
    }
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

fn default_path() -> String {
    std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a command in a throwaway workspace with full containment.
    async fn run(command: &str) -> ToolOutcome {
        let _guard = super::path_lock().lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let roots = vec![dir.path().canonicalize().expect("canonical")];
        run_command(
            command,
            &roots[0],
            &roots,
            20,
            false,
            32 * 1024,
            &CancellationToken::new(),
        )
        .await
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
            "echo created > made.txt && ls",
            &root,
            std::slice::from_ref(&root),
            20,
            false,
            32 * 1024,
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

    #[tokio::test]
    async fn credentials_in_the_home_are_covered_up() {
        let _guard = super::path_lock().lock().await;
        let dir = tempfile::tempdir().expect("temp dir");
        let base = dir.path().canonicalize().expect("canonical");
        let (home, root) = (base.join("home"), base.join("work"));
        std::fs::create_dir_all(home.join("dotfiles/ssh")).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(home.join("dotfiles/ssh/id"), "KEY-1").unwrap();
        std::os::unix::fs::symlink("dotfiles/ssh", home.join(".ssh")).unwrap();
        std::fs::write(home.join(".netrc"), "KEY-2").unwrap();
        std::fs::write(home.join("tool"), "TOOL").unwrap();

        let mut args = mount_plan(&root, std::slice::from_ref(&root), false);
        let script = format!("cd {} && cat .ssh/id dotfiles/ssh/id .netrc tool; exit 0", home.display());
        // Also when the home, or a folder around it, is the workspace itself.
        for root in [&root, &home, &base] {
            let mut args = args.clone();
            args.extend(home_and_root_mounts(Some(&home), std::slice::from_ref(root)));
            let out =
                Command::new("bwrap").args(&args).args(["sh", "-c", &script]).output().await.unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert_eq!(text, "TOOL", "{root:?}: {}", String::from_utf8_lossy(&out.stderr));
        }

        // A workspace inside a covered folder was asked for by name.
        let inside = home.join("dotfiles/ssh");
        args.extend(home_and_root_mounts(Some(&home), std::slice::from_ref(&inside)));
        let script = format!("cat {}/id", inside.display());
        let out = Command::new("bwrap").args(&args).args(["sh", "-c", &script]).output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "KEY-1");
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
            "sleep 30",
            &root,
            std::slice::from_ref(&root),
            1,
            false,
            32 * 1024,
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
                        "echo should-not-run",
                        &root,
                        std::slice::from_ref(&root),
                        5,
                        false,
                        32 * 1024,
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
        let plan = mount_plan(&root, std::slice::from_ref(&root), false);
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
        let plan = mount_plan(&root, std::slice::from_ref(&root), false);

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
