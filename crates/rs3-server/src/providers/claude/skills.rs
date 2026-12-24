use super::process::{string, Instance};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub(super) fn discover(instance: &Instance, cwd: Option<&Path>) -> Vec<Value> {
    let mut skills = BTreeMap::new();
    let overrides = overrides(instance, cwd);
    for (directory, scope) in roots(instance, cwd) {
        collect(&directory, scope, &overrides, &mut skills);
    }
    skills.into_values().collect()
}

fn roots(instance: &Instance, cwd: Option<&Path>) -> Vec<(PathBuf, &'static str)> {
    let mut roots = Vec::new();
    if let Some(managed) = managed_dir() {
        roots.push((managed.join(".claude").join("skills"), "user"));
    }
    roots.push((instance.config_dir().join("skills"), "user"));
    if let Some(cwd) = cwd {
        roots.push((cwd.join(".claude").join("skills"), "project"));
        if let Some(args) = string(&instance.config, "launchArgs") {
            for directory in add_dirs(args) {
                let path = Path::new(&directory);
                let resolved = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    cwd.join(path)
                };
                roots.push((resolved.join(".claude").join("skills"), "project"));
            }
        }
    }
    roots
}

fn collect(
    directory: &Path,
    scope: &'static str,
    overrides: &HashMap<String, Override>,
    skills: &mut BTreeMap<String, Value>,
) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut names: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        if name.eq_ignore_ascii_case("anthropic-skills")
            || name.to_ascii_lowercase().starts_with("anthropic-skills:")
        {
            continue;
        }
        if skills.contains_key(&name) {
            continue;
        }
        let path = directory.join(&name).join("SKILL.md");
        let Ok(contents) = std::fs::read_to_string(&path) else {
            continue;
        };
        let parsed = frontmatter(&contents);
        if parsed.malformed {
            continue;
        }
        if parsed.name.as_deref().is_some_and(|declared| {
            declared.eq_ignore_ascii_case("anthropic-skills")
                || declared
                    .to_ascii_lowercase()
                    .starts_with("anthropic-skills:")
        }) {
            continue;
        }
        let override_ = overrides.get(&name);
        let mut skill = json!({
            "name": name,
            "path": path.to_string_lossy(),
            "enabled": override_.map(|item| item.enabled).unwrap_or(true),
            "scope": scope,
        });
        if let Some(description) = parsed.description {
            skill["description"] = json!(description);
        }
        if parsed.user_invocation_only || override_.is_some_and(|item| item.user_invocation_only) {
            skill["userInvocationOnly"] = json!(true);
        }
        if parsed.user_invocable == Some(false) {
            skill["userInvocable"] = json!(false);
        }
        skills.insert(name, skill);
    }
}

struct Frontmatter {
    malformed: bool,
    name: Option<String>,
    description: Option<String>,
    user_invocation_only: bool,
    user_invocable: Option<bool>,
}

fn frontmatter(contents: &str) -> Frontmatter {
    let Some(rest) = contents
        .strip_prefix("---\r\n")
        .or_else(|| contents.strip_prefix("---\n"))
    else {
        return Frontmatter {
            malformed: false,
            name: None,
            description: None,
            user_invocation_only: false,
            user_invocable: None,
        };
    };
    let Some((block, _)) = rest.split_once("\n---") else {
        return Frontmatter {
            malformed: true,
            name: None,
            description: None,
            user_invocation_only: false,
            user_invocable: None,
        };
    };
    let mut fields = HashMap::new();
    for line in block.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return Frontmatter {
                malformed: true,
                name: None,
                description: None,
                user_invocation_only: false,
                user_invocable: None,
            };
        };
        fields.insert(key.trim().to_ascii_lowercase(), unquote(value.trim()));
    }
    Frontmatter {
        malformed: false,
        name: fields
            .get("name")
            .cloned()
            .filter(|value| !value.is_empty()),
        description: fields
            .get("description")
            .cloned()
            .filter(|value| !value.is_empty()),
        user_invocation_only: fields
            .get("disable-model-invocation")
            .is_some_and(|value| boolean(value) == Some(true)),
        user_invocable: fields
            .get("user-invocable")
            .and_then(|value| boolean(value)),
    }
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value[1..value.len() - 1].to_owned()
    } else {
        value.to_owned()
    }
}

fn boolean(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "y" | "1" => Some(true),
        "false" | "no" | "off" | "n" | "0" => Some(false),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct Override {
    enabled: bool,
    user_invocation_only: bool,
}

fn overrides(instance: &Instance, cwd: Option<&Path>) -> HashMap<String, Override> {
    let mut overrides = HashMap::new();
    let mut files = vec![instance.config_dir().join("settings.json")];
    if let Some(cwd) = cwd {
        files.push(cwd.join(".claude").join("settings.json"));
        files.push(cwd.join(".claude").join("settings.local.json"));
    }
    if let Some(managed) = managed_settings() {
        files.push(managed);
    }
    for file in files {
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(entries) = value["skillOverrides"].as_object() else {
            continue;
        };
        for (name, value) in entries {
            let Some(kind) = value.as_str() else { continue };
            overrides.insert(
                name.clone(),
                match kind {
                    "off" => Override {
                        enabled: false,
                        user_invocation_only: false,
                    },
                    "user-invocable-only" => Override {
                        enabled: true,
                        user_invocation_only: true,
                    },
                    _ => Override {
                        enabled: true,
                        user_invocation_only: false,
                    },
                },
            );
        }
    }
    overrides
}

fn add_dirs(launch_args: &str) -> Vec<String> {
    let tokens = shlex::split(launch_args).unwrap_or_default();
    let mut directories = Vec::new();
    let mut collecting = false;
    for token in tokens {
        if token == "--" {
            break;
        }
        if token == "--add-dir" {
            collecting = true;
        } else if let Some(directory) = token.strip_prefix("--add-dir=") {
            directories.push(directory.to_owned());
            collecting = false;
        } else if token.starts_with('-') {
            collecting = false;
        } else if collecting {
            directories.push(token);
        }
    }
    directories
}

fn managed_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("ProgramFiles").map(|root| PathBuf::from(root).join("ClaudeCode"))
    } else if cfg!(target_os = "macos") {
        Some(PathBuf::from("/Library/Application Support/ClaudeCode"))
    } else {
        Some(PathBuf::from("/etc/claude-code"))
    }
}

fn managed_settings() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("ProgramData").map(|root| {
            PathBuf::from(root)
                .join("ClaudeCode")
                .join("managed-settings.json")
        })
    } else {
        managed_dir().map(|dir| dir.join("managed-settings.json"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn instance(home: &Path) -> Instance {
        Instance::from_settings(
            &json!({"providerInstances":{"claudeAgent":{"driver":"claudeAgent","config":{"homePath": home.to_string_lossy()}}}}),
            "claudeAgent",
        )
        .unwrap()
    }

    #[test]
    fn discovers_user_and_project_skills_and_honors_overrides() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let cwd = temp.path().join("project");
        std::fs::create_dir_all(home.join("skills").join("review")).unwrap();
        std::fs::write(
            home.join("skills").join("review").join("SKILL.md"),
            "---\nname: Review\ndescription: Check a change\n---\nDo the review.\n",
        )
        .unwrap();
        std::fs::create_dir_all(cwd.join(".claude").join("skills").join("lint")).unwrap();
        std::fs::write(
            cwd.join(".claude")
                .join("skills")
                .join("lint")
                .join("SKILL.md"),
            "---\ndescription: Lint the tree\nuser-invocable: false\n---\n",
        )
        .unwrap();
        std::fs::write(
            home.join("settings.json"),
            r#"{"skillOverrides":{"review":"off"}}"#,
        )
        .unwrap();
        let skills = discover(&instance(&home), Some(&cwd));
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0]["name"], "lint");
        assert_eq!(skills[0]["userInvocable"], false);
        assert_eq!(skills[1]["name"], "review");
        assert_eq!(skills[1]["enabled"], false);
        assert_eq!(skills[1]["description"], "Check a change");
    }
}
