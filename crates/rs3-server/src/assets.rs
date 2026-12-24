//! Signed asset URLs (assets.createUrl) and the /api/assets route.

use crate::auth::now_ms;
use crate::state::AppState;
use serde_json::{json, Value};
use sha2::Digest;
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
    FAVICON_CANDIDATES
        .iter()
        .map(|c| root.join(c))
        .find(|p| p.is_file())
}

fn file_name_of(path: &Path, fallback: &str) -> String {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback)
        .to_string();
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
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
                let full = if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    Path::new(cwd).join(candidate)
                };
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
            Some(if p.is_absolute() {
                p.to_path_buf()
            } else {
                Path::new(cwd).join(path)
            })
        }
        _ => None,
    }
}

fn inside_allowed(state: &AppState, path: &Path) -> bool {
    let Ok(real) = std::fs::canonicalize(path) else {
        return false;
    };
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
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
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

const ATTACHMENT_UPLOAD_TTL_MS: i64 = 10 * 60 * 1000;
const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_DIRECT_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const PENDING_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;
const PART_MAX_AGE_MS: i64 = 60 * 60 * 1000;

pub fn attachments_dir(state: &AppState) -> PathBuf {
    state.t3_home.join("userdata").join("attachments")
}

fn safe_thread_segment(thread_id: &str) -> Option<String> {
    let mut segment: String = thread_id
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    while segment.contains("--") {
        segment = segment.replace("--", "-");
    }
    let segment = segment
        .trim_matches(|c| c == '-' || c == '_')
        .chars()
        .take(80)
        .collect::<String>();
    let segment = segment
        .trim_end_matches(|c| c == '-' || c == '_')
        .to_string();
    if segment.is_empty() {
        None
    } else if segment == "pending" {
        Some("_pending".into())
    } else {
        Some(segment)
    }
}

fn infer_image_extension(mime: &str, file_name: &str) -> &'static str {
    match mime.to_lowercase().as_str() {
        "image/avif" => ".avif",
        "image/bmp" => ".bmp",
        "image/gif" => ".gif",
        "image/heic" => ".heic",
        "image/heif" => ".heif",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/svg+xml" => ".svg",
        "image/tiff" => ".tiff",
        "image/webp" => ".webp",
        _ => {
            let lower = file_name.to_lowercase();
            for ext in [
                ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg",
                ".tiff", ".webp",
            ] {
                if lower.ends_with(ext) {
                    return match ext {
                        ".jpeg" => ".jpeg",
                        ".jpg" => ".jpg",
                        ".png" => ".png",
                        ".gif" => ".gif",
                        ".webp" => ".webp",
                        ".svg" => ".svg",
                        ".bmp" => ".bmp",
                        ".ico" => ".ico",
                        ".avif" => ".avif",
                        ".heic" => ".heic",
                        ".heif" => ".heif",
                        ".tiff" => ".tiff",
                        _ => ".bin",
                    };
                }
            }
            ".bin"
        }
    }
}

fn attachment_file_extension(file_name: &str) -> String {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_else(|| ".bin".into());
    if ext == ".part"
        || !ext[1..].chars().all(|c| c.is_ascii_alphanumeric())
        || ext.len() < 2
        || ext.len() > 11
    {
        ".bin".into()
    } else {
        ext
    }
}

fn parse_base64_data_url(data_url: &str) -> Option<(String, String)> {
    let trimmed = data_url.trim();
    if trimmed.len() < 5 || !trimmed[..5].eq_ignore_ascii_case("data:") {
        return None;
    }
    let comma = trimmed.find(',')?;
    let header = &trimmed[5..comma];
    let parts: Vec<&str> = header
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 2 || !parts.last()?.eq_ignore_ascii_case("base64") {
        return None;
    }
    let mime = parts[0].to_lowercase();
    let payload: String = trimmed[comma + 1..]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if payload.is_empty() || payload.len() % 4 != 0 {
        return None;
    }
    Some((mime, payload))
}

fn deterministic_attachment_id(thread_id: &str, stable_key: &str) -> Option<String> {
    let segment = safe_thread_segment(thread_id)?;
    let payload = serde_json::to_string(&json!([thread_id, stable_key])).ok()?;
    let digest = sha2::Sha256::digest(payload.as_bytes());
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    Some(format!(
        "{segment}-{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

fn chat_stable_key(message_id: &str, index: usize, bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{message_id}:{index}:{hex}")
}

pub fn persist_chat_attachments(state: &AppState, payload: &Value) -> Result<Value, String> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or("threadId is required")?;
    let message_id = payload
        .get("messageId")
        .and_then(Value::as_str)
        .ok_or("messageId is required")?;
    let attachments = payload
        .get("attachments")
        .and_then(Value::as_array)
        .ok_or("attachments is required")?;
    let dir = attachments_dir(state);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for (index, attachment) in attachments.iter().enumerate() {
        let name = attachment
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("image");
        let mime = attachment
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("");
        let size = attachment
            .get("sizeBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let data_url = attachment
            .get("dataUrl")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (parsed_mime, b64) = parse_base64_data_url(data_url)
            .ok_or_else(|| format!("Attachment {name} has an invalid image payload."))?;
        if parsed_mime != mime.to_lowercase() {
            return Err(format!("Attachment {name} has an invalid image payload."));
        }
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|_| format!("Attachment {name} is not valid base64."))?;
        if bytes.len() as u64 != size {
            return Err(format!(
                "Attachment {name} size does not match its payload."
            ));
        }
        let id =
            deterministic_attachment_id(thread_id, &chat_stable_key(message_id, index, &bytes))
                .ok_or("Could not allocate an attachment identifier.")?;
        let ext = infer_image_extension(mime, name);
        std::fs::write(dir.join(format!("{id}{ext}")), &bytes)
            .map_err(|_| format!("Could not persist attachment {name}."))?;
        out.push(json!({
            "type": "image",
            "id": id,
            "name": name,
            "mimeType": mime,
            "sizeBytes": size,
        }));
    }
    Ok(json!({ "attachments": out }))
}

fn sweep_pending(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let now = now_ms();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(meta) = entry.metadata() else { continue };
        let age = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| now - d.as_millis() as i64)
            .unwrap_or(0);
        if name.ends_with(".part") && age > PART_MAX_AGE_MS {
            let _ = std::fs::remove_file(entry.path());
        } else if name.starts_with("pending-") && age > PENDING_MAX_AGE_MS {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn pending_id(extension: Option<&str>) -> String {
    let uuid = uuid::Uuid::new_v4();
    match extension {
        Some(ext) => {
            let normalized = ext.trim_start_matches('.').to_lowercase();
            if normalized.chars().all(|c| c.is_ascii_alphanumeric())
                && (1..=10).contains(&normalized.len())
            {
                format!("pending-{uuid}-{normalized}")
            } else {
                format!("pending-{uuid}-bin")
            }
        }
        None => format!("pending-{uuid}"),
    }
}

fn is_svg(name: &str, mime: &str) -> bool {
    let mime = mime.split(';').next().unwrap_or("").trim().to_lowercase();
    mime == "image/svg+xml"
        || ((mime.is_empty() || mime == "application/octet-stream")
            && name.to_lowercase().ends_with(".svg"))
}

pub fn create_upload_url(state: &AppState, payload: &Value) -> Result<Value, String> {
    let dir = attachments_dir(state);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    sweep_pending(&dir);
    let kind = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("image");
    let mut name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mime = payload
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("");
    let size = payload
        .get("sizeBytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if name.is_empty() || size == 0 {
        return Err("name and sizeBytes are required".into());
    }
    if kind == "file" {
        if size > MAX_DIRECT_FILE_BYTES {
            return Err("file is too large".into());
        }
        if is_svg(&name, mime) && !name.to_lowercase().ends_with(".svg") {
            name.push_str(".svg");
        }
    } else if size > MAX_IMAGE_BYTES {
        return Err("image is too large".into());
    }
    let ext = if kind == "file" {
        Some(attachment_file_extension(&name))
    } else {
        None
    };
    let attachment_id = pending_id(ext.as_deref());
    let expires_at = now_ms() + ATTACHMENT_UPLOAD_TTL_MS;
    let claims = json!({
        "version": 1,
        "kind": "attachment-upload",
        "type": kind,
        "attachmentId": attachment_id,
        "name": name,
        "mimeType": mime,
        "sizeBytes": size,
        "expiresAt": expires_at,
    });
    let token = state.auth.issue_token(&claims);
    Ok(json!({
        "attachmentId": attachment_id,
        "relativeUrl": format!("/api/attachments/upload/{token}"),
        "expiresAt": expires_at,
    }))
}

fn parse_attachment_id(attachment_id: &str) -> Option<(String, Option<String>)> {
    if attachment_id.contains('/') || attachment_id.contains('.') {
        return None;
    }
    let lower = attachment_id.to_lowercase();
    let mut i = 0;
    while i + 36 <= lower.len() {
        let slice = &lower[i..i + 36];
        if uuid::Uuid::parse_str(slice).is_ok() {
            let segment = lower[..i].trim_end_matches('-').to_string();
            let rest = &lower[i + 36..];
            let ext = rest.strip_prefix('-').map(str::to_string);
            return Some((segment, ext));
        }
        i += 1;
    }
    None
}

fn resolve_attachment_by_id(dir: &Path, attachment_id: &str) -> Option<PathBuf> {
    let (_, ext) = parse_attachment_id(attachment_id)?;
    if let Some(ext) = ext {
        let path = dir.join(format!("{attachment_id}.{ext}"));
        if path.is_file() {
            return Some(path);
        }
    }
    for extension in [
        ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg",
        ".tiff", ".webp", ".bin",
    ] {
        let path = dir.join(format!("{attachment_id}{extension}"));
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

pub fn delete_attachment(state: &AppState, payload: &Value) -> Result<Value, String> {
    let attachment_id = payload
        .get("attachmentId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some((segment, _)) = parse_attachment_id(attachment_id) else {
        return Ok(Value::Null);
    };
    if segment != "pending" {
        return Ok(Value::Null);
    }
    let dir = attachments_dir(state);
    if let Some(path) = resolve_attachment_by_id(&dir, attachment_id) {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}.txt", path.display()));
    }
    Ok(Value::Null)
}

fn normalize_ip(value: &str) -> Option<String> {
    let trimmed = value.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    Some(
        lower
            .strip_prefix("::ffff:")
            .map(str::to_string)
            .unwrap_or(lower),
    )
}

fn is_loopback_ip(address: &str) -> bool {
    address == "localhost"
        || address == "::1"
        || address
            .parse::<std::net::Ipv4Addr>()
            .map(|ip| ip.octets()[0] == 127)
            .unwrap_or(false)
}

fn is_tailnet_ipv6(address: &str) -> bool {
    address
        .parse::<std::net::Ipv6Addr>()
        .map(|ip| {
            let s = ip.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        })
        .unwrap_or(false)
}

fn is_shared_address_space(address: &str) -> bool {
    address
        .parse::<std::net::Ipv4Addr>()
        .map(|ip| {
            let o = ip.octets();
            o[0] == 100 && (64..=127).contains(&o[1])
        })
        .unwrap_or(false)
}

fn is_ip(address: &str) -> bool {
    address.parse::<std::net::IpAddr>().is_ok()
}

/// Whether the client is on this machine or reaches it over Tailscale, with no tunnel between.
/// Mirrors the TypeScript server isDirectRouteRequest check.
pub fn is_direct_route(headers: &axum::http::HeaderMap, peer: Option<std::net::IpAddr>) -> bool {
    if headers.contains_key("cf-ray") {
        return false;
    }
    let Some(peer) = peer else {
        return false;
    };
    let peer = match peer {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(|v4| v4.to_string())
            .unwrap_or_else(|| v6.to_string()),
        std::net::IpAddr::V4(v4) => v4.to_string(),
    };
    // A loopback peer may be a local reverse proxy (Tailscale Serve); trust only the entry it appended.
    let address = if is_loopback_ip(&peer) {
        headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next_back())
            .and_then(normalize_ip)
            .filter(|v| is_ip(v))
            .unwrap_or(peer)
    } else {
        peer
    };
    is_loopback_ip(&address) || is_tailnet_ipv6(&address) || is_shared_address_space(&address)
}

pub fn store_upload(
    state: &AppState,
    token: &str,
    content_length: Option<u64>,
    body: &[u8],
    direct_route: bool,
) -> (u16, String) {
    let Some(claims) = state.auth.verify_token(token) else {
        return (404, "Not Found".into());
    };
    if claims.get("kind").and_then(Value::as_str) != Some("attachment-upload") {
        return (404, "Not Found".into());
    }
    if claims.get("expiresAt").and_then(Value::as_i64).unwrap_or(0) <= now_ms() {
        return (404, "Not Found".into());
    }
    let size = claims.get("sizeBytes").and_then(Value::as_u64).unwrap_or(0);
    if let Some(len) = content_length {
        if len != size {
            return (400, "Content-Length must match the upload size.".into());
        }
    }
    if body.len() as u64 != size {
        return (
            400,
            format!("Body was {} bytes, expected {size}.", body.len()),
        );
    }
    // A relay or tunnel has its own body limit, and the bytes travel on this request.
    if size > MAX_FILE_BYTES && !direct_route {
        return (413, "This connection accepts files up to 50 MB.".into());
    }
    if size > MAX_DIRECT_FILE_BYTES {
        return (413, "Files up to 2 GB can be uploaded.".into());
    }
    let dir = attachments_dir(state);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return (500, format!("Failed to persist upload: {e}"));
    }
    let attachment_id = claims
        .get("attachmentId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let kind = claims
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("image");
    let name = claims.get("name").and_then(Value::as_str).unwrap_or("");
    let mime = claims.get("mimeType").and_then(Value::as_str).unwrap_or("");
    let ext = if kind == "file" {
        attachment_file_extension(name)
    } else {
        infer_image_extension(mime, name).to_string()
    };
    let final_path = dir.join(format!("{attachment_id}{ext}"));
    if !final_path.starts_with(&dir) {
        return (500, "Failed to resolve attachment path.".into());
    }
    let part_path = dir.join(format!(
        "{attachment_id}{ext}.{}.part",
        uuid::Uuid::new_v4()
    ));
    if let Err(e) = std::fs::write(&part_path, body) {
        return (500, format!("Failed to persist upload: {e}"));
    }
    if final_path.exists() {
        let existing = std::fs::read(&final_path).unwrap_or_default();
        let _ = std::fs::remove_file(&part_path);
        if existing == body {
            return (204, String::new());
        }
        return (409, "Attachment already uploaded.".into());
    }
    if std::fs::rename(&part_path, &final_path).is_err() {
        let copied = std::fs::copy(&part_path, &final_path);
        let _ = std::fs::remove_file(&part_path);
        if copied.is_err() {
            return (500, "Failed to persist upload.".into());
        }
    }
    (204, String::new())
}

#[cfg(test)]
mod attachment_tests {
    use super::*;
    use crate::workspace_files::test_state;

    #[test]
    fn persist_upload_and_delete() {
        let home = std::env::temp_dir().join(format!("rs3-att-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let state = test_state(&home);
        use base64::Engine;
        let png = base64::engine::general_purpose::STANDARD.encode([0x89, 0x50, 0x4e, 0x47]);
        let persisted = persist_chat_attachments(
            &state,
            &json!({
                "threadId": "thread-1",
                "messageId": "msg-1",
                "attachments": [{
                    "type": "image",
                    "name": "dot.png",
                    "mimeType": "image/png",
                    "sizeBytes": 4,
                    "dataUrl": format!("data:image/png;base64,{png}")
                }]
            }),
        )
        .unwrap();
        let id = persisted["attachments"][0]["id"].as_str().unwrap();
        assert!(attachments_dir(&state).join(format!("{id}.png")).is_file());

        let issued = create_upload_url(
            &state,
            &json!({
                "name": "note.txt",
                "mimeType": "text/plain",
                "sizeBytes": 5,
                "type": "file"
            }),
        )
        .unwrap();
        let url = issued["relativeUrl"].as_str().unwrap();
        let token = url.rsplit('/').next().unwrap();
        let (status, _) = store_upload(&state, token, Some(5), b"hello", true);
        assert_eq!(status, 204);
        let attachment_id = issued["attachmentId"].as_str().unwrap();
        assert!(resolve_attachment_by_id(&attachments_dir(&state), attachment_id).is_some());
        delete_attachment(&state, &json!({ "attachmentId": attachment_id })).unwrap();
        assert!(resolve_attachment_by_id(&attachments_dir(&state), attachment_id).is_none());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn large_upload_needs_direct_route() {
        let home = std::env::temp_dir().join(format!("rs3-att-direct-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let state = test_state(&home);
        let issued = create_upload_url(
            &state,
            &json!({
                "name": "big.bin",
                "mimeType": "application/octet-stream",
                "sizeBytes": 5,
                "type": "file"
            }),
        )
        .unwrap();
        let url = issued["relativeUrl"].as_str().unwrap();
        let token = url.rsplit('/').next().unwrap();
        // Small uploads are accepted on any route.
        let (status, _) = store_upload(&state, token, Some(5), b"hello", false);
        assert_eq!(status, 204);

        let mut relay = axum::http::HeaderMap::new();
        relay.insert("cf-ray", "abc".parse().unwrap());
        assert!(!is_direct_route(&relay, Some("127.0.0.1".parse().unwrap())));
        let plain = axum::http::HeaderMap::new();
        assert!(is_direct_route(&plain, Some("127.0.0.1".parse().unwrap())));
        assert!(is_direct_route(&plain, Some("::1".parse().unwrap())));
        assert!(is_direct_route(
            &plain,
            Some("100.101.1.2".parse().unwrap())
        ));
        assert!(is_direct_route(
            &plain,
            Some("fd7a:115c:a1e0::1".parse().unwrap())
        ));
        assert!(!is_direct_route(
            &plain,
            Some("203.0.113.9".parse().unwrap())
        ));
        assert!(!is_direct_route(&plain, None));
        let mut proxied = axum::http::HeaderMap::new();
        proxied.insert("x-forwarded-for", "10.0.0.1, 203.0.113.9".parse().unwrap());
        assert!(!is_direct_route(
            &proxied,
            Some("127.0.0.1".parse().unwrap())
        ));
        let mut served = axum::http::HeaderMap::new();
        served.insert("x-forwarded-for", "100.64.0.7".parse().unwrap());
        assert!(is_direct_route(&served, Some("127.0.0.1".parse().unwrap())));
        let _ = std::fs::remove_dir_all(home);
    }
}
