use super::{maintenance, now_iso, process::home_dir, InstanceConfig, ProcessEnv};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

pub(crate) fn manifest() -> Arc<Value> {
    static BUNDLED: LazyLock<Arc<Value>> = LazyLock::new(|| {
        Arc::new(
            serde_json::from_str(include_str!(
                "../../../../apps/server/src/provider/model-manifest.json"
            ))
            .expect("bundled model manifest is valid"),
        )
    });
    BUNDLED.clone()
}

fn host_env() -> ProcessEnv {
    std::env::vars().collect()
}

fn binary(config: &Value, default: &str) -> String {
    let path = config["binaryPath"]
        .as_str()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or(default);
    match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(relative) => super::process::home_dir()
            .join(relative)
            .to_string_lossy()
            .into_owned(),
        None => path.to_owned(),
    }
}

pub(super) async fn capabilities(
    state: &crate::state::AppState,
    cfg: &InstanceConfig,
) -> Option<maintenance::Capabilities> {
    let mut env = host_env();
    if let Some(entries) = cfg.config["env"].as_object() {
        env.extend(
            entries
                .iter()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned()))),
        );
    }
    let driver = cfg.driver.as_str();
    let command = binary(&cfg.config, driver);
    let caps = match driver {
        "codex" => codex_maintenance(&cfg.config, &env).await,
        "claudeAgent" => claude_maintenance(&cfg.config, &env).await,
        "fx" => fx_maintenance(&command, &env).await,
        "antigravity" => super::antigravity_install::maintenance(state, cfg, &env)?,
        "muse" => muse_maintenance(&command, &env).await,
        "pi" | "opencode" => {
            let open_code = driver == "opencode";
            if open_code
                && cfg.string("serverUrl").is_some_and(|url| {
                    url::Url::parse(&url)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_owned))
                        .is_none_or(|host| {
                            !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
                        })
                })
            {
                return None;
            }
            let v2 = if open_code {
                let (_, version) = super::probe::version_of(&command).await.ok()?;
                version
                    .as_deref()
                    .is_some_and(|v| satisfies_range(v, ">=2.0.0"))
            } else {
                false
            };
            let definition = maintenance::PackageDefinition {
                provider: if open_code { "opencode" } else { "pi" },
                npm_package_name: if !open_code {
                    "@earendil-works/pi-coding-agent"
                } else if v2 {
                    "@opencode/cli"
                } else {
                    "opencode-ai"
                },
                native_update: Some(maintenance::NativeUpdate {
                    args: if open_code {
                        &["upgrade", "--method", "curl"]
                    } else {
                        &["update", "--self"]
                    },
                    is_command_path: open_code.then_some(opencode_native as fn(&str) -> bool),
                    requires_command_path: open_code,
                }),
                mise: Some(maintenance::MiseTool {
                    tool: if open_code { "opencode" } else { "pi" },
                    upgrade: !open_code || v2,
                }),
            };
            let context = maintenance::context(&command, &env);
            let resolved = maintenance::resolve_package_managed(&definition, context.clone()).await;
            if !open_code
                && resolved.update.as_ref().is_some_and(|update| {
                    update.lock_key == "pi-native" && pi_bun_release(&update.executable)
                })
                && !pi_self_update_configured(&env)
            {
                maintenance::manual(
                    Some(definition.npm_package_name),
                    context
                        .as_ref()
                        .map(|value| value.real_command_path.as_str()),
                )
            } else {
                maintenance::with_configured_npm(resolved, &host_env())
            }
        }
        _ => return None,
    };
    Some(caps)
}

fn pi_bun_release(executable: &str) -> bool {
    fn has_export_html(path: &Path) -> bool {
        path.canonicalize()
            .ok()
            .and_then(|path| path.parent().map(|parent| parent.join("export-html")))
            .is_some_and(|path| path.exists())
    }
    use std::path::Path;
    let path = Path::new(executable);
    if has_export_html(path) {
        return true;
    }
    let script = std::fs::metadata(path)
        .ok()
        .filter(|meta| meta.len() <= 16 * 1024)
        .and_then(|_| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    if !script.starts_with("#!") {
        return false;
    }
    script
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("exec "))
        .filter_map(shlex::split)
        .filter_map(|words| words.into_iter().next())
        .any(|target| target.starts_with('/') && has_export_html(Path::new(&target)))
}

fn pi_self_update_configured(env: &ProcessEnv) -> bool {
    if env
        .get("PI_SELF_UPDATE_COMMAND")
        .is_some_and(|value| !value.trim().is_empty())
    {
        return true;
    }
    let dir = env
        .get("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".pi").join("agent"));
    std::fs::read(dir.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|value| {
            value["selfUpdateCommand"]
                .as_array()
                .is_some_and(|values| !values.is_empty())
        })
}

fn opencode_native(path: &str) -> bool {
    let path = path.replace('\\', "/").to_ascii_lowercase();
    path.ends_with("/.opencode/bin/opencode") || path.ends_with("/.opencode/bin/opencode.exe")
}

pub(super) async fn with_version_advisory(
    mut row: Value,
    capabilities: Option<&maintenance::Capabilities>,
    update_checks: bool,
) -> Value {
    if row["enabled"] != true {
        return row;
    }
    let manual = maintenance::manual(None, None);
    // `installedVersion`, when the snapshot has one, is what an update replaces.
    let current = match row.get("installedVersion") {
        Some(installed) => installed.as_str().map(str::to_owned),
        None => row["version"].as_str().map(str::to_owned),
    };
    // With update checks on, an installed CLI with a version has its latest
    // release looked up, and the advisory is dated then.
    let (latest, checked_at) = if update_checks && row["installed"] == true && current.is_some() {
        let latest = maintenance::resolve_latest(capabilities.unwrap_or(&manual)).await;
        (latest, now_iso())
    } else {
        (None, row["checkedAt"].as_str().unwrap_or("").to_owned())
    };
    row["versionAdvisory"] = maintenance::version_advisory(
        capabilities.unwrap_or(&manual),
        current.as_deref(),
        latest.as_deref(),
        &checked_at,
        capabilities
            .and_then(|c| c.compare_versions)
            .unwrap_or(maintenance::compare_semver),
    );
    row
}

async fn codex_maintenance(config: &Value, env: &ProcessEnv) -> maintenance::Capabilities {
    fn standalone(path: &str) -> bool {
        regex::Regex::new(r"(?is)^(.*)/packages/standalone/")
            .unwrap()
            .is_match(&path.replace('\\', "/"))
    }
    let definition = maintenance::PackageDefinition {
        provider: "codex",
        npm_package_name: "@openai/codex",
        native_update: Some(maintenance::NativeUpdate {
            args: &["update"],
            is_command_path: Some(standalone),
            requires_command_path: true,
        }),
        mise: Some(maintenance::MiseTool {
            tool: "codex",
            upgrade: true,
        }),
    };
    let binary = binary(config, "codex");
    let caps = maintenance::with_configured_npm(
        maintenance::resolve_package_managed(&definition, maintenance::context(&binary, env)).await,
        &host_env(),
    );
    if caps
        .update
        .as_ref()
        .is_some_and(|u| u.lock_key == "codex-native")
    {
        return maintenance::Capabilities {
            latest: Some(None),
            cache_key: Some("https://releases.openai.com/codex/channels/latest".into()),
            lookup: Some(std::sync::Arc::new(maintenance::Lookup::CodexNative)),
            ..caps
        };
    }
    caps
}

/// The reference's Claude resolver: package-managed
/// `@anthropic-ai/claude-code`, its native install updated with `claude
/// update`, and the native release channel its settings choose.
async fn claude_maintenance(config: &Value, env: &ProcessEnv) -> maintenance::Capabilities {
    fn native(path: &str) -> bool {
        let normalized = path.replace('\\', "/").to_lowercase();
        normalized.ends_with("/.local/bin/claude.exe")
            || normalized.contains("/.local/share/claude/")
            || normalized.contains("/claude/versions/")
    }
    let definition = maintenance::PackageDefinition {
        provider: "claudeAgent",
        npm_package_name: "@anthropic-ai/claude-code",
        native_update: Some(maintenance::NativeUpdate {
            args: &["update"],
            is_command_path: Some(native),
            requires_command_path: true,
        }),
        mise: Some(maintenance::MiseTool {
            tool: "claude",
            upgrade: true,
        }),
    };
    let binary = binary(config, "claude");
    let caps = maintenance::with_configured_npm(
        maintenance::resolve_package_managed(&definition, maintenance::context(&binary, env)).await,
        &host_env(),
    );
    if caps
        .update
        .as_ref()
        .is_some_and(|u| u.lock_key == "claudeAgent-native")
    {
        let url = format!(
            "https://downloads.claude.ai/claude-code-releases/{}",
            claude_update_channel()
        );
        return maintenance::Capabilities {
            latest: Some(None),
            cache_key: Some(url.clone()),
            lookup: Some(std::sync::Arc::new(maintenance::Lookup::ClaudeNative {
                url,
            })),
            ..caps
        };
    }
    caps
}

/// `readUpdateChannel`: the last `autoUpdatesChannel` among the user's and
/// the managed Claude Code settings, `latest` by default.
fn claude_update_channel() -> String {
    let managed = match std::env::consts::OS {
        "macos" => PathBuf::from("/Library/Application Support/ClaudeCode"),
        "windows" => PathBuf::from(
            std::env::var("PROGRAMFILES").unwrap_or_else(|_| "C:\\Program Files".into()),
        )
        .join("ClaudeCode"),
        _ => PathBuf::from("/etc/claude-code"),
    };
    let config_dir = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .map(|d| d.trim().to_owned())
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".claude"));
    let mut paths = vec![
        config_dir.join("settings.json"),
        managed.join("managed-settings.json"),
    ];
    let mut drop_ins: Vec<String> = std::fs::read_dir(managed.join("managed-settings.d"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".json") && !n.starts_with('.'))
        .collect();
    drop_ins.sort();
    paths.extend(
        drop_ins
            .iter()
            .map(|n| managed.join("managed-settings.d").join(n)),
    );
    paths
        .iter()
        .filter_map(|path| {
            let settings: Value =
                serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
            settings["autoUpdatesChannel"]
                .as_str()
                .filter(|c| matches!(*c, "latest" | "stable"))
                .map(str::to_owned)
        })
        .next_back()
        .unwrap_or_else(|| "latest".into())
}

pub(super) fn satisfies_range(raw: &str, range: &str) -> bool {
    let version = raw.trim().trim_start_matches('v');
    let core = version.split('-').next().unwrap_or("");
    let parse = |text: &str| -> Option<(u64, Option<u64>, Option<u64>)> {
        let mut parts = text.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = match parts.next() {
            Some(p) => Some(p.parse().ok()?),
            None => None,
        };
        let patch = match parts.next() {
            Some(p) => Some(p.parse().ok()?),
            None => None,
        };
        parts.next().is_none().then_some((major, minor, patch))
    };
    let Some((major, minor, patch)) = parse(core) else {
        return false;
    };
    let version = (major, minor.unwrap_or(0), patch.unwrap_or(0));
    let operator_space = regex::Regex::new(r"(\^|>=|>|<=|<|=)\s+(v?\d)").unwrap();
    range.split("||").any(|group| {
        let group = operator_space.replace_all(group.trim(), "$1$2");
        let comparators: Vec<&str> = group.split_whitespace().collect();
        !comparators.is_empty()
            && comparators.iter().all(|comparator| {
                let (operator, rest) = ["^", ">=", "<=", ">", "<", "="]
                    .iter()
                    .find_map(|op| comparator.strip_prefix(op).map(|rest| (*op, rest)))
                    .unwrap_or(("=", comparator));
                let Some((t_major, t_minor, t_patch)) = parse(rest.trim_start_matches('v')) else {
                    return false;
                };
                let target = (t_major, t_minor.unwrap_or(0), t_patch.unwrap_or(0));
                let compared = version.cmp(&target);
                use std::cmp::Ordering::*;
                match operator {
                    "^" => {
                        if compared == Less {
                            return false;
                        }
                        if target.0 > 0 || t_minor.is_none() {
                            return version.0 == target.0;
                        }
                        if target.1 > 0 || t_patch.is_none() {
                            return version.0 == 0 && version.1 == target.1;
                        }
                        version.0 == 0 && version.1 == 0 && version.2 == target.2
                    }
                    ">=" => compared != Less,
                    ">" => compared == Greater,
                    "<=" => compared != Greater,
                    "<" => compared == Less,
                    _ => compared == Equal,
                }
            })
    })
}

/// `resolveProviderCompatibility`.
pub(super) fn resolve_compatibility(
    policies: &Value,
    driver: &str,
    version: Option<&str>,
) -> Option<Value> {
    let policy = policies.as_array()?.iter().find(|policy| {
        policy["driver"] == driver
            && satisfies_range(
                env!("CARGO_PKG_VERSION"),
                policy["t3CodeRange"].as_str().unwrap_or(""),
            )
    })?;
    // Cursor build hashes, Google ACP release prefixes and Muse revisions are
    // stripped; semver prereleases stay unknown.
    let stable = version.map(|v| {
        let unprefixed = v.strip_prefix('v').unwrap_or(v);
        policy["versionPattern"]
            .as_str()
            .and_then(|pattern| regex::Regex::new(pattern).ok())
            .and_then(|pattern| {
                pattern
                    .captures(unprefixed)?
                    .get(1)
                    .map(|part| part.as_str().to_owned())
            })
            .unwrap_or_else(|| unprefixed.to_owned())
    });
    let is_stable = |v: &str| {
        let parts: Vec<&str> = v.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    let status = match stable.as_deref().filter(|v| is_stable(v)) {
        Some(v) => policy["ranges"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| satisfies_range(v, entry["range"].as_str().unwrap_or("")))
            .and_then(|entry| entry["status"].as_str())
            .unwrap_or("unknown")
            .to_owned(),
        None => "unknown".to_owned(),
    };
    let message = match status.as_str() {
        "broken" => {
            Some("This provider version is known to be incompatible with this T3 Code release.")
        }
        "unsupported" => {
            Some("This provider version is outside the supported range for this T3 Code release.")
        }
        "graceful" => {
            Some("This provider version has limited compatibility with this T3 Code release.")
        }
        _ => None,
    };
    let recommended_version = policy
        .get("recommendedVersion")
        .cloned()
        .unwrap_or(Value::Null);
    let recommended_range = policy
        .get("recommendedRange")
        .cloned()
        .unwrap_or(Value::Null);
    let recommendation = recommended_version
        .as_str()
        .or(recommended_range.as_str())
        .map(str::to_owned);
    let message = match (message, recommendation) {
        (Some(message), Some(rec)) => json!(format!("{message} Use {rec}.")),
        (Some(message), None) => json!(message),
        _ => Value::Null,
    };
    Some(json!({
        "status": status,
        "message": message,
        "recommendedVersion": recommended_version,
        "recommendedRange": recommended_range,
    }))
}

pub(super) async fn fx_maintenance(binary: &str, env: &ProcessEnv) -> maintenance::Capabilities {
    let lookup = || {
        Some(std::sync::Arc::new(maintenance::Lookup::FxRelease {
            url: "https://releases.fx.sh/latest.txt".into(),
        }))
    };
    let Some(context) = maintenance::context(binary, env) else {
        return maintenance::manual(None, None);
    };
    if cfg!(target_os = "macos") && darwin_major().is_some_and(|major| major < 24) {
        return maintenance::manual(None, None);
    }
    if maintenance::resolve_mise(None, None, &context)
        .await
        .is_some()
    {
        // fx has no mise registry tool, so a mise-owned install stays manual-only.
        return maintenance::Capabilities {
            latest: Some(None),
            lookup: lookup(),
            ..maintenance::manual(None, Some(&context.real_command_path))
        };
    }
    if [&context.resolved_command_path, &context.real_command_path]
        .iter()
        .any(|p| maintenance::is_nix_store(p))
    {
        return maintenance::manual(None, Some(&context.real_command_path));
    }
    if let Some(name) = maintenance::resolve_macports_owner(&context).await {
        return maintenance::Capabilities {
            manual_command: (!name.is_empty()).then(|| format!("sudo port upgrade {name}")),
            ..maintenance::manual(None, Some(&context.real_command_path))
        };
    }
    if let Some(homebrew) = maintenance::homebrew_ownership(&context.real_command_path) {
        if homebrew.cask || homebrew.name != "fx-agent" {
            return maintenance::manual(None, None);
        }
        return maintenance::resolve_homebrew(None, &homebrew, &context)
            .await
            .unwrap_or_else(|| maintenance::manual(None, None));
    }
    maintenance::Capabilities {
        update: Some(maintenance::Update {
            command: format!(
                "{} upgrade",
                maintenance::quote(&context.resolved_command_path)
            ),
            executable: context.resolved_command_path.clone(),
            args: vec!["upgrade".into()],
            lock_key: format!("fx:{}", context.real_command_path),
            env: Some(context.env.clone()),
        }),
        lookup: lookup(),
        ..Default::default()
    }
}

/// The macOS kernel's major release (`os.release()`).
fn darwin_major() -> Option<u32> {
    let output = std::process::Command::new("uname")
        .arg("-r")
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .split('.')
        .next()?
        .parse()
        .ok()
}

pub(super) async fn muse_maintenance(binary: &str, env: &ProcessEnv) -> maintenance::Capabilities {
    // `latestMuseVersion`: an installer without its own lookup is compared
    // with the release channel Muse's launcher follows.
    let channel = env
        .get("MUSE_CHANNEL")
        .filter(|c| !c.is_empty())
        .map(String::as_str)
        .unwrap_or("muse-stable");
    let muse_channel = matches!(channel, "muse-stable" | "muse-canary")
        .then(|| format!("https://api.meta.ai/muse-code/channels/{channel}"));
    let manual = maintenance::Capabilities {
        compare_versions: Some(maintenance::compare_semver),
        muse_channel: muse_channel.clone(),
        ..maintenance::manual(None, None)
    };
    let Some(context) = maintenance::context(binary, env) else {
        return manual;
    };
    let mise = maintenance::MiseTool {
        tool: "muse",
        upgrade: true,
    };
    if let Some(caps) = maintenance::resolve_mise(None, Some(&mise), &context).await {
        return maintenance::Capabilities {
            compare_versions: Some(maintenance::compare_semver),
            ..caps
        };
    }
    let launcher = std::fs::metadata(&context.real_command_path)
        .ok()
        .filter(|m| m.len() <= 128 * 1024)
        .and_then(|_| std::fs::read_to_string(&context.real_command_path).ok())
        .is_some_and(|source| {
            source.contains("muse-code/launcher-") && source.contains("MUSE_SYNC_UPDATE")
        });
    if !launcher {
        return manual;
    }
    let mut update_env: Vec<(&str, String)> = Vec::new();
    if let Some(channel) = context.env.get("MUSE_CHANNEL").filter(|c| !c.is_empty()) {
        update_env.push(("MUSE_CHANNEL", channel.clone()));
    }
    update_env.push(("MUSE_NO_AUTO_UPDATE", "0".into()));
    update_env.push(("MUSE_SYNC_UPDATE", "1".into()));
    update_env.push(("MUSE_UPDATE_INTERVAL_SECONDS", "0".into()));
    let command = update_env
        .iter()
        .map(|(k, v)| format!("{k}={}", maintenance::quote(v)))
        .chain([
            maintenance::quote(&context.resolved_command_path),
            "--version".into(),
        ])
        .collect::<Vec<_>>()
        .join(" ");
    maintenance::Capabilities {
        package_name: None,
        update: Some(maintenance::Update {
            command,
            executable: context.resolved_command_path.clone(),
            args: vec!["--version".into()],
            lock_key: format!("muse:{}", context.real_command_path),
            env: Some(
                update_env
                    .into_iter()
                    .map(|(key, value)| (key.to_owned(), value))
                    .collect(),
            ),
        }),
        compare_versions: Some(maintenance::compare_semver),
        muse_channel,
        ..Default::default()
    }
}
