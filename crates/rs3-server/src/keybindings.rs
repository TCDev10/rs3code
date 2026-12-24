//! Server keybindings: keybindings.json overrides merged with the built-in defaults.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::sync::broadcast;

const DEFAULTS: &str = include_str!("../assets/default-keybindings.json");
const MAX_KEYBINDINGS_COUNT: usize = 256;
const MAX_WHEN_DEPTH: usize = 64;

pub struct KeybindingStore {
    path: PathBuf,
    defaults: Vec<Value>,
    custom: Mutex<Vec<Value>>,
    pub changes: broadcast::Sender<Value>,
}

impl KeybindingStore {
    pub fn load(t3_home: &Path) -> Result<Self, String> {
        let dir = t3_home.join("userdata");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join("keybindings.json");
        let custom = read_custom(&path);
        let defaults: Vec<Value> = serde_json::from_str(DEFAULTS).expect("default keybindings");
        let (changes, _) = broadcast::channel(32);
        Ok(Self {
            path,
            defaults,
            custom: Mutex::new(custom),
            changes,
        })
    }

    pub fn config_path(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    pub fn resolved(&self) -> Value {
        let custom = self.custom.lock().unwrap();
        json!(merge_resolved(&self.defaults, &custom))
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "keybindings": self.resolved(),
            "issues": issues_for(&self.path),
        })
    }

    pub fn upsert(&self, input: &Value) -> Result<Value, String> {
        let rule = rule_from_input(input)?;
        let replace = input.get("replace").and_then(replace_target);
        let mut custom = self.custom.lock().unwrap();
        let writable = custom.clone();
        let mut sibling_defaults = Vec::new();
        if !writable.iter().any(|entry| {
            entry.get("command").and_then(Value::as_str)
                == rule.get("command").and_then(Value::as_str)
        }) && compile_rule(&rule).is_some()
        {
            let visible = merge_resolved(&self.defaults, &writable);
            let command = rule.get("command").and_then(Value::as_str).unwrap_or("");
            sibling_defaults = self
                .defaults
                .iter()
                .filter(|entry| {
                    entry.get("command").and_then(Value::as_str) == Some(command)
                        && replace
                            .as_ref()
                            .map(|t| !same_rule(entry, t))
                            .unwrap_or(true)
                        && !same_rule(entry, &rule)
                        && compile_rule(entry)
                            .map(|resolved| {
                                visible
                                    .iter()
                                    .any(|binding| same_resolved(binding, &resolved))
                            })
                            .unwrap_or(false)
                })
                .cloned()
                .collect();
        }
        let retained: Vec<Value> = writable
            .into_iter()
            .filter(|entry| {
                replace
                    .as_ref()
                    .map(|t| !same_rule(entry, t))
                    .unwrap_or(true)
                    && !same_rule(entry, &rule)
            })
            .collect();
        let available = MAX_KEYBINDINGS_COUNT - 1;
        if !sibling_defaults.is_empty() && retained.len() + sibling_defaults.len() > available {
            return Err(
                "Not enough room to save this shortcut and its inherited shortcuts.".into(),
            );
        }
        let mut next = sibling_defaults;
        let keep = retained.len().min(available.saturating_sub(next.len()));
        next.extend(retained.into_iter().rev().take(keep).rev());
        next.push(rule);
        write_custom(&self.path, &next)?;
        *custom = next;
        drop(custom);
        let snap = self.snapshot();
        let _ = self.changes.send(snap.clone());
        Ok(snap)
    }

    pub fn remove(&self, input: &Value) -> Result<Value, String> {
        let target =
            replace_target(input).ok_or_else(|| "keybinding rule is required".to_string())?;
        let mut custom = self.custom.lock().unwrap();
        let next: Vec<Value> = custom
            .iter()
            .filter(|entry| !same_rule(entry, &target))
            .cloned()
            .collect();
        write_custom(&self.path, &next)?;
        *custom = next;
        drop(custom);
        let snap = self.snapshot();
        let _ = self.changes.send(snap.clone());
        Ok(snap)
    }

    pub fn compact(&self, mut snap: Value, input: &Value) -> Value {
        if input.get("overridesOnly").and_then(Value::as_bool) != Some(true) {
            return snap;
        }
        if input
            .get("keybindingsDefaultsDigest")
            .and_then(Value::as_str)
            != Some(self.defaults_digest().as_str())
        {
            return snap;
        }
        let Some(resolved) = snap.get("keybindings").and_then(Value::as_array).cloned() else {
            return snap;
        };
        let extracted = extract_overrides(&self.defaults, &resolved);
        if extracted == resolved {
            return snap;
        }
        if let Some(obj) = snap.as_object_mut() {
            obj.insert("keybindings".into(), json!(extracted));
            obj.insert("overridesOnly".into(), json!(true));
        }
        snap
    }

    fn defaults_digest(&self) -> String {
        let defaults: Vec<Value> = self.defaults.iter().filter_map(compile_rule).collect();
        canonical_json_digest(&json!({
            "maxCount": MAX_KEYBINDINGS_COUNT,
            "defaults": defaults,
        }))
    }
}

fn read_custom(path: &Path) -> Vec<Value> {
    match std::fs::read_to_string(path) {
        Ok(raw) if !raw.trim().is_empty() => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Array(items)) => items,
            _ => {
                eprintln!("[rs3-server] failed to parse keybindings.json, using defaults");
                Vec::new()
            }
        },
        _ => Vec::new(),
    }
}

fn write_custom(path: &Path, rules: &[Value]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string_pretty(rules).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).map_err(|e| format!("cannot write keybindings: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace keybindings: {e}"))?;
    Ok(())
}

fn issues_for(path: &Path) -> Value {
    match std::fs::read_to_string(path) {
        Ok(raw) if !raw.trim().is_empty() => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Array(_)) => json!([]),
            Ok(_) => {
                json!([{ "kind": "keybindings.malformed-config", "message": "Keybindings config must be an array." }])
            }
            Err(err) => {
                json!([{ "kind": "keybindings.malformed-config", "message": err.to_string() }])
            }
        },
        _ => json!([]),
    }
}

fn rule_from_input(input: &Value) -> Result<Value, String> {
    let key = input
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let command = input
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if key.is_empty() || command.is_empty() {
        return Err("key and command are required".into());
    }
    let mut rule = Map::new();
    rule.insert("key".into(), json!(key));
    rule.insert("command".into(), json!(command));
    if let Some(when) = input
        .get("when")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        rule.insert("when".into(), json!(when));
    }
    let value = Value::Object(rule);
    if compile_rule(&value).is_none() {
        return Err("Invalid keybinding rule".into());
    }
    Ok(value)
}

fn replace_target(input: &Value) -> Option<Value> {
    let key = input.get("key").and_then(Value::as_str)?;
    let command = input.get("command").and_then(Value::as_str)?;
    let mut rule = json!({ "key": key, "command": command });
    if let Some(when) = input.get("when").and_then(Value::as_str) {
        rule["when"] = json!(when);
    }
    Some(rule)
}

fn same_rule(left: &Value, right: &Value) -> bool {
    rule_identity(left) == rule_identity(right)
}

fn rule_identity(rule: &Value) -> String {
    let command = rule.get("command").and_then(Value::as_str).unwrap_or("");
    let key = rule.get("key").and_then(Value::as_str).unwrap_or("");
    let shortcut = parse_shortcut(key).unwrap_or_else(|| json!(key));
    let when = match rule.get("when").and_then(Value::as_str) {
        None => Value::Null,
        Some(expr) => parse_when(expr).unwrap_or_else(|| json!(expr)),
    };
    json!([command, shortcut, when]).to_string()
}

fn same_resolved(left: &Value, right: &Value) -> bool {
    left.get("command") == right.get("command")
        && left.get("shortcut") == right.get("shortcut")
        && left.get("whenAst") == right.get("whenAst")
}

fn merge_resolved(defaults: &[Value], custom: &[Value]) -> Vec<Value> {
    let compiled_custom: Vec<Value> = custom.iter().filter_map(compile_rule).collect();
    if compiled_custom.is_empty() {
        return defaults.iter().filter_map(compile_rule).collect();
    }
    let overridden: Vec<String> = compiled_custom
        .iter()
        .filter_map(|b| b.get("command").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut merged: Vec<Value> = defaults
        .iter()
        .filter_map(compile_rule)
        .filter(|b| {
            b.get("command")
                .and_then(Value::as_str)
                .map(|c| !overridden.iter().any(|o| o == c))
                .unwrap_or(true)
        })
        .collect();
    merged.extend(compiled_custom);
    if merged.len() > MAX_KEYBINDINGS_COUNT {
        merged.split_off(merged.len() - MAX_KEYBINDINGS_COUNT)
    } else {
        merged
    }
}

fn compile_rule(rule: &Value) -> Option<Value> {
    let key = rule.get("key").and_then(Value::as_str)?;
    let command = rule.get("command").and_then(Value::as_str)?;
    let shortcut = parse_shortcut(key)?;
    let mut out = json!({ "command": command, "shortcut": shortcut });
    if let Some(when) = rule.get("when").and_then(Value::as_str) {
        out["whenAst"] = parse_when(when)?;
    }
    Some(out)
}

fn parse_shortcut(value: &str) -> Option<Value> {
    let raw: Vec<String> = value
        .to_lowercase()
        .split('+')
        .map(|t| t.trim().to_string())
        .collect();
    let mut tokens = raw;
    let mut trailing_empty = 0;
    while tokens.last().map(|t| t.is_empty()).unwrap_or(false) {
        trailing_empty += 1;
        tokens.pop();
    }
    if trailing_empty == 2 {
        tokens.push("+".into());
    } else if trailing_empty != 0 {
        return None;
    }
    if tokens.is_empty() || tokens.iter().any(|t| t.is_empty()) {
        return None;
    }
    let mut key: Option<String> = None;
    let mut meta = false;
    let mut ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut modi = false;
    for token in tokens {
        match token.as_str() {
            "cmd" | "meta" => meta = true,
            "ctrl" | "control" => ctrl = true,
            "shift" => shift = true,
            "alt" | "option" => alt = true,
            "mod" => modi = true,
            other => {
                if key.is_some() || other.chars().any(char::is_whitespace) {
                    return None;
                }
                key = Some(normalize_key(other));
            }
        }
    }
    Some(json!({
        "key": key?,
        "metaKey": meta,
        "ctrlKey": ctrl,
        "shiftKey": shift,
        "altKey": alt,
        "modKey": modi,
    }))
}

fn normalize_key(token: &str) -> String {
    if token == "space" {
        " ".into()
    } else if token == "esc" {
        "escape".into()
    } else {
        token.to_string()
    }
}

#[derive(Clone)]
enum WhenTok {
    Ident(String),
    Not,
    And,
    Or,
    LParen,
    RParen,
}

fn tokenize_when(expression: &str) -> Option<Vec<WhenTok>> {
    let bytes = expression.as_bytes();
    let mut i = 0;
    let mut tokens = Vec::new();
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if expression[i..].starts_with("&&") {
            tokens.push(WhenTok::And);
            i += 2;
            continue;
        }
        if expression[i..].starts_with("||") {
            tokens.push(WhenTok::Or);
            i += 2;
            continue;
        }
        if c == '!' {
            tokens.push(WhenTok::Not);
            i += 1;
            continue;
        }
        if c == '(' {
            tokens.push(WhenTok::LParen);
            i += 1;
            continue;
        }
        if c == ')' {
            tokens.push(WhenTok::RParen);
            i += 1;
            continue;
        }
        let start = i;
        if !(c.is_ascii_alphabetic() || c == '_') {
            return None;
        }
        i += 1;
        while i < bytes.len() {
            let ch = bytes[i] as char;
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' || ch == '-' {
                i += 1;
            } else {
                break;
            }
        }
        tokens.push(WhenTok::Ident(expression[start..i].to_string()));
    }
    Some(tokens)
}

fn extract_overrides(defaults: &[Value], resolved: &[Value]) -> Vec<Value> {
    let compiled_defaults: Vec<Value> = defaults.iter().filter_map(compile_rule).collect();
    let mut overridden = std::collections::HashSet::new();
    let mut commands = std::collections::HashSet::new();
    for binding in resolved {
        if let Some(command) = binding.get("command").and_then(Value::as_str) {
            commands.insert(command.to_string());
        }
    }
    for command in &commands {
        let current: Vec<&Value> = resolved
            .iter()
            .filter(|b| b.get("command").and_then(Value::as_str) == Some(command.as_str()))
            .collect();
        let defaults_for: Vec<&Value> = compiled_defaults
            .iter()
            .filter(|b| b.get("command").and_then(Value::as_str) == Some(command.as_str()))
            .collect();
        if defaults_for.is_empty() || current != defaults_for {
            overridden.insert(command.clone());
        }
    }
    if overridden.is_empty()
        && resolved.len() == compiled_defaults.len()
        && resolved == compiled_defaults.as_slice()
    {
        return Vec::new();
    }
    let overrides: Vec<Value> = resolved
        .iter()
        .filter(|b| {
            b.get("command")
                .and_then(Value::as_str)
                .map(|c| overridden.contains(c))
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    if overrides.len() >= resolved.len() {
        return resolved.to_vec();
    }
    let merged = merge_resolved_values(defaults, &overrides);
    if merged == resolved {
        overrides
    } else {
        resolved.to_vec()
    }
}

fn merge_resolved_values(defaults: &[Value], custom_resolved: &[Value]) -> Vec<Value> {
    if custom_resolved.is_empty() {
        return defaults.iter().filter_map(compile_rule).collect();
    }
    let overridden: Vec<String> = custom_resolved
        .iter()
        .filter_map(|b| b.get("command").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut merged: Vec<Value> = defaults
        .iter()
        .filter_map(compile_rule)
        .filter(|b| {
            b.get("command")
                .and_then(Value::as_str)
                .map(|c| !overridden.iter().any(|o| o == c))
                .unwrap_or(true)
        })
        .collect();
    merged.extend(custom_resolved.iter().cloned());
    if merged.len() > MAX_KEYBINDINGS_COUNT {
        merged.split_off(merged.len() - MAX_KEYBINDINGS_COUNT)
    } else {
        merged
    }
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(v) => v.to_string(),
        Value::Number(v) => v.to_string(),
        Value::String(v) => serde_json::to_string(v).unwrap_or_else(|_| "\"\"".into()),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(canonical_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let body = keys
                .into_iter()
                .filter_map(|key| {
                    map.get(key).map(|item| {
                        format!(
                            "{}:{}",
                            serde_json::to_string(key).unwrap_or_default(),
                            canonical_json(item)
                        )
                    })
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{body}}}")
        }
    }
}

fn canonical_json_digest(value: &Value) -> String {
    let canonical = canonical_json(value);
    let mut hash: u64 = 0xcbf29ce484222325;
    for unit in canonical.encode_utf16() {
        hash ^= u64::from(unit & 0xff);
        hash = hash.wrapping_mul(0x100000001b3);
        hash ^= u64::from((unit >> 8) & 0xff);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn parse_when(expression: &str) -> Option<Value> {
    let tokens = tokenize_when(expression)?;
    if tokens.is_empty() {
        return None;
    }
    let mut index = 0;
    let ast = parse_or(&tokens, &mut index, 0)?;
    if index != tokens.len() {
        return None;
    }
    Some(ast)
}

fn parse_or(tokens: &[WhenTok], index: &mut usize, depth: usize) -> Option<Value> {
    let mut left = parse_and(tokens, index, depth)?;
    while matches!(tokens.get(*index), Some(WhenTok::Or)) {
        *index += 1;
        let right = parse_and(tokens, index, depth)?;
        left = json!({ "type": "or", "left": left, "right": right });
    }
    Some(left)
}

fn parse_and(tokens: &[WhenTok], index: &mut usize, depth: usize) -> Option<Value> {
    let mut left = parse_unary(tokens, index, depth)?;
    while matches!(tokens.get(*index), Some(WhenTok::And)) {
        *index += 1;
        let right = parse_unary(tokens, index, depth)?;
        left = json!({ "type": "and", "left": left, "right": right });
    }
    Some(left)
}

fn parse_unary(tokens: &[WhenTok], index: &mut usize, depth: usize) -> Option<Value> {
    let mut not_count = 0;
    while matches!(tokens.get(*index), Some(WhenTok::Not)) {
        *index += 1;
        not_count += 1;
        if not_count > MAX_WHEN_DEPTH {
            return None;
        }
    }
    let mut node = parse_primary(tokens, index, depth)?;
    while not_count > 0 {
        node = json!({ "type": "not", "node": node });
        not_count -= 1;
    }
    Some(node)
}

fn parse_primary(tokens: &[WhenTok], index: &mut usize, depth: usize) -> Option<Value> {
    if depth > MAX_WHEN_DEPTH {
        return None;
    }
    match tokens.get(*index)? {
        WhenTok::Ident(name) => {
            *index += 1;
            Some(json!({ "type": "identifier", "name": name }))
        }
        WhenTok::LParen => {
            *index += 1;
            let expr = parse_or(tokens, index, depth + 1)?;
            if !matches!(tokens.get(*index), Some(WhenTok::RParen)) {
                return None;
            }
            *index += 1;
            Some(expr)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mod_shortcut_and_when() {
        let shortcut = parse_shortcut("mod+shift+b").unwrap();
        assert_eq!(shortcut["key"], "b");
        assert_eq!(shortcut["modKey"], true);
        assert_eq!(shortcut["shiftKey"], true);
        let ast = parse_when("!terminalFocus && composerFocus").unwrap();
        assert_eq!(ast["type"], "and");
    }

    #[test]
    fn upsert_and_remove_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rs3-kb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("userdata")).unwrap();
        let store = KeybindingStore::load(&dir).unwrap();
        let before = store.resolved();
        assert!(before
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["command"] == "sidebar.toggle"));
        store
            .upsert(&json!({
                "key": "mod+shift+y",
                "command": "sidebar.toggle",
                "replace": { "key": "mod+b", "command": "sidebar.toggle" }
            }))
            .unwrap();
        let after = store.resolved();
        let sidebar: Vec<_> = after
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["command"] == "sidebar.toggle")
            .collect();
        assert_eq!(sidebar.len(), 1);
        assert_eq!(sidebar[0]["shortcut"]["key"], "y");
        store
            .remove(&json!({ "key": "mod+shift+y", "command": "sidebar.toggle" }))
            .unwrap();
        let restored = store.resolved();
        assert!(restored
            .as_array()
            .unwrap()
            .iter()
            .any(|b| { b["command"] == "sidebar.toggle" && b["shortcut"]["key"] == "b" }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_overrides_only_when_digest_matches() {
        let dir = std::env::temp_dir().join(format!("rs3-kb-digest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("userdata")).unwrap();
        let store = KeybindingStore::load(&dir).unwrap();
        store
            .upsert(&json!({
                "key": "mod+shift+y",
                "command": "sidebar.toggle",
                "replace": { "key": "mod+b", "command": "sidebar.toggle" }
            }))
            .unwrap();
        let snap = store.snapshot();
        let digest = store.defaults_digest();
        let compact = store.compact(
            snap.clone(),
            &json!({ "overridesOnly": true, "keybindingsDefaultsDigest": digest }),
        );
        assert_eq!(compact["overridesOnly"], true);
        assert!(
            compact["keybindings"].as_array().unwrap().len()
                < snap["keybindings"].as_array().unwrap().len()
        );
        let full = store.compact(
            snap,
            &json!({ "overridesOnly": true, "keybindingsDefaultsDigest": "deadbeef" }),
        );
        assert!(full.get("overridesOnly").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
