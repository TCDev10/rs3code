use super::process::string;
use crate::auth::now_ms;
use crate::http::json_response;
use crate::rpc::{defect, failure, success, Out, ReqId};
use crate::state::AppState;
use axum::extract::{Path as RoutePath, State};
use axum::http::StatusCode;
use axum::response::Response;
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

const IMAGE_LIMIT: u64 = 10 * 1024 * 1024;
const FILE_LIMIT: u64 = 2 * 1024 * 1024 * 1024;
const IMAGES: &[(&str, &str)] = &[
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/gif", "gif"),
    ("image/webp", "webp"),
];

fn dir(state: &AppState) -> PathBuf {
    state.t3_home.join("userdata").join("attachments")
}

fn safe_id(id: &str) -> bool {
    id.len() <= 160
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
        && id.as_bytes().windows(36).any(|s| {
            std::str::from_utf8(s)
                .ok()
                .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok())
        })
}

fn segment(thread: &str) -> String {
    let name = thread
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let name: String = name.chars().take(80).collect();
    let name = name.trim_matches(['-', '_']);
    match name {
        "" => "thread".into(),
        "pending" => "_pending".into(),
        other => other.into(),
    }
}

fn file_extension(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|v| v.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|s| {
            (1..=10).contains(&s.len())
                && s != "part"
                && s.bytes().all(|c| c.is_ascii_alphanumeric())
        })
        .unwrap_or_else(|| "bin".into())
}

fn image_extension(mime: &str) -> Option<&'static str> {
    IMAGES
        .iter()
        .find(|(kind, _)| *kind == mime)
        .map(|(_, ext)| *ext)
}

fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

pub(crate) fn path(state: &AppState, id: &str) -> Option<PathBuf> {
    if !safe_id(id) {
        return None;
    }
    let root = std::fs::canonicalize(dir(state)).ok()?;
    let suffix = id
        .rsplit_once('-')
        .map(|(_, s)| s)
        .filter(|s| !s.is_empty() && s.len() <= 10);
    suffix
        .into_iter()
        .chain(["png", "jpg", "jpeg", "gif", "webp", "bin"])
        .find_map(|ext| {
            let path = std::fs::canonicalize(root.join(format!("{id}.{ext}"))).ok()?;
            (path.parent() == Some(root.as_path()) && path.is_file()).then_some(path)
        })
}

fn metadata(input: &Value) -> Result<(&str, &str, &str, u64, String), &'static str> {
    let name = string(input, "name")
        .filter(|s| s.chars().count() <= 255)
        .ok_or("Attachment name is required.")?;
    let mime = string(input, "mimeType")
        .filter(|s| s.len() <= 100 && !s.chars().any(char::is_control))
        .ok_or("Attachment MIME type is required.")?;
    let kind = string(input, "type").unwrap_or("image");
    let (limit, ext) = match kind {
        "image" => (
            IMAGE_LIMIT,
            image_extension(mime)
                .ok_or("Unsupported image type.")?
                .to_owned(),
        ),
        "file" => (FILE_LIMIT, file_extension(name)),
        _ => return Err("Unsupported attachment type."),
    };
    let size = input["sizeBytes"]
        .as_u64()
        .filter(|n| *n > 0 && *n <= limit)
        .ok_or("Attachment size is outside the allowed range.")?;
    Ok((kind, name, mime, size, ext))
}

fn issue(state: &AppState, input: &Value) -> Result<Value, &'static str> {
    let (kind, _, mime, size, ext) = metadata(input)?;
    let mut id = format!("pending-{}", uuid::Uuid::new_v4());
    if kind == "file" {
        id.push('-');
        id.push_str(&ext);
    }
    let expires = now_ms() + 600_000;
    let token = state
        .auth
        .issue_token(&json!({"kind":"rs3-attachment-upload","id":id,"type":kind,
        "mime":mime,"ext":ext,"size":size,"exp":expires}));
    Ok(
        json!({"attachmentId":id,"relativeUrl":format!("/api/attachments/upload/{token}"),"expiresAt":expires}),
    )
}

pub(crate) async fn upload(
    State(state): State<Arc<AppState>>,
    RoutePath(token): RoutePath<String>,
    request: axum::extract::Request,
) -> Response {
    let Some(claims) = state.auth.verify_token(&token).filter(|v| {
        v["kind"] == "rs3-attachment-upload" && v["exp"].as_i64().is_some_and(|exp| exp > now_ms())
    }) else {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({"error":"Invalid or expired upload."}),
        );
    };
    let result = store_body(&state, &claims, request).await;
    match result {
        Ok(()) => json_response(StatusCode::OK, json!({"attachmentId":claims["id"]})),
        Err((status, error)) => json_response(status, json!({"error":error})),
    }
}

async fn store_body(
    state: &AppState,
    claims: &Value,
    request: axum::extract::Request,
) -> Result<(), (StatusCode, &'static str)> {
    let invalid = (
        StatusCode::BAD_REQUEST,
        "Upload does not match the authorized attachment.",
    );
    let storage = (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not save attachment.",
    );
    let id = string(claims, "id")
        .filter(|id| safe_id(id) && id.starts_with("pending-"))
        .ok_or(invalid)?;
    let ext = string(claims, "ext")
        .filter(|v| v.len() <= 10 && v.bytes().all(|c| c.is_ascii_alphanumeric()))
        .ok_or(invalid)?;
    let limit = claims["size"]
        .as_u64()
        .filter(|n| *n > 0 && *n <= FILE_LIMIT)
        .ok_or(invalid)?;
    let root = dir(state);
    tokio::fs::create_dir_all(&root)
        .await
        .map_err(|_| storage)?;
    let tmp = tempfile::Builder::new()
        .prefix("upload-")
        .tempfile_in(&root)
        .map_err(|_| storage)?;
    let mut output = tokio::fs::File::from_std(tmp.reopen().map_err(|_| storage)?);
    let mut received = 0u64;
    let mut head = Vec::new();
    let mut stream = request.into_body().into_data_stream();
    let complete = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| invalid)?;
            received = received
                .checked_add(chunk.len() as u64)
                .filter(|n| *n <= limit)
                .ok_or(invalid)?;
            head.extend_from_slice(&chunk[..chunk.len().min(12usize.saturating_sub(head.len()))]);
            output.write_all(&chunk).await.map_err(|_| storage)?;
        }
        output.flush().await.map_err(|_| storage)
    };
    tokio::time::timeout(std::time::Duration::from_secs(600), complete)
        .await
        .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "Upload timed out."))??;
    drop(output);
    if received != limit
        || (claims["type"] == "image" && image_mime(&head) != claims["mime"].as_str())
    {
        return Err(invalid);
    }
    tmp.persist_noclobber(root.join(format!("{id}.{ext}")))
        .map_err(|e| {
            if e.error.kind() == std::io::ErrorKind::AlreadyExists {
                (StatusCode::CONFLICT, "Attachment already uploaded.")
            } else {
                storage
            }
        })?;
    Ok(())
}

fn persist(state: &AppState, input: &Value) -> Result<Value, &'static str> {
    let thread = string(input, "threadId").ok_or("Thread is required.")?;
    let message = string(input, "messageId").ok_or("Message is required.")?;
    let uploads = input["attachments"]
        .as_array()
        .filter(|a| a.len() <= 100)
        .ok_or("Too many attachments.")?;
    let root = dir(state);
    std::fs::create_dir_all(&root).map_err(|_| "Could not prepare attachment storage.")?;
    let mut attachments = Vec::new();
    let mut total = 0;
    for (index, upload) in uploads.iter().enumerate() {
        let (kind, _, mime, size, ext) = metadata(upload)?;
        let data = string(upload, "dataUrl")
            .and_then(|s| s.split_once(","))
            .filter(|(prefix, _)| *prefix == format!("data:{mime};base64"))
            .map(|(_, data)| data)
            .ok_or("Invalid image data URL.")?;
        if kind != "image" || data.len() as u64 > IMAGE_LIMIT.div_ceil(3) * 4 {
            return Err("Invalid image data.");
        }
        let bytes = STANDARD
            .decode(data)
            .map_err(|_| "Invalid image encoding.")?;
        total += bytes.len();
        if bytes.len() as u64 != size
            || image_mime(&bytes) != Some(mime)
            || total > 80 * 1024 * 1024
        {
            return Err("Invalid image data or attachment size.");
        }
        let hash = Sha256::digest([message.as_bytes(), &index.to_le_bytes(), &bytes].concat());
        let uuid =
            uuid::Uuid::from_slice(&hash[..16]).map_err(|_| "Invalid attachment identity.")?;
        let id = format!("{}-{uuid}", segment(thread));
        let target = root.join(format!("{id}.{ext}"));
        if !target.is_file() {
            use std::io::Write;
            let mut tmp =
                tempfile::NamedTempFile::new_in(&root).map_err(|_| "Could not save attachment.")?;
            tmp.write_all(&bytes)
                .map_err(|_| "Could not save attachment.")?;
            if let Err(error) = tmp.persist_noclobber(&target) {
                if error.error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err("Could not save attachment.");
                }
            }
        }
        let mut attachment = upload.clone();
        let fields = attachment.as_object_mut().unwrap();
        fields.remove("dataUrl");
        fields.insert("id".into(), json!(id));
        attachments.push(attachment);
    }
    Ok(json!({"attachments":attachments}))
}

pub(crate) fn rpc(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    request: ReqId,
    method: &str,
    input: Value,
) {
    let (state, tx, method) = (state.clone(), tx.clone(), method.to_owned());
    tokio::task::spawn_blocking(move || {
        let result = match method.as_str() {
            "assets.persistChatAttachments" => persist(&state, &input),
            "attachments.createUploadUrl" => issue(&state, &input),
            _ => {
                if let Some(id) =
                    string(&input, "attachmentId").filter(|id| id.starts_with("pending-"))
                {
                    if let Some(file) = path(&state, id) {
                        let _ = std::fs::remove_file(file);
                    }
                }
                Ok(Value::Null)
            }
        };
        let _ = tx.send(match result {
            Ok(value) => success(&request, value),
            Err(message) if method == "assets.persistChatAttachments" => failure(
                &request,
                json!({"_tag":"PersistChatAttachmentsError","message":message}),
            ),
            Err(message) => defect(&request, message.to_owned()),
        });
    });
}

pub(super) fn claim(
    state: &AppState,
    thread: &str,
    attachments: &Value,
) -> Result<Value, &'static str> {
    let Some(inputs) = attachments.as_array() else {
        return Ok(json!([]));
    };
    if inputs.len() > 100 {
        return Err("Too many attachments.");
    }
    let mut output = Vec::new();
    let mut bytes = 0;
    let owner = segment(thread);
    for input in inputs {
        let id = string(input, "id").ok_or("Attachment ID is required.")?;
        if !id.starts_with("pending-") && !id.starts_with(&format!("{owner}-")) {
            return Err("The attachment does not belong to this thread.");
        }
        let mut claimed = input.clone();
        if let Some(suffix) = id.strip_prefix("pending-") {
            claimed["id"] = json!(format!("{owner}-{suffix}"));
        }
        let to = claimed["id"].as_str().unwrap();
        let file = path(state, to)
            .or_else(|| path(state, id))
            .ok_or("Attachment is no longer available.")?;
        let size = std::fs::metadata(&file)
            .map_err(|_| "Attachment is no longer available.")?
            .len();
        let declared = input["fullSizeBytes"]
            .as_u64()
            .or_else(|| input["sizeBytes"].as_u64())
            .ok_or("Attachment size is required.")?;
        if declared != size {
            return Err("Attachment size does not match the stored file.");
        }
        if input["type"] == "image" {
            bytes += size;
            if size > IMAGE_LIMIT || bytes > 80 * 1024 * 1024 {
                return Err("Image attachments exceed the allowed size.");
            }
        }
        if to != id && path(state, to).is_none() {
            let ext = file
                .extension()
                .and_then(|v| v.to_str())
                .ok_or("Invalid attachment extension.")?;
            match std::fs::hard_link(&file, dir(state).join(format!("{to}.{ext}"))) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err("Could not associate attachment with thread."),
            }
        }
        output.push(claimed);
    }
    Ok(json!(output))
}

pub(super) fn prompt(
    state: &AppState,
    text: &str,
    attachments: &Value,
) -> Result<Value, &'static str> {
    let mut content = Vec::new();
    let mut text = text.to_owned();
    for file in attachments.as_array().into_iter().flatten() {
        let id = string(file, "id").ok_or("Attachment ID is required.")?;
        let path = path(state, id).ok_or("Attachment is no longer available.")?;
        let mime = string(file, "mimeType").unwrap_or("");
        if file["type"] == "image" {
            let bytes = std::fs::read(path).map_err(|_| "Could not read image attachment.")?;
            let mime = image_mime(&bytes).ok_or("Unsupported Claude image attachment.")?;
            content.push(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":STANDARD.encode(bytes)}}));
        } else {
            text.push_str(&format!(
                "\nAttached file {}: {}",
                json!(file["name"]),
                json!(path.to_string_lossy())
            ));
            if mime.split(';').next() == Some("application/pdf")
                && file["source"]["_tag"] != "pasted-text"
                && std::fs::metadata(&path).is_ok_and(|f| f.len() <= 20 * 1024 * 1024)
            {
                if let Ok(bytes) = std::fs::read(&path) {
                    if bytes.starts_with(b"%PDF-") {
                        content.push(json!({"type":"document","source":{"type":"base64","media_type":"application/pdf","data":STANDARD.encode(bytes)}}));
                    }
                }
            }
        }
    }
    if text.trim_start().starts_with('/') {
        content.push(json!({"type":"text","text":text}));
    } else {
        content.insert(0, json!({"type":"text","text":text}));
    }
    Ok(json!(content))
}
use axum::body::Body;
use axum::http::{header, HeaderValue};
use axum::response::IntoResponse;

pub(crate) async fn download(state: &AppState, uri: &str) -> Option<Response> {
    let token = uri.strip_prefix("/api/assets/")?.split('/').next()?;
    let claims = state.auth.verify_token(token)?;
    if claims["kind"] != "rs3-attachment-file" {
        return None;
    }
    if claims["expiresAt"]
        .as_i64()
        .is_none_or(|expires| expires <= now_ms())
    {
        return Some(StatusCode::FORBIDDEN.into_response());
    }
    let file = string(&claims, "attachmentId").and_then(|id| path(state, id));
    let Some(path) = file else {
        return Some(StatusCode::NOT_FOUND.into_response());
    };
    let Ok(file) = tokio::fs::File::open(&path).await else {
        return Some(StatusCode::NOT_FOUND.into_response());
    };
    let size = file.metadata().await.ok()?.len();
    let mime = match path.extension().and_then(|ext| ext.to_str()) {
        Some("png") => "image/png",
        Some("jpeg" | "jpg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        Some("txt" | "md") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };
    let name = string(&claims, "name")
        .or_else(|| path.file_name().and_then(|p| p.to_str()))
        .unwrap_or("attachment");
    let disposition = if claims["disposition"] == "inline" && mime != "application/octet-stream" {
        "inline"
    } else {
        "attachment"
    };
    let name: String = name
        .chars()
        .take(255)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    use tokio::io::AsyncReadExt;
    let stream = futures_util::stream::try_unfold(file, |mut file| async move {
        let mut bytes = vec![0; 64 * 1024];
        let count = file.read(&mut bytes).await?;
        bytes.truncate(count);
        Ok::<_, std::io::Error>((count > 0).then_some((bytes, file)))
    });
    let mut response = (StatusCode::OK, Body::from_stream(stream)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    if let Ok(value) = HeaderValue::from_str(&size.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    if let Ok(value) = HeaderValue::from_str(&format!("{disposition}; filename=\"{name}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    Some(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth::Auth, bootstrap::Bootstrap, db::Database, settings::SettingsStore};

    fn state() -> (tempfile::TempDir, AppState) {
        let temp = tempfile::tempdir().unwrap();
        let bootstrap = serde_json::from_value::<Bootstrap>(json!({"t3Home":temp.path()})).unwrap();
        let auth = Auth::load(temp.path(), None).unwrap();
        let settings = SettingsStore::load(temp.path()).unwrap();
        let t3_home = temp.path().to_path_buf();
        (
            temp,
            AppState::new(
                bootstrap,
                t3_home,
                Database::open_in_memory(),
                auth,
                settings,
                None,
            ),
        )
    }

    #[test]
    fn claims_pending_uploads_into_the_thread_and_builds_claude_image_content() {
        let (_temp, state) = state();
        let png = b"\x89PNG\r\n\x1a\nfixture".to_vec();
        let issued = issue(
            &state,
            &json!({"name":"dot.png","mimeType":"image/png","type":"image","sizeBytes":png.len()}),
        )
        .unwrap();
        let id = issued["attachmentId"].as_str().unwrap();
        std::fs::create_dir_all(dir(&state)).unwrap();
        std::fs::write(dir(&state).join(format!("{id}.png")), &png).unwrap();
        let claimed = claim(
            &state,
            "thread-1",
            &json!([{"id":id,"type":"image","mimeType":"image/png","sizeBytes":png.len(),"name":"dot.png"}]),
        )
        .unwrap();
        assert!(claimed[0]["id"].as_str().unwrap().starts_with("thread-1-"));
        let content = prompt(&state, "look at this", &claimed).unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert!(claim(&state, "other-thread", &claimed).is_err());
    }

    #[test]
    fn persists_chat_images_under_stable_ids() {
        let (_temp, state) = state();
        let png = b"\x89PNG\r\n\x1a\nfixture".to_vec();
        let data = format!("data:image/png;base64,{}", STANDARD.encode(&png));
        let first = persist(
            &state,
            &json!({"threadId":"thread-1","messageId":"m1","attachments":[{
                "type":"image","name":"dot.png","mimeType":"image/png","sizeBytes":png.len(),"dataUrl":data
            }]}),
        )
        .unwrap();
        let second = persist(
            &state,
            &json!({"threadId":"thread-1","messageId":"m1","attachments":[{
                "type":"image","name":"dot.png","mimeType":"image/png","sizeBytes":png.len(),"dataUrl":data
            }]}),
        )
        .unwrap();
        assert_eq!(
            first["attachments"][0]["id"],
            second["attachments"][0]["id"]
        );
        assert!(path(&state, first["attachments"][0]["id"].as_str().unwrap()).is_some());
    }
}
