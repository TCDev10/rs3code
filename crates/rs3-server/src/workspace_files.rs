//! Projects, workspace folders, files, editor launch, and filesystem metadata.

use crate::auth::{iso, now_ms};
use crate::state::AppState;
use regex::RegexBuilder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const LIST_MAX_ENTRIES: usize = 25_000;
const IGNORED_FILES_LIMIT: usize = 200;
const TRACKED_FOLDERS_MAX: usize = 128;
const FOLDER_NAME_MAX: usize = 128;
const CONTENT_LINE_MAX: usize = 512;
const CONTENT_MATCHES_PER_FILE: usize = 100;
const SEARCH_CONTENTS_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "ico", "avif", "heic", "heif", "tif", "tiff",
];

pub fn handles(method: &str) -> bool {
    matches!(
        method,
        "projects.searchEntries"
            | "projects.searchContents"
            | "projects.listEntries"
            | "projects.listIgnoredFiles"
            | "projects.writeFile"
            | "projects.mutate"
            | "projects.createNew"
            | "projects.createFromThread"
            | "threads.moveWorkspace"
            | "shell.openInEditor"
            | "filesystem.getMetadata"
            | "workspace.listFolders"
            | "workspace.scanFolders"
            | "workspace.taskFolder"
            | "workspace.addTaskFolderRepository"
            | "workspace.layoutCommands"
            | "workspace.approveLayoutCommands"
    )
}

pub fn dispatch(state: &AppState, method: &str, payload: &Value) -> Result<Value, String> {
    match method {
        "projects.searchEntries" => search_entries(payload),
        "projects.searchContents" => search_contents(payload),
        "projects.listEntries" => list_entries(payload),
        "projects.listIgnoredFiles" => list_ignored_files(payload),
        "projects.writeFile" => write_file(state, payload),
        "projects.mutate" => mutate_project(state, payload),
        "projects.createNew" => create_new(state, payload),
        "projects.createFromThread" => create_from_thread(state, payload),
        "threads.moveWorkspace" => move_workspace(state, payload),
        "shell.openInEditor" => open_in_editor(payload),
        "filesystem.getMetadata" => get_metadata(state, payload),
        "workspace.listFolders" => list_folders(state, payload),
        "workspace.scanFolders" => scan_folders(payload),
        "workspace.taskFolder" => task_folder(state, payload),
        "workspace.addTaskFolderRepository" => add_task_folder_repository(state, payload),
        "workspace.layoutCommands" => layout_commands(state, payload),
        "workspace.approveLayoutCommands" => approve_layout_commands(state, payload),
        other => Err(format!("{other} is not a workspace-files method")),
    }
}

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn expand_home(p: &str) -> PathBuf {
    if p == "~" {
        home_dir()
    } else if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        home_dir().join(rest)
    } else {
        PathBuf::from(p)
    }
}

fn to_posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn normalize_root(cwd: &str) -> Result<PathBuf, String> {
    let root = expand_home(cwd.trim());
    let resolved = if root.is_absolute() {
        root
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(root)
    };
    let meta = std::fs::metadata(&resolved)
        .map_err(|_| format!("workspace root not found: {}", resolved.display()))?;
    if !meta.is_dir() {
        return Err(format!(
            "workspace root is not a directory: {}",
            resolved.display()
        ));
    }
    Ok(resolved)
}

fn is_git_name(segment: &str) -> bool {
    let name = segment
        .split(':')
        .next()
        .unwrap_or(segment)
        .trim_end_matches(['.', ' ']);
    name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case("git~1")
}

fn has_git_segment(path: &Path) -> bool {
    path.components()
        .any(|c| is_git_name(&c.as_os_str().to_string_lossy()))
}

fn is_within(root: &Path, candidate: &Path) -> bool {
    let Ok(root) = dunce_canonicalize(root) else {
        return false;
    };
    let Ok(candidate) = dunce_canonicalize(candidate) else {
        return candidate.starts_with(&root);
    };
    candidate == root || candidate.starts_with(&root)
}

fn dunce_canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    let canonical = std::fs::canonicalize(path)?;
    Ok(simplify_windows_path(canonical))
}

fn simplify_windows_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            if let Some(unc) = rest.strip_prefix(r"UNC\") {
                return PathBuf::from(format!(r"\\{unc}"));
            }
            return PathBuf::from(rest);
        }
    }
    path
}

fn resolve_relative(root: &Path, relative: &str) -> Result<(PathBuf, String), String> {
    if relative.is_empty() {
        return Ok((root.to_path_buf(), String::new()));
    }
    let rel = Path::new(relative);
    if rel.is_absolute() {
        return Err(format!("path '{relative}' is outside the workspace"));
    }
    let mut out = root.to_path_buf();
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() || !is_within(root, &out) && out != root {
                    return Err(format!("path '{relative}' is outside the workspace"));
                }
            }
            std::path::Component::Normal(name) => {
                out.push(name);
                parts.push(name.to_string_lossy().into_owned());
            }
            _ => return Err(format!("path '{relative}' is outside the workspace")),
        }
    }
    if !out.starts_with(root) && dunce_canonicalize(root).ok().as_ref() != Some(&out) {
        let joined = root.join(relative);
        if !joined.starts_with(root) {
            return Err(format!("path '{relative}' is outside the workspace"));
        }
    }
    Ok((out, parts.join("/")))
}

fn git_output(cwd: &Path, args: &[&str]) -> Option<(i32, Vec<u8>, String)> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    Some((
        output.status.code().unwrap_or(1),
        output.stdout,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

fn git_ok(cwd: &Path, args: &[&str]) -> bool {
    git_output(cwd, args)
        .map(|(code, _, _)| code == 0)
        .unwrap_or(false)
}

fn ignored_set(cwd: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Some((0, stdout, _)) = git_output(
        cwd,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ],
    ) {
        for entry in stdout.split(|b| *b == 0) {
            if entry.is_empty() {
                continue;
            }
            let path = String::from_utf8_lossy(entry)
                .trim_end_matches('/')
                .replace('\\', "/");
            if !path.is_empty() {
                set.insert(path);
            }
        }
    }
    set
}

fn path_ignored(ignored: &HashSet<String>, rel: &str) -> bool {
    if rel.split('/').any(is_git_name) {
        return true;
    }
    if ignored.contains(rel) {
        return true;
    }
    let mut prefix = String::new();
    for part in rel.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        if ignored.contains(&prefix) {
            return true;
        }
    }
    false
}

fn walk_workspace(root: &Path) -> (Vec<(String, &'static str)>, bool) {
    let ignored = ignored_set(root);
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut queue = VecDeque::from([root.to_path_buf()]);
    while let Some(dir) = queue.pop_front() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<_> = rd.flatten().collect();
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let name = child.file_name().to_string_lossy().into_owned();
            if is_git_name(&name) {
                continue;
            }
            let full = child.path();
            let rel = match full.strip_prefix(root) {
                Ok(p) => to_posix(p),
                Err(_) => continue,
            };
            if path_ignored(&ignored, &rel) {
                continue;
            }
            let ft = child.file_type().ok();
            let is_dir = ft.map(|t| t.is_dir()).unwrap_or(false)
                || (ft.map(|t| t.is_symlink()).unwrap_or(false) && full.is_dir());
            if entries.len() >= LIST_MAX_ENTRIES {
                truncated = true;
                return (entries, truncated);
            }
            if is_dir {
                entries.push((rel, "directory"));
                queue.push_back(full);
            } else if full.is_file() {
                entries.push((rel, "file"));
            }
        }
    }
    (entries, truncated)
}

fn list_entries(payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let root = normalize_root(cwd)?;
    if let Some(directory_path) = payload.get("directoryPath").and_then(Value::as_str) {
        let (target, rel_dir) = resolve_relative(&root, directory_path)?;
        if has_git_segment(Path::new(directory_path)) {
            return Err("Directory must not be a network share or inside .git.".into());
        }
        let real_root = dunce_canonicalize(&root).unwrap_or_else(|_| root.clone());
        let real_target =
            dunce_canonicalize(&target).map_err(|e| format!("cannot list directory: {e}"))?;
        if !is_within(&real_root, &real_target) && has_git_segment(&real_target) {
            return Err("Directory must not be a network share or inside .git.".into());
        }
        let ignored = ignored_set(&root);
        let mut entries = Vec::new();
        let rd =
            std::fs::read_dir(&real_target).map_err(|e| format!("cannot list directory: {e}"))?;
        for child in rd.flatten() {
            let name = child.file_name().to_string_lossy().into_owned();
            if is_git_name(&name) {
                continue;
            }
            let full = child.path();
            let ft = child.file_type().ok();
            let is_dir = ft.map(|t| t.is_dir()).unwrap_or(false)
                || (ft.map(|t| t.is_symlink()).unwrap_or(false) && full.is_dir());
            let path = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            let mut entry = json!({
                "path": path,
                "kind": if is_dir { "directory" } else { "file" },
            });
            if path_ignored(&ignored, entry["path"].as_str().unwrap_or("")) {
                entry["ignored"] = json!(true);
            }
            entries.push(entry);
        }
        entries.sort_by(|a, b| {
            a["path"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b["path"].as_str().unwrap_or("").to_lowercase())
        });
        return Ok(json!({ "entries": entries, "truncated": false }));
    }
    let (walked, truncated) = walk_workspace(&root);
    let entries: Vec<Value> = walked
        .into_iter()
        .map(|(path, kind)| json!({ "path": path, "kind": kind }))
        .collect();
    Ok(json!({ "entries": entries, "truncated": truncated }))
}

fn normalize_search_query(query: &str) -> String {
    let mut q = query.trim().to_string();
    for prefix in ["../", "./", "/", "@"] {
        if let Some(rest) = q.strip_prefix(prefix) {
            q = rest.to_string();
            break;
        }
    }
    q.to_lowercase()
}

fn is_image_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| IMAGE_EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
        .unwrap_or(false)
}

fn search_entries(payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
    let kind = payload.get("kind").and_then(Value::as_str);
    let image_only = payload.get("imageOnly").and_then(Value::as_bool) == Some(true);
    let root = normalize_root(cwd)?;
    let needle = normalize_search_query(query).replace('[', "");
    let (walked, walk_truncated) = walk_workspace(&root);
    let mut scored: Vec<(i32, String, &'static str)> = Vec::new();
    for (path, entry_kind) in walked {
        if let Some(want) = kind {
            if entry_kind != want {
                continue;
            }
        }
        if image_only && (entry_kind != "file" || !is_image_path(&path)) {
            continue;
        }
        let hay = path.to_lowercase();
        if needle.is_empty() || hay.contains(&needle) || subsequence(&hay, &needle) {
            let score = if hay == needle {
                0
            } else if hay.ends_with(&needle) || hay.split('/').any(|p| p == needle) {
                1
            } else if hay.contains(&needle) {
                2
            } else {
                3
            };
            scored.push((score, path, entry_kind));
        }
    }
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
    });
    if kind != Some("directory") && !image_only {
        if let Some(extra) = nested_worktree_file(&root, query, &scored) {
            scored.insert(0, (0, extra, "file"));
        }
    }
    let truncated = walk_truncated || scored.len() > limit;
    let entries: Vec<Value> = scored
        .into_iter()
        .take(limit)
        .map(|(_, path, kind)| json!({ "path": path, "kind": kind }))
        .collect();
    Ok(json!({ "entries": entries, "truncated": truncated }))
}

fn subsequence(hay: &str, needle: &str) -> bool {
    let mut chars = needle.chars();
    let mut want = chars.next();
    for c in hay.chars() {
        if Some(c) == want {
            want = chars.next();
            if want.is_none() {
                return true;
            }
        }
    }
    needle.is_empty()
}

fn nested_worktree_file(
    root: &Path,
    query: &str,
    indexed: &[(i32, String, &'static str)],
) -> Option<String> {
    let relative = query
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string();
    if !relative.contains('/')
        || relative.ends_with('/')
        || Path::new(&relative).is_absolute()
        || relative.split('/').any(|s| s == "..")
        || indexed.iter().any(|(_, path, kind)| {
            *kind == "file" && (path == &relative || path.ends_with(&format!("/{relative}")))
        })
    {
        return None;
    }
    let listed = git_output(root, &["worktree", "list", "--porcelain", "-z"])
        .filter(|(c, _, _)| *c == 0)
        .or_else(|| git_output(root, &["worktree", "list", "--porcelain"]))?;
    let text = String::from_utf8_lossy(&listed.1).replace('\n', "\0");
    let real_cwd = dunce_canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    for record in text.split("\0\0") {
        let fields: Vec<&str> = record.split('\0').collect();
        if fields.iter().any(|f| f.starts_with("prunable")) {
            continue;
        }
        let Some(worktree) = fields.iter().find_map(|f| f.strip_prefix("worktree ")) else {
            continue;
        };
        let wt = PathBuf::from(worktree);
        let Ok(rel_root) = wt.strip_prefix(&real_cwd) else {
            continue;
        };
        if rel_root.as_os_str().is_empty() {
            continue;
        }
        let candidate = format!("{}/{}", to_posix(rel_root), relative);
        if real_cwd.join(&candidate).is_file() {
            return Some(candidate);
        }
    }
    None
}

fn clip_line(line: &str) -> String {
    if line.chars().count() <= CONTENT_LINE_MAX {
        return line.to_string();
    }
    line.chars().take(CONTENT_LINE_MAX).collect()
}

fn search_contents(payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
    if query.is_empty() {
        return Err("query is required".into());
    }
    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
    let case_sensitive = payload.get("caseSensitive").and_then(Value::as_bool) == Some(true);
    let whole_word = payload.get("wholeWord").and_then(Value::as_bool) == Some(true);
    let use_regex = payload.get("useRegex").and_then(Value::as_bool) == Some(true);
    let root = normalize_root(cwd)?;

    if let Some(result) =
        search_contents_git(&root, query, limit, case_sensitive, whole_word, use_regex)
    {
        return Ok(result);
    }
    search_contents_walk(&root, query, limit, case_sensitive, whole_word, use_regex)
}

fn search_contents_git(
    root: &Path,
    query: &str,
    limit: usize,
    case_sensitive: bool,
    whole_word: bool,
    use_regex: bool,
) -> Option<Value> {
    if !root.join(".git").exists() {
        return None;
    }
    let mut args = vec!["grep", "-n", "-I", "--untracked", "--no-color"];
    if !case_sensitive {
        args.push("-i");
    }
    if whole_word {
        args.push("-w");
    }
    if use_regex {
        args.push("-E");
    } else {
        args.push("-F");
    }
    args.push("-e");
    args.push(query);
    let (code, stdout, stderr) = git_output(root, &args)?;
    let mut regex_fallback = None;
    let stdout = if use_regex && code == 128 {
        regex_fallback = Some(
            stderr
                .lines()
                .next()
                .unwrap_or("invalid regular expression")
                .to_string(),
        );
        let mut fallback = vec!["grep", "-n", "-I", "--untracked", "--no-color", "-F"];
        if !case_sensitive {
            fallback.push("-i");
        }
        if whole_word {
            fallback.push("-w");
        }
        fallback.push("-e");
        fallback.push(query);
        git_output(root, &fallback)?.1
    } else if code != 0 && code != 1 {
        return None;
    } else {
        stdout
    };
    let text = String::from_utf8_lossy(&stdout);
    let mut matches = Vec::new();
    let mut per_file: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut truncated = false;
    for line in text.lines() {
        let Some((path, rest)) = line.split_once(':') else {
            continue;
        };
        let Some((num, content)) = rest.split_once(':') else {
            continue;
        };
        let Ok(line_number) = num.parse::<u64>() else {
            continue;
        };
        let count = per_file.entry(path.to_string()).or_insert(0);
        if *count >= CONTENT_MATCHES_PER_FILE {
            truncated = true;
            continue;
        }
        *count += 1;
        if matches.len() >= limit {
            truncated = true;
            break;
        }
        let ranges = match_ranges(
            content,
            query,
            case_sensitive,
            whole_word,
            use_regex && regex_fallback.is_none(),
        );
        matches.push(json!({
            "path": path.replace('\\', "/"),
            "lineNumber": line_number,
            "lineContent": clip_line(content),
            "matchRanges": ranges,
        }));
    }
    let mut result = json!({ "matches": matches, "truncated": truncated });
    if let Some(err) = regex_fallback {
        result["regexFallbackError"] = json!(err);
    }
    Some(result)
}

fn search_contents_walk(
    root: &Path,
    query: &str,
    limit: usize,
    case_sensitive: bool,
    whole_word: bool,
    use_regex: bool,
) -> Result<Value, String> {
    let (walked, _) = walk_workspace(root);
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut regex_fallback = None;
    let matcher = build_matcher(
        query,
        case_sensitive,
        whole_word,
        use_regex,
        &mut regex_fallback,
    )?;
    for (path, kind) in walked {
        if kind != "file" {
            continue;
        }
        let full = root.join(&path);
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        if meta.len() > SEARCH_CONTENTS_MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let mut file_hits = 0;
        for (idx, line) in text.lines().enumerate() {
            let ranges = matcher.ranges(line);
            if ranges.is_empty() {
                continue;
            }
            if file_hits >= CONTENT_MATCHES_PER_FILE {
                truncated = true;
                break;
            }
            if matches.len() >= limit {
                truncated = true;
                break;
            }
            file_hits += 1;
            matches.push(json!({
                "path": path,
                "lineNumber": idx + 1,
                "lineContent": clip_line(line),
                "matchRanges": ranges,
            }));
        }
        if matches.len() >= limit {
            truncated = true;
            break;
        }
    }
    let mut result = json!({ "matches": matches, "truncated": truncated });
    if let Some(err) = regex_fallback {
        result["regexFallbackError"] = json!(err);
    }
    Ok(result)
}

struct LineMatcher {
    regex: Option<regex::Regex>,
    needle: String,
    case_sensitive: bool,
    whole_word: bool,
}

impl LineMatcher {
    fn ranges(&self, line: &str) -> Vec<Value> {
        if let Some(re) = &self.regex {
            return re
                .find_iter(line)
                .map(|m| json!({ "start": m.start(), "end": m.end() }))
                .collect();
        }
        let hay = if self.case_sensitive {
            line.to_string()
        } else {
            line.to_lowercase()
        };
        let needle = if self.case_sensitive {
            self.needle.clone()
        } else {
            self.needle.to_lowercase()
        };
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(pos) = hay[start..].find(&needle) {
            let abs = start + pos;
            let end = abs + needle.len();
            if !self.whole_word || is_word_boundary(line, abs, end) {
                out.push(json!({ "start": abs, "end": end }));
            }
            start = end.max(abs + 1);
        }
        out
    }
}

fn is_word_boundary(line: &str, start: usize, end: usize) -> bool {
    let before = line[..start].chars().last();
    let after = line[end..].chars().next();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    before.map(word) != Some(true) && after.map(word) != Some(true)
}

fn build_matcher(
    query: &str,
    case_sensitive: bool,
    whole_word: bool,
    use_regex: bool,
    fallback: &mut Option<String>,
) -> Result<LineMatcher, String> {
    if use_regex {
        let pattern = if whole_word {
            format!(r"\b(?:{query})\b")
        } else {
            query.to_string()
        };
        match RegexBuilder::new(&pattern)
            .case_insensitive(!case_sensitive)
            .build()
        {
            Ok(regex) => {
                return Ok(LineMatcher {
                    regex: Some(regex),
                    needle: query.to_string(),
                    case_sensitive,
                    whole_word,
                });
            }
            Err(err) => {
                *fallback = Some(err.to_string());
            }
        }
    }
    Ok(LineMatcher {
        regex: None,
        needle: query.to_string(),
        case_sensitive,
        whole_word,
    })
}

fn match_ranges(
    line: &str,
    query: &str,
    case_sensitive: bool,
    whole_word: bool,
    use_regex: bool,
) -> Vec<Value> {
    let mut fallback = None;
    build_matcher(query, case_sensitive, whole_word, use_regex, &mut fallback)
        .map(|m| m.ranges(line))
        .unwrap_or_default()
}

fn list_ignored_files(payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let root = normalize_root(cwd)?;
    let Some((0, stdout, _)) = git_output(
        &root,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
            "-z",
        ],
    ) else {
        return Ok(json!({ "files": [], "truncated": false }));
    };
    let mut paths = Vec::new();
    for entry in stdout.split(|b| *b == 0) {
        if entry.is_empty() {
            continue;
        }
        let path = String::from_utf8_lossy(entry).replace('\\', "/");
        if path.ends_with('/') {
            continue;
        }
        if !query.is_empty() && !path.to_lowercase().contains(&query) {
            continue;
        }
        paths.push(path);
    }
    paths.sort();
    let truncated = paths.len() > IGNORED_FILES_LIMIT;
    paths.truncate(IGNORED_FILES_LIMIT);
    let mut files = Vec::new();
    for path in paths {
        let full = root.join(&path);
        if let Ok(meta) = std::fs::symlink_metadata(&full) {
            if meta.is_file() {
                files.push(json!({ "path": path, "byteLength": meta.len() }));
            }
        }
    }
    Ok(json!({ "files": files, "truncated": truncated }))
}

fn known_workspace(state: &AppState, cwd: &Path) -> bool {
    let real = dunce_canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if real.starts_with(&state.t3_home) {
        return true;
    }
    for root in state.db.asset_roots() {
        if is_within(Path::new(&root), &real) {
            return true;
        }
    }
    for project in state.db.projects() {
        if let Some(folders) = project.get("trackedFolders").and_then(Value::as_array) {
            for folder in folders {
                if let Some(path) = folder.get("path").and_then(Value::as_str) {
                    if is_within(Path::new(path), &real) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn write_file(state: &AppState, payload: &Value) -> Result<Value, String> {
    let cwd = payload.get("cwd").and_then(Value::as_str).unwrap_or("");
    let relative = payload
        .get("relativePath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let contents = payload
        .get("contents")
        .and_then(Value::as_str)
        .unwrap_or("");
    let root = normalize_root(cwd)?;
    if !known_workspace(state, &root) {
        return Err(format!("workspace '{cwd}' is not a known project"));
    }
    let (target, rel) = resolve_relative(&root, relative)?;
    if has_git_segment(&target) {
        return Err(format!(
            "Workspace file '{relative}' resolves outside workspace root '{cwd}'"
        ));
    }
    let real_root = dunce_canonicalize(&root).unwrap_or_else(|_| root.clone());
    if target.exists() {
        let real_target = dunce_canonicalize(&target).map_err(|e| e.to_string())?;
        if !is_within(&real_root, &real_target) || has_git_segment(&real_target) {
            return Err(format!(
                "Workspace file '{relative}' resolves outside workspace root '{cwd}'"
            ));
        }
    } else if let Some(parent) = target.parent() {
        if parent.exists() {
            let real_parent = dunce_canonicalize(parent).map_err(|e| e.to_string())?;
            if !is_within(&real_root, &real_parent) {
                return Err(format!(
                    "Workspace file '{relative}' resolves outside workspace root '{cwd}'"
                ));
            }
        }
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create directory: {e}"))?;
    }
    let mut bytes = contents.as_bytes().to_vec();
    if target.is_file() && !contents.starts_with('\u{feff}') {
        if let Ok(existing) = std::fs::read(&target) {
            if existing.starts_with(&[0xEF, 0xBB, 0xBF]) {
                let mut with_bom = vec![0xEF, 0xBB, 0xBF];
                with_bom.extend_from_slice(contents.as_bytes());
                bytes = with_bom;
            }
        }
    }
    std::fs::write(&target, bytes)
        .map_err(|e| format!("cannot write {}: {e}", target.display()))?;
    Ok(json!({ "relativePath": if rel.is_empty() { relative.replace('\\', "/") } else { rel } }))
}

fn mutate_project(state: &AppState, payload: &Value) -> Result<Value, String> {
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let (sequence, removed) = state.db.mutate_project(payload, &iso(now_ms()))?;
    if removed {
        let _ = state.shell_changes.send(json!({
            "kind": "project.removed", "sequence": sequence, "projectId": project_id,
        }));
        let mut project = state
            .db
            .project_http(&project_id)
            .unwrap_or_else(|| json!({ "id": project_id }));
        project["deletedAt"] = json!(iso(now_ms()));
        Ok(project)
    } else {
        if let Some(project) = state.db.project(&project_id) {
            let _ = state.shell_changes.send(json!({
                "kind": "project.updated", "sequence": sequence, "project": project,
            }));
        }
        state
            .db
            .project_http(&project_id)
            .ok_or_else(|| format!("Project '{project_id}' does not exist."))
    }
}

fn slug_name(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(64)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string();
    if slug.is_empty() {
        "project".into()
    } else {
        slug
    }
}

fn named_project_icon(name: &str) -> String {
    const BACKGROUNDS: [&str; 15] = [
        "#d97706", "#16a34a", "#059669", "#0d9488", "#0891b2", "#0284c7", "#2563eb", "#4f46e5",
        "#7c3aed", "#9333ea", "#c026d3", "#db2777", "#e11d48", "#b45309", "#0f766e",
    ];
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let initials: String = words
        .iter()
        .take(2)
        .filter_map(|w| w.chars().next())
        .collect::<String>()
        .to_uppercase();
    let initials = if initials.is_empty() {
        name.trim()
            .chars()
            .next()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "?".into())
    } else {
        initials
    };
    let mut hash: u32 = 0;
    for c in name.chars() {
        hash = hash.wrapping_mul(31).wrapping_add(c as u32);
    }
    let background = BACKGROUNDS[(hash as usize) % BACKGROUNDS.len()];
    let size = if initials.chars().count() > 1 { 26 } else { 32 };
    let escaped = initials
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\">\n  <rect width=\"64\" height=\"64\" rx=\"14\" fill=\"{background}\"/>\n  <text x=\"32\" y=\"32\" dy=\"0.35em\" text-anchor=\"middle\" font-family=\"ui-sans-serif, system-ui, -apple-system, sans-serif\" font-size=\"{size}\" font-weight=\"600\" fill=\"#ffffff\">{escaped}</text>\n</svg>\n"
    )
}

fn create_new(state: &AppState, payload: &Value) -> Result<Value, String> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if name.is_empty() {
        return Err("name is required".into());
    }
    let projects_root = state.t3_home.join("projects");
    std::fs::create_dir_all(&projects_root).map_err(|e| e.to_string())?;
    let slug = slug_name(name);
    let mut workspace = None;
    for attempt in 1..=100 {
        let folder = if attempt == 1 {
            slug.clone()
        } else {
            format!("{slug}-{attempt}")
        };
        let path = projects_root.join(folder);
        match std::fs::create_dir(&path) {
            Ok(()) => {
                workspace = Some(path);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create project folder: {e}")),
        }
    }
    let workspace = workspace.ok_or_else(|| "could not claim a project folder".to_string())?;
    let workspace_root = workspace.to_string_lossy().into_owned();
    let branch = git_output(&workspace, &["config", "--get", "init.defaultBranch"])
        .and_then(|(code, out, _)| {
            if code == 0 {
                let b = String::from_utf8_lossy(&out).trim().to_string();
                if b.is_empty() {
                    None
                } else {
                    Some(b)
                }
            } else {
                None
            }
        })
        .unwrap_or_else(|| "main".into());
    if !git_ok(&workspace, &["init", &format!("--initial-branch={branch}")]) {
        let _ = std::fs::remove_dir_all(&workspace);
        return Err("Git is required to create a project.".into());
    }
    let readme = format!(
        "<img src=\"assets/icon.svg\" width=\"64\" height=\"64\" alt=\"\">\n\n# {name}\n\nCreated in [T3 Code](https://t3.codes).\n"
    );
    std::fs::create_dir_all(workspace.join("assets")).map_err(|e| e.to_string())?;
    std::fs::write(workspace.join("README.md"), readme).map_err(|e| e.to_string())?;
    std::fs::write(workspace.join("assets/icon.svg"), named_project_icon(name))
        .map_err(|e| e.to_string())?;
    let _ = git_ok(
        &workspace,
        &[
            "-c",
            "core.safecrlf=false",
            "add",
            "--force",
            "--",
            "README.md",
            "assets/icon.svg",
        ],
    );
    let commit = git_output(&workspace, &["commit", "-m", "Initial commit"]);
    let commit_error = match commit {
        Some((0, _, _)) => None,
        Some((_, _, stderr)) => Some(describe_commit_failure(&stderr)),
        None => Some("Git commit failed.".into()),
    };
    let project_id = uuid::Uuid::new_v4().to_string();
    let mutation = json!({
        "type": "project.create",
        "commandId": format!("named-project:{project_id}"),
        "projectId": project_id,
        "title": name,
        "workspaceRoot": workspace_root,
    });
    match state.db.mutate_project(&mutation, &iso(now_ms())) {
        Ok((sequence, _)) => {
            if let Some(project) = state.db.project(&project_id) {
                let _ = state.shell_changes.send(json!({
                    "kind": "project.updated", "sequence": sequence, "project": project,
                }));
            }
        }
        Err(message) => {
            let _ = std::fs::remove_dir_all(&workspace);
            return Err(message);
        }
    }
    let mut result = json!({ "projectId": project_id, "workspaceRoot": workspace_root });
    if let Some(err) = commit_error {
        result["commitError"] = json!(err);
    }
    Ok(result)
}

fn describe_commit_failure(stderr: &str) -> String {
    let lower = stderr.to_lowercase();
    if lower.contains("identity unknown")
        || lower.contains("tell me who you are")
        || lower.contains("no name was given")
        || lower.contains("no email was given")
    {
        return "Git has no name or email on this machine. Set user.name and user.email, then commit.".into();
    }
    stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("Git commit failed.")
        .trim()
        .to_string()
}

fn thread_cwd(state: &AppState, thread: &Value) -> Option<String> {
    if let Some(w) = thread.get("worktreePath").and_then(Value::as_str) {
        if !w.is_empty() {
            return Some(w.to_string());
        }
    }
    thread
        .get("projectId")
        .and_then(Value::as_str)
        .and_then(|id| state.db.project_root(id))
}

fn scratch_root(state: &AppState) -> PathBuf {
    state.t3_home.join("scratch")
}

pub(crate) fn is_scratch_project(state: &AppState, project_id: &str) -> bool {
    state
        .db
        .project_root(project_id)
        .map(|root| {
            Path::new(&root) == scratch_root(state) || root == scratch_root(state).to_string_lossy()
        })
        .unwrap_or(false)
}

fn ensure_scratch(state: &AppState) -> Result<String, String> {
    let root = scratch_root(state);
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let root_str = root.to_string_lossy().into_owned();
    if let Some(id) = state.db.project_id_by_root(&root_str) {
        return Ok(id);
    }
    let new_id = uuid::Uuid::new_v4().to_string();
    let mutation = json!({
        "type": "project.create",
        "commandId": format!("scratch-project:{new_id}"),
        "projectId": new_id,
        "title": "No project",
        "workspaceRoot": root_str,
    });
    state.db.mutate_project(&mutation, &iso(now_ms()))?;
    Ok(new_id)
}

fn fold_scratch_letter(c: char) -> String {
    match c {
        'Ŀ' => "L".into(),
        'ŀ' => "l".into(),
        'ŉ' => "n".into(),
        'Đ' | 'Ð' => "D".into(),
        'đ' | 'ð' => "d".into(),
        'ß' => "ss".into(),
        'ẞ' => "SS".into(),
        'Ł' => "L".into(),
        'ł' => "l".into(),
        'Ø' => "O".into(),
        'ø' => "o".into(),
        'Æ' => "AE".into(),
        'æ' => "ae".into(),
        'Œ' => "OE".into(),
        'œ' => "oe".into(),
        'Þ' => "TH".into(),
        'þ' => "th".into(),
        'Ħ' => "H".into(),
        'ħ' => "h".into(),
        'ı' => "i".into(),
        'ĸ' => "q".into(),
        'Ŋ' => "N".into(),
        'ŋ' => "n".into(),
        'Ŧ' => "T".into(),
        'ŧ' => "t".into(),
        _ => c.to_string(),
    }
}

fn folder_words(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    // Scratch folder names fold Latin accents, as the TS managed folders do.
    let folded: String = text.chars().map(fold_scratch_letter).collect();
    let folded: String = folded
        .nfkd()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
        .collect();
    let words: Vec<String> = folded
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(5)
        .map(str::to_owned)
        .collect();
    let joined = words.join("-");
    joined
        .chars()
        .take(48)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string()
}

pub(crate) fn claim_scratch_folder(
    state: &AppState,
    thread_id: &str,
    title: &str,
) -> Result<String, String> {
    let root = scratch_root(state);
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let date = iso(now_ms()).chars().take(10).collect::<String>();
    let words = folder_words(title);
    let id: String = thread_id
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let folder_for = |id_part: &str| {
        let mut parts = vec![date.clone()];
        if !words.is_empty() {
            parts.push(words.clone());
        }
        if !id_part.is_empty() {
            parts.push(id_part.to_string());
        }
        root.join(parts.join("-"))
    };
    let candidates = [
        folder_for(
            &id.chars()
                .rev()
                .take(8)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>(),
        ),
        folder_for(&id),
    ];
    for path in candidates {
        if std::fs::create_dir(&path).is_ok() {
            return Ok(path.to_string_lossy().into_owned());
        }
    }
    for _ in 0..20 {
        let path = folder_for(&format!("{id}-{}", &uuid::Uuid::new_v4().to_string()[..8]));
        if std::fs::create_dir(&path).is_ok() {
            return Ok(path.to_string_lossy().into_owned());
        }
    }
    Err("Could not create a No project folder.".into())
}

fn create_from_thread(state: &AppState, payload: &Value) -> Result<Value, String> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or("threadId is required")?;
    let thread = state
        .db
        .thread_payload(thread_id)
        .ok_or("Thread not found.")?;
    let project_id = thread
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let folder = thread_cwd(state, &thread)
        .ok_or("Only a No project thread with its own folder can become a project.")?;
    let scratch = scratch_root(state);
    let parent = Path::new(&folder)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let same_parent =
        dunce_canonicalize(&parent).ok() == dunce_canonicalize(&scratch).ok() || parent == scratch;
    let scratch_project = is_scratch_project(state, project_id);
    let already =
        state.db.project_root(project_id).as_deref() == Some(folder.as_str()) && !scratch_project;
    if !same_parent || !(scratch_project || already) {
        return Err("Only a No project thread with its own folder can become a project.".into());
    }
    let title = thread
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Project");
    let new_id = if already {
        project_id.to_string()
    } else if let Some(existing) = state.db.project_id_by_root(&folder) {
        existing
    } else {
        let id = uuid::Uuid::new_v4().to_string();
        let mutation = json!({
            "type": "project.create",
            "commandId": format!("scratch-promotion:{id}"),
            "projectId": id,
            "title": title,
            "workspaceRoot": folder,
        });
        let (sequence, _) = state.db.mutate_project(&mutation, &iso(now_ms()))?;
        if let Some(project) = state.db.project(&id) {
            let _ = state.shell_changes.send(json!({
                "kind": "project.updated", "sequence": sequence, "project": project,
            }));
        }
        id
    };
    let now = iso(now_ms());
    for other in state.db.thread_payloads() {
        let other_id = other.get("id").and_then(Value::as_str).unwrap_or("");
        let other_project = other.get("projectId").and_then(Value::as_str).unwrap_or("");
        let other_cwd = thread_cwd(state, &other);
        if other_cwd.as_deref() == Some(folder.as_str())
            && (is_scratch_project(state, other_project) || other_id == thread_id)
        {
            state
                .db
                .move_thread_workspace(other_id, &new_id, None, &now)?;
        }
    }
    Ok(json!({ "projectId": new_id }))
}

fn move_workspace(state: &AppState, payload: &Value) -> Result<Value, String> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or("threadId is required")?;
    let target = payload.get("target").ok_or("target is required")?;
    let thread = state
        .db
        .thread_payload(thread_id)
        .ok_or("Thread is unavailable.")?;
    if thread.get("deletedAt").and_then(Value::as_str).is_some()
        || thread.get("archivedAt").and_then(Value::as_str).is_some()
    {
        return Err("Thread is unavailable.".into());
    }
    let kind = target.get("type").and_then(Value::as_str).unwrap_or("");
    let now = iso(now_ms());
    match kind {
        "project" => {
            let project_id = target
                .get("projectId")
                .and_then(Value::as_str)
                .ok_or("projectId is required")?;
            let project = state
                .db
                .project(project_id)
                .ok_or("The destination project is unavailable.")?;
            if project.get("archivedAt").and_then(Value::as_str).is_some() {
                return Err("The destination project is unavailable.".into());
            }
            state
                .db
                .move_thread_workspace(thread_id, project_id, None, &now)?;
            Ok(json!({
                "projectId": project_id,
                "cwd": project.get("workspaceRoot").cloned().unwrap_or(Value::Null),
            }))
        }
        "scratch" => {
            let project_id = ensure_scratch(state)?;
            let current_project = thread
                .get("projectId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let existing = thread.get("worktreePath").and_then(Value::as_str);
            let worktree = if current_project == project_id {
                existing
                    .filter(|p| Path::new(p).is_dir())
                    .map(str::to_string)
            } else {
                None
            };
            let worktree = match worktree {
                Some(p) => p,
                None => claim_scratch_folder(
                    state,
                    thread_id,
                    thread
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("thread"),
                )?,
            };
            state
                .db
                .move_thread_workspace(thread_id, &project_id, Some(&worktree), &now)?;
            Ok(json!({ "projectId": project_id, "cwd": worktree }))
        }
        "directory" => {
            let path = target
                .get("path")
                .and_then(Value::as_str)
                .ok_or("path is required")?;
            let expanded = expand_home(path);
            if !expanded.is_absolute() {
                return Err("Enter an absolute path on the thread's machine.".into());
            }
            let real = dunce_canonicalize(&expanded)
                .map_err(|_| format!("The destination directory is unavailable: {path}"))?;
            if !real.is_dir() {
                return Err(format!("The destination directory is unavailable: {path}"));
            }
            let project_id = thread
                .get("projectId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cwd = real.to_string_lossy().into_owned();
            state
                .db
                .move_thread_workspace(thread_id, project_id, Some(&cwd), &now)?;
            Ok(json!({ "projectId": project_id, "cwd": cwd }))
        }
        "project-directory" => {
            let path = target
                .get("path")
                .and_then(Value::as_str)
                .ok_or("path is required")?;
            let expanded = expand_home(path);
            if !expanded.is_absolute() {
                return Err("Enter an absolute path on the thread's machine.".into());
            }
            let project_id = thread
                .get("projectId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if is_scratch_project(state, project_id)
                || thread.get("worktreePath").and_then(Value::as_str).is_some()
            {
                return Err("This thread does not use the project directory.".into());
            }
            let current_root = state.db.project_root(project_id).unwrap_or_default();
            if Path::new(&current_root).exists() {
                return Err("Could not change the project folder.".into());
            }
            if !expanded.is_dir() {
                std::fs::create_dir_all(&expanded).map_err(|e| e.to_string())?;
            }
            let mutation = json!({
                "type": "project.update",
                "commandId": format!("repair-project-directory:{thread_id}"),
                "projectId": project_id,
                "workspaceRoot": expanded.to_string_lossy(),
            });
            state.db.mutate_project(&mutation, &now)?;
            Ok(json!({ "projectId": project_id, "cwd": expanded.to_string_lossy() }))
        }
        _ => Err("unknown workspace destination".into()),
    }
}

fn editor_command(editor: &str) -> Option<(&'static str, &'static [&'static str])> {
    Some(match editor {
        "cursor" => ("cursor", &["--classic"][..]),
        "trae" => ("trae", &[][..]),
        "kiro" => ("kiro", &["ide"][..]),
        "vscode" => ("code", &[][..]),
        "vscode-insiders" => ("code-insiders", &[][..]),
        "vscodium" => ("codium", &[][..]),
        "zed" => ("zeditor", &[][..]),
        "antigravity" => ("antigravity-ide", &[][..]),
        "idea" => ("idea", &[][..]),
        "file-manager" => ("xdg-open", &[][..]),
        "devin" => ("devin-desktop", &[][..]),
        "webstorm" => ("webstorm", &[][..]),
        "pycharm" => ("pycharm", &[][..]),
        "goland" => ("goland", &[][..]),
        "phpstorm" => ("phpstorm", &[][..]),
        "rubymine" => ("rubymine", &[][..]),
        "rider" => ("rider", &[][..]),
        "clion" => ("clion", &[][..]),
        "rustrover" => ("rustrover", &[][..]),
        _ => return None,
    })
}

fn which(cmd: &str) -> Option<PathBuf> {
    if cmd.contains('/') {
        let p = PathBuf::from(cmd);
        return p.is_file().then_some(p);
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(cmd);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn open_in_editor(payload: &Value) -> Result<Value, String> {
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or("cwd is required")?;
    let editor = payload
        .get("editor")
        .and_then(Value::as_str)
        .ok_or("editor is required")?;
    let expanded = expand_home(cwd);
    let (bin, base) = editor_command(editor).ok_or_else(|| format!("unknown editor '{editor}'"))?;
    let command = if editor == "zed" {
        which("zeditor")
            .or_else(|| which("zed"))
            .ok_or("Zed is not installed.")?
    } else {
        which(bin).ok_or_else(|| format!("{bin} is not installed."))?
    };
    let mut args: Vec<String> = base.iter().map(|s| s.to_string()).collect();
    let position = payload.get("position");
    let line = position.and_then(|p| p.get("line")).and_then(Value::as_u64);
    let column = position
        .and_then(|p| p.get("column"))
        .and_then(Value::as_u64);
    match editor {
        "file-manager" => {
            args.push(expanded.to_string_lossy().into_owned());
        }
        "zed" => {
            let mut target = expanded.to_string_lossy().into_owned();
            if let Some(line) = line {
                target.push_str(&format!(":{line}"));
                if let Some(column) = column {
                    target.push_str(&format!(":{column}"));
                }
            }
            args.push(target);
        }
        e if matches!(
            e,
            "idea"
                | "webstorm"
                | "pycharm"
                | "goland"
                | "phpstorm"
                | "rubymine"
                | "rider"
                | "clion"
                | "rustrover"
        ) =>
        {
            if let Some(root) = payload.get("projectRoot").and_then(Value::as_str) {
                args.push(expand_home(root).to_string_lossy().into_owned());
            }
            if let Some(line) = line {
                args.push("--line".into());
                args.push(line.to_string());
            }
            if let Some(column) = column {
                args.push("--column".into());
                args.push(column.saturating_sub(1).to_string());
            }
            args.push(expanded.to_string_lossy().into_owned());
        }
        _ => {
            if expanded.is_dir() && position.is_none() {
                args.push("--new-window".into());
                args.push(expanded.to_string_lossy().into_owned());
            } else if let Some(line) = line {
                let mut goto = format!("{}:{line}", expanded.display());
                if let Some(column) = column {
                    goto.push_str(&format!(":{column}"));
                }
                args.push("--goto".into());
                args.push(goto);
            } else {
                args.push(expanded.to_string_lossy().into_owned());
            }
        }
    }
    Command::new(command)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to launch editor: {e}"))?;
    Ok(Value::Null)
}

fn server_internal(state: &AppState, path: &Path) -> bool {
    let userdata = state.t3_home.join("userdata");
    path.starts_with(&userdata) || path.starts_with(state.t3_home.join("secrets"))
}

fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    if bytes.starts_with(&[0x50, 0x4b, 0x03, 0x04]) || bytes.starts_with(&[0x50, 0x4b, 0x05, 0x06])
    {
        return Some("application/zip");
    }
    if bytes.starts_with(b"%PDF-") {
        return Some("application/pdf");
    }
    if bytes.starts_with(b"SQLite format 3\0") {
        return Some("application/vnd.sqlite3");
    }
    None
}

fn metadata_for_path(state: &AppState, raw: &str) -> Value {
    let path = expand_home(raw);
    if !path.is_absolute() {
        return Value::Null;
    }
    if server_internal(state, &path) {
        return Value::Null;
    }
    let Ok(meta) = std::fs::metadata(&path) else {
        return Value::Null;
    };
    if meta.is_dir() {
        return json!({ "kind": "directory" });
    }
    if !meta.is_file() {
        return json!({ "kind": "other" });
    }
    let mut entry = json!({ "kind": "file", "byteLength": meta.len() });
    if path.extension().is_none() && meta.len() > 0 {
        if let Ok(bytes) = std::fs::read(&path) {
            let header = &bytes[..bytes.len().min(512)];
            if let Some(mime) = sniff_mime(header) {
                entry["mimeType"] = json!(mime);
            }
        }
    }
    entry
}

fn get_metadata(state: &AppState, payload: &Value) -> Result<Value, String> {
    let paths = payload
        .get("paths")
        .and_then(Value::as_array)
        .ok_or("paths is required")?;
    let entries: Vec<Value> = paths
        .iter()
        .map(|p| metadata_for_path(state, p.as_str().unwrap_or("")))
        .collect();
    Ok(json!({ "entries": entries }))
}

fn bounded_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.chars().count() <= FOLDER_NAME_MAX {
        trimmed.to_string()
    } else {
        trimmed
            .chars()
            .take(FOLDER_NAME_MAX)
            .collect::<String>()
            .trim_end()
            .to_string()
    }
}

fn owns_history(path: &Path) -> bool {
    path.join(".git").is_dir()
}

fn classify_folder(path: &Path) -> &'static str {
    if path.join(".git").exists() {
        "git"
    } else if path.exists() {
        "plain"
    } else {
        "missing"
    }
}

fn parse_gitmodules(text: &str) -> HashSet<String> {
    let mut paths = HashSet::new();
    let mut in_sub = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_sub = trimmed.to_lowercase().starts_with("[submodule");
            continue;
        }
        if in_sub {
            if let Some(rest) = trimmed.strip_prefix("path") {
                let value = rest.trim().trim_start_matches('=').trim().trim_matches('"');
                if !value.is_empty() {
                    paths.insert(value.replace('\\', "/"));
                }
            }
        }
    }
    paths
}

fn read_code_workspace(root: &Path, name: &str) -> Option<Vec<(PathBuf, String)>> {
    let raw = std::fs::read_to_string(root.join(name)).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let folders = value.get("folders")?.as_array()?;
    let mut out = Vec::new();
    for folder in folders {
        let path = folder
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if path.is_empty() {
            continue;
        }
        let resolved = if Path::new(path).is_absolute() {
            PathBuf::from(path)
        } else {
            root.join(path)
        };
        let name = folder
            .get("name")
            .and_then(Value::as_str)
            .map(bounded_name)
            .unwrap_or_else(|| {
                bounded_name(
                    &resolved
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
            });
        out.push((resolved, name));
    }
    Some(out)
}

fn scan_folders_inner(workspace_root: &str, limit: usize) -> Result<Value, String> {
    let root = {
        let expanded = expand_home(workspace_root.trim());
        if expanded.is_absolute() {
            expanded
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(expanded)
        }
    };
    let mut names: Vec<String> = std::fs::read_dir(&root)
        .map_err(|_| format!("Could not read {}.", root.display()))?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut code_workspace_file = None;
    let mut listed = None;
    for name in names.iter().filter(|n| n.ends_with(".code-workspace")) {
        if let Some(folders) = read_code_workspace(&root, name) {
            listed = Some(folders);
            code_workspace_file = Some(root.join(name).to_string_lossy().into_owned());
            break;
        }
    }
    let is_mix = names.iter().any(|n| n == "mix.exs");
    let mut children = Vec::new();
    for name in &names {
        if name.starts_with('.') || name == "node_modules" || (is_mix && name == "deps") {
            continue;
        }
        let folder = root.join(name);
        if !folder.is_dir() {
            continue;
        }
        if owns_history(&folder) {
            children.push((folder, bounded_name(name), "child"));
            continue;
        }
        if folder.join(".git").exists() {
            continue;
        }
        if let Ok(rd) = std::fs::read_dir(&folder) {
            for nested in rd.flatten() {
                let nested_path = nested.path();
                if nested_path.is_dir() && owns_history(&nested_path) {
                    let nested_name = nested.file_name().to_string_lossy().into_owned();
                    children.push((nested_path, bounded_name(&nested_name), "child"));
                }
            }
        }
    }
    let submodules =
        parse_gitmodules(&std::fs::read_to_string(root.join(".gitmodules")).unwrap_or_default());
    let real_root = dunce_canonicalize(&root).unwrap_or_else(|_| root.clone());
    let mut seen = HashSet::new();
    let mut folders = Vec::new();
    let mut candidates = Vec::new();
    if let Some(listed) = listed {
        for (path, name) in listed {
            candidates.push((path, name, "code-workspace"));
        }
    }
    candidates.extend(children);
    for (path, name, source) in candidates {
        let real = dunce_canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.contains(&real) || is_within(&real, &real_root) {
            continue;
        }
        seen.insert(real);
        let rel = path.strip_prefix(&root).map(to_posix).unwrap_or_default();
        if submodules.contains(&rel) {
            continue;
        }
        let state = classify_folder(&path);
        if state == "missing" {
            continue;
        }
        folders.push(json!({
            "path": path.to_string_lossy(),
            "name": name,
            "isGitRepository": state == "git",
            "source": source,
        }));
        if folders.len() >= limit {
            break;
        }
    }
    Ok(json!({
        "workspaceRoot": root.to_string_lossy(),
        "isGitRepository": root.join(".git").exists(),
        "codeWorkspaceFile": code_workspace_file,
        "folders": folders,
    }))
}

fn scan_folders(payload: &Value) -> Result<Value, String> {
    let root = payload
        .get("workspaceRoot")
        .and_then(Value::as_str)
        .unwrap_or("");
    scan_folders_inner(root, TRACKED_FOLDERS_MAX)
}

fn ignore_repositories(root: &Path) -> HashSet<String> {
    let raw = std::fs::read_to_string(root.join("t3.json")).unwrap_or_default();
    let parsed = parse_lenient_json(&raw).unwrap_or(Value::Null);
    parsed
        .get("ignoreRepositories")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|p| root.join(p).to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn parse_lenient_json(raw: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str(raw) {
        return Some(v);
    }
    let mut stripped = String::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    let mut in_str = false;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            stripped.push(c);
            if c == '\\' && i + 1 < chars.len() {
                stripped.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            stripped.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        stripped.push(c);
        i += 1;
    }
    serde_json::from_str(&stripped).ok()
}

fn discovered_folders(root: &Path) -> Vec<Value> {
    let scan =
        scan_folders_inner(&root.to_string_lossy(), usize::MAX).unwrap_or(json!({ "folders": [] }));
    let ignored = ignore_repositories(root);
    let real_root = dunce_canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut out = Vec::new();
    if let Some(folders) = scan.get("folders").and_then(Value::as_array) {
        for folder in folders {
            if folder.get("isGitRepository").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let path = folder.get("path").and_then(Value::as_str).unwrap_or("");
            if ignored.contains(path) {
                continue;
            }
            let p = Path::new(path);
            if !owns_history(p) {
                continue;
            }
            let real = dunce_canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            if real == real_root || !is_within(&real_root, &real) {
                continue;
            }
            out.push(json!({
                "name": folder.get("name").cloned().unwrap_or(json!("folder")),
                "path": path,
                "discovered": true,
            }));
        }
    }
    out
}

fn merge_folders(discovered: Vec<Value>, tracked: &[Value]) -> Vec<Value> {
    let found: HashSet<String> = discovered
        .iter()
        .filter_map(|f| f.get("path").and_then(Value::as_str).map(str::to_string))
        .collect();
    let added: Vec<Value> = tracked
        .iter()
        .filter(|f| f.get("discovered").and_then(Value::as_bool) != Some(true))
        .filter(|f| {
            f.get("path")
                .and_then(Value::as_str)
                .map(|p| !found.contains(p))
                .unwrap_or(false)
        })
        .take(TRACKED_FOLDERS_MAX)
        .cloned()
        .collect();
    let keep = TRACKED_FOLDERS_MAX.saturating_sub(added.len());
    let mut out: Vec<Value> = discovered.into_iter().take(keep).collect();
    out.extend(added);
    out
}

fn list_folders(state: &AppState, payload: &Value) -> Result<Value, String> {
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .ok_or("projectId is required")?;
    let project = state
        .db
        .project(project_id)
        .ok_or_else(|| format!("Project {project_id} was not found."))?;
    let root = project
        .get("workspaceRoot")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tracked = project
        .get("trackedFolders")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let merged = merge_folders(discovered_folders(Path::new(root)), &tracked);
    let mut folders = Vec::new();
    for folder in merged {
        let path = folder.get("path").and_then(Value::as_str).unwrap_or("");
        let state_name = classify_folder(Path::new(path));
        let mut item = json!({
            "name": folder.get("name").and_then(Value::as_str).unwrap_or("folder"),
            "path": path,
            "state": state_name,
        });
        if folder.get("discovered").and_then(Value::as_bool) == Some(true) {
            item["discovered"] = json!(true);
        }
        if state_name == "git" {
            if let Some((1, _, _)) = git_output(
                Path::new(path),
                &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            ) {
                item["hasCommits"] = json!(false);
            }
        }
        folders.push(item);
    }
    Ok(json!({ "folders": folders }))
}

fn ancestor_candidates(path: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = path.to_path_buf();
    loop {
        out.push(current.to_string_lossy().into_owned());
        if let Ok(real) = dunce_canonicalize(&current) {
            let s = real.to_string_lossy().into_owned();
            if !out.contains(&s) {
                out.push(s);
            }
        }
        if !current.pop() {
            break;
        }
    }
    out
}

fn task_folder(state: &AppState, payload: &Value) -> Result<Value, String> {
    let worktree = payload
        .get("worktreePath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let path = PathBuf::from(worktree);
    if !path.is_absolute() {
        return Ok(json!({ "taskFolder": null }));
    }
    let found = state.db.find_task_folder(&ancestor_candidates(&path))?;
    Ok(json!({ "taskFolder": found }))
}

fn add_task_folder_repository(state: &AppState, payload: &Value) -> Result<Value, String> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or("threadId is required")?;
    let repository_path = payload
        .get("repositoryPath")
        .and_then(Value::as_str)
        .ok_or("repositoryPath is required")?;
    let thread = state
        .db
        .thread_payload(thread_id)
        .ok_or("This thread does not work in a worktree.")?;
    let worktree = thread
        .get("worktreePath")
        .and_then(Value::as_str)
        .ok_or("This thread does not work in a worktree.")?;
    let recorded_branch = thread
        .get("branch")
        .and_then(Value::as_str)
        .ok_or("This thread does not work in a worktree.")?;
    let mut folder = state
        .db
        .find_task_folder(&ancestor_candidates(Path::new(worktree)))?
        .ok_or("This thread does not work in a worktree.")?;
    let project_id = folder
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let listed = list_folders(state, &json!({ "projectId": project_id }))?;
    let resolved_repo = dunce_canonicalize(Path::new(repository_path))
        .unwrap_or_else(|_| PathBuf::from(repository_path));
    let tracked = listed
        .get("folders")
        .and_then(Value::as_array)
        .and_then(|folders| {
            folders.iter().find(|f| {
                f.get("path")
                    .and_then(Value::as_str)
                    .map(|p| {
                        dunce_canonicalize(Path::new(p)).unwrap_or_else(|_| PathBuf::from(p))
                            == resolved_repo
                            || p == repository_path
                    })
                    .unwrap_or(false)
            })
        })
        .cloned()
        .ok_or_else(|| format!("\"{repository_path}\" is not a tracked folder of the project."))?;
    if tracked.get("state").and_then(Value::as_str) != Some("git") {
        return Err(format!("\"{repository_path}\" is not a Git repository."));
    }
    let name = tracked
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("repository")
        .to_string();
    let already = folder
        .get("repositories")
        .and_then(Value::as_array)
        .map(|repos| {
            repos.iter().any(|r| {
                r.get("repositoryPath").and_then(Value::as_str) == Some(repository_path)
                    || r.get("repositoryPath").and_then(Value::as_str)
                        == Some(resolved_repo.to_string_lossy().as_ref())
            })
        })
        .unwrap_or(false);
    if already {
        return Err(format!("{name} already has a worktree in this thread."));
    }
    let anchor = PathBuf::from(folder.get("anchor").and_then(Value::as_str).unwrap_or(""));
    let anchor = dunce_canonicalize(&anchor).unwrap_or(anchor);
    if !is_within(&anchor, &resolved_repo) && resolved_repo != anchor {
        return Err(format!(
            "{name} lies outside the folders this thread's worktree was laid out for. Start a new worktree thread to include it."
        ));
    }
    let root = PathBuf::from(folder.get("root").and_then(Value::as_str).unwrap_or(""));
    let rel = resolved_repo
        .strip_prefix(&anchor)
        .unwrap_or(resolved_repo.as_path());
    let worktree_path = root.join(rel);
    if worktree_path.exists()
        && std::fs::read_dir(&worktree_path)
            .map(|mut d| d.next().is_some())
            .unwrap_or(true)
    {
        return Err(format!(
            "{} already holds files, so no worktree can go there.",
            worktree_path.display()
        ));
    }
    let branch = {
        let checkout = if folder.get("projectIsWorktree").and_then(Value::as_bool) == Some(true) {
            folder.get("projectPath").and_then(Value::as_str)
        } else {
            folder
                .get("repositories")
                .and_then(Value::as_array)
                .and_then(|r| r.first())
                .and_then(|r| r.get("worktreePath"))
                .and_then(Value::as_str)
        };
        checkout
            .and_then(|p| git_output(Path::new(p), &["rev-parse", "--abbrev-ref", "HEAD"]))
            .and_then(|(code, out, _)| {
                if code == 0 {
                    Some(String::from_utf8_lossy(&out).trim().to_string())
                } else {
                    None
                }
            })
            .filter(|b| !b.is_empty() && b != "HEAD")
            .unwrap_or_else(|| recorded_branch.to_string())
    };
    if let Some(parent) = worktree_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let branches = git_output(&resolved_repo, &["branch", "--list", &branch])
        .map(|(_, out, _)| String::from_utf8_lossy(&out).contains(&branch))
        .unwrap_or(false);
    let created = if branches {
        git_ok(
            &resolved_repo,
            &["worktree", "add", &worktree_path.to_string_lossy(), &branch],
        )
    } else {
        git_ok(
            &resolved_repo,
            &[
                "worktree",
                "add",
                "-b",
                &branch,
                &worktree_path.to_string_lossy(),
            ],
        )
    };
    if !created {
        return Err(format!("Could not create the {name} worktree"));
    }
    let mut repos = folder
        .get("repositories")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    repos.push(json!({
        "repositoryPath": resolved_repo.to_string_lossy(),
        "worktreePath": worktree_path.to_string_lossy(),
        "name": name,
    }));
    folder["repositories"] = json!(repos);
    state.db.put_task_folder(&folder, &iso(now_ms()))?;
    Ok(folder)
}

fn worktree_layout(root: &Path) -> (Option<String>, Option<String>) {
    let raw = std::fs::read_to_string(root.join("t3.json")).unwrap_or_default();
    let parsed = parse_lenient_json(&raw).unwrap_or(Value::Null);
    let layout = parsed.get("worktreeLayout");
    let create = layout
        .and_then(|l| l.get("create"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let remove = layout
        .and_then(|l| l.get("remove"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (create, remove)
}

fn command_hash(command: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(command.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn layout_commands(state: &AppState, payload: &Value) -> Result<Value, String> {
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .ok_or("projectId is required")?;
    let root = state
        .db
        .project_root(project_id)
        .ok_or_else(|| format!("Project {project_id} was not found."))?;
    let (create, remove) = worktree_layout(Path::new(&root));
    let mut commands = Vec::new();
    for (kind, command) in [("create", create), ("remove", remove)] {
        if let Some(command) = command {
            let approved = state
                .db
                .layout_command_hash(project_id, kind)?
                .map(|hash| hash == command_hash(&command))
                .unwrap_or(false);
            commands.push(json!({ "kind": kind, "command": command, "approved": approved }));
        }
    }
    Ok(json!({ "commands": commands }))
}

fn approve_layout_commands(state: &AppState, payload: &Value) -> Result<Value, String> {
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .ok_or("projectId is required")?;
    let approvals = payload
        .get("approvals")
        .and_then(Value::as_array)
        .ok_or("approvals is required")?;
    let now = iso(now_ms());
    for approval in approvals {
        let kind = approval.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind != "create" && kind != "remove" {
            continue;
        }
        match approval.get("command") {
            Some(Value::Null) | None => {
                state
                    .db
                    .set_layout_command_approval(project_id, kind, None, &now)?;
            }
            Some(Value::String(command)) => {
                state.db.set_layout_command_approval(
                    project_id,
                    kind,
                    Some(&command_hash(command)),
                    &now,
                )?;
            }
            _ => {}
        }
    }
    layout_commands(state, payload)
}

#[cfg(test)]
pub(crate) fn test_state(home: &Path) -> AppState {
    let db = crate::db::Database::open(home).expect("db");
    let auth = crate::auth::Auth::load(home, None).expect("auth");
    let settings = crate::settings::SettingsStore::load(home).expect("settings");
    AppState::new(
        crate::bootstrap::Bootstrap {
            mode: "web".into(),
            port: 0,
            host: "127.0.0.1".into(),
            t3_home: home.to_string_lossy().into_owned(),
            desktop_bootstrap_token: None,
            desktop_readiness_secret: None,
        },
        home.to_path_buf(),
        db,
        auth,
        settings,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_home() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rs3-ws-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        assert!(git_ok(dir, &["init", "--initial-branch=main"]));
        let _ = git_ok(dir, &["config", "user.email", "test@example.com"]);
        let _ = git_ok(dir, &["config", "user.name", "Test"]);
    }

    #[test]
    fn list_search_write_and_metadata() {
        let home = temp_home();
        let state = test_state(&home);
        let root = home.join("proj");
        init_repo(&root);
        fs::write(root.join("README.md"), "hello world\nsecond line\n").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/app.ts"), "export const n = 1;\n").unwrap();
        fs::write(root.join(".gitignore"), "secret.txt\n").unwrap();
        fs::write(root.join("secret.txt"), "hidden\n").unwrap();
        let _ = git_ok(&root, &["add", "."]);
        let _ = git_ok(&root, &["commit", "-m", "init"]);

        let listed = list_entries(&json!({ "cwd": root, "directoryPath": "" })).unwrap();
        let paths: Vec<&str> = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["path"].as_str())
            .collect();
        assert!(paths.contains(&"README.md"));
        assert!(paths.contains(&"src"));
        assert!(!paths.iter().any(|p| *p == ".git"));

        let found = search_entries(&json!({
            "cwd": root, "query": "app", "limit": 20
        }))
        .unwrap();
        assert!(found["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"] == "src/app.ts"));

        let contents = search_contents(&json!({
            "cwd": root,
            "query": "hello",
            "limit": 10,
            "caseSensitive": false,
            "wholeWord": false,
            "useRegex": false
        }))
        .unwrap();
        assert_eq!(contents["matches"][0]["path"], "README.md");

        let ignored = list_ignored_files(&json!({ "cwd": root })).unwrap();
        assert!(ignored["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "secret.txt"));

        state
            .db
            .mutate_project(
                &json!({
                    "type": "project.create",
                    "commandId": "c1",
                    "projectId": "p1",
                    "title": "Proj",
                    "workspaceRoot": root.to_string_lossy(),
                }),
                &iso(now_ms()),
            )
            .unwrap();
        write_file(
            &state,
            &json!({
                "cwd": root,
                "relativePath": "src/new.ts",
                "contents": "ok\n"
            }),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(root.join("src/new.ts")).unwrap(), "ok\n");

        let meta = get_metadata(
            &state,
            &json!({ "paths": [root.join("README.md").to_string_lossy(), "/no/such/file"] }),
        )
        .unwrap();
        assert_eq!(meta["entries"][0]["kind"], "file");
        assert!(meta["entries"][1].is_null());
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn create_new_and_move_workspace() {
        let home = temp_home();
        let state = test_state(&home);
        let created = create_new(&state, &json!({ "name": "Pinball Stats" })).unwrap();
        let project_id = created["projectId"].as_str().unwrap();
        assert!(Path::new(created["workspaceRoot"].as_str().unwrap())
            .join("README.md")
            .is_file());

        let scratch = ensure_scratch(&state).unwrap();
        let folder = home.join("scratch").join("thread-folder");
        fs::create_dir_all(&folder).unwrap();
        let now = iso(now_ms());
        state
            .db
            .create_thread(
                &json!({
                    "id": "thread-1",
                    "projectId": scratch,
                    "title": "Scratch work",
                    "worktreePath": folder.to_string_lossy(),
                    "createdAt": now,
                    "updatedAt": now,
                }),
                "cmd-1",
                &now,
            )
            .unwrap();
        let moved = move_workspace(
            &state,
            &json!({ "threadId": "thread-1", "target": { "type": "project", "projectId": project_id } }),
        )
        .unwrap();
        assert_eq!(moved["projectId"], project_id);

        let promoted_folder = home.join("scratch").join("promote-me");
        fs::create_dir_all(&promoted_folder).unwrap();
        state
            .db
            .create_thread(
                &json!({
                    "id": "thread-2",
                    "projectId": scratch,
                    "title": "Promote me",
                    "worktreePath": promoted_folder.to_string_lossy(),
                    "createdAt": now,
                    "updatedAt": now,
                }),
                "cmd-2",
                &now,
            )
            .unwrap();
        let promoted = create_from_thread(&state, &json!({ "threadId": "thread-2" })).unwrap();
        assert!(promoted["projectId"].as_str().unwrap().len() > 8);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn scan_list_layout_and_task_folder() {
        let home = temp_home();
        let state = test_state(&home);
        let root = home.join("multi");
        fs::create_dir_all(root.join("app")).unwrap();
        fs::create_dir_all(root.join("lib")).unwrap();
        init_repo(&root.join("app"));
        init_repo(&root.join("lib"));
        fs::write(root.join("app/README.md"), "app\n").unwrap();
        fs::write(
            root.join("t3.json"),
            r#"{ "worktreeLayout": { "create": "echo create", "remove": "echo remove" } }"#,
        )
        .unwrap();
        let scan = scan_folders(&json!({ "workspaceRoot": root })).unwrap();
        assert_eq!(scan["folders"].as_array().unwrap().len(), 2);

        state
            .db
            .mutate_project(
                &json!({
                    "type": "project.create",
                    "commandId": "c2",
                    "projectId": "multi",
                    "title": "Multi",
                    "workspaceRoot": root.to_string_lossy(),
                }),
                &iso(now_ms()),
            )
            .unwrap();
        let listed = list_folders(&state, &json!({ "projectId": "multi" })).unwrap();
        assert!(listed["folders"].as_array().unwrap().len() >= 2);

        let commands = layout_commands(&state, &json!({ "projectId": "multi" })).unwrap();
        assert_eq!(commands["commands"][0]["approved"], false);
        let approved = approve_layout_commands(
            &state,
            &json!({
                "projectId": "multi",
                "approvals": [{ "kind": "create", "command": "echo create" }]
            }),
        )
        .unwrap();
        assert_eq!(approved["commands"][0]["approved"], true);

        let task_root = home.join("task");
        fs::create_dir_all(task_root.join("multi")).unwrap();
        state
            .db
            .put_task_folder(
                &json!({
                    "root": task_root.to_string_lossy(),
                    "projectId": "multi",
                    "projectRoot": root.to_string_lossy(),
                    "anchor": root.to_string_lossy(),
                    "projectPath": task_root.join("multi").to_string_lossy(),
                    "projectIsWorktree": false,
                    "repositories": [],
                }),
                &iso(now_ms()),
            )
            .unwrap();
        let found = task_folder(
            &state,
            &json!({ "worktreePath": task_root.join("multi").to_string_lossy() }),
        )
        .unwrap();
        assert_eq!(found["taskFolder"]["projectId"], "multi");
        let missing = task_folder(&state, &json!({ "worktreePath": "relative" })).unwrap();
        assert!(missing["taskFolder"].is_null());

        let app = root.join("app");
        fs::write(app.join("README.md"), "app\n").unwrap();
        let _ = git_ok(&app, &["add", "."]);
        let _ = git_ok(&app, &["commit", "-m", "init"]);
        let lib = root.join("lib");
        fs::write(lib.join("README.md"), "lib\n").unwrap();
        let _ = git_ok(&lib, &["add", "."]);
        let _ = git_ok(&lib, &["commit", "-m", "init"]);

        let project_checkout = task_root.join("multi");
        init_repo(&project_checkout);
        fs::write(project_checkout.join("README.md"), "project\n").unwrap();
        let _ = git_ok(&project_checkout, &["add", "."]);
        let _ = git_ok(&project_checkout, &["commit", "-m", "init"]);
        let _ = git_ok(&project_checkout, &["checkout", "-b", "feature"]);

        state
            .db
            .put_task_folder(
                &json!({
                    "root": task_root.to_string_lossy(),
                    "projectId": "multi",
                    "projectRoot": root.to_string_lossy(),
                    "anchor": root.to_string_lossy(),
                    "projectPath": project_checkout.to_string_lossy(),
                    "projectIsWorktree": true,
                    "repositories": [],
                }),
                &iso(now_ms()),
            )
            .unwrap();
        let now = iso(now_ms());
        state
            .db
            .create_thread(
                &json!({
                    "id": "wt-1",
                    "projectId": "multi",
                    "title": "Worktree",
                    "worktreePath": project_checkout.to_string_lossy(),
                    "branch": "feature",
                    "createdAt": now,
                    "updatedAt": now,
                }),
                "cmd-wt",
                &now,
            )
            .unwrap();
        let added = add_task_folder_repository(
            &state,
            &json!({ "threadId": "wt-1", "repositoryPath": app.to_string_lossy() }),
        )
        .unwrap();
        assert_eq!(added["repositories"].as_array().unwrap().len(), 1);
        assert!(task_root.join("app").join("README.md").is_file());
        let _ = fs::remove_dir_all(home);
    }
}

/// Folders a project works in besides its own, as the TS task-folder plan reads them.
pub(crate) fn project_folders_for_launch(root: &Path, tracked: &[Value]) -> Vec<Value> {
    merge_folders(discovered_folders(root), tracked)
}

pub(crate) fn project_has_worktree_layout(root: &Path) -> bool {
    let (create, remove) = worktree_layout(root);
    create.is_some() || remove.is_some()
}
