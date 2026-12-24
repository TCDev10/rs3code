use crate::auth::Auth;
use crate::bootstrap::Bootstrap;
use crate::db::Database;
use crate::settings::SettingsStore;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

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
    /// Shell stream deltas (project.updated / project.removed), broadcast to subscribers.
    pub shell_changes: tokio::sync::broadcast::Sender<Value>,
    /// Thread stream updates: (thread id, stream item).
    pub thread_changes: tokio::sync::broadcast::Sender<(String, Value)>,
    /// Bumped when a client asks to refresh git status; VCS streams re-send.
    pub vcs_refresh: tokio::sync::broadcast::Sender<()>,
    pub turns: crate::orchestration_runs::Turns,
    pub git: Arc<crate::git_runtime::GitRuntime>,
    /// Pull request refresh events for subscribeRefreshes.
    pub pull_request_refresh: tokio::sync::broadcast::Sender<Value>,
    /// Linked-thread refresh ticks for pullRequests.subscribeLinkedThreadRefreshes.
    pub linked_thread_refresh: tokio::sync::broadcast::Sender<Value>,
    pub terminals: Arc<crate::terminal::Terminals>,
    pub codex: crate::codex_app_server::Sessions,
    pub claude: crate::claude::Claude,
    pub providers: Arc<crate::providers::ProviderHub>,
    pub core: crate::server_core::ServerCore,
    pub mcp_oauth: crate::mcp_oauth::McpOAuth,
    pub connect_keys: crate::connect::ConnectKeys,
    /// Scheduled-task list snapshots, broadcast after every mutation or run.
    pub scheduled_changes: tokio::sync::broadcast::Sender<Value>,
    pub prompt_suggestions: Arc<crate::prompt_suggestions::PromptSuggestions>,
    pub webhook_runtime: Arc<crate::scheduled_tasks::WebhookRuntime>,
    pub preview: Arc<crate::preview::Preview>,
    pub devices: Arc<crate::devices::Devices>,
    pub voice: Arc<crate::voice::Voice>,
    pub integrations: Arc<crate::integrations::Runtime>,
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
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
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
        crate::codex_store::recover(&db);
        let environment_id = db.environment_id(&t3_home);
        if db.claude_recover().is_err() {
            eprintln!("[rs3-server] could not settle Claude runs from the previous process");
        }
        let core = crate::server_core::ServerCore::new(&t3_home).expect("server core");
        let mcp_oauth = crate::mcp_oauth::McpOAuth::load(&t3_home).expect("mcp oauth key");
        let connect_keys =
            crate::connect::ConnectKeys::load(&t3_home).expect("connect signing key");
        Self {
            bootstrap,
            t3_home,
            db,
            auth,
            settings,
            static_dir,
            environment_id,
            shell_changes: tokio::sync::broadcast::channel(256).0,
            thread_changes: tokio::sync::broadcast::channel(1024).0,
            vcs_refresh: tokio::sync::broadcast::channel(16).0,
            turns: crate::orchestration_runs::Turns::default(),
            git: Arc::new(crate::git_runtime::GitRuntime::new()),
            pull_request_refresh: tokio::sync::broadcast::channel(64).0,
            linked_thread_refresh: tokio::sync::broadcast::channel(64).0,
            terminals: Arc::new(crate::terminal::Terminals::new()),
            codex: Default::default(),
            claude: crate::claude::Claude::new(),
            providers: Arc::new(crate::providers::ProviderHub::new()),
            core,
            mcp_oauth,
            connect_keys,
            scheduled_changes: tokio::sync::broadcast::channel(64).0,
            prompt_suggestions: Arc::new(crate::prompt_suggestions::PromptSuggestions::new()),
            webhook_runtime: Arc::new(crate::scheduled_tasks::WebhookRuntime::new()),
            preview: Arc::new(crate::preview::Preview::new()),
            devices: Arc::new(crate::devices::Devices::new()),
            voice: Arc::new(crate::voice::Voice::new()),
            integrations: Arc::new(crate::integrations::Runtime::new()),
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
        let mut cfg = self.server_config_base();
        if let Ok(snapshots) = self.providers.try_snapshots() {
            if let Some(providers) = cfg.get_mut("providers").and_then(Value::as_array_mut) {
                for provider in providers {
                    let Some(id) = provider.get("instanceId").and_then(Value::as_str) else {
                        continue;
                    };
                    if let Some(live) = snapshots.get(id) {
                        if let Some(obj) = provider.as_object_mut() {
                            for key in [
                                "enabled",
                                "installed",
                                "version",
                                "status",
                                "auth",
                                "checkedAt",
                                "message",
                                "models",
                                "slashCommands",
                                "skills",
                            ] {
                                if let Some(v) = live.get(key) {
                                    obj.insert(key.to_string(), v.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
        cfg
    }

    pub fn server_config_base(&self) -> Value {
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
        cfg["keybindings"] = self.core.keybindings.resolved();
        cfg["keybindingsConfigPath"] = json!(self.core.keybindings.config_path());
        cfg["scratchWorkspaceRoot"] =
            json!(Self::path_string(&self.t3_home.join("scratch-workspaces")));
        cfg["newProjectsRoot"] = json!(format!(
            "{home}{}rs3code-projects",
            std::path::MAIN_SEPARATOR
        ));
        cfg["serverTime"] = json!(crate::auth::iso(crate::auth::now_ms()));
        // The template omits per-provider check timestamps (required by the schema).
        let now = crate::auth::iso(crate::auth::now_ms());
        if let Some(providers) = cfg.get_mut("providers").and_then(Value::as_array_mut) {
            for provider in providers {
                if let Some(obj) = provider.as_object_mut() {
                    obj.entry("checkedAt".to_string())
                        .or_insert_with(|| json!(now));
                }
            }
        }
        // Seed provider status from the TS server's status cache (<t3Home>/caches/<instanceId>.json),
        // the same way the TS registry hydrates boot snapshots. Live provider checks are not
        // implemented in the Rust server yet.
        if let Some(providers) = cfg.get_mut("providers").and_then(Value::as_array_mut) {
            let cache_dir = self.t3_home.join("caches");
            for provider in providers {
                let Some(obj) = provider.as_object_mut() else {
                    continue;
                };
                let Some(instance_id) = obj
                    .get("instanceId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    continue;
                };
                if instance_id.contains(['/', '\\']) || instance_id.starts_with('.') {
                    continue;
                }
                let Ok(text) =
                    std::fs::read_to_string(cache_dir.join(format!("{instance_id}.json")))
                else {
                    continue;
                };
                let Ok(cached) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let same = cached
                    .get("instanceId")
                    .and_then(Value::as_str)
                    .map_or(true, |v| v == instance_id)
                    && cached.get("driver") == obj.get("driver");
                if !same
                    || obj.get("enabled") == Some(&Value::Bool(false))
                    || cached.get("enabled") == Some(&Value::Bool(false))
                {
                    continue;
                }
                obj.remove("message");
                for key in [
                    "installed",
                    "version",
                    "status",
                    "auth",
                    "checkedAt",
                    "slashCommands",
                    "skills",
                    "message",
                ] {
                    if let Some(v) = cached.get(key) {
                        if !v.is_null() {
                            obj.insert(key.to_string(), v.clone());
                        }
                    }
                }
                // Append cached non-custom models the template does not list.
                if let (Some(models), Some(cached_models)) = (
                    obj.get_mut("models").and_then(Value::as_array_mut),
                    cached.get("models").and_then(Value::as_array),
                ) {
                    let known: Vec<String> = models
                        .iter()
                        .filter_map(|m| m.get("slug").and_then(Value::as_str).map(str::to_owned))
                        .collect();
                    for m in cached_models {
                        let slug = m.get("slug").and_then(Value::as_str).unwrap_or("");
                        if m.get("isCustom") != Some(&Value::Bool(true))
                            && !known.iter().any(|k| k == slug)
                        {
                            models.push(m.clone());
                        }
                    }
                }
            }
        }
        crate::codex_catalog::apply(self, &mut cfg);
        if let Some(obs) = cfg.get_mut("observability").and_then(Value::as_object_mut) {
            obs.insert(
                "logsDirectoryPath".into(),
                json!(Self::path_string(
                    &self.t3_home.join("userdata").join("logs")
                )),
            );
        }
        self.claude.merge_config(&mut cfg);
        cfg
    }
}
