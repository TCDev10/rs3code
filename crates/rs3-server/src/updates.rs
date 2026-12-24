//! npm release lookup and server self-update.

use serde_json::{json, Value};
use std::time::Duration;

const NPM_SPEC: &str = r"^(?:latest|nightly|\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)$";

pub fn get_npm_release(input: &Value) -> Result<Value, String> {
    let spec = input.get("spec").and_then(Value::as_str).unwrap_or("");
    if spec.len() > 64 || !spec_ok(spec) {
        return Err("Invalid release version or track.".into());
    }
    if npm_installed() {
        return match npm_view(spec) {
            NpmLookup::Release(json) => parse_release(spec, &json),
            NpmLookup::NotFound => Ok(Value::Null),
            NpmLookup::Incomplete => Err("npm returned an incomplete response.".into()),
            NpmLookup::Failed => Err("npm could not read release metadata.".into()),
            NpmLookup::Unavailable => Err("npm could not complete the lookup.".into()),
        };
    }
    public_registry(spec)
}

fn npm_installed() -> bool {
    command_on_path("npm")
}

fn command_on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let names: Vec<String> = if cfg!(windows) {
        vec![
            format!("{name}.cmd"),
            format!("{name}.exe"),
            format!("{name}.bat"),
            name.to_string(),
        ]
    } else {
        vec![name.to_string()]
    };
    for dir in std::env::split_paths(&path) {
        for candidate in &names {
            if dir.join(candidate).is_file() {
                return true;
            }
        }
    }
    false
}

enum NpmLookup {
    Release(String),
    NotFound,
    Incomplete,
    Failed,
    Unavailable,
}

fn spec_ok(spec: &str) -> bool {
    if spec == "latest" || spec == "nightly" {
        return true;
    }
    let mut parts = spec.splitn(2, '-');
    let core = parts.next().unwrap_or("");
    let nums: Vec<&str> = core.split('.').collect();
    nums.len() == 3
        && nums
            .iter()
            .all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

fn npm_view(spec: &str) -> NpmLookup {
    let mut cmd = std::process::Command::new(if cfg!(windows) { "npm.cmd" } else { "npm" });
    cmd.args([
        "view",
        "--global",
        "--json",
        &format!("t3@{spec}"),
        "version",
        "t3code",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let Ok(out) = cmd.output() else {
        return NpmLookup::Unavailable;
    };
    if out.stdout.len() > 256 * 1024 {
        return NpmLookup::Incomplete;
    }
    if !out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if stdout.contains("E404") {
            return NpmLookup::NotFound;
        }
        return NpmLookup::Failed;
    }
    match String::from_utf8(out.stdout) {
        Ok(text) => NpmLookup::Release(text),
        Err(_) => NpmLookup::Incomplete,
    }
}

fn public_registry(spec: &str) -> Result<Value, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| {
            "npm is not installed and the public npm registry could not be reached.".to_string()
        })?;
    let response = client
        .get(format!("https://registry.npmjs.org/t3/{spec}"))
        .send()
        .map_err(|_| {
            "npm is not installed and the public npm registry could not be reached.".to_string()
        })?;
    if response.status().as_u16() == 404 {
        return Ok(Value::Null);
    }
    if !response.status().is_success() {
        return Err(
            "npm is not installed and the public npm registry could not be reached.".into(),
        );
    }
    let text = response
        .text()
        .map_err(|_| "npm returned invalid release metadata.".to_string())?;
    parse_release(spec, &text)
}

fn parse_release(spec: &str, raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed == "null" {
        return Ok(Value::Null);
    }
    let parsed: Value = serde_json::from_str(trimmed)
        .map_err(|_| "npm returned invalid release metadata.".to_string())?;
    let manifest = if parsed.is_string() {
        json!({ "version": parsed })
    } else if parsed.is_array() {
        parsed.get(0).cloned().unwrap_or(Value::Null)
    } else {
        parsed
    };
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("");
    if version.is_empty() || (spec != "latest" && spec != "nightly" && version != spec) {
        return Err("npm returned invalid release metadata.".into());
    }
    let mut out = json!({ "version": version });
    if let Some(mig) = manifest
        .pointer("/t3code/databaseMigration")
        .and_then(Value::as_i64)
    {
        out["databaseMigration"] = json!(mig);
    }
    Ok(out)
}

pub fn update_server(mode: &str, input: &Value) -> Result<Value, String> {
    let target = input
        .get("targetVersion")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if target.is_empty() {
        return Err("targetVersion is required.".into());
    }
    if mode == "desktop" {
        return Err(
            "This server is managed by the T3 Code desktop app on its machine; update the desktop app to update it."
                .into(),
        );
    }
    Err("Remote updates require the T3 Code background service. Run `t3 service install` on the server machine.".into())
}

pub fn commit_desktop_update(_request_id: &str) -> Result<Value, String> {
    Err("This server cannot commit a desktop app update.".into())
}

#[allow(dead_code)]
fn _npm_spec_docs() -> &'static str {
    NPM_SPEC
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_spec() {
        let err = get_npm_release(&json!({ "spec": "not a version" })).unwrap_err();
        assert!(err.contains("Invalid"));
    }

    #[test]
    fn desktop_update_is_refused() {
        let err = update_server("desktop", &json!({ "targetVersion": "1.2.3" })).unwrap_err();
        assert!(err.contains("desktop app"));
    }
}
