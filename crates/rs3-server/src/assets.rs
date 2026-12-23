//! Signed asset URLs (assets.createUrl) and the /api/assets route.

use crate::auth::now_ms;
use crate::state::AppState;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const ASSET_TTL_MS: i64 = 60 * 60 * 1000;

const FAVICON_CANDIDATES: [&str; 14] = [
    "favicon.svg",
    "favicon.ico",
    "favicon.png",
    "public/favicon.svg",
    "public/favicon.ico",
    "public/favicon.png",
    "static/favicon.svg",
    "static/favicon.ico",
    "static/favicon.png",
    "app/favicon.ico",
    "src/favicon.ico",
    "src/app/favicon.ico",
    "assets/favicon.png",
    "assets/icon.png",
];

fn thread_root(state: &AppState, thread_id: &str) -> Option<PathBuf> {
    let thread = state.db.thread_payload(thread_id)?;
    if let Some(w) = thread.get("worktreePath").and_then(Value::as_str) {
        return Some(PathBuf::from(w));
    }
    thread
        .get("projectId")
        .and_then(Value::as_str)
        .and_then(|p| state.db.project_root(p))
        .map(PathBuf::from)
}

fn find_favicon(root: &Path) -> Option<PathBuf> {
    FAVICON_CANDIDATES.iter().map(|c| root.join(c)).find(|p| p.is_file())
}

fn file_name_of(path: &Path, fallback: &str) -> String {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback)
        .to_string();
    let safe: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if safe.is_empty() || safe == "." || safe == ".." {
        fallback.to_string()
    } else {
        safe
    }
}

fn percent_encode_name(name: &str) -> String {
    name.to_string()
}

/// Resolves a resource to a file path on disk, if supported and present.
fn resolve_resource(state: &AppState, resource: &Value) -> Option<PathBuf> {
    let kind = resource.get("_tag").and_then(Value::as_str)?;
    match kind {
        "attachment" => crate::claude::attachment_path(state, resource["attachmentId"].as_str()?),
        "project-favicon" => {
            let cwd = resource.get("cwd").and_then(Value::as_str)?;
            if let Some(p) = resource.get("path").and_then(Value::as_str) {
                let candidate = Path::new(p);
                let full = if candidate.is_absolute() { candidate.to_path_buf() } else { Path::new(cwd).join(candidate) };
                if full.is_file() {
                    return Some(full);
                }
            }
            find_favicon(Path::new(cwd))
        }
        "workspace-file" | "media-file" => {
            let thread_id = resource.get("threadId").and_then(Value::as_str)?;
            let path = resource.get("path").and_then(Value::as_str)?;
            let p = Path::new(path);
            if p.is_absolute() {
                return Some(p.to_path_buf());
            }
            thread_root(state, thread_id).map(|root| root.join(path))
        }
        "draft-workspace-file" => {
            let cwd = resource.get("cwd").and_then(Value::as_str)?;
            let path = resource.get("path").and_then(Value::as_str)?;
            let p = Path::new(path);
            Some(if p.is_absolute() { p.to_path_buf() } else { Path::new(cwd).join(path) })
        }
        _ => None,
    }
}

fn inside_allowed(state: &AppState, path: &Path) -> bool {
    let Ok(real) = std::fs::canonicalize(path) else { return false };
    if real.starts_with(&state.t3_home) {
        return true;
    }
    // Files under a known project root or thread worktree are allowed.
    for root in state.db.asset_roots() {
        if let Ok(r) = std::fs::canonicalize(&root) {
            if real.starts_with(&r) {
                return true;
            }
        }
    }
    false
}

pub fn create_url(state: &AppState, payload: &Value) -> Result<Value, String> {
    let resource = payload.get("resource").ok_or("resource is required")?;
    let path = resolve_resource(state, resource).ok_or("asset not found")?;
    if !path.is_file() {
        return Err("asset not found".to_string());
    }
    let expires_at = now_ms() + ASSET_TTL_MS;
    let mut claims = json!({
        "version": 1,
        "kind": "rs3-file",
        "filePath": path.to_string_lossy(),
        "expiresAt": expires_at,
    });
    if resource["_tag"] == "attachment" {
        claims = json!({"kind":"rs3-attachment-file","attachmentId":resource["attachmentId"],
            "name":resource["fileName"],"disposition":resource["disposition"],"expiresAt":expires_at});
    }
    let token = state.auth.issue_token(&claims);
    let name = file_name_of(&path, "asset");
    let mut result = json!({
        "relativeUrl": format!("/api/assets/{token}/{}", percent_encode_name(&name)),
        "expiresAt": expires_at,
        "sourcePath": path.to_string_lossy(),
    });
    if let Ok(meta) = std::fs::metadata(&path) {
        if let Ok(modified) = meta.modified() {
            if let Ok(d) = modified.duration_since(std::time::UNIX_EPOCH) {
                result["fileRevision"] = json!(format!("{}-{}", d.as_millis(), meta.len()));
            }
        }
    }
    Ok(result)
}

/// Serves /api/assets/<token>/<name>. Returns None when the path is not an asset route.
pub fn serve(state: &AppState, path: &str) -> Option<(u16, &'static str, Vec<u8>)> {
    let rest = path.strip_prefix("/api/assets/")?;
    let token = rest.split('/').next().unwrap_or("");
    let Some(claims) = state.auth.verify_token(token) else {
        return Some((403, "text/plain", b"invalid asset token".to_vec()));
    };
    if claims.get("expiresAt").and_then(Value::as_i64).unwrap_or(0) < now_ms() {
        return Some((403, "text/plain", b"asset token expired".to_vec()));
    }
    let Some(file) = claims.get("filePath").and_then(Value::as_str) else {
        return Some((404, "text/plain", b"not found".to_vec()));
    };
    let file = PathBuf::from(file);
    if !inside_allowed(state, &file) {
        return Some((403, "text/plain", b"forbidden".to_vec()));
    }
    match std::fs::read(&file) {
        Ok(bytes) => Some((200, mime_for(&file), bytes)),
        Err(_) => Some((404, "text/plain", b"not found".to_vec())),
    }
}

fn mime_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("txt") | Some("md") => "text/plain; charset=utf-8",
        Some("json") => "application/json",
        Some("html") => "text/html; charset=utf-8",
        _ => "application/octet-stream",
    }
}
