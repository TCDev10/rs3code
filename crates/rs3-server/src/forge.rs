//! Shared git-host helpers for pull requests, issues and review diffs.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn now_iso() -> String {
    crate::auth::iso(crate::auth::now_ms())
}

pub fn run(cwd: Option<&str>, program: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if err.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            err.trim().to_string()
        };
        return Err(if detail.is_empty() {
            format!("{program} exited with {}", out.status)
        } else {
            detail
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub fn run_ok(cwd: Option<&str>, program: &str, args: &[&str]) -> Option<String> {
    run(cwd, program, args)
        .ok()
        .map(|s| s.trim_end_matches(['\r', '\n']).to_string())
}

pub fn git(cwd: &str, args: &[&str]) -> Result<String, String> {
    run(Some(cwd), "git", args).map(|s| s.trim_end_matches(['\r', '\n']).to_string())
}

pub fn git_raw(cwd: &str, args: &[&str]) -> Result<String, String> {
    run(Some(cwd), "git", args)
}

pub fn git_ok(cwd: &str, args: &[&str]) -> Option<String> {
    git(cwd, args).ok()
}

pub fn gh_bin() -> String {
    std::env::var("RS3_GH").unwrap_or_else(|_| "gh".into())
}

pub fn gh(args: &[&str]) -> Result<String, String> {
    run(None, &gh_bin(), args)
}

pub fn gh_json(args: &[&str]) -> Result<Value, String> {
    let out = gh(args)?;
    serde_json::from_str(out.trim()).map_err(|e| format!("GitHub CLI returned invalid JSON: {e}"))
}

pub fn gh_available() -> bool {
    run_ok(None, &gh_bin(), &["--version"]).is_some()
}

pub fn gh_viewer(host: &str) -> Result<(String, String), String> {
    if !gh_available() {
        return Err(
            "No GitHub credential on the server. Set GH_TOKEN, or install the GitHub CLI (https://cli.github.com/) and run `gh auth login`."
                .into(),
        );
    }
    let user = gh_json(&["api", "--hostname", host, "user"])?;
    let login = user
        .get("login")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GitHub has no working credential for this host.".to_string())?
        .to_string();
    let account = user
        .get("id")
        .map(|v| v.to_string().trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| login.clone());
    Ok((account, login))
}

#[derive(Clone, Debug)]
pub struct RepoIdentity {
    pub host: String,
    pub repository: String,
    pub kind: String,
}

pub fn parse_remote_url(url: &str) -> Option<RepoIdentity> {
    let url = url.trim().trim_end_matches('/').trim_end_matches(".git");
    if url.is_empty() {
        return None;
    }
    let (host, path) = if let Some(rest) = url.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        (host, path)
    } else if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("ssh://git@"))
        .or_else(|| url.strip_prefix("ssh://"))
    {
        let rest = rest.split('@').next_back().unwrap_or(rest);
        let (host, path) = rest.split_once('/')?;
        (host, path)
    } else {
        return None;
    };
    let host = host.split(':').next().unwrap_or(host).to_lowercase();
    let host = if host.starts_with("github.com") {
        "github.com".into()
    } else {
        host
    };
    let repository = path.trim_matches('/').to_string();
    if repository.is_empty() || !repository.contains('/') {
        return None;
    }
    let kind = if host == "github.com" || host.contains("github") {
        "github"
    } else if host.contains("gitlab") {
        "gitlab"
    } else if host.contains("bitbucket") {
        "bitbucket"
    } else if host.contains("dev.azure.com") || host.contains("visualstudio.com") {
        "azure-devops"
    } else if host.contains("forgejo") || host.contains("codeberg") {
        "forgejo"
    } else {
        "github"
    };
    Some(RepoIdentity {
        host,
        repository,
        kind: kind.into(),
    })
}

pub fn identity_for_cwd(cwd: &str) -> Option<RepoIdentity> {
    let remotes = git_ok(cwd, &["remote"])?;
    let names: Vec<&str> = remotes.lines().filter(|l| !l.trim().is_empty()).collect();
    let preferred = ["upstream", "origin"];
    for name in preferred.iter().chain(names.iter()) {
        if let Some(url) = git_ok(cwd, &["remote", "get-url", name]) {
            if let Some(id) = parse_remote_url(&url) {
                return Some(id);
            }
        }
    }
    None
}

pub fn worktree_root(cwd: &str) -> Option<String> {
    git_ok(cwd, &["rev-parse", "--show-toplevel"])
}

pub fn is_git_repo(cwd: &str) -> bool {
    git_ok(cwd, &["rev-parse", "--is-inside-work-tree"]).as_deref() == Some("true")
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn actor(login: Option<&str>, name: Option<&str>, avatar: Option<&str>) -> Value {
    match login.filter(|s| !s.is_empty()) {
        Some(login) => serde_json::json!({
            "login": login,
            "name": name.filter(|s| !s.is_empty()),
            "avatarUrl": avatar.filter(|s| !s.is_empty()),
            "isBot": login.ends_with("[bot]"),
        }),
        None => Value::Null,
    }
}

pub fn actor_from_gh(user: &Value) -> Value {
    if user.is_null() {
        return Value::Null;
    }
    actor(
        user.get("login").and_then(Value::as_str),
        user.get("name").and_then(Value::as_str),
        user.get("avatarUrl")
            .or_else(|| user.get("avatar_url"))
            .and_then(Value::as_str),
    )
}

pub fn label_from_gh(label: &Value) -> Value {
    serde_json::json!({
        "name": label.get("name").and_then(Value::as_str).unwrap_or("label"),
        "color": label.get("color").and_then(Value::as_str),
        "description": label.get("description").and_then(Value::as_str),
    })
}

pub fn http_json(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<Value, String> {
    let mut args: Vec<String> = vec![
        "-sS".into(),
        "-X".into(),
        method.into(),
        "-H".into(),
        "Accept: application/json".into(),
        "-w".into(),
        "\n%{http_code}".into(),
    ];
    for (k, v) in headers {
        args.push("-H".into());
        args.push(format!("{k}: {v}"));
    }
    if let Some(body) = body {
        args.push("-H".into());
        args.push("Content-Type: application/json".into());
        args.push("--data".into());
        args.push(body.into());
    }
    args.push(url.into());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run(None, "curl", &arg_refs)?;
    let (payload, status) = out.rsplit_once('\n').unwrap_or((out.as_str(), "0"));
    let code: u16 = status.trim().parse().unwrap_or(0);
    if !(200..300).contains(&code) {
        let detail = payload.trim();
        return Err(if detail.is_empty() {
            format!("HTTP {code} from {url}")
        } else {
            detail.chars().take(400).collect()
        });
    }
    if payload.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(payload.trim()).map_err(|e| format!("invalid JSON from {url}: {e}"))
}

pub fn secrets_dir(t3_home: &Path) -> PathBuf {
    t3_home.join("userdata").join("secrets")
}

pub fn classify_changed_file(path: &str) -> &'static str {
    let mut segments: Vec<&str> = path.split('/').collect();
    let name = segments.pop().unwrap_or("");
    let dirs: Vec<String> = segments.iter().map(|s| s.to_lowercase()).collect();
    let in_dir = |set: &[&str]| dirs.iter().any(|d| set.iter().any(|s| d == s));
    let lower = name.to_lowercase();
    const GENERATED_FILES: &[&str] = &[
        ".terraform.lock.hcl",
        "bun.lock",
        "bun.lockb",
        "cargo.lock",
        "composer.lock",
        "deno.lock",
        "flake.lock",
        "gemfile.lock",
        "go.sum",
        "gradle.lockfile",
        "mix.lock",
        "npm-shrinkwrap.json",
        "package-lock.json",
        "package.resolved",
        "packages.lock.json",
        "pdm.lock",
        "pipfile.lock",
        "pnpm-lock.yaml",
        "podfile.lock",
        "poetry.lock",
        "pubspec.lock",
        "uv.lock",
        "yarn.lock",
    ];
    if GENERATED_FILES.contains(&lower.as_str())
        || lower.contains(".generated.")
        || lower.contains(".gen.")
        || lower.ends_with(".map")
        || in_dir(&["__generated__", "_generated", "generated"])
    {
        return "generated";
    }
    if lower.ends_with(".snap")
        || lower.contains(".mock.")
        || lower.contains(".fixture.")
        || in_dir(&[
            "__fixtures__",
            "__mocks__",
            "__snapshots__",
            "fakes",
            "fixture",
            "fixtures",
            "mock",
            "mocks",
            "stubs",
            "testdata",
        ])
    {
        return "mocks";
    }
    if lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.starts_with("test_")
        || in_dir(&[
            "__tests__",
            "__test__",
            "cypress",
            "e2e",
            "evals",
            "spec",
            "specs",
            "test",
            "tests",
        ])
    {
        return "tests";
    }
    if (lower.ends_with(".md")
        || lower.ends_with(".mdx")
        || lower.ends_with(".markdown")
        || lower.ends_with(".rst")
        || lower.ends_with(".txt"))
        && !lower.starts_with("requirements")
        && lower != "cmakelists.txt"
    {
        return "docs";
    }
    "code"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_remotes() {
        let https = parse_remote_url("https://github.com/acme/web.git").unwrap();
        assert_eq!(https.host, "github.com");
        assert_eq!(https.repository, "acme/web");
        assert_eq!(https.kind, "github");
        let ssh = parse_remote_url("git@github.com:acme/web.git").unwrap();
        assert_eq!(ssh.repository, "acme/web");
    }

    #[test]
    fn classifies_changed_files() {
        assert_eq!(classify_changed_file("src/app.ts"), "code");
        assert_eq!(classify_changed_file("src/app.test.ts"), "tests");
        assert_eq!(classify_changed_file("README.md"), "docs");
        assert_eq!(classify_changed_file("pnpm-lock.yaml"), "generated");
    }
}
