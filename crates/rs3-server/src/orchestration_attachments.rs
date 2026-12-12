use crate::orchestration::list;
use crate::state::AppState;
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};

fn segment(thread: &str) -> String {
    let mut result = String::new();
    for letter in thread.trim().chars() {
        let letter = if letter.is_ascii_alphanumeric() || letter == '_' {
            letter.to_ascii_lowercase()
        } else {
            '-'
        };
        if letter != '-' || !result.ends_with('-') {
            result.push(letter);
        }
    }
    let segment: String = result.trim_matches(['-', '_']).chars().take(80).collect();
    let segment = segment.trim_end_matches(['-', '_']);
    if segment == "pending" {
        "_pending".into()
    } else {
        segment.into()
    }
}

fn filename(thread: &str, file: &Value) -> Option<String> {
    let id = file["id"].as_str()?;
    let owner = segment(thread);
    let tail = id.strip_prefix("pending-").or_else(|| {
        (!owner.is_empty())
            .then(|| id.strip_prefix(&format!("{owner}-")))
            .flatten()
    })?;
    let key = tail.get(..36)?;
    if uuid::Uuid::parse_str(key).is_err() {
        return None;
    }
    if !id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        || id.len() > 160
    {
        return None;
    }
    let suffix = if file["type"] == "image" {
        match file["mimeType"].as_str()? {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            "image/svg+xml" => "svg",
            "image/bmp" => "bmp",
            _ => Path::new(file["name"].as_str()?).extension()?.to_str()?,
        }
    } else if file["type"] == "file" {
        Path::new(file["name"].as_str()?)
            .extension()
            .and_then(|ext| ext.to_str())
            .filter(|ext| *ext != "part")
            .unwrap_or("bin")
    } else {
        return None;
    };
    if suffix.is_empty()
        || suffix.len() > 10
        || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(format!("{id}.{}", suffix.to_ascii_lowercase()))
}

fn owned_path(root: &Path, thread: &str, file: &Value) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let candidate = root.join(filename(thread, file)?);
    let metadata = candidate.symlink_metadata().ok()?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > 1024 * 1024 * 1024
    {
        return None;
    }
    let resolved = candidate.canonicalize().ok()?;
    (resolved.parent() == Some(root.as_path())).then_some(resolved)
}

pub(crate) fn resolve(state: &AppState, thread: &str, message: &Value) -> Value {
    let root = state.t3_home.join("userdata").join("attachments");
    let mut message = message.clone();
    if let Some(files) = message["attachments"].as_array_mut() {
        for file in files.iter_mut().take(20) {
            let path = owned_path(&root, thread, file);
            if let Some(object) = file.as_object_mut() {
                object.remove("rs3LocalPath");
                object.remove("dataUrl");
            }
            if let Some(path) = path {
                file["rs3LocalPath"] = json!(path);
            }
        }
        files.truncate(20);
    }
    message
}

pub(crate) fn file_paths(message: &Value) -> String {
    let names = list(message, "attachments")
        .iter()
        .filter(|file| file["type"] == "file")
        .filter_map(|file| {
            Some(format!(
                "- {}: {}",
                file["name"].as_str()?,
                file["rs3LocalPath"].as_str()?
            ))
        })
        .collect::<Vec<_>>();
    if names.is_empty() {
        String::new()
    } else {
        format!("\n\nAttached files:\n{}", names.join("\n"))
    }
}

pub(crate) fn claude_images(message: &Value) -> Vec<Value> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    const CAP: usize = 20 * 1024 * 1024;
    list(message,"attachments").iter().filter(|file|file["type"] == "image").filter_map(|file| {
        let path = file["rs3LocalPath"].as_str()?;
        let media_type = file["mimeType"].as_str()?;
        if !matches!(media_type,"image/png"|"image/jpeg"|"image/webp"|"image/gif") { return None; }
        let mut bytes = Vec::new();
        std::fs::File::open(path).ok()?.take(CAP as u64 + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > CAP { return None; }
        Some(json!({"type":"image","source":{"type":"base64","media_type":media_type,"data":STANDARD.encode(bytes)}}))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_owned_pending_or_thread_attachment_ids_resolve() {
        let file = |id: &str| json!({"id":id,"type":"file","name":"report.txt"});
        let id = "46c7b5ee-e8c5-4765-a859-bc826ff4da02";
        assert_eq!(
            filename("thread:1", &file(&format!("thread-1-{id}"))),
            Some(format!("thread-1-{id}.txt"))
        );
        assert!(filename("thread:1", &file(&format!("thread-2-{id}"))).is_none());
        assert!(filename("thread:1", &file(&format!("pending-{id}/../../other"))).is_none());
    }
}
