use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn snapshots_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("snapshots")
}

pub fn get_state() -> Value {
    json!({
        "mode": if cfg!(target_os = "windows") { "ready" } else { "unavailable" },
        "shortcut": "Ctrl+Shift+S",
        "shortcutRegistered": false,
        "shortcutMessage": Value::Null,
        "message": Value::Null,
    })
}

pub fn capture_screen(app_data_dir: &Path) -> Result<Value, String> {
    let dir = snapshots_dir(app_data_dir);
    fs::create_dir_all(&dir)
        .map_err(|err| format!("Failed to create snapshots directory: {err}"))?;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let id = format!("snap-{stamp}");
    let out_path = dir.join(format!("{id}.png"));

    #[cfg(target_os = "windows")]
    {
        let escaped = out_path.to_string_lossy().replace('\'', "''");
        let ps = format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             Add-Type -AssemblyName System.Drawing; \
             $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds; \
             $bmp = New-Object System.Drawing.Bitmap($b.Width, $b.Height); \
             $g = [System.Drawing.Graphics]::FromImage($bmp); \
             $g.CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size); \
             $bmp.Save('{escaped}', [System.Drawing.Imaging.ImageFormat]::Png); \
             $g.Dispose(); $bmp.Dispose();"
        );
        let status = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
            .status()
            .map_err(|err| format!("Failed to run screen capture command: {err}"))?;
        if !status.success() {
            return Err("Screen capture failed".to_string());
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = &out_path;
        return Err("Native screen capture is only implemented on Windows".to_string());
    }

    Ok(json!({
        "id": id,
        "path": out_path.to_string_lossy().into_owned(),
        "createdAt": stamp,
    }))
}

pub fn list_pending(app_data_dir: &Path) -> Vec<Value> {
    let dir = snapshots_dir(app_data_dir);
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("png") {
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            items.push(json!({
                "id": id,
                "path": path.to_string_lossy().into_owned(),
            }));
        }
    }
    items
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn read_snapshot(app_data_dir: &Path, id: &str) -> Result<Value, String> {
    if id.contains('/') || id.contains('\\') || id.contains("..") {
        return Err("Invalid snapshot id".to_string());
    }
    let path = snapshots_dir(app_data_dir).join(format!("{id}.png"));
    let bytes = fs::read(&path).map_err(|err| format!("Failed to read snapshot {id}: {err}"))?;
    let encoded = base64_encode(&bytes);
    Ok(json!({
        "id": id,
        "mimeType": "image/png",
        "sizeBytes": bytes.len(),
        "path": path.to_string_lossy().into_owned(),
        "dataUrl": format!("data:image/png;base64,{encoded}"),
    }))
}

pub fn acknowledge_snapshot(app_data_dir: &Path, id: &str) -> Result<(), String> {
    if id.contains('/') || id.contains('\\') || id.contains("..") {
        return Err("Invalid snapshot id".to_string());
    }
    let path = snapshots_dir(app_data_dir).join(format!("{id}.png"));
    if path.exists() {
        fs::remove_file(&path).map_err(|err| format!("Failed to remove snapshot {id}: {err}"))?;
    }
    Ok(())
}
