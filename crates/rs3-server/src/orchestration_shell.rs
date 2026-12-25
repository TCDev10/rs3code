use crate::rpc::{chunk, success, Out, ReqId};
use crate::state::AppState;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;

/// A git remote's host and repository path, lower case, the way the TypeScript
/// `parseGitRemoteRepository` reads it: the host drops any port, and the path
/// drops a trailing `.git` unless the written name is asked for.
struct RemoteRepository {
    host: String,
    hostname: String,
    path: String,
    written_path: String,
    ssh: bool,
}

const GIT_REMOTE_HELPER: &str = r"^\s*([a-z][a-z0-9+.-]*)::([\s\S]*)$";

fn helper_regex() -> regex::Regex {
    regex::Regex::new(&format!("(?i){GIT_REMOTE_HELPER}")).unwrap()
}

fn percent_decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = segment.get(index + 1..index + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn encode_uri_component(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A repository path in one lower-case spelling (`canonicalRepositoryPath`).
pub(crate) fn canonical_repository_path(path: &str) -> String {
    path.split('/')
        .map(|segment| match percent_decode(segment) {
            Some(decoded) => encode_uri_component(&decoded.to_lowercase()).to_lowercase(),
            None => segment.to_lowercase(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn strip_git_suffix(path: &str) -> String {
    if path.len() >= 4 && path[path.len() - 4..].eq_ignore_ascii_case(".git") {
        path[..path.len() - 4].to_owned()
    } else {
        path.to_owned()
    }
}

fn has_scheme(value: &str) -> bool {
    regex::Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://")
        .unwrap()
        .is_match(value)
}

fn parse_git_remote_repository(value: &str) -> Option<RemoteRepository> {
    if helper_regex().is_match(value) {
        return None;
    }
    let trimmed = value.trim();
    let lower = trimmed.to_lowercase();
    let scheme_url = ["ssh://", "http://", "https://", "git://"]
        .iter()
        .any(|scheme| lower.starts_with(scheme));
    if scheme_url {
        let url = url::Url::parse(trimmed).ok()?;
        let hostname = url.host_str()?.to_lowercase();
        if hostname.is_empty() {
            return None;
        }
        let path = canonical_repository_path(url.path().trim_end_matches('/'));
        let segments: Vec<_> = path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();
        if segments.len() <= 1 {
            return None;
        }
        let written_path = segments.join("/").trim_end_matches('/').to_owned();
        let ssh = url.scheme() == "ssh";
        let host = match url.port() {
            Some(port) if !ssh => format!("{hostname}:{port}"),
            _ => hostname.clone(),
        };
        return Some(RemoteRepository {
            host,
            hostname,
            path: strip_git_suffix(&written_path)
                .trim_end_matches('/')
                .to_owned(),
            written_path,
            ssh,
        });
    }
    // A userless one-letter prefix is a Windows drive, not an SCP host.
    if regex::Regex::new(r"(?i)^[a-z]:").unwrap().is_match(&lower) {
        return None;
    }
    let scp = regex::Regex::new(
        r"(?i)^(?:[^-@/\\:\s][^/\\:\s]*@)?(\[[0-9a-f:.]+\]|[^@:/\\\s\[\]]+):/?((?:[^/\s]| )+(?:/+(?:[^/\s]| )+)+)$",
    )
    .unwrap();
    let captures = scp.captures(&lower)?;
    let scp_host = captures.get(1)?.as_str().to_owned();
    let scp_path = captures.get(2)?.as_str();
    let collapsed = regex::Regex::new(r"/+").unwrap().replace_all(scp_path, "/");
    let written_path = canonical_repository_path(&collapsed)
        .trim_end_matches('/')
        .to_owned();
    let host = if scp_host.starts_with('[') {
        url::Url::parse(&format!("ssh://{scp_host}"))
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))?
    } else {
        scp_host
    };
    Some(RemoteRepository {
        hostname: host.clone(),
        host,
        path: strip_git_suffix(&written_path)
            .trim_end_matches('/')
            .to_owned(),
        written_path,
        ssh: true,
    })
}

fn lower_case_remote(value: &str) -> String {
    let trimmed = value.trim().trim_end_matches('/');
    strip_git_suffix(trimmed).to_lowercase()
}

/// `host/path` for a remote that names a host, otherwise the remote itself (`normalizeGitRemoteUrl`).
fn normalize_git_remote_url(value: &str) -> String {
    if let Some(captures) = helper_regex().captures(value) {
        return format!(
            "{}::{}",
            captures[1].to_lowercase(),
            normalize_git_remote_url(&captures[2])
        );
    }
    if let Some(remote) = parse_git_remote_repository(value) {
        return format!("{}/{}", remote.hostname, remote.path);
    }
    let remote = lower_case_remote(value);
    let pattern = regex::Regex::new(r"^([a-z][a-z0-9+.-]*)://(?:([^/?#]*)@)?([^?#]*)").unwrap();
    let Some(captures) = pattern.captures(&remote) else {
        return remote;
    };
    let scheme = &captures[1];
    let userinfo = captures.get(2).map(|m| m.as_str()).unwrap_or("");
    let rest = &captures[3];
    let user = userinfo.split(':').next().unwrap_or("");
    let login = if scheme == "ssh" && !user.is_empty() {
        format!("{user}@")
    } else {
        String::new()
    };
    lower_case_remote(&format!("{scheme}://{login}{rest}"))
}

fn is_azure_hostname(hostname: &str) -> bool {
    hostname == "dev.azure.com"
        || hostname.ends_with(".dev.azure.com")
        || hostname.ends_with(".visualstudio.com")
}

/// The forge that claims a remote by its host name, or None for a host no forge claims.
fn recognized_kind(hostname: &str) -> Option<&'static str> {
    let host = hostname.to_lowercase();
    let labels: Vec<_> = host.split('.').collect();
    if host == "github.com" || host.ends_with(".ghe.com") || labels.contains(&"github") {
        Some("github")
    } else if host == "altssh.gitlab.com" || host == "gitlab.com" || labels.contains(&"gitlab") {
        Some("gitlab")
    } else if host == "bitbucket.org"
        || host.ends_with(".bitbucket.org")
        || labels.contains(&"bitbucket")
    {
        Some("bitbucket")
    } else if is_azure_hostname(&host) {
        Some("azure-devops")
    } else if host == "codeberg.org" || labels.contains(&"forgejo") || labels.contains(&"gitea") {
        Some("forgejo")
    } else if host == "git.cafe" || host == "staging.git.cafe" {
        Some("gitcafe")
    } else if host == "source.tanstack.com" {
        Some("tanstack-source")
    } else if host == "origin.cursor.com" {
        Some("cursor-origin")
    } else {
        None
    }
}

/// The host `recognizeRemote` reads: `host` keeps an HTTP port, `hostname` never does.
fn parse_git_remote_host(remote_url: &str) -> Option<(String, String)> {
    let trimmed = remote_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let scp = parse_git_remote_repository(trimmed).filter(|remote| remote.ssh);
    if let Some(remote) = scp {
        if !has_scheme(trimmed) {
            return Some((remote.host.clone(), remote.hostname));
        }
    }
    if let Ok(url) = url::Url::parse(trimmed) {
        if let Some(hostname) = url.host_str() {
            let hostname = hostname.to_lowercase();
            let host = if url.scheme() == "ssh" {
                hostname.clone()
            } else {
                match url.port() {
                    Some(port) => format!("{hostname}:{port}"),
                    None => hostname.clone(),
                }
            };
            if !host.is_empty() {
                return Some((host, hostname));
            }
        }
    }
    let remote = parse_git_remote_repository(trimmed)?;
    Some((remote.host.clone(), remote.hostname))
}

fn is_recognized_remote(url: &str) -> bool {
    parse_git_remote_host(url).is_some_and(|(_, hostname)| recognized_kind(&hostname).is_some())
}

fn azure_repository_key(key: &str) -> Option<String> {
    let ssh = regex::Regex::new(
        r"^(?:ssh\.dev\.azure\.com|vs-ssh\.visualstudio\.com)/v3/([^/]+)/([^/]+)/([^/]+)$",
    )
    .unwrap();
    let legacy = regex::Regex::new(
        r"^([^./]+)\.visualstudio\.com/(?:defaultcollection/)?((?:[^/]+/)?_git/[^/]+)$",
    )
    .unwrap();
    let short = regex::Regex::new(r"^(dev\.azure\.com/[^/]+)/(?:defaultcollection/)?_git/([^/]+)$")
        .unwrap();
    let canonical = ssh.replace(key, "dev.azure.com/$1/$2/_git/$3");
    let canonical = legacy.replace(&canonical, "dev.azure.com/$1/$2");
    let canonical = short.replace(&canonical, "$1/$2/_git/$2").into_owned();
    canonical.starts_with("dev.azure.com/").then_some(canonical)
}

/// The persisted repository key of a remote (`repositoryKeyFromRemote`).
fn repository_key_from_remote(remote_url: &str) -> String {
    let key = normalize_git_remote_url(remote_url);
    let Some(written) = parse_git_remote_repository(remote_url) else {
        return key;
    };
    // `parseGitRemoteRepository` names the host without its port, so a forge on a custom port
    // is still matched, and an Azure key keeps the `.git` the host takes as written.
    let spelled = format!("{}/{}", written.hostname, written.written_path);
    if let Some(repository) = spelled.strip_prefix("altssh.gitlab.com/") {
        return format!("gitlab.com/{}", strip_git_suffix(repository));
    }
    for prefix in ["ssh.bitbucket.org/", "altssh.bitbucket.org/"] {
        if let Some(repository) = spelled.strip_prefix(prefix) {
            if repository.split('/').count() == 2 {
                return format!("bitbucket.org/{}", strip_git_suffix(repository));
            }
        }
    }
    if let Some(repository) = spelled.strip_prefix("source.tanstack.com/") {
        if let Some(rest) = repository
            .strip_prefix('@')
            .or_else(|| repository.strip_prefix("%40"))
        {
            if rest.split('/').count() == 2 && !rest.contains('@') {
                return format!(
                    "source.tanstack.com/{}",
                    strip_git_suffix(rest).trim_end_matches(".private")
                );
            }
        }
    }
    let host = spelled.split('/').next().unwrap_or_default();
    if is_azure_hostname(host) || host == "ssh.dev.azure.com" || host == "vs-ssh.visualstudio.com" {
        if let Some(azure) = azure_repository_key(&spelled) {
            return azure;
        }
        // Azure takes a name as written, so its keys keep the `.git` other hosts drop.
        if is_azure_hostname(host) {
            return spelled;
        }
    }
    key
}

fn public_host(host: &str) -> bool {
    matches!(
        host,
        "github.com"
            | "gitlab.com"
            | "bitbucket.org"
            | "codeberg.org"
            | "git.cafe"
            | "source.tanstack.com"
            | "origin.cursor.com"
    )
}

fn is_ssh_remote_url(remote_url: &str) -> bool {
    let trimmed = remote_url.trim();
    if trimmed.to_lowercase().starts_with("ssh://") {
        return true;
    }
    if has_scheme(trimmed) {
        return false;
    }
    if regex::Regex::new(r"(?i)^[a-z]:[\\/]")
        .unwrap()
        .is_match(trimmed)
    {
        return false;
    }
    regex::Regex::new(r"^(?:[^-@/:\s][^/\\:\s]*@)?[^:/\\\s]+:.+$")
        .unwrap()
        .is_match(trimmed)
}

/// Keys an SSH remote by the host its ssh config alias points at.
fn ssh_resolved_remote_url(remote_url: &str) -> String {
    let pattern = regex::Regex::new(
        r"(?s)^((?:ssh://)?)((?:[^-@/:][^@/:]*@)?)([A-Za-z0-9][A-Za-z0-9._-]*)([:/].*)$",
    )
    .unwrap();
    let trimmed = remote_url.trim();
    let Some(captures) = is_ssh_remote_url(trimmed)
        .then(|| pattern.captures(trimmed))
        .flatten()
    else {
        return remote_url.to_owned();
    };
    let host = captures[3].to_lowercase();
    if public_host(&host) {
        return remote_url.to_owned();
    }
    let target = format!("{}{}", &captures[2], &captures[3]);
    let Ok(output) = std::process::Command::new("ssh")
        .args(["-G", &target])
        .output()
    else {
        return remote_url.to_owned();
    };
    if !output.status.success() {
        return remote_url.to_owned();
    }
    let Some(resolved) = String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("hostname "))
        .map(|host| host.trim().to_lowercase())
    else {
        return remote_url.to_owned();
    };
    let valid = regex::Regex::new(r"^[a-z0-9][a-z0-9.-]*$").unwrap();
    if !valid.is_match(&resolved)
        || resolved.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
        || resolved == host
        || (host.contains('.') && !public_host(&resolved))
    {
        return remote_url.to_owned();
    }
    format!(
        "{}{}{}{}",
        &captures[1], &captures[2], resolved, &captures[4]
    )
}

/// Drops the password, and the user unless the remote is reached over SSH.
fn without_remote_url_credentials(url: &str) -> String {
    let trimmed = url.trim_start();
    if let Some(captures) = helper_regex().captures(trimmed) {
        return format!(
            "{}{}",
            &captures[1],
            without_remote_url_credentials(&captures[2])
        );
    }
    let pattern = regex::Regex::new(r"(?is)^([a-z][a-z0-9+.-]*://)([^/]*)([\s\S]*)$").unwrap();
    let Some(captures) = pattern.captures(trimmed) else {
        return trimmed.to_owned();
    };
    let scheme = captures[1].to_lowercase();
    let authority = &captures[2];
    let path = &captures[3];
    let (login, address) = match authority.rfind('@') {
        Some(at) => (
            Some(&authority[..at]),
            format!("{}{}", &authority[at + 1..], path),
        ),
        None => (None, format!("{authority}{path}")),
    };
    let ssh = matches!(scheme.as_str(), "ssh://" | "git+ssh://" | "ssh+git://");
    if !ssh {
        let address = match address.find('?') {
            Some(query) => {
                let rest = &address[query..];
                match rest.find('#') {
                    Some(fragment) => format!("{}{}", &address[..query], &rest[fragment..]),
                    None => address[..query].to_owned(),
                }
            }
            None => address,
        };
        return format!("{}{}", &captures[1], address);
    }
    let user = login
        .map(|login| login.split(':').next().unwrap_or(""))
        .unwrap_or("");
    format!(
        "{}{}{}",
        &captures[1],
        if user.is_empty() {
            String::new()
        } else {
            format!("{user}@")
        },
        address
    )
}

/// Local paths such as GitButler's `gb-local=.` would give unrelated repos the same identity.
fn is_local_remote_url(url: &str) -> bool {
    if url.len() >= 5 && url[..5].eq_ignore_ascii_case("file:") {
        return true;
    }
    if has_scheme(url) {
        return false;
    }
    if regex::Regex::new(r"(?i)^[a-z]:[\\/]")
        .unwrap()
        .is_match(url)
    {
        return true;
    }
    let colon = url.find(':');
    let slash = url.find(['\\', '/']);
    match colon {
        None => true,
        Some(colon) => slash.is_some_and(|slash| slash < colon),
    }
}

/// `github:owner/repo` reads as scp syntax with a dotless host.
fn is_instead_of_shorthand(url: &str) -> bool {
    !has_scheme(url)
        && parse_git_remote_host(url).is_some_and(|(_, hostname)| !hostname.contains('.'))
}

fn run_git(root: &Path, arguments: &[&str]) -> Option<String> {
    let output = crate::orchestration_checkpoints::git(root)
        .args(arguments)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn remote_urls(root: &Path, bare: bool) -> HashMap<String, String> {
    let prefix: &[&str] = if bare { &["--git-dir=."] } else { &[] };
    let with = |arguments: &[&str]| {
        let mut all = prefix.to_vec();
        all.extend_from_slice(arguments);
        run_git(root, &all)
    };
    let config =
        with(&["config", "--get-regexp", r"^remote\..*\.(url|gh-resolved)$"]).unwrap_or_default();
    let mut configured = HashMap::new();
    let url_line = regex::Regex::new(r"^remote\.([^ ]+)\.url (.+)$").unwrap();
    for line in config.split('\n') {
        if let Some(captures) = url_line.captures(line) {
            configured
                .entry(captures[1].to_owned())
                .or_insert_with(|| captures[2].to_owned());
        }
    }
    let mut remotes = HashMap::new();
    let Some(verbose) = with(&["remote", "-v"]) else {
        return remotes;
    };
    let line_pattern =
        regex::Regex::new(r"^([^\t]+)\t(.+) \((fetch|push)\)(?:\s+\[[^\]]+\])?$").unwrap();
    for line in verbose.split(['\r', '\n']) {
        let Some(captures) = line_pattern.captures(line) else {
            continue;
        };
        let name = captures[1].to_owned();
        let fetch_url = captures[2].to_owned();
        let remote_url = match configured.get(&name) {
            Some(configured_url)
                if is_recognized_remote(configured_url)
                    && !(is_instead_of_shorthand(configured_url)
                        && is_recognized_remote(&fetch_url)) =>
            {
                configured_url.clone()
            }
            _ => fetch_url,
        };
        if &captures[3] != "fetch"
            || name.is_empty()
            || remote_url.is_empty()
            || is_local_remote_url(&remote_url)
        {
            continue;
        }
        remotes.insert(name, without_remote_url_credentials(&remote_url));
    }
    remotes
}

fn pick_remote(remotes: &HashMap<String, String>, resolved: &str) -> Option<(String, String)> {
    let mark = regex::Regex::new(r"^remote\.(.+)\.gh-resolved\s+(\S+)$").unwrap();
    let marks: Vec<_> = resolved
        .split('\n')
        .filter_map(|line| {
            let captures = mark.captures(line.trim())?;
            let remote_url = remotes.get(&captures[1])?;
            Some((
                captures[1].to_owned(),
                remote_url.clone(),
                captures[2].to_owned(),
            ))
        })
        .collect();
    if marks.len() == 1 {
        let (name, url, value) = &marks[0];
        if value == "base" {
            return Some((name.clone(), url.clone()));
        }
        let host = parse_git_remote_host(url).map(|(host, _)| host);
        let marked = value.to_lowercase();
        if let Some((remote_name, remote_url)) = remotes.iter().find(|(_, candidate)| {
            parse_git_remote_host(candidate).map(|(host, _)| host) == host
                && normalize_git_remote_url(candidate)
                    .split('/')
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join("/")
                    == marked
        }) {
            return Some((remote_name.clone(), remote_url.clone()));
        }
    }
    for preferred in ["upstream", "origin"] {
        if let Some(url) = remotes.get(preferred) {
            return Some((preferred.to_owned(), url.clone()));
        }
    }
    remotes
        .iter()
        .min_by(|left, right| left.0.cmp(right.0))
        .map(|(name, url)| (name.clone(), url.clone()))
}

fn repository_path_from_remote_url(url: &str) -> Option<String> {
    let remote = url.trim();
    let trimmed = if ["ssh://", "http://", "https://", "git://"]
        .iter()
        .any(|scheme| remote.to_lowercase().starts_with(scheme))
    {
        remote.split(['?', '#']).next().unwrap_or(remote)
    } else {
        remote
    };
    if trimmed.is_empty() {
        return None;
    }
    // `:(?!:)` in the TypeScript pattern: a userless SCP host is not a scheme.
    let body = if let Some(scheme) = regex::Regex::new(r"(?i)^(?:ssh|https?|git)://[^/\s]+/")
        .unwrap()
        .find(trimmed)
    {
        &trimmed[scheme.end()..]
    } else {
        let scp = regex::Regex::new(r"(?i)^(?:[^@/:\s]+@[^:/\s]+:/?|[^@:/\\\s]{2,}:/?)")
            .unwrap()
            .find(trimmed)?;
        let matched = &trimmed[..scp.end()];
        if matched.contains("://") {
            return None;
        }
        &trimmed[scp.end()..]
    };
    let pattern = regex::Regex::new(
        r"(?i)^((?:[^/\s]+(?: +[^/\s]+)*\/)+[^/\s]+?(?: +[^/\s]+?)*)(?:\.git)?/?$",
    )
    .unwrap();
    let path = pattern.captures(body)?.get(1)?.as_str().trim().to_owned();
    (!path.is_empty()).then_some(path)
}

fn repository_path_of(canonical_key: &str, remote_url: &str) -> String {
    let canonical_path = canonical_key
        .split('/')
        .skip(1)
        .collect::<Vec<_>>()
        .join("/");
    let Some(display) = repository_path_from_remote_url(remote_url) else {
        return canonical_path;
    };
    [display.clone(), format!("{display}.git")]
        .into_iter()
        .find(|path| canonical_repository_path(path) == canonical_repository_path(&canonical_path))
        .unwrap_or(canonical_path)
}

/// The repository root a folder belongs to, and whether it is bare.
fn repository_root(cwd: &Path) -> Option<(String, bool)> {
    if !cwd.is_dir() {
        return None;
    }
    if let Some(output) = run_git(cwd, &["rev-parse", "--show-toplevel"]) {
        let root = output.strip_suffix('\n').unwrap_or(&output);
        let root = root.strip_suffix('\r').unwrap_or(root);
        return (!root.is_empty()).then(|| (root.to_owned(), false));
    }
    for (git_dir, entry) in [(".", "HEAD"), (".git", ".git")] {
        let target = cwd.join(entry);
        if !target.exists() && std::fs::read_link(&target).is_err() {
            continue;
        }
        let Some(output) = run_git(
            cwd,
            &[
                &format!("--git-dir={git_dir}"),
                "rev-parse",
                "--is-bare-repository",
                "--absolute-git-dir",
            ],
        ) else {
            continue;
        };
        let mut lines = output.split('\n');
        let is_bare = lines.next().unwrap_or_default();
        let root = lines.collect::<Vec<_>>().join("\n");
        let root = root.strip_suffix('\n').unwrap_or(&root).to_owned();
        return (is_bare == "true" && !root.is_empty()).then_some((root, true));
    }
    None
}

fn resolve_identity(cwd: &Path, saved: &GitHubHostSettings) -> Option<Value> {
    let (root_path, bare) = repository_root(cwd)?;
    let root = Path::new(&root_path);
    let prefix: &[&str] = if bare { &["--git-dir=."] } else { &[] };
    let mut args = prefix.to_vec();
    args.extend_from_slice(&["config", "--get-regexp", r"^remote\..*\.(url|gh-resolved)$"]);
    let resolved = run_git(root, &args).unwrap_or_default();
    let remotes = remote_urls(root, bare);
    let (preferred, remote_url) = pick_remote(&remotes, &resolved)?;
    let origin_url = remotes.get("origin").cloned();
    let key_url = ssh_resolved_remote_url(&remote_url);
    let origin_key_url = match &origin_url {
        Some(origin) if *origin != remote_url => ssh_resolved_remote_url(origin),
        _ => key_url.clone(),
    };
    let canonical = repository_key_from_remote(&key_url);
    let display = repository_path_of(&canonical, &remote_url);
    let segments: Vec<_> = display
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let mut identity = json!({
        "canonicalKey": canonical,
        "locator": {"source": "git-remote", "remoteName": preferred, "remoteUrl": remote_url},
        "rootPath": root_path,
    });
    if !display.is_empty() {
        identity["displayName"] = json!(display);
    }
    if let Some((_, hostname)) = parse_git_remote_host(&remote_url) {
        identity["provider"] = json!(recognized_kind(&hostname).unwrap_or("unknown"));
    }
    if let Some(owner) = segments.first() {
        identity["owner"] = json!(owner);
    }
    if let Some(name) = segments.last() {
        identity["name"] = json!(name);
    }
    if let Some(origin_url) = origin_url {
        let origin_key = repository_key_from_remote(&origin_key_url);
        if origin_key != canonical {
            let display = repository_path_of(&origin_key, &origin_url);
            let mut origin = json!({"canonicalKey": origin_key, "remoteUrl": origin_url});
            if !display.is_empty() {
                origin["displayName"] = json!(display);
            }
            identity["origin"] = origin;
        }
    }
    Some(refine_identity(identity, root, saved))
}

/// Runs a forge CLI with a timeout. Returns (success, stdout, stderr), or None when it
/// cannot start or does not finish in time. Output is never logged.
fn run_cli(
    program: &str,
    args: &[&str],
    cwd: &Path,
    envs: &[(&str, &str)],
    timeout: std::time::Duration,
) -> Option<(bool, String, String)> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(_) => return None,
        }
    };
    let out = String::from_utf8_lossy(&out_thread.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&err_thread.join().unwrap_or_default()).into_owned();
    Some((status.success(), out, err))
}

fn env_nonempty(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

/// The GitHub settings saved in Settings: per-host choices and tokens.
struct GitHubHostSettings {
    settings: Value,
    t3_home: std::path::PathBuf,
}

impl GitHubHostSettings {
    fn github(&self) -> &Value {
        &self.settings["sourceControlHosts"]["github"]
    }

    fn host_key(host: &str) -> String {
        host.trim().to_lowercase()
    }

    /// Whether Settings turned `host` off.
    fn disabled(&self, host: &str) -> bool {
        self.github()["hosts"][Self::host_key(host)]["enabled"] == json!(false)
    }

    /// A secret field's literal, reading the secret store when settings keep only the redaction.
    fn literal(&self, field: &str, host: &str) -> Option<String> {
        let host = Self::host_key(host);
        let value = &self.github()[field][&host];
        let encode = |text: &str| URL_SAFE_NO_PAD.encode(text.as_bytes());
        let stored = || {
            let name = format!(
                "source-control-{}-{}-{}",
                encode("github"),
                encode(field),
                encode(&host)
            );
            std::fs::read(self.t3_home.join("secrets").join(format!("{name}.bin")))
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        };
        if let Some(text) = value.as_str() {
            if text == "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}" || text.is_empty() {
                return stored().or_else(|| Some(text.to_owned()));
            }
            return Some(text.to_owned());
        }
        if value.is_object() && value.get("provider").is_some() {
            // A secret provider reference: resolved through its provider, else unresolved.
            let provider = value["provider"].as_str().unwrap_or("");
            let reference = value["reference"].as_str().unwrap_or("");
            let config = &self.settings["secretProviders"][provider];
            if config["kind"] == "one_password" && reference.starts_with("op://") {
                let account = config["config"]["account"].as_str().unwrap_or("");
                if !account.is_empty() {
                    let mut cmd = std::process::Command::new("op");
                    cmd.args([
                        "--cache=false",
                        "read",
                        "--account",
                        account,
                        "--no-newline",
                        reference,
                    ]);
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        cmd.creation_flags(0x0800_0000);
                    }
                    if let Ok(out) = cmd.output() {
                        if out.status.success() {
                            return String::from_utf8(out.stdout)
                                .ok()
                                .map(|s| s.trim().to_owned());
                        }
                    }
                }
            }
            return None;
        }
        stored()
    }

    /// The token saved in Settings for `host`, or None when there is none or it cannot be read.
    fn saved_token(&self, host: &str) -> Option<String> {
        self.literal("tokens", host)
            .filter(|token| !token.trim().is_empty())
    }

    fn saved_unresolved(&self, host: &str) -> bool {
        let value = &self.github()["tokens"][Self::host_key(host)];
        value.is_object()
            && value.get("provider").is_some()
            && self.literal("tokens", host).is_none()
    }

    /// Whether the GitHub app sign-in holds a session for `host`.
    fn app_signed_in(&self, host: &str) -> bool {
        let enabled = std::env::var("github_app_client_id")
            .or_else(|_| std::env::var("GITHUB_APP_CLIENT_ID"))
            .is_ok_and(|value| !value.is_empty());
        enabled
            && Self::host_key(host) == "github.com"
            && self
                .literal("signIns", host)
                .is_some_and(|session| !session.trim().is_empty())
    }
}

/// Whether GitHub claims `host`: Settings turned it off, a token is saved there, the app
/// sign-in holds a session, or gh or the environment has a credential, as the TS check reads it.
fn github_knows_host(host: &str, cwd: &Path, saved: &GitHubHostSettings) -> bool {
    let host = host.to_lowercase();
    if saved.disabled(&host) {
        return true;
    }
    if saved.saved_token(&host).is_some() {
        return true;
    }
    if saved.saved_unresolved(&host) {
        return false;
    }
    if saved.app_signed_in(&host) {
        return true;
    }
    let dot_com = host == "github.com" || host.ends_with(".ghe.com");
    if dot_com && (env_nonempty("GH_TOKEN") || env_nonempty("GITHUB_TOKEN")) {
        return true;
    }
    if !dot_com
        && std::env::var("GH_HOST").is_ok_and(|value| value.trim().to_lowercase() == host)
        && (env_nonempty("GH_ENTERPRISE_TOKEN") || env_nonempty("GITHUB_ENTERPRISE_TOKEN"))
    {
        return true;
    }
    let Some((ok, out, _)) = run_cli(
        &crate::forge::gh_bin(),
        &["auth", "token", "--hostname", &host],
        cwd,
        &[
            ("GH_DEBUG", ""),
            ("GH_PROMPT_DISABLED", "1"),
            ("GH_ENTERPRISE_TOKEN", ""),
            ("GITHUB_ENTERPRISE_TOKEN", ""),
        ],
        std::time::Duration::from_secs(10),
    ) else {
        return false;
    };
    ok && !out.trim().is_empty()
}

/// The hosts `glab auth status` reports, with the account each one is logged in as.
fn parse_gitlab_auth_status_hosts(text: &str) -> Vec<(String, Option<String>)> {
    let host_line =
        regex::Regex::new(r"(?i)^(?:[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?|\[[a-f0-9:.]+\])(?::\d+)?$")
            .unwrap();
    let logged_in = regex::Regex::new(r"(?i)Logged in to .+? as\s+([^\s(]+)").unwrap();
    let mut hosts: Vec<(String, Option<String>)> = Vec::new();
    let mut current: Option<(String, Vec<String>)> = None;
    let flush = |current: &mut Option<(String, Vec<String>)>,
                 hosts: &mut Vec<(String, Option<String>)>| {
        if let Some((host, lines)) = current.take() {
            let account = logged_in
                .captures(&lines.join("\n"))
                .and_then(|caps| caps.get(1))
                .map(|m| m.as_str().trim().to_owned())
                .filter(|account| !account.is_empty());
            hosts.push((host, account));
        }
    };
    for raw in text.split('\n') {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if raw.len() == raw.trim_start().len() && host_line.is_match(line) {
            flush(&mut current, &mut hosts);
            current = Some((line.to_lowercase(), Vec::new()));
            continue;
        }
        if let Some((_, lines)) = current.as_mut() {
            lines.push(line.to_owned());
        }
    }
    flush(&mut current, &mut hosts);
    hosts
}

/// The `--hostname` glab is asked about, keeping the remote's exact spelling.
fn gitlab_refinement_host(remote_url: &str, provider_name: &str) -> String {
    let trimmed = remote_url.trim();
    let authority = regex::Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://([^/]+)")
        .unwrap()
        .captures(trimmed)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_owned());
    let remote_host = match authority {
        Some(authority) => authority[authority.rfind('@').map(|i| i + 1).unwrap_or(0)..].to_owned(),
        None => regex::Regex::new(r"^[^@:/]+@")
            .unwrap()
            .replace(trimmed, "")
            .into_owned(),
    };
    if remote_host
        .to_lowercase()
        .starts_with(&provider_name.to_lowercase())
    {
        remote_host
            .chars()
            .take(provider_name.chars().count())
            .collect()
    } else {
        provider_name.to_owned()
    }
}

fn gitlab_host_of(value: &str) -> String {
    let lower = value.trim().to_lowercase();
    let stripped = regex::Regex::new(r"^[a-z][a-z0-9+.-]*://")
        .unwrap()
        .replace(&lower, "")
        .into_owned();
    stripped.split('/').next().unwrap_or("").to_owned()
}

/// Whether glab is signed in to `host`, as the TS unknown-remote check reads its status.
fn gitlab_knows_host(host: &str, remote_url: &str, cwd: &Path) -> bool {
    let asked = gitlab_refinement_host(remote_url, host);
    let default_host = gitlab_host_of(
        &std::env::var("GITLAB_HOST")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "gitlab.com".into()),
    );
    let envs: &[(&str, &str)] = if gitlab_host_of(&asked) == default_host {
        &[]
    } else {
        &[
            ("GITLAB_TOKEN", ""),
            ("GITLAB_ACCESS_TOKEN", ""),
            ("OAUTH_TOKEN", ""),
        ]
    };
    let Some((_, out, err)) = run_cli(
        "glab",
        &["auth", "status", "--hostname", &asked],
        cwd,
        envs,
        std::time::Duration::from_secs(5),
    ) else {
        return false;
    };
    let mut parts = Vec::new();
    if !out.trim().is_empty() {
        parts.push(out.as_str());
    }
    if !err.trim().is_empty() {
        parts.push(err.as_str());
    }
    let output = parts.join("\n");
    let host = host.to_lowercase();
    parse_gitlab_auth_status_hosts(&output)
        .iter()
        .any(|(entry, account)| account.is_some() && *entry == host)
}

#[derive(Clone)]
struct ForgejoLogin {
    url: String,
    ssh_host: Option<String>,
    default: bool,
}

fn forgejo_logins(cwd: &Path, remote_url: &str) -> Vec<ForgejoLogin> {
    let mut logins = Vec::new();
    let appdata = std::env::var("APPDATA").unwrap_or_default();
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    let base = if appdata.is_empty() {
        Path::new(&home).join("AppData").join("Roaming")
    } else {
        Path::new(&appdata).to_owned()
    };
    for organization in ["forgejo-cli", "Cyborus"] {
        let path = base
            .join(organization)
            .join("forgejo-cli")
            .join("data")
            .join("keys.json");
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(keys) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(hosts) = keys["hosts"].as_object() {
            let aliases = keys["aliases"].as_object();
            for host in hosts.keys() {
                let matching: Vec<String> = aliases
                    .map(|aliases| {
                        aliases
                            .iter()
                            .filter(|(_, target)| target.as_str() == Some(host.as_str()))
                            .map(|(alias, _)| alias.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                if matching.is_empty() {
                    logins.push(ForgejoLogin {
                        url: format!("https://{host}"),
                        ssh_host: None,
                        default: false,
                    });
                } else {
                    for alias in matching {
                        logins.push(ForgejoLogin {
                            url: format!("https://{host}"),
                            ssh_host: Some(alias),
                            default: false,
                        });
                    }
                }
            }
        }
        break;
    }
    let ssh_alias_target = parse_git_remote_repository(remote_url)
        .filter(|remote| remote.ssh && !has_scheme(remote_url.trim()));
    if let Some((ok, out, _)) = run_cli(
        "gt",
        &["auth", "status", "--json", "host,user,active"],
        cwd,
        &[],
        std::time::Duration::from_secs(10),
    ) {
        if ok {
            if let Ok(Value::Array(accounts)) = serde_json::from_str::<Value>(out.trim()) {
                for account in accounts {
                    if let Some(url) = account["host"].as_str() {
                        // Only an instance's ssh_host setting maps an SSH alias to it. One named
                        // after the remote matches without it; every other instance is asked.
                        let ssh_host = ssh_alias_target
                            .as_ref()
                            .filter(|remote| {
                                parse_git_remote_repository(url)
                                    .is_none_or(|login| login.hostname != remote.hostname)
                            })
                            .and_then(|_| {
                                run_cli(
                                    "gt",
                                    &["config", "get", "ssh_host", "--host", url],
                                    cwd,
                                    &[],
                                    std::time::Duration::from_secs(10),
                                )
                            })
                            .filter(|(ok, _, _)| *ok)
                            .map(|(_, out, _)| out.trim().to_owned())
                            .filter(|alias| !alias.is_empty());
                        logins.push(ForgejoLogin {
                            url: url.to_owned(),
                            ssh_host,
                            default: account["active"].as_bool() == Some(true),
                        });
                    }
                }
            }
        }
    }
    logins
}

fn forgejo_claim(remote_url: &str, cwd: &Path) -> Option<String> {
    let remote = parse_git_remote_repository(remote_url)?;
    let (host, hostname) = parse_git_remote_host(remote_url)?;
    let ssh = remote.ssh && !has_scheme(remote_url.trim());
    let path = remote.written_path.clone();
    let logins = forgejo_logins(cwd, remote_url);
    let mut matches: Vec<&ForgejoLogin> = logins
        .iter()
        .filter(|login| {
            let Ok(url) = url::Url::parse(&login.url) else {
                return false;
            };
            let login_hostname = url.host_str().unwrap_or_default().to_lowercase();
            let login_host = login_hostname.clone()
                + &url
                    .port()
                    .map(|port| format!(":{port}"))
                    .unwrap_or_default();
            let login_path = url.path().trim_matches('/').to_lowercase();
            if ssh {
                login.ssh_host.as_deref().is_some_and(|alias| {
                    alias.eq_ignore_ascii_case(&host) || alias.eq_ignore_ascii_case(&hostname)
                }) || login_hostname == hostname
            } else {
                login_host == host
                    && (login_path.is_empty()
                        || path == login_path
                        || path.starts_with(&format!("{login_path}/")))
            }
        })
        .collect();
    if !ssh && !path.is_empty() && !matches.is_empty() {
        let depth = |login: &ForgejoLogin| {
            url::Url::parse(&login.url)
                .map(|url| url.path().trim_matches('/').len())
                .unwrap_or(0)
        };
        let deepest = matches.iter().map(|login| depth(login)).max().unwrap_or(0);
        matches.retain(|login| depth(login) == deepest);
    }
    let chosen = if matches.len() == 1 {
        Some(matches[0])
    } else {
        let urls: std::collections::HashSet<_> =
            matches.iter().map(|login| login.url.clone()).collect();
        if !matches.is_empty() && urls.len() == 1 {
            matches.iter().copied().find(|login| login.default)
        } else {
            None
        }
    }?;
    Some(chosen.url.trim_end_matches('/').to_owned())
}

fn forgejo_web_url(base_url: &str, remote_url: &str) -> Option<String> {
    let remote = parse_git_remote_repository(remote_url)?;
    let base = base_url.trim_end_matches('/');
    let base_path = url::Url::parse(base)
        .ok()
        .map(|url| url.path().trim_matches('/').to_owned())
        .unwrap_or_default();
    let ssh = remote.ssh && !has_scheme(remote_url.trim());
    let path = if !ssh
        && !base_path.is_empty()
        && remote
            .written_path
            .starts_with(&format!("{}/", base_path.to_lowercase()))
    {
        remote.written_path[base_path.len() + 1..].to_owned()
    } else {
        strip_git_suffix(&remote.written_path)
    };
    Some(format!("{base}/{path}"))
}

/// Applies the source control providers' identity refinement, as the TS resolver does.
fn refine_identity(mut identity: Value, cwd: &Path, saved: &GitHubHostSettings) -> Value {
    let Some(remote_url) = identity["locator"]["remoteUrl"].as_str().map(str::to_owned) else {
        return identity;
    };
    let provider = identity["provider"]
        .as_str()
        .unwrap_or("unknown")
        .to_owned();
    if provider == "cursor-origin" {
        if let Some(path) = repository_path_from_remote_url(&remote_url) {
            identity["webUrl"] = json!(format!("https://cursor.com/codebase/{path}"));
        }
        return identity;
    }
    if provider == "forgejo" {
        if parse_git_remote_repository(&remote_url).is_some() {
            if let Some((host, _)) = parse_git_remote_host(&remote_url) {
                let base = if remote_url.trim().to_lowercase().starts_with("http") {
                    url::Url::parse(remote_url.trim())
                        .map(|url| url.origin().ascii_serialization())
                        .unwrap_or_else(|_| format!("https://{host}"))
                } else {
                    format!("https://{host}")
                };
                if let Some(web) = forgejo_web_url(&base, &remote_url) {
                    identity["webUrl"] = json!(web);
                }
            }
        }
        return identity;
    }
    if provider != "unknown" {
        return identity;
    }
    let Some((host, _)) = parse_git_remote_host(&remote_url) else {
        return identity;
    };
    if github_knows_host(&host, cwd, saved) {
        identity["provider"] = json!("github");
        return identity;
    }
    if gitlab_knows_host(&host, &remote_url, cwd) {
        identity["provider"] = json!("gitlab");
        return identity;
    }
    if let Some(base) = forgejo_claim(&remote_url, cwd) {
        identity["provider"] = json!("forgejo");
        if let Some(web) = forgejo_web_url(&base, &remote_url) {
            identity["webUrl"] = json!(web);
        }
    }
    identity
}

struct CachedIdentity {
    stored: std::time::Instant,
    value: Option<Value>,
}

/// Minute-by-minute sweeps reuse identities: 15 minutes for a resolved one, 1 minute for none.
fn identity(project: &Value, state: &AppState) -> Option<Value> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, CachedIdentity>>> =
        std::sync::OnceLock::new();
    let root = project["workspaceRoot"].as_str()?;
    let saved = GitHubHostSettings {
        settings: state.settings.current(),
        t3_home: state.t3_home.clone(),
    };
    // Settings changes alter which forge claims a host, so they key the cache too.
    let key = format!(
        "{root}SEP{}",
        saved.settings["sourceControlHosts"]["github"]
    );
    let root_key = key.as_str();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().unwrap().get(root_key) {
        let ttl = if hit.value.is_some() { 15 * 60 } else { 60 };
        if hit.stored.elapsed() < std::time::Duration::from_secs(ttl) {
            return hit.value.clone();
        }
    }
    let value = resolve_identity(Path::new(root), &saved);
    let mut cache = cache.lock().unwrap();
    if cache.len() >= 512 {
        cache.clear();
    }
    cache.insert(
        key.clone(),
        CachedIdentity {
            stored: std::time::Instant::now(),
            value: value.clone(),
        },
    );
    value
}

pub(crate) fn projects(state: &AppState) -> Vec<Value> {
    state
        .db
        .projects()
        .into_iter()
        .map(|mut project| {
            if let Some(identity) = identity(&project, state) {
                project["repositoryIdentity"] = identity;
            }
            project
        })
        .collect()
}

pub(crate) fn identities(projects: &[Value]) -> String {
    let mut digest = Sha256::new();
    for project in projects {
        digest.update(json!([project["id"], project["repositoryIdentity"]]).to_string());
    }
    URL_SAFE_NO_PAD.encode(digest.finalize())
}

fn plan(state: &AppState, after: i64, head: i64) -> Option<Vec<(String, String, i64)>> {
    if after < 0 || after > head {
        return None;
    }
    if after == head {
        return Some(Vec::new());
    }
    let conn = state.db.conn.lock().unwrap();
    let pruned: i64 = conn.query_row(
        "SELECT COALESCE(MAX(last_sequence),0) FROM orchestration_v2_projection_metadata WHERE projection_name='event-log-pruned-through'",
        [],|row| row.get(0),
    ).ok()?;
    if after < pruned {
        return None;
    }
    let mut query = conn.prepare(
        "SELECT aggregate_kind,stream_id,MAX(sequence) FROM orchestration_events
           WHERE sequence>?1 AND sequence<=?2 AND (aggregate_kind='project' OR (aggregate_kind='thread' AND application_event_version=2))
           GROUP BY aggregate_kind,stream_id ORDER BY MAX(sequence) LIMIT 5001",
    ).ok()?;
    let rows = query
        .query_map(params![after, head], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    (rows.len() <= 5000
        && rows
            .last()
            .is_some_and(|(_, _, sequence)| *sequence == head))
    .then_some(rows)
}

pub(crate) fn resumable(state: &AppState, after: i64, head: i64) -> bool {
    plan(state, after, head).is_some()
}

pub(crate) fn subscribe(
    state: &Arc<AppState>,
    tx: &mpsc::UnboundedSender<Out>,
    streams: &mut HashMap<ReqId, tokio::task::JoinHandle<()>>,
    id: ReqId,
    input: Value,
) {
    let mut changes = state.shell_changes.subscribe();
    let head = state.db.max_sequence();
    let after = input["afterSequence"].as_i64();
    let mut initial = Vec::new();
    if let Some(replay) = after.and_then(|after| plan(state, after, head)) {
        for (kind, key, sequence) in replay {
            if kind == "project" {
                initial.push(match state.db.project(&key) {
                    Some(mut project) => {
                        if let Some(identity) = identity(&project, state) {
                            project["repositoryIdentity"] = identity;
                        }
                        json!({"kind":"project.updated","sequence":sequence,"project":project})
                    }
                    None => json!({"kind":"project.removed","sequence":sequence,"projectId":key}),
                });
            } else if let Some(thread) = state.db.thread_shell(&key) {
                let location = if thread["archivedAt"].is_null() {
                    "active"
                } else {
                    "archive"
                };
                initial.push(json!({"kind":"thread.updated","sequence":sequence,"location":location,"thread":thread}));
            } else {
                for location in ["active", "archive"] {
                    initial.push(json!({"kind":"thread.removed","sequence":sequence,"location":location,"threadId":key}));
                }
            }
        }
    } else if after.is_some() && input["httpSnapshotFallback"] == true {
        let _ = tx.send(chunk(&id, vec![json!({"kind":"snapshot-required"})]));
        let _ = tx.send(success(&id, Value::Null));
        return;
    } else {
        let options: HashMap<_, _> = ["omitIdleSubagents", "omitOlderSettled"]
            .into_iter()
            .filter(|key| input[*key] == true)
            .map(|key| (key.into(), "1".into()))
            .collect();
        let data = crate::orchestration_http::active_snapshot(state, &options, head);
        let mut data = crate::orchestration_wire::shell(
            data,
            input["compactShell"] == true,
            input["compactIds"] == true,
            &["projects", "threads", "archivedThreads"],
        );
        let mut item = json!({"kind":"snapshot"});
        if let Some(data) = data.as_object_mut() {
            for field in ["compactShell", "ids"] {
                if let Some(value) = data.remove(field) {
                    item[field] = value;
                }
            }
            data.remove("projectIdentities");
        }
        item["snapshot"] = data;
        initial.push(item);
    }
    if input["requestCompletionMarker"] == true {
        initial.push(json!({"kind":"synchronized","throughSequence":head}));
    } else if initial.is_empty() {
        initial.push(json!({"kind":"cursor","sequence":head}));
    }
    if tx.send(chunk(&id, initial)).is_err() {
        return;
    }
    let queue = tx.clone();
    let request = id.clone();
    let handle = tokio::spawn(async move {
        loop {
            match changes.recv().await {
                Ok(item)
                    if item["sequence"]
                        .as_i64()
                        .is_some_and(|sequence| sequence <= head) => {}
                Ok(item) => {
                    if queue.send(chunk(&request, vec![item])).is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let _ = queue.send(chunk(&request, vec![json!({"kind":"snapshot-required"})]));
                    let _ = queue.send(success(&request, Value::Null));
                    break;
                }
                Err(_) => break,
            }
        }
    });
    streams.insert(id, handle);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credentials_and_query_are_excluded_from_identity() {
        let remote = parse_git_remote_repository(
            "https://example-user@example.test/group/repo.git?key=example",
        )
        .unwrap();
        assert_eq!(
            (remote.hostname.as_str(), remote.path.as_str()),
            ("example.test", "group/repo")
        );
        let remote = parse_git_remote_repository("git@example.test:group/repo.git").unwrap();
        assert_eq!(
            (remote.hostname.as_str(), remote.path.as_str()),
            ("example.test", "group/repo")
        );
        assert!(parse_git_remote_repository(r"C:\workspace\repo").is_none());
        assert!(is_local_remote_url(r"C:\workspace\repo"));
        assert!(is_instead_of_shorthand("github:owner/repo"));
        assert!(!is_instead_of_shorthand("git@github.com:owner/repo.git"));
        assert_eq!(
            without_remote_url_credentials("https://user:secret@example.test/group/repo.git?x=1"),
            "https://example.test/group/repo.git"
        );
    }

    #[test]
    fn azure_repository_keys_keep_the_written_git_suffix_on_a_custom_port() {
        assert_eq!(
            repository_key_from_remote("https://dev.azure.com:8443/org/project/_git/repo.git"),
            "dev.azure.com/org/project/_git/repo.git"
        );
        assert_eq!(
            repository_key_from_remote("https://dev.azure.com/org/project/_git/repo.git"),
            "dev.azure.com/org/project/_git/repo.git"
        );
        assert_eq!(
            repository_key_from_remote("https://github.com:8443/owner/repo.git"),
            "github.com/owner/repo"
        );
    }
}
