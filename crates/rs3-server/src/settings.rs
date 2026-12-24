use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::sync::broadcast;

const DEFAULTS: &str = include_str!("../assets/settings-default.json");

pub struct SettingsStore {
    path: PathBuf,
    defaults: Value,
    /// Only the values written to settings.json (overrides over defaults).
    stored: Mutex<Map<String, Value>>,
    pub changes: broadcast::Sender<Value>,
}

impl SettingsStore {
    pub fn load(t3_home: &Path) -> Result<Self, String> {
        let dir = t3_home.join("userdata");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join("settings.json");
        let stored = match std::fs::read_to_string(&path) {
            Ok(raw) if !raw.trim().is_empty() => match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(map)) => map,
                _ => {
                    eprintln!("[rs3-server] failed to parse settings.json, using defaults");
                    Map::new()
                }
            },
            _ => Map::new(),
        };
        let defaults: Value = serde_json::from_str(DEFAULTS).expect("embedded settings defaults");
        let (changes, _) = broadcast::channel(64);
        Ok(Self {
            path,
            defaults,
            stored: Mutex::new(stored),
            changes,
        })
    }

    pub fn current(&self) -> Value {
        let stored = self.stored.lock().unwrap();
        let mut out = self.defaults.as_object().cloned().unwrap_or_default();
        for (k, v) in stored.iter() {
            out.insert(k.clone(), v.clone());
        }
        Value::Object(out)
    }

    /// Applies a server.updateSettings patch and returns the new settings.
    pub fn apply_patch(&self, patch: &Value) -> Value {
        {
            let mut stored = self.stored.lock().unwrap();
            if let Some(obj) = patch.as_object() {
                for (k, v) in obj {
                    match k.as_str() {
                        "setModelFavorites"
                        | "setModelsHidden"
                        | "setProviderModelOrder"
                        | "migrateModelPreferences" => {}
                        _ => {
                            stored.insert(k.clone(), v.clone());
                        }
                    }
                }
                apply_model_ops(&mut stored, &self.defaults, obj);
            }
            let serialized = serde_json::to_string_pretty(&Value::Object(stored.clone()))
                .unwrap_or_else(|_| "{}".into());
            if let Err(err) = std::fs::write(&self.path, serialized) {
                eprintln!("[rs3-server] failed to write settings.json: {err}");
            }
        }
        let current = self.current();
        let _ = self.changes.send(current.clone());
        current
    }
}

fn model_key(v: &Value) -> (String, String) {
    let provider = v
        .get("provider")
        .or_else(|| v.get("instanceId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let model = v
        .get("model")
        .or_else(|| v.get("modelId"))
        .or_else(|| v.get("slug"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (provider, model)
}

fn apply_model_ops(stored: &mut Map<String, Value>, defaults: &Value, patch: &Map<String, Value>) {
    let favorites_now = |stored: &Map<String, Value>| -> Vec<Value> {
        stored
            .get("favorites")
            .or_else(|| defaults.get("favorites"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    if let Some(Value::Array(ops)) = patch.get("setModelFavorites") {
        let mut favs = favorites_now(stored);
        for op in ops {
            let key = model_key(op);
            let want = op.get("favorite").and_then(Value::as_bool).unwrap_or(true);
            favs.retain(|f| model_key(f) != key);
            if want {
                let mut entry = op.clone();
                if let Some(o) = entry.as_object_mut() {
                    o.remove("favorite");
                }
                favs.push(entry);
            }
        }
        stored.insert("favorites".into(), Value::Array(favs));
    }
    if let Some(migrate) = patch
        .get("migrateModelPreferences")
        .and_then(Value::as_object)
    {
        for key in ["favorites", "providerModelPreferences"] {
            let unset = matches!(stored.get(key), None | Some(Value::Null));
            if unset {
                if let Some(v) = migrate.get(key) {
                    stored.insert(key.into(), v.clone());
                }
            }
        }
    }
}
