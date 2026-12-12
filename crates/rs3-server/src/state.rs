use crate::auth::Auth;
use crate::bootstrap::Bootstrap;
use crate::db::Database;
use crate::settings::SettingsStore;
use serde_json::{json, Value};
use std::path::PathBuf;

const CONFIG_TEMPLATE: &str = include_str!("../assets/config-template.json");
const ENVIRONMENT: &str = include_str!("../assets/environment.json");

pub struct AppState {
    pub bootstrap: Bootstrap,
    pub t3_home: PathBuf,
    pub db: Database,
    pub auth: Auth,
    pub settings: SettingsStore,
    pub static_dir: Option<PathBuf>,
    pub environment_id: String,
    config_template: Value,
    environment_template: Value,
}

pub fn platform_os() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

pub fn platform_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "rs3code".into())
}

impl AppState {
    pub fn new(
        bootstrap: Bootstrap,
        t3_home: PathBuf,
        db: Database,
        auth: Auth,
        settings: SettingsStore,
        static_dir: Option<PathBuf>,
    ) -> Self {
        let environment_id = db.environment_id(&t3_home);
        Self {
            bootstrap,
            t3_home,
            db,
            auth,
            settings,
            static_dir,
            environment_id,
            config_template: serde_json::from_str(CONFIG_TEMPLATE).expect("config template"),
            environment_template: serde_json::from_str(ENVIRONMENT).expect("environment template"),
        }
    }

    pub fn cookie_name(&self) -> String {
        format!("t3_session_{}", self.bootstrap.port)
    }

    pub fn auth_descriptor(&self) -> Value {
        json!({
            "policy": "desktop-managed-local",
            "bootstrapMethods": ["desktop-bootstrap"],
            "sessionMethods": ["browser-session-cookie", "bearer-access-token", "dpop-access-token"],
            "sessionCookieName": self.cookie_name(),
            "serverUpdateScope": "environment:maintain",
        })
    }

    pub fn environment(&self) -> Value {
        let mut env = self.environment_template.clone();
        env["environmentId"] = json!(self.environment_id);
        env["label"] = json!(hostname());
        env["platform"] = json!({ "os": platform_os(), "arch": platform_arch() });
        env["serverVersion"] = json!(env!("CARGO_PKG_VERSION"));
        env
    }

    fn path_string(p: &std::path::Path) -> String {
        p.to_string_lossy().into_owned()
    }

    pub fn server_config(&self) -> Value {
        let mut cfg = self.config_template.clone();
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| ".".into());
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        cfg["environment"] = self.environment();
        cfg["auth"] = self.auth_descriptor();
        cfg["settings"] = self.settings.current();
        cfg["cwd"] = json!(Self::path_string(&cwd));
        cfg["hostname"] = json!(hostname());
        cfg["keybindingsConfigPath"] =
            json!(Self::path_string(&self.t3_home.join("userdata").join("keybindings.json")));
        cfg["scratchWorkspaceRoot"] =
            json!(Self::path_string(&self.t3_home.join("scratch-workspaces")));
        cfg["newProjectsRoot"] = json!(format!("{home}{}rs3code-projects", std::path::MAIN_SEPARATOR));
        cfg["serverTime"] = json!(crate::auth::iso(crate::auth::now_ms()));
        // The template omits per-provider check timestamps (required by the schema).
        let now = crate::auth::iso(crate::auth::now_ms());
        if let Some(providers) = cfg.get_mut("providers").and_then(Value::as_array_mut) {
            for provider in providers {
                if let Some(obj) = provider.as_object_mut() {
                    obj.entry("checkedAt".to_string()).or_insert_with(|| json!(now));
                }
            }
        }
        if let Some(obs) = cfg.get_mut("observability").and_then(Value::as_object_mut) {
            let logs = self
                .t3_home
                .parent()
                .map(|p| p.join("logs"))
                .unwrap_or_else(|| self.t3_home.join("logs"));
            obs.insert("logsDirectoryPath".into(), json!(Self::path_string(&logs)));
        }
        cfg
    }

    pub fn shell_snapshot(&self) -> Value {
        json!({
            "kind": "snapshot",
            "snapshot": {
                "schemaVersion": 2,
                "snapshotSequence": self.db.max_sequence(),
                "threads": self.db.threads(false),
                "archivedThreads": self.db.threads(true),
                "projects": self.db.projects(),
            }
        })
    }
}
