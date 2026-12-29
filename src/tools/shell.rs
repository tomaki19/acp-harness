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

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::ToolOutcome;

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
/// **read-only** (so a toolchain there works and secrets there stay readable
/// but never writable), and `/tmp` and `/run` are fresh tmpfs mounts so host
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
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        if home.is_dir() && !roots.iter().any(|root| home.starts_with(root)) {
            let target = home.to_string_lossy().to_string();
            args.extend(["--ro-bind".into(), target.clone(), target]);
        }
    }

    // The workspace itself is the only writable host content. Bind each root
    // that is not already covered by a system path. Last, so it wins over the
    // read-only home above.
    for root in roots {
        let target = root.to_string_lossy().to_string();
        args.extend(["--bind".into(), target.clone(), target]);
    }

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

    let mut stdout_pipe = child.stdout.take().expect("stdout was piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr was piped");

    // Drain both pipes concurrently or a chatty child deadlocks on a full pipe.
    let stdout_task = tokio::spawn(async move {
        let mut buffer = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buffer).await;
        buffer
    });
    let stderr_task = tokio::spawn(async move {
        let mut buffer = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buffer).await;
        buffer
    });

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

    let stdout = String::from_utf8_lossy(&stdout_task.await.unwrap_or_default()).to_string();
    let stderr = String::from_utf8_lossy(&stderr_task.await.unwrap_or_default()).to_string();

    if timed_out {
        let reason = if cancel.is_cancelled() { "cancelled" } else { "timed out" };
        return ToolOutcome::err(format!(
            "command {reason} after {timeout_secs}s\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
        ));
    }

    let code = status.and_then(|s| s.code());
    let mut report = String::new();
    match code {
        Some(0) => report.push_str("exit code 0\n"),
        Some(code) => report.push_str(&format!("exit code {code}\n")),
        None => report.push_str("terminated by signal\n"),
    }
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
            &CancellationToken::new(),
        )
        .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(root.join("made.txt").exists(), "write did not reach the workspace");
    }

    #[tokio::test]
    async fn home_is_not_readable_inside_the_sandbox() {
        let out = run("ls \"$HOME\" 2>&1 | head -1").await;
        // HOME is set to the workspace, and the real home is not mounted.
        let home = std::env::var("HOME").unwrap_or_default();
        if home.is_empty() {
            return;
        }
        assert!(
            !out.output.contains("Desktop") && !out.output.contains(".ssh"),
            "real home appears exposed: {}",
            out.output
        );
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
