//! Filesystem tools. Every path goes through [`Workspace::resolve`].

use std::path::Path;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::ToolOutcome;
use crate::policy::Workspace;

/// Directories that are never worth walking.
pub(crate) const SKIP_DIRS: [&str; 6] = [".git", "node_modules", "target", ".venv", "dist", "build"];

pub async fn read_file(workspace: &Workspace, args: &Value) -> ToolOutcome {
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return ToolOutcome::err("missing required argument: path");
    };
    let resolved = match workspace.resolve(path) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e.to_string()),
    };
    if resolved.is_dir() {
        return ToolOutcome::err(format!("{path} is a directory; use list_dir"));
    }
    let bytes = match tokio::fs::read(&resolved).await {
        Ok(bytes) => bytes,
        Err(e) => return ToolOutcome::err(format!("reading {path}: {e}")),
    };
    // Reject binary content instead of returning mojibake.
    if bytes.contains(&0) {
        return ToolOutcome::err(format!("{path} looks binary (contains NUL bytes)"));
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();

    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = args.get("limit").and_then(Value::as_u64).map(|n| n as usize);

    if offset >= total && total > 0 {
        return ToolOutcome::err(format!(
            "offset {offset} is past the end of {path} ({total} lines)"
        ));
    }
    let end = match limit {
        Some(n) => offset.saturating_add(n).min(total),
        None => total,
    };
    let slice = lines[offset.min(total)..end].join("\n");

    let header = if offset == 0 && end == total {
        format!("{path} ({total} lines)\n")
    } else {
        format!("{path} (lines {}-{} of {total})\n", offset + 1, end)
    };
    ToolOutcome::ok(format!("{header}{slice}"))
}

pub async fn list_dir(workspace: &Workspace, args: &Value) -> ToolOutcome {
    let requested = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let resolved = match workspace.resolve(requested) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e.to_string()),
    };
    if !resolved.is_dir() {
        return ToolOutcome::err(format!("{requested} is not a directory"));
    }
    let recursive = args.get("recursive").and_then(Value::as_bool).unwrap_or(false);
    let base = resolved.clone();

    let listing = tokio::task::spawn_blocking(move || render_tree(&base, recursive, 0))
        .await
        .unwrap_or_else(|e| Err(format!("listing failed: {e}")));

    match listing {
        Ok(text) if text.is_empty() => ToolOutcome::ok(format!("{requested}/ is empty")),
        Ok(text) => ToolOutcome::ok(text),
        Err(e) => ToolOutcome::err(e),
    }
}

fn render_tree(dir: &Path, recursive: bool, depth: usize) -> Result<String, String> {
    // Depth is capped so a huge tree cannot flood the context.
    const MAX_DEPTH: usize = 4;
    const MAX_ENTRIES: usize = 2000;

    let entries = std::fs::read_dir(dir).map_err(|e| format!("reading {}: {e}", dir.display()))?;
    let mut rows: Vec<String> = Vec::new();
    let mut children: Vec<std::path::PathBuf> = Vec::new();

    let mut names: Vec<_> = entries.filter_map(Result::ok).collect();
    names.sort_by_key(|entry| entry.file_name());

    for entry in names {
        if rows.len() >= MAX_ENTRIES {
            rows.push("… [entry limit reached]".into());
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let indent = "  ".repeat(depth);
        let metadata = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                rows.push(format!("{indent}{name}  [stat failed: {e}]"));
                continue;
            }
        };
        if metadata.is_dir() {
            rows.push(format!("{indent}{name}/"));
            if !SKIP_DIRS.contains(&name.as_str()) {
                children.push(path);
            }
        } else {
            rows.push(format!("{indent}{name}  ({} bytes)", metadata.len()));
        }
    }

    if recursive && depth < MAX_DEPTH {
        for child in children {
            if let Ok(sub) = render_tree(&child, true, depth + 1) {
                rows.push(sub);
            }
        }
    }
    Ok(rows.join("\n"))
}

pub async fn search_files(
    workspace: &Workspace,
    args: &Value,
    cancel: &CancellationToken,
) -> ToolOutcome {
    let Some(pattern) = args.get("pattern").and_then(Value::as_str) else {
        return ToolOutcome::err("missing required argument: pattern");
    };
    let requested = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let resolved = match workspace.resolve(requested) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::err(e.to_string()),
    };
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .unwrap_or(200)
        .clamp(1, 2000) as usize;

    let regex = match regex::Regex::new(pattern) {
        Ok(regex) => regex,
        Err(e) => return ToolOutcome::err(format!("invalid regex: {e}")),
    };
    let root = workspace.primary().to_path_buf();
    let token = cancel.clone();

    let result = tokio::task::spawn_blocking(move || {
        let mut hits = Vec::new();
        let walker = walkdir::WalkDir::new(&resolved)
            .max_depth(24)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                let name = entry.file_name().to_string_lossy();
                !(entry.file_type().is_dir() && SKIP_DIRS.contains(&name.as_ref()))
            });

        for entry in walker.flatten() {
            if token.is_cancelled() {
                break;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            // Skip files large enough that a regex scan would stall.
            if metadata.len() > 4 * 1024 * 1024 {
                continue;
            }
            let Ok(bytes) = std::fs::read(entry.path()) else { continue };
            if bytes.contains(&0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            for (number, line) in text.lines().enumerate() {
                if regex.is_match(line) {
                    let shown = entry
                        .path()
                        .strip_prefix(&root)
                        .unwrap_or(entry.path())
                        .display();
                    hits.push(format!("{shown}:{}:{}", number + 1, line.trim_end()));
                    if hits.len() >= max_results {
                        return (hits, true);
                    }
                }
            }
        }
        (hits, false)
    })
    .await;

    match result {
        Ok((hits, _)) if hits.is_empty() => {
            ToolOutcome::ok(format!("no matches for /{pattern}/"))
        }
        Ok((hits, capped)) => {
            let mut text = hits.join("\n");
            if capped {
                text.push_str("\n… [result limit reached]");
            }
            ToolOutcome::ok(text)
        }
        Err(e) => ToolOutcome::err(format!("search failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn setup() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("nested").join("b.txt"), "needle here\n").unwrap();
        std::fs::write(dir.path().join("bin.dat"), [0u8, 1, 2]).unwrap();
        let ws = Workspace::new(dir.path(), &[]).unwrap();
        (dir, ws)
    }

    #[tokio::test]
    async fn reads_whole_file() {
        let (_d, ws) = setup();
        let out = read_file(&ws, &json!({ "path": "a.txt" })).await;
        assert!(!out.is_error);
        assert!(out.output.contains("alpha") && out.output.contains("3 lines"));
    }

    #[tokio::test]
    async fn pages_with_offset_and_limit() {
        let (_d, ws) = setup();
        let out = read_file(&ws, &json!({ "path": "a.txt", "offset": 1, "limit": 1 })).await;
        assert!(out.output.contains("beta"));
        assert!(!out.output.contains("alpha"));
        assert!(out.output.contains("lines 2-2 of 3"));
    }

    #[tokio::test]
    async fn refuses_binary() {
        let (_d, ws) = setup();
        let out = read_file(&ws, &json!({ "path": "bin.dat" })).await;
        assert!(out.is_error);
        assert!(out.output.contains("binary"));
    }

    #[tokio::test]
    async fn rejects_escape_attempt() {
        let (_d, ws) = setup();
        let out = read_file(&ws, &json!({ "path": "../../etc/passwd" })).await;
        assert!(out.is_error);
    }

    #[tokio::test]
    async fn search_finds_matches_and_skips_binary() {
        let (_d, ws) = setup();
        let out = search_files(&ws, &json!({ "pattern": "needle" }), &CancellationToken::new()).await;
        assert!(!out.is_error);
        assert!(out.output.contains("nested/b.txt:1"), "{}", out.output);
    }

    #[tokio::test]
    async fn search_reports_no_matches() {
        let (_d, ws) = setup();
        let out = search_files(&ws, &json!({ "pattern": "zzz" }), &CancellationToken::new()).await;
        assert!(!out.is_error);
        assert!(out.output.contains("no matches"));
    }

    #[tokio::test]
    async fn lists_recursively() {
        let (_d, ws) = setup();
        let out = list_dir(&ws, &json!({ "recursive": true })).await;
        assert!(out.output.contains("a.txt"));
        assert!(out.output.contains("nested/"));
        assert!(out.output.contains("b.txt"));
    }
}
