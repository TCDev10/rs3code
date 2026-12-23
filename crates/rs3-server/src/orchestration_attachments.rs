use crate::orchestration::list;
use crate::state::AppState;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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
        || metadata.len() > 2 * 1024 * 1024 * 1024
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
        for file in files.iter_mut().take(100) {
            let path = owned_path(&root, thread, file);
            if let Some(object) = file.as_object_mut() {
                object.remove("rs3LocalPath");
                object.remove("dataUrl");
            }
            if let Some(path) = path {
                file["rs3LocalPath"] = json!(path);
            }
        }
        files.truncate(100);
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

#[derive(Default)]
pub(crate) struct Claims(Vec<PathBuf>);

impl Drop for Claims {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Claims {
    pub(crate) fn keep(mut self) {
        self.0.clear();
    }

    fn copy(&mut self, from: &Path, to: PathBuf, max: u64) -> Result<u64, String> {
        let mut source = std::fs::File::open(from)
            .map_err(|_| "Attachment could not be opened")?
            .take(max + 1);
        let mut dest = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&to)
            .map_err(|_| "Attachment could not be claimed")?;
        self.0.push(to);
        std::io::copy(&mut source, &mut dest).map_err(|_| "Attachment could not be copied".into())
    }

    pub(crate) fn files(
        &mut self,
        home: &Path,
        thread: &str,
        files: &mut Value,
    ) -> Result<(), String> {
        let files = files.as_array_mut().ok_or("Invalid attachments")?;
        let root = home.join("userdata").join("attachments");
        let target = segment(thread);
        let mut ids = HashSet::new();
        let mut images = 0u64;
        if files.len() > 100 {
            return Err("Too many attachments".into());
        }
        for file in files.iter_mut() {
            let id = crate::orchestration::required(file, "id")?.to_owned();
            if !ids.insert(id.clone()) {
                return Err("Duplicate attachment IDs".into());
            }
            let size = file["sizeBytes"]
                .as_u64()
                .ok_or("Attachment size is required")?;
            if file["type"] == "image" {
                images = images.saturating_add(size);
                if size > 10 * 1024 * 1024 || images > 80 * 1024 * 1024 {
                    return Err("Image attachments exceed their size limit".into());
                }
            } else if size > 2 * 1024 * 1024 * 1024 {
                return Err("Attachment exceeds its size limit".into());
            }
            if let Some(mime) = file["mimeType"].as_str() {
                file["mimeType"] = json!(mime.to_ascii_lowercase());
            }
            let source = owned_path(&root, thread, file).ok_or("Attachment not found")?;
            if source.metadata().map_err(|_| "Attachment not found")?.len() != size {
                return Err("Stored attachment size does not match".into());
            }
            if let Some(pending) = id.strip_prefix("pending-") {
                if target.is_empty() {
                    return Err("Invalid attachment thread".into());
                }
                let suffix = pending.get(36..).ok_or("Invalid attachment ID")?;
                file["id"] = json!(format!("{target}-{}{suffix}", uuid::Uuid::new_v4()));
                let dest = source
                    .parent()
                    .ok_or("Attachment directory is unavailable")?
                    .join(filename(thread, file).ok_or("Invalid attachment type")?);
                if self.copy(&source, dest.clone(), size)? != size {
                    return Err("Stored attachment changed while copying".into());
                }
                let mut sidecar = source.as_os_str().to_os_string();
                sidecar.push(".txt");
                let sidecar = PathBuf::from(sidecar);
                if sidecar
                    .symlink_metadata()
                    .is_ok_and(|info| info.is_file() && info.len() <= 1024 * 1024)
                    && sidecar
                        .canonicalize()
                        .ok()
                        .and_then(|path| path.parent().map(Path::to_owned))
                        == source.parent().map(Path::to_owned)
                {
                    let mut dest_sidecar = dest.into_os_string();
                    dest_sidecar.push(".txt");
                    self.copy(&sidecar, PathBuf::from(dest_sidecar), 1024 * 1024)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn command(state: &AppState, input: &mut Value) -> Result<Claims, String> {
    let command_type = input["type"].as_str().unwrap_or_default().to_owned();
    let kind = command_type.as_str();
    let mut claims = Claims::default();
    if !matches!(
        kind,
        "message.dispatch"
            | "queued-run.edit"
            | "runtime-request.respond"
            | "thread.metadata.update"
    ) {
        return Ok(claims);
    }
    let thread = crate::orchestration::required(input, "threadId")?.to_owned();
    let id = crate::orchestration::required(input, "commandId")?;
    if crate::orchestration_commands::lookup_receipt(
        &state.db.conn.lock().unwrap(),
        id,
        kind,
        &thread,
    )?
    .is_some()
    {
        return Ok(claims);
    }
    if kind == "message.dispatch" {
        if let Some(guest_id) = input["guestMessageId"].as_str() {
            let snapshot = state.db.thread_payload(&thread).ok_or("Thread not found")?;
            let guest = list(&snapshot["guestShare"], "messages")
                .iter()
                .find(|message| message["id"] == guest_id && message["status"] == "pending")
                .ok_or("Guest message is no longer pending")?;
            input["attachments"] = json!(list(guest, "attachments"));
        }
    }
    if matches!(kind, "message.dispatch" | "queued-run.edit") && input.get("attachments").is_some()
    {
        let before = list(input, "attachments").to_vec();
        claims.files(&state.t3_home, &thread, &mut input["attachments"])?;
        remap_context(input, &before);
    }
    if kind == "runtime-request.respond" {
        if let Some(map) = input["attachmentsByQuestionId"].as_object_mut() {
            if map
                .values()
                .map(|files| files.as_array().map_or(0, Vec::len))
                .sum::<usize>()
                > 100
            {
                return Err("Too many question attachments".into());
            }
            for files in map.values_mut() {
                claims.files(&state.t3_home, &thread, files)?;
            }
        }
    }
    if kind == "thread.metadata.update" && input["continuation"].get("attachments").is_some() {
        claims.files(
            &state.t3_home,
            &thread,
            &mut input["continuation"]["attachments"],
        )?;
    }
    Ok(claims)
}

fn remap_context(input: &mut Value, before: &[Value]) {
    let after = list(input, "attachments").to_vec();
    let Some(records) = input
        .get_mut("context")
        .and_then(|context| context.get_mut("records"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let ids: HashMap<_, _> = before
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            Some((
                file["id"].as_str()?.to_owned(),
                after.get(index)?["id"].as_str()?.to_owned(),
            ))
        })
        .collect();
    for record in records {
        if matches!(record["kind"].as_str(), Some("image" | "file")) {
            if let Some(old) = record["attachmentId"].as_str() {
                if let Some(next) = ids.get(old) {
                    record["attachmentId"] = json!(next);
                }
            }
        }
    }
}

pub(crate) fn cleanup(
    conn: &Connection,
    thread: &str,
    before: &[Value],
    after: &[Value],
) -> Result<(), String> {
    let mut dropped = before
        .iter()
        .filter(|file| !after.iter().any(|kept| kept["id"] == file["id"]))
        .peekable();
    if dropped.peek().is_none() {
        return Ok(());
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS rs3_attachment_cleanup (
        file_name TEXT PRIMARY KEY, attachment_id TEXT NOT NULL, thread_id TEXT NOT NULL
    )",
    )
    .map_err(|error| error.to_string())?;
    for file in dropped {
        if let Some(name) = filename(thread, file) {
            conn.execute(
                "INSERT OR IGNORE INTO rs3_attachment_cleanup VALUES (?1,?2,?3)",
                params![name, file["id"].as_str(), thread],
            )
            .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

pub(crate) fn cleanup_guest(
    conn: &Connection,
    thread: &str,
    before: &Value,
    after: &Value,
) -> Result<(), String> {
    let before: Vec<_> = list(before, "messages")
        .iter()
        .filter(|message| message["status"] == "pending")
        .flat_map(|message| list(message, "attachments"))
        .cloned()
        .collect();
    let after: Vec<_> = list(after, "messages")
        .iter()
        .filter(|message| message["status"] != "dismissed")
        .flat_map(|message| list(message, "attachments"))
        .cloned()
        .collect();
    cleanup(conn, thread, &before, &after)
}

pub(crate) fn drain_cleanup(state: &AppState) -> Result<(), rusqlite::Error> {
    let conn = state.db.conn.lock().unwrap();
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='rs3_attachment_cleanup')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(());
    }
    let mut query = conn.prepare(
        "SELECT file_name,attachment_id,thread_id FROM rs3_attachment_cleanup LIMIT 200",
    )?;
    let entries = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let root = state.t3_home.join("userdata").join("attachments");
    for (name, id, thread) in entries {
        if name.split_once('.').is_none_or(|(prefix, suffix)| {
            prefix != id
                || suffix.is_empty()
                || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        }) || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            continue;
        }
        let referenced:bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_messages m,json_each(m.payload_json,'$.attachments') a
                        WHERE m.thread_id=?1 AND json_extract(a.value,'$.id')=?2)
             OR EXISTS(SELECT 1 FROM orchestration_v2_projection_turn_items item,
                       json_tree(item.payload_json,'$.questionAnswer.attachmentsByQuestionId') a
                        WHERE item.thread_id=?1 AND a.key='id' AND a.value=?2)
             OR EXISTS(SELECT 1 FROM orchestration_v2_projection_threads t,
                       json_each(t.payload_json,'$.guestShare.messages') m,json_each(m.value,'$.attachments') a
                        WHERE t.thread_id=?1 AND json_extract(a.value,'$.id')=?2)",
            params![thread,id],|row|row.get(0))?;
        if !referenced {
            let mut failed = false;
            for path in [root.join(&name), root.join(format!("{name}.txt"))] {
                if let Err(error) = std::fs::remove_file(path) {
                    failed |= error.kind() != std::io::ErrorKind::NotFound;
                }
            }
            if failed {
                continue;
            }
        }
        conn.execute(
            "DELETE FROM rs3_attachment_cleanup WHERE file_name=?1",
            [name],
        )?;
    }
    Ok(())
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

    #[test]
    fn claimed_attachments_remap_composer_context() {
        let mut input = json!({
            "attachments":[{"id":"thread-1-new"}],
            "context":{"records":[{"kind":"file","attachmentId":"pending-old"}]}
        });
        remap_context(
            &mut input,
            &[json!({"id":"pending-old"})],
        );
        assert_eq!(input["context"]["records"][0]["attachmentId"], "thread-1-new");
    }
}
