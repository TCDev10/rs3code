use crate::orchestration::{list, required};
use crate::state::AppState;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

const PATCH_LIMIT: usize = 10_000_000;
const TRUNCATED: &str = "\n\n[truncated]";

pub(crate) fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(cwd);
    command
}

fn reference(scope: &str, ordinal: u64) -> String {
    let digest = format!("{:x}", Sha256::digest(scope.as_bytes()));
    let key = URL_SAFE_NO_PAD.encode(&digest[..32]);
    format!("refs/t3/orchestration-v2/checkpoints/{key}/ordinal/{ordinal}")
}

fn patch_paths(
    cwd: &Path,
    from: &str,
    to: &str,
    ignore_whitespace: bool,
    cap: usize,
    paths: &[String],
) -> Result<(String, bool), String> {
    let mut git = git(cwd);
    // Render patches like the TS checkpoint diff: default rename detection, short
    // submodule summaries, a/ and b/ prefixes and blank context lines kept.
    git.args([
        "-c",
        "diff.relative=false",
        "-c",
        "diff.suppressBlankEmpty=false",
        "diff",
        "--patch",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--submodule=short",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]);
    if ignore_whitespace {
        git.arg("--ignore-all-space");
    }
    let mut child = git
        .args(["--end-of-options", from, to, "--"])
        .args(paths)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            json!({
                "_tag": "VcsProcessSpawnError",
                "operation": "GitVcsDriver.checkpoints.diffCheckpoints",
                "command": "git diff",
                "cwd": cwd.to_string_lossy(),
                "cause": error.to_string(),
            })
            .to_string()
        })?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > cap {
        let _ = child.kill();
        let _ = child.wait();
        // The process stops at limit + 1 bytes; the collapsed text is cut later.
        return Ok((collapse_binary(&String::from_utf8_lossy(&bytes)), true));
    }
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(json!({
            "_tag": "VcsProcessExitError",
            "operation": "GitVcsDriver.checkpoints.diffCheckpoints",
            "command": "git diff",
            "cwd": cwd.to_string_lossy(),
            "exitCode": output.status.code().unwrap_or(1),
            "detail": if detail.is_empty() {
                "Checkpoint ref is unavailable for diff operation.".to_owned()
            } else {
                detail
            },
        })
        .to_string());
    }
    Ok((collapse_binary(&String::from_utf8_lossy(&bytes)), false))
}

/// Cuts an overflowing diff to limit - marker bytes without splitting a UTF-8
/// character, then appends the marker, as the TS patchBetween overflow does.
fn truncate_diff(diff: &str, limit: usize) -> String {
    let mut bytes = diff.as_bytes();
    let keep = limit.saturating_sub(TRUNCATED.len());
    if bytes.len() > keep {
        bytes = &bytes[..keep];
        if let Err(error) = std::str::from_utf8(bytes) {
            if error.error_len().is_none() {
                bytes = &bytes[..error.valid_up_to()];
            }
        }
    }
    let mut result = String::from_utf8_lossy(bytes).into_owned();
    result.push_str(TRUNCATED);
    result
}

#[cfg(test)]
fn patch(cwd: &Path, from: &str, to: &str, ignore: bool, cap: usize) -> Result<String, String> {
    patch_paths(cwd, from, to, ignore, cap, &[".".into()]).map(|(diff, _)| diff)
}

fn collapse_binary(patch: &str) -> String {
    let patch_ends_with_newline = patch.ends_with('\n');
    let binary = |path: &str| {
        Path::new(path.trim_matches('"').trim_end_matches('\t'))
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "pdf"
                        | "png"
                        | "jpeg"
                        | "jpg"
                        | "gif"
                        | "bmp"
                        | "webp"
                        | "ico"
                        | "tif"
                        | "tiff"
                        | "avif"
                        | "heic"
                        | "heif"
                        | "jfif"
                        | "mp4"
                        | "webm"
                        | "mov"
                        | "avi"
                        | "m4v"
                        | "mkv"
                        | "ogv"
                        | "mp3"
                        | "wav"
                        | "ogg"
                        | "oga"
                        | "flac"
                        | "aac"
                        | "m4a"
                        | "opus"
                        | "aiff"
                        | "weba"
                        | "webm-audio"
                        | "woff"
                        | "woff2"
                        | "ttf"
                        | "otf"
                        | "zip"
                        | "jar"
                        | "tar"
                        | "gz"
                        | "tgz"
                        | "dmg"
                        | "sqlite"
                        | "sqlite3"
                        | "db"
                        | "docx"
                        | "xlsx"
                        | "pptx"
                        | "odt"
                        | "ods"
                        | "odp"
                        | "epub"
                )
            })
    };
    let mut result = String::new();
    let mut lines = patch.split_inclusive('\n').peekable();
    let mut skipping = false;
    let mut in_header = false;
    while let Some(line) = lines.next() {
        if line.starts_with("diff --git ") {
            skipping = false;
            in_header = true;
        }
        if skipping {
            continue;
        }
        if line.starts_with("@@") {
            in_header = false;
        }
        if in_header {
            if let Some(old) = line.strip_prefix("--- ") {
                if let Some(new) = lines.peek().and_then(|line| line.strip_prefix("+++ ")) {
                    let old = old.trim_end_matches(['\n', '\r', '\t']);
                    let new = new.trim_end_matches(['\n', '\r', '\t']);
                    if binary(if new == "/dev/null" { old } else { new }) {
                        lines.next();
                        let ended = patch_ends_with_newline;
                        result.push_str(&format!("Binary files {old} and {new} differ"));
                        if lines.peek().is_some() || ended {
                            result.push('\n');
                        }
                        skipping = true;
                        continue;
                    }
                }
            }
        }
        result.push_str(line);
    }
    result
}

fn git_bytes(mut command: Command) -> Result<Vec<u8>, String> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(PATCH_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > PATCH_LIMIT {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Git output exceeded the checkpoint limit".into());
    }
    if !child.wait().map_err(|error| error.to_string())?.success() {
        return Err("Git rejected the checkpoint operation".into());
    }
    Ok(bytes)
}

fn changed_paths(cwd: &Path, from: &str, to: &str) -> Result<BTreeSet<String>, String> {
    let mut diff = git(cwd);
    diff.args([
        "-c",
        "diff.relative=false",
        "diff",
        "--name-only",
        "--no-renames",
        "--no-ext-diff",
        "-z",
        "--end-of-options",
        from,
        to,
        "--",
    ]);
    let bytes = git_bytes(diff)?;
    let names = std::str::from_utf8(&bytes).map_err(|_| "Git returned a non-UTF-8 filename")?;
    Ok(names.split_terminator('\0').map(str::to_owned).collect())
}

fn git_stdin_output(cwd: &Path, args: &[&str], stdin: &str) -> Result<Vec<u8>, String> {
    use std::io::Write;
    let mut child = git(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    if let Some(mut pipe) = child.stdin.take() {
        let _ = pipe.write_all(stdin.as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(output.stdout)
}

fn lines_of(text: String) -> Vec<String> {
    text.split('\n')
        .map(|line| line.trim_end_matches('\r').to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

fn split_paths(bytes: &[u8]) -> Result<Vec<String>, String> {
    let names = std::str::from_utf8(bytes).map_err(|_| "Git returned a non-UTF-8 filename")?;
    Ok(names
        .split_terminator('\0')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect())
}

struct ReflogEntry {
    commit: String,
    fetched: bool,
    subject: String,
}

fn parse_reflog_entry(line: &str) -> ReflogEntry {
    let mut parts = line.split(' ');
    let commit = parts.next().unwrap_or_default().to_owned();
    let selector = parts.next().unwrap_or_default();
    ReflogEntry {
        commit,
        fetched: selector.starts_with("refs/remotes/"),
        subject: parts.collect::<Vec<_>>().join(" "),
    }
}

/// Reflog subjects that only point a ref at an existing commit, as the
/// TypeScript REF_MOVE_REFLOG_SUBJECT pattern. Anything else counts as creating one.
fn ref_move_subject(subject: &str) -> bool {
    let lower = subject.to_lowercase();
    if lower.is_empty() {
        return true;
    }
    let word = |prefix: &str| {
        lower.strip_prefix(prefix).is_some_and(|rest| {
            rest.is_empty() || !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_')
        })
    };
    if ["checkout", "reset", "branch", "clone", "fetch"]
        .iter()
        .any(|prefix| word(prefix))
    {
        return true;
    }
    // [^:]*\((?:start|finish|abort|reset)\):
    if let Some(colon) = lower.find(':') {
        let head = &lower[..colon];
        if let Some(open) = head.find('(') {
            let inner = &head[open + 1..];
            if ["start)", "finish)", "abort)", "reset)"]
                .iter()
                .any(|kind| inner.starts_with(kind))
                && lower[colon + 1..].starts_with(' ')
            {
                return true;
            }
        }
    }
    for verb in ["merge", "pull", "rebase", "cherry-pick"] {
        if word(verb) {
            let rest = &lower[verb.len()..];
            if let Some(colon) = rest.find(':') {
                if !rest[..colon].contains(['(', ')']) && rest[colon + 1..] == *" fast-forward" {
                    return true;
                }
            }
        }
    }
    false
}

fn local_reflog_creation(entry: &ReflogEntry) -> bool {
    !entry.fetched && !ref_move_subject(&entry.subject)
}

fn walk_reflogs(
    cwd: &Path,
    revision_args: &[&str],
    refs: &[String],
    captured_at: &str,
) -> Result<Vec<ReflogEntry>, String> {
    let mut args = vec!["log", "--walk-reflogs"];
    args.extend_from_slice(revision_args);
    let max_age = format!("--max-age={captured_at}");
    args.push(&max_age);
    args.extend(["--format=%H %gD %gs", "--ignore-missing", "--stdin"]);
    let stdin = format!("{}\n", refs.join("\n"));
    let text = String::from_utf8_lossy(&git_stdin_output(cwd, &args, &stdin)?).into_owned();
    Ok(lines_of(text)
        .iter()
        .map(|line| parse_reflog_entry(line))
        .collect())
}

/// Refs under the namespace that contain any of the commits.
fn refs_containing(
    cwd: &Path,
    commits: &HashSet<String>,
    namespace: &str,
) -> Result<(Option<&'static str>, Vec<String>), String> {
    let mut sorted: Vec<&String> = commits.iter().collect();
    sorted.sort();
    let stdin = format!(
        "{}\n",
        sorted
            .iter()
            .map(|commit| commit.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    let parents = lines_of(
        String::from_utf8_lossy(&git_stdin_output(
            cwd,
            &["rev-list", "--no-walk=unsorted", "--parents", "--stdin"],
            &stdin,
        )?)
        .into_owned(),
    );
    let roots: Vec<String> = parents
        .iter()
        .filter_map(|line| {
            let mut parts = line.split(' ');
            let commit = parts.next().unwrap_or_default();
            if parts.any(|parent| commits.contains(parent)) {
                None
            } else {
                Some(commit.to_owned())
            }
        })
        .collect();
    let mut refs = Vec::new();
    for chunk in roots.chunks(256) {
        let mut command = git(cwd);
        command.args(["for-each-ref", "--format=%(refname)"]);
        for commit in chunk {
            command.args(["--contains", commit]);
        }
        command.arg(namespace);
        let output = command.output().map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
        if std::str::from_utf8(&output.stdout).is_err() {
            return Ok((
                Some(if namespace == "refs/heads" {
                    "--branches"
                } else {
                    "--remotes"
                }),
                Vec::new(),
            ));
        }
        refs.extend(lines_of(
            String::from_utf8_lossy(&output.stdout).into_owned(),
        ));
    }
    let unique: BTreeSet<String> = refs.into_iter().collect();
    Ok((None, unique.into_iter().collect()))
}

fn list_imported_commits(
    cwd: &Path,
    candidates: &HashSet<String>,
    captured_at: &str,
    start_head: &str,
) -> Result<HashSet<String>, String> {
    let (remote_arg, remote_refs) = refs_containing(cwd, candidates, "refs/remotes")?;
    if remote_arg.is_none() && remote_refs.is_empty() {
        return Ok(HashSet::new());
    }
    let revision: Vec<&str> = remote_arg.into_iter().collect();
    // A push records commits this repository already had.
    let fetched_tips: HashSet<String> = walk_reflogs(cwd, &revision, &remote_refs, captured_at)?
        .into_iter()
        .filter(|entry| entry.fetched && entry.subject != "update by push")
        .map(|entry| entry.commit)
        .collect();
    if fetched_tips.is_empty() {
        return Ok(HashSet::new());
    }
    let mut tips: Vec<String> = fetched_tips.into_iter().collect();
    tips.sort();
    tips.push(format!("^{start_head}"));
    let stdin = format!("{}\n", tips.join("\n"));
    let max_age = format!("--max-age={captured_at}");
    let fetched: HashSet<String> = lines_of(
        String::from_utf8_lossy(&git_stdin_output(
            cwd,
            &["rev-list", &max_age, "--stdin"],
            &stdin,
        )?)
        .into_owned(),
    )
    .into_iter()
    .filter(|commit| candidates.contains(commit))
    .collect();
    if fetched.is_empty() {
        return Ok(fetched);
    }
    let (local_arg, local_refs) = refs_containing(cwd, &fetched, "refs/heads")?;
    let mut local_revision: Vec<&str> = vec!["--exclude=refs/*", "--all"];
    local_revision.extend(local_arg);
    let created_here: HashSet<String> =
        walk_reflogs(cwd, &local_revision, &local_refs, captured_at)?
            .into_iter()
            .filter(local_reflog_creation)
            .map(|entry| entry.commit)
            .collect();
    Ok(fetched
        .into_iter()
        .filter(|commit| !created_here.contains(commit))
        .collect())
}

fn supports_remerge(cwd: &Path) -> bool {
    let Ok(version) = ({
        let mut c = git(cwd);
        c.args(["version"]);
        git_text(c)
    }) else {
        return false;
    };
    let Some(rest) = version.trim().strip_prefix("git version ") else {
        return false;
    };
    let mut parts = rest.split('.');
    let number = |part: Option<&str>| {
        part.map(|part| {
            part.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|part| part.parse::<u32>().ok())
        .unwrap_or(0)
    };
    let major = number(parts.next());
    let minor = number(parts.next());
    major > 2 || (major == 2 && minor >= 36)
}

fn commit_paths(
    cwd: &Path,
    args: &[&str],
    stdin: Option<&str>,
    remerge: bool,
) -> Result<Vec<String>, String> {
    let run = |extra: &[&str]| -> Result<Vec<String>, String> {
        let mut full = vec![
            "-c",
            "diff.relative=false",
            "-c",
            "log.showSignature=false",
            "log",
        ];
        full.extend_from_slice(args);
        full.extend([
            "--format=",
            "--name-only",
            "--no-renames",
            "-z",
            "--no-ext-diff",
        ]);
        full.extend_from_slice(extra);
        match stdin {
            Some(stdin) => split_paths(&git_stdin_output(cwd, &full, stdin)?),
            None => {
                let mut c = git(cwd);
                c.args(&full);
                split_paths(&git_bytes(c)?)
            }
        }
    };
    if remerge {
        return run(&["--diff-merges=remerge"]);
    }
    // Older Git gets dense combined diffs, which miss a conflict resolved to one
    // side's version, so it also keeps every path more than one parent changed.
    let mut paths = run(&["--cc"])?;
    let mut merges = vec!["rev-list", "--merges", "--parents"];
    merges.extend_from_slice(args);
    let merges = match stdin {
        Some(stdin) => git_stdin_output(cwd, &merges, stdin)?,
        None => {
            let mut c = git(cwd);
            c.args(&merges);
            git_text(c)?.into_bytes()
        }
    };
    for merge in lines_of(String::from_utf8_lossy(&merges).into_owned()) {
        let parents: Vec<&str> = merge.split(' ').skip(1).collect();
        let mut base_args = vec!["merge-base", "--octopus"];
        base_args.extend(parents.iter().copied());
        let Ok(base) = ({
            let mut c = git(cwd);
            c.args(&base_args);
            git_text(c)
        }) else {
            continue;
        };
        let Some(base) = base
            .lines()
            .next()
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let mut counts: std::collections::HashMap<String, usize> = Default::default();
        for parent in &parents {
            for path in changed_paths(cwd, &base, parent)? {
                *counts.entry(path).or_default() += 1;
            }
        }
        paths.extend(
            counts
                .into_iter()
                .filter(|(_, count)| *count > 1)
                .map(|(path, _)| path),
        );
    }
    Ok(paths)
}

/// A checkpoint taken after a branch switch has a second parent: the checkpoint before it
/// with the switch applied, which is where that turn started, as the TS driver resolves it.
fn resolve_turn_start(cwd: &Path, from: &str, to: &str) -> Result<String, String> {
    let mut command = git(cwd);
    command.args([
        "-c",
        "log.showSignature=false",
        "log",
        "--no-walk=unsorted",
        "--format=%H %P",
        &format!("{from}^{{commit}}"),
        &format!("{to}^{{commit}}^2"),
    ]);
    let output = command.output().map_err(|error| error.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.trim_end().lines();
    let from_line = lines.next().unwrap_or_default();
    let start_line = lines.next().unwrap_or_default();
    let mut start_parts = start_line.split(' ');
    let start = start_parts.next().unwrap_or_default();
    let started_from = start_parts.nth(1);
    if output.status.success() && !start.is_empty() && started_from == from_line.split(' ').next() {
        Ok(start.to_owned())
    } else {
        Ok(from.to_owned())
    }
}

fn authored_paths(cwd: &Path, from: &str, to: &str) -> Result<Option<BTreeSet<String>>, String> {
    let parents = |ref_name: &str| {
        let mut command = git(cwd);
        command.args([
            "-c",
            "log.showSignature=false",
            "log",
            "--no-walk=unsorted",
            "--format=%ct %P",
            ref_name,
        ]);
        let raw = git_text(command)?;
        Ok::<_, String>(
            raw.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    };
    let turn_start = resolve_turn_start(cwd, from, to)?;
    let from = turn_start.as_str();
    let before = parents(&format!("{from}^{{commit}}"))?;
    let after = parents(&format!("{to}^{{commit}}"))?;
    let (Some(start), Some(end)) = (before.get(1), after.get(1)) else {
        return Ok(None);
    };
    if start == end {
        return Ok(None);
    }
    let (start, end) = (start.clone(), end.clone());
    let timestamp = before[0].clone();
    timestamp
        .parse::<u64>()
        .map_err(|_| "Invalid checkpoint time")?;
    let remerge = supports_remerge(cwd);
    let mut retained = changed_paths(cwd, &start, from)?;
    retained.extend(changed_paths(cwd, &end, to)?);
    retained.extend(commit_paths(
        cwd,
        &[&format!("{end}..{start}")],
        None,
        remerge,
    )?);

    let mut ancestry = git(cwd);
    ancestry.args([
        "rev-list",
        &format!("--max-age={timestamp}"),
        &format!("{start}..{end}"),
    ]);
    let recent = lines_of(git_text(ancestry)?);
    let mut unproven: HashSet<String> = recent.iter().cloned().collect();
    if !recent.is_empty() && recent.len() <= 512 {
        let mut probe = git(cwd);
        probe.args([
            "log",
            "--walk-reflogs",
            "--max-count=512",
            "HEAD",
            &format!("--since=@{timestamp}"),
            "--format=%H %gD %gs",
        ]);
        if let Ok(text) = git_text(probe) {
            for line in lines_of(text) {
                let entry = parse_reflog_entry(&line);
                if local_reflog_creation(&entry) {
                    unproven.remove(&entry.commit);
                }
            }
        }
    }
    // Without readable reflogs every recent commit stays attributed, as before.
    let imported = if unproven.is_empty() {
        HashSet::new()
    } else {
        list_imported_commits(cwd, &unproven, &timestamp, &start).unwrap_or_default()
    };
    let own: Vec<String> = recent
        .iter()
        .filter(|commit| !imported.contains(*commit))
        .cloned()
        .collect();
    if !own.is_empty() {
        retained.extend(commit_paths(
            cwd,
            &["--no-walk=unsorted", "--stdin"],
            Some(&format!("{}\n", own.join("\n"))),
            remerge,
        )?);
    }
    Ok(Some(retained))
}

/// Submodule paths a .gitmodules file declares, as TypeScript parseGitmodulesPaths.
fn parse_gitmodules_paths(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let mut paths: Vec<(String, String)> = Vec::new();
    let mut submodule: Option<String> = None;
    let mut line_index = 0;
    while line_index < lines.len() {
        let mut rest = lines[line_index].to_owned();
        while let Some((header, consumed)) = git_config_section(&rest) {
            submodule = git_submodule_section(&header);
            rest = rest[consumed..].to_owned();
        }
        let Some((key, raw)) = git_config_entry(&rest) else {
            line_index += 1;
            continue;
        };
        let mut raw: Vec<char> = raw.chars().collect();
        let mut value = String::new();
        let mut blank = String::new();
        let mut quoted = false;
        let mut index = 0;
        while index < raw.len() {
            let ch = raw[index];
            if !quoted && matches!(ch, ' ' | '\t' | '\r') {
                if !value.is_empty() {
                    blank.push(ch);
                }
                index += 1;
                continue;
            }
            if !quoted && (ch == '#' || ch == ';') {
                break;
            }
            value.push_str(&blank);
            blank.clear();
            if ch == '"' {
                quoted = !quoted;
            } else if ch != '\\' {
                value.push(ch);
            } else if index + 1 == raw.len() {
                line_index += 1;
                if line_index < lines.len() {
                    raw.extend(lines[line_index].chars());
                }
            } else {
                index += 1;
                value.push(match raw[index] {
                    'n' => '\n',
                    't' => '\t',
                    'b' => '\u{8}',
                    other => other,
                });
            }
            index += 1;
        }
        if let Some(name) = submodule.as_ref() {
            if key.eq_ignore_ascii_case("path") {
                let trimmed = value.trim_end_matches('/').to_owned();
                if let Some(existing) = paths.iter_mut().find(|(stored, _)| stored == name) {
                    existing.1 = trimmed;
                } else {
                    paths.push((name.clone(), trimmed));
                }
            }
        }
        line_index += 1;
    }
    paths
        .into_iter()
        .map(|(_, path)| path)
        .filter(|path| !path.is_empty())
        .collect()
}

fn git_config_section(rest: &str) -> Option<(String, usize)> {
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'\r' | b'\n') {
        index += 1;
    }
    if bytes.get(index) != Some(&b'[') {
        return None;
    }
    index += 1;
    let start = index;
    let mut quoted = false;
    while index < bytes.len() {
        let ch = bytes[index];
        if quoted {
            if ch == b'\\' {
                index += 2;
                continue;
            }
            if ch == b'"' {
                quoted = false;
            }
            index += 1;
            continue;
        }
        if ch == b'"' {
            quoted = true;
            index += 1;
            continue;
        }
        if ch == b']' {
            return Some((rest[start..index].to_owned(), index + 1));
        }
        index += 1;
    }
    None
}

fn git_submodule_section(header: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let after = lower.strip_prefix("submodule")?;
    let original_after = &header["submodule".len()..];
    let (dotted, quoted_src) = if let Some(rest) = after.strip_prefix('.') {
        let name_end = rest
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '.' || ch == '-'))
            .unwrap_or(rest.len());
        (
            Some(rest[..name_end].to_owned()),
            original_after[1 + name_end..].trim_start(),
        )
    } else {
        (None, original_after.trim_start())
    };
    let quoted = if quoted_src.is_empty() {
        None
    } else if quoted_src.starts_with('"') && quoted_src.ends_with('"') && quoted_src.len() >= 2 {
        let inner = &quoted_src[1..quoted_src.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                out.push(chars.next()?);
            } else if ch == '"' {
                return None;
            } else {
                out.push(ch);
            }
        }
        Some(out)
    } else {
        return None;
    };
    Some(match (dotted, quoted) {
        (Some(dotted), Some(quoted)) => format!("{dotted}.{quoted}"),
        (Some(dotted), None) => dotted,
        (None, Some(quoted)) => quoted,
        (None, None) => String::new(),
    })
}

fn git_config_entry(rest: &str) -> Option<(String, String)> {
    let trimmed = rest.trim_start();
    let mut chars = trimmed.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let mut end = first.len_utf8();
    for (index, ch) in chars {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }
    let key = trimmed[..end].to_owned();
    let value = trimmed[end..].trim_start().strip_prefix('=')?;
    Some((key, value.to_owned()))
}

fn nested_paths(cwd: &Path, scopes: &[Value]) -> Vec<String> {
    let base = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
    let submodules = std::fs::read_to_string(cwd.join(".gitmodules")).unwrap_or_default();
    let declared: HashSet<String> = parse_gitmodules_paths(&submodules).into_iter().collect();
    let mut nested = BTreeSet::new();
    for scope in scopes {
        let Some(child) = scope["cwd"].as_str().map(Path::new) else {
            continue;
        };
        let child = child.canonicalize().unwrap_or_else(|_| child.to_owned());
        let Ok(path) = child.strip_prefix(&base) else {
            continue;
        };
        let path = path.to_string_lossy().replace('\\', "/");
        if !path.is_empty() && !declared.contains(path.as_str()) {
            nested.insert(path);
        }
    }
    nested.into_iter().collect()
}

fn pathspecs(excluded: &[String]) -> Vec<String> {
    std::iter::once(".".to_owned())
        .chain(
            excluded
                .iter()
                .map(|path| format!(":(exclude,literal){path}")),
        )
        .collect()
}

fn diff_pathspecs(excluded: &[String]) -> Vec<String> {
    // Without exclusions the diff takes no pathspec, and with them it starts at the
    // repository root, as the TS checkpoint diff does; "." would drop changes outside a
    // checkpoint folder that is a subdirectory of its repository.
    if excluded.is_empty() {
        return Vec::new();
    }
    std::iter::once(":(top)".to_owned())
        .chain(
            excluded
                .iter()
                .map(|path| format!(":(exclude,literal){path}")),
        )
        .collect()
}

struct DiffFile {
    path: String,
    previous: Option<String>,
}

impl Clone for DiffFile {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            previous: self.previous.clone(),
        }
    }
}

fn retained_diff_files(
    cwd: &Path,
    from: &str,
    to: &str,
    ignore: bool,
    paths: &[String],
    authored: &BTreeSet<String>,
) -> Option<Vec<DiffFile>> {
    let mut numstat = git(cwd);
    numstat.args([
        "-c",
        "diff.relative=false",
        "-c",
        "diff.suppressBlankEmpty=false",
        "diff",
        "--numstat",
        "-z",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--submodule=short",
    ]);
    if ignore {
        numstat.arg("--ignore-all-space");
    }
    numstat
        .args(["--end-of-options", from, to, "--"])
        .args(paths);
    let files = match git_bytes(numstat) {
        Ok(bytes) => parse_numstat_files(&String::from_utf8_lossy(&bytes)),
        Err(_) => Vec::new(),
    };
    let retained: Vec<DiffFile> = files
        .iter()
        .filter(|file| {
            authored.contains(&file.path)
                || file
                    .previous
                    .as_ref()
                    .is_some_and(|previous| authored.contains(previous))
        })
        .cloned()
        .collect();
    if retained.len() == files.len() {
        None
    } else {
        Some(retained)
    }
}

/// Orders paths the way JavaScript localeCompare does with default options in the
/// user's locale. On Windows that comparison comes from ICU, so ask the system ICU
/// collator; the Windows NLS comparison orders punctuation differently.
fn locale_compare(left: &str, right: &str) -> std::cmp::Ordering {
    #[cfg(windows)]
    {
        if let Some(ordering) = icu_collate(left, right) {
            return ordering;
        }
    }
    left.cmp(right)
}

#[cfg(windows)]
fn icu_collate(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    use std::sync::OnceLock;
    type Collator = usize;
    type Strcoll = unsafe extern "C" fn(Collator, *const u16, i32, *const u16, i32) -> i32;
    static COLLATOR: OnceLock<Option<(Collator, Strcoll)>> = OnceLock::new();
    let (collator, strcoll) = (*COLLATOR.get_or_init(|| {
        #[link(name = "kernel32")]
        extern "system" {
            fn LoadLibraryW(name: *const u16) -> *mut core::ffi::c_void;
            fn GetProcAddress(
                module: *mut core::ffi::c_void,
                name: *const u8,
            ) -> *mut core::ffi::c_void;
        }
        type Open = unsafe extern "C" fn(*const u8, *mut i32) -> *mut core::ffi::c_void;
        let name: Vec<u16> = "icu.dll\0".encode_utf16().collect();
        let module = unsafe { LoadLibraryW(name.as_ptr()) };
        if module.is_null() {
            return None;
        }
        let open = unsafe { GetProcAddress(module, b"ucol_open\0".as_ptr()) };
        let strcoll = unsafe { GetProcAddress(module, b"ucol_strcoll\0".as_ptr()) };
        if open.is_null() || strcoll.is_null() {
            return None;
        }
        let open: Open = unsafe { std::mem::transmute(open) };
        let strcoll: Strcoll = unsafe { std::mem::transmute(strcoll) };
        let mut status = 0;
        // A null locale selects the user's default locale, as localeCompare does.
        let collator = unsafe { open(std::ptr::null(), &mut status) };
        if collator.is_null() || status > 0 {
            return None;
        }
        Some((collator as usize, strcoll))
    }))?;
    let a: Vec<u16> = left.encode_utf16().collect();
    let b: Vec<u16> = right.encode_utf16().collect();
    let result = unsafe {
        strcoll(
            collator,
            a.as_ptr(),
            a.len() as i32,
            b.as_ptr(),
            b.len() as i32,
        )
    };
    Some(result.cmp(&0))
}

fn parse_numstat_files(numstat: &str) -> Vec<DiffFile> {
    let records: Vec<&str> = numstat.split('\0').collect();
    let mut files = Vec::new();
    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        let mut parts = record.splitn(3, '\t');
        let additions = parts.next().unwrap_or("");
        let deletions = parts.next();
        let rest = parts.next();
        let digit = |value: &str| {
            value == "-" || (!value.is_empty() && value.chars().all(|c| c.is_ascii_digit()))
        };
        let counts_ok = deletions.is_some_and(digit) && rest.is_some() && digit(additions);
        if !counts_ok {
            index += 1;
            continue;
        }
        let mut path = rest.unwrap_or("").to_owned();
        let mut previous = None;
        if path.is_empty() {
            previous = records.get(index + 1).map(|value| (*value).to_owned());
            path = records.get(index + 2).copied().unwrap_or("").to_owned();
            index += 2;
        }
        if !path.is_empty() {
            files.push(DiffFile { path, previous });
        }
        index += 1;
    }
    // TypeScript sorts these with localeCompare in the server locale.
    files.sort_by(|left, right| locale_compare(&left.path, &right.path));
    files
}

fn review_patch(
    cwd: &Path,
    from: &str,
    to: &str,
    ignore: bool,
    cap: usize,
    scopes: &[Value],
) -> Result<String, String> {
    let paths = diff_pathspecs(&nested_paths(cwd, scopes));
    let authored = authored_paths(cwd, from, to).ok().flatten();
    // The patch itself starts where the turn started, as the TS checkpoint diff does.
    let turn_start = resolve_turn_start(cwd, from, to).unwrap_or_else(|_| from.to_owned());
    let from = turn_start.as_str();
    // Null keeps every changed file, as retainedFilePaths does when nothing was imported.
    let retained = authored
        .as_ref()
        .and_then(|authored| retained_diff_files(cwd, from, to, ignore, &paths, authored));
    let Some(retained) = retained else {
        let (diff, truncated) = patch_paths(cwd, from, to, ignore, cap, &paths)?;
        return Ok(if truncated {
            truncate_diff(&diff, cap)
        } else {
            diff
        });
    };
    if retained.is_empty() {
        return Ok(String::new());
    }
    let excluded: Vec<_> = paths
        .into_iter()
        .filter(|path| path.starts_with(":(exclude"))
        .collect();
    let mut result = String::new();
    let mut paths = Vec::new();
    let mut length = 0;
    for file in retained {
        let mut group = Vec::new();
        if let Some(previous) = file.previous {
            group.push(previous);
        }
        group.push(file.path);
        let size: usize = group
            .iter()
            .map(|path| path.encode_utf16().count() + 16)
            .sum();
        if !paths.is_empty() && length + size > 24_000 {
            let mut batch = std::mem::take(&mut paths);
            batch.extend(excluded.iter().cloned());
            let (piece, truncated) = patch_paths(
                cwd,
                from,
                to,
                ignore,
                cap.saturating_sub(result.len()),
                &batch,
            )?;
            result.push_str(&piece);
            if truncated {
                return Ok(truncate_diff(&result, cap));
            }
            length = 0;
        }
        length += size;
        paths.extend(
            group
                .into_iter()
                .map(|path| format!(":(top,literal){path}")),
        );
    }
    if !paths.is_empty() {
        paths.extend(excluded);
        let (piece, truncated) = patch_paths(
            cwd,
            from,
            to,
            ignore,
            cap.saturating_sub(result.len()),
            &paths,
        )?;
        result.push_str(&piece);
        if truncated {
            return Ok(truncate_diff(&result, cap));
        }
    }
    Ok(result)
}

fn relative_path(base: &Path, target: &Path) -> String {
    let mut base = base.components().peekable();
    let mut target = target.components().peekable();
    while base.peek().is_some() && base.peek() == target.peek() {
        base.next();
        target.next();
    }
    let mut relative = std::path::PathBuf::new();
    relative.extend(base.map(|_| ".."));
    relative.extend(target.map(|part| part.as_os_str()));
    relative.to_string_lossy().replace('\\', "/")
}

pub(crate) fn diff(state: &AppState, input: &Value, full: bool) -> Result<Value, String> {
    let id = required(input, "threadId")?;
    let from = if full {
        0
    } else {
        input["fromTurnCount"]
            .as_u64()
            .ok_or("Invalid fromTurnCount")?
    };
    let to = input["toTurnCount"].as_u64().ok_or("Invalid toTurnCount")?;
    if from > to {
        return Err("fromTurnCount must be less than or equal to toTurnCount".into());
    }
    let mut result = json!({"threadId":id, "fromTurnCount":from, "toTurnCount":to, "diff":""});
    if from == to {
        return Ok(result);
    }

    let operation = if full {
        "CheckpointDiffQuery.getFullThreadDiff"
    } else {
        "CheckpointDiffQuery.getTurnDiff"
    };
    let projection = state.db.thread_projection(id).ok_or_else(|| {
        format!("Checkpoint invariant violation in {operation}: Thread '{id}' not found.")
    })?;
    let all_scopes = list(&projection, "checkpointScopes");
    let scopes = all_scopes;
    let checkpoints = list(&projection, "checkpoints");
    let runs = list(&projection, "runs");
    let turns: Vec<_> = checkpoints
        .iter()
        .filter(|checkpoint| {
            matches!(checkpoint["status"].as_str(), Some("ready" | "missing"))
                && !checkpoint["runId"].is_null()
                && runs.iter().any(|run| {
                    run["id"] == checkpoint["runId"]
                        && matches!(
                            run["status"].as_str(),
                            Some("completed" | "interrupted" | "cancelled")
                        )
                })
        })
        .collect();
    let max_turn = turns
        .iter()
        .filter_map(|checkpoint| checkpoint["appRunOrdinal"].as_u64())
        .max()
        .unwrap_or(0);
    if to > max_turn {
        return Err(format!(
            "Checkpoint unavailable for thread {id} turn {to}: Turn diff range exceeds current turn count: requested {to}, current {max_turn}."
        ));
    }
    let end = turns
        .iter()
        .find(|checkpoint| checkpoint["appRunOrdinal"] == to)
        .ok_or_else(|| {
            format!(
                "Checkpoint unavailable for thread {id} turn {to}: Checkpoint ref is unavailable for turn {to}."
            )
        })?;
    let scope = scopes
        .iter()
        .find(|scope| scope["id"] == end["scopeId"])
        .ok_or_else(|| {
            let diff = if full { "full thread diff" } else { "turn diff" };
            format!(
                "Checkpoint invariant violation in {operation}: Workspace path missing for thread '{id}' when computing {diff}."
            )
        })?;
    let cwd = Path::new(required(scope, "cwd")?);
    let ignore = input["ignoreWhitespace"].as_bool().unwrap_or(true);
    let mut remaining = PATCH_LIMIT;
    // A folder that became a repository after the range still belongs to the thread's patch,
    // so only scopes recorded by the end of the range are left to their own scope.
    let nested_scopes: Vec<Value> = scopes
        .iter()
        .filter(|candidate| {
            candidate["id"] == scope["id"]
                || (candidate["repositoryPath"].is_string()
                    && checkpoints.iter().any(|checkpoint| {
                        checkpoint["scopeId"] == candidate["id"]
                            && !checkpoint["runId"].is_null()
                            && checkpoint["ordinalWithinScope"]
                                .as_u64()
                                .is_some_and(|ordinal| ordinal <= to)
                    }))
        })
        .cloned()
        .collect();
    let scopes = nested_scopes.as_slice();
    if end["status"] == "ready" {
        let start = if from == 0 {
            let root = all_scopes
                .iter()
                .find(|scope| scope["kind"] == "root_run")
                .ok_or_else(|| {
                    format!(
                        "Checkpoint unavailable for thread {id} turn {from}: Checkpoint ref is unavailable for turn {from}."
                    )
                })?;
            reference(required(root, "id")?, 0)
        } else {
            let parent = (from + 1 == to)
                .then(|| {
                    checkpoints.iter().find(|checkpoint| {
                        checkpoint["scopeId"] == end["scopeId"]
                            && checkpoint["status"] == "ready"
                            && checkpoint["ordinalWithinScope"]
                                .as_u64()
                                .and_then(|ord| ord.checked_add(1))
                                == end["ordinalWithinScope"].as_u64()
                    })
                })
                .flatten();
            let start = parent
                .or_else(|| {
                    turns.iter().copied().find(|checkpoint| {
                        checkpoint["appRunOrdinal"] == from && checkpoint["status"] == "ready"
                    })
                })
                .ok_or_else(|| {
                    format!(
                        "Checkpoint unavailable for thread {id} turn {from}: Checkpoint ref is unavailable for turn {from}."
                    )
                })?;
            required(start, "ref")?.to_owned()
        };
        let diff = review_patch(
            cwd,
            &start,
            required(end, "ref")?,
            ignore,
            remaining,
            scopes,
        )?;
        remaining = remaining.saturating_sub(diff.len());
        result["diff"] = json!(diff);
    }
    let mut repos = Vec::new();
    let mut has_repos = false;
    has_repos = all_scopes
        .iter()
        .any(|scope| scope["repositoryPath"].is_string());
    for repository in all_scopes
        .iter()
        .filter(|scope| scope["repositoryPath"].is_string())
    {
        let mut range: Vec<_> = checkpoints
            .iter()
            .filter(|checkpoint| {
                checkpoint["scopeId"] == repository["id"]
                    && checkpoint["status"] == "ready"
                    && checkpoint["ordinalWithinScope"]
                        .as_u64()
                        .is_some_and(|ordinal| (from..=to).contains(&ordinal))
            })
            .collect();
        range.sort_by_key(|checkpoint| checkpoint["ordinalWithinScope"].as_u64());
        let Some(first) = range.first().copied() else {
            continue;
        };
        let Some(last) = range
            .iter()
            .rev()
            .find(|entry| !entry["runId"].is_null())
            .copied()
        else {
            continue;
        };
        if first["id"] == last["id"] {
            continue;
        }
        let repo = Path::new(required(repository, "cwd")?);
        if let Ok(diff) = review_patch(
            repo,
            required(first, "ref")?,
            required(last, "ref")?,
            ignore,
            remaining,
            scopes,
        ) {
            if diff.is_empty() {
                continue;
            }
            remaining = remaining.saturating_sub(diff.len());
            repos.push(json!({
                "name":repository["label"].as_str().or_else(|| repo.file_name().and_then(|name| name.to_str())).unwrap_or("Repository"),
                "repositoryPath": repository["repositoryPath"], "relativePath":relative_path(cwd, repo), "diff":diff,
            }));
        }
    }
    if has_repos {
        result["repositories"] = json!(repos);
    }
    Ok(result)
}

fn git_text(mut command: Command) -> Result<String, String> {
    let output = command.output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("Git rejected the checkpoint operation".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

struct ScratchIndex(std::path::PathBuf);

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl ScratchIndex {
    fn git(&self, cwd: &Path) -> Command {
        let mut command = git(cwd);
        command.env("GIT_INDEX_FILE", &self.0);
        command
    }
}

fn indexed_tree_excluding(
    cwd: &Path,
    working_dir: &Path,
    excluded: &[String],
) -> Result<(ScratchIndex, String), String> {
    std::fs::create_dir_all(working_dir).map_err(|error| error.to_string())?;
    let index = ScratchIndex(working_dir.join(format!("index-{}", uuid::Uuid::new_v4())));
    let mut read = index.git(cwd);
    read.args(["read-tree", "HEAD"]);
    if git_text(read).is_err() {
        let mut empty = index.git(cwd);
        empty.args(["read-tree", "--empty"]);
        git_text(empty)?;
    }
    let mut add = index.git(cwd);
    add.args(["add", "-A", "--"]).args(pathspecs(excluded));
    git_text(add)?;
    let mut write = index.git(cwd);
    write.arg("write-tree");
    let tree = git_text(write)?;
    Ok((index, tree))
}

#[cfg(test)]
fn indexed_tree(cwd: &Path, working_dir: &Path) -> Result<(ScratchIndex, String), String> {
    indexed_tree_excluding(cwd, working_dir, &[])
}

fn checkpoint_commit(cwd: &Path, tree: &str) -> Result<String, String> {
    let mut commit = git(cwd);
    commit
        .env("GIT_AUTHOR_NAME", "T3 Code")
        .env("GIT_AUTHOR_EMAIL", "checkpoint@localhost")
        .env("GIT_COMMITTER_NAME", "T3 Code")
        .env("GIT_COMMITTER_EMAIL", "checkpoint@localhost")
        .args(["commit-tree", tree, "-m", "T3 Code checkpoint"]);
    let mut head = git(cwd);
    head.args(["rev-parse", "--verify", "HEAD"]);
    if let Ok(head) = git_text(head) {
        commit.args(["-p", &head]);
    }
    git_text(commit)
}

fn repository_scopes(state: &AppState, thread: &Value, root: &Value, time: &str) -> Vec<Value> {
    let Some(project) = thread["projectId"]
        .as_str()
        .and_then(|id| state.db.project(id))
    else {
        return Vec::new();
    };
    let root_dir = Path::new(root["cwd"].as_str().unwrap_or_default())
        .canonicalize()
        .ok();
    let mut used = HashSet::new();
    list(&project,"trackedFolders").iter().filter_map(|folder| {
        let repository = folder["path"].as_str()?;
        let path = thread["rs3TrackedWorktrees"][repository].as_str().unwrap_or(repository);
        let cwd = Path::new(path).canonicalize().ok()?;
        if root_dir.as_ref() == Some(&cwd) || !used.insert(cwd.clone()) { return None; }
        let mut top = git(&cwd);
        top.args(["rev-parse","--show-toplevel"]);
        if Path::new(&git_text(top).ok()?).canonicalize().ok()? != cwd { return None; }
        let id = format!("{}:repository:{:x}",root["id"].as_str()?,Sha256::digest(repository.as_bytes()));
        Some(json!({
            "id":id,"threadId":thread["id"],"runId":root["runId"],"nodeId":root["nodeId"],
            "parentScopeId":root["id"],"providerThreadId":null,"kind":"manual","ordinalWithinParent":0,
            "advancesAppRunCount":false,"cwd":cwd,"repositoryPath":repository,
            "label":folder["name"].as_str().unwrap_or(repository),"createdAt":time,
        }))
    }).collect()
}

pub(crate) fn capture(
    state: &AppState,
    thread: &str,
    run: &str,
    before: bool,
) -> Result<(), String> {
    use rusqlite::params;
    let projection = state
        .db
        .thread_projection(thread)
        .ok_or("Thread not found")?;
    let run = list(&projection, "runs")
        .iter()
        .find(|row| row["id"] == run)
        .ok_or("Run not found")?;
    let ordinal = run["ordinal"]
        .as_u64()
        .ok_or("Run ordinal is unavailable")?;

    let node = required(run, "rootNodeId")?;
    let time = crate::threads::now();
    let cwd = crate::threads::thread_cwd(state, &projection["thread"]);
    let root = json!({
        "id":format!("checkpoint-scope:rs3:{thread}"), "threadId":thread,"runId":run["id"],"nodeId":node,
        "parentScopeId":null,"providerThreadId":null,"kind":"root_run","ordinalWithinParent":0,
        "advancesAppRunCount":true,"cwd":cwd,"createdAt":time,
    });
    let _capture = state.turns.checkpoints.lock().unwrap();
    let mut scopes = vec![root];
    scopes.extend(repository_scopes(
        state,
        &projection["thread"],
        &scopes[0],
        &time,
    ));
    let checkpoints = list(&projection, "checkpoints");
    let mut captures = Vec::new();
    for scope in &scopes {
        let scope_id = required(scope, "id")?;
        let is_root = scope["kind"] == "root_run";
        let point = if before {
            ordinal.saturating_sub(1)
        } else {
            ordinal
        };
        if before
            && checkpoints
                .iter()
                .any(|entry| entry["scopeId"] == scope_id && entry["ordinalWithinScope"] == point)
        {
            continue;
        }
        let ref_name = reference(scope_id, point);
        let cwd = Path::new(required(scope, "cwd")?);
        let status = if projection["thread"]["lineage"]["sideChat"] == true {
            "missing"
        } else if cwd.is_dir()
            && git(cwd)
                .args(["rev-parse", "--show-toplevel"])
                .output()
                .is_ok_and(|output| output.status.success())
        {
            let (_, tree) = indexed_tree_excluding(
                cwd,
                &state.t3_home.join("checkpoint-indexes"),
                &nested_paths(cwd, &scopes),
            )?;
            let commit = checkpoint_commit(cwd, &tree)?;
            let mut update = git(cwd);
            update.args(["update-ref", &ref_name, &commit]);
            git_text(update)?;
            "ready"
        } else {
            "missing"
        };
        let prior = checkpoints
            .iter()
            .filter(|entry| {
                entry["scopeId"] == scope_id
                    && entry["ordinalWithinScope"]
                        .as_u64()
                        .is_some_and(|ordinal| ordinal < point)
            })
            .max_by_key(|entry| entry["ordinalWithinScope"].as_u64());
        let mut files = Vec::new();
        if status == "ready" {
            if let Some(old) = prior.filter(|entry| entry["status"] == "ready") {
                let previous = required(old, "ref")?;
                let retained = authored_paths(cwd, previous, &ref_name).ok().flatten();
                let mut numstat = git(cwd);
                numstat
                    .args([
                        "diff",
                        "--numstat",
                        "-z",
                        "--no-renames",
                        "--end-of-options",
                        previous,
                        &ref_name,
                        "--",
                    ])
                    .args(diff_pathspecs(&nested_paths(cwd, &scopes)));
                if let Ok(bytes) = git_bytes(numstat) {
                    for row in String::from_utf8_lossy(&bytes).split_terminator('\0') {
                        let fields: Vec<_> = row.splitn(3, '\t').collect();
                        if let [additions, deletions, path] = fields.as_slice() {
                            if retained
                                .as_ref()
                                .is_some_and(|paths| !paths.contains(*path))
                            {
                                continue;
                            }
                            files.push(json!({"path":path,"kind":"modified",
                                "additions":additions.parse::<u64>().unwrap_or(0),
                                "deletions":deletions.parse::<u64>().unwrap_or(0)}));
                        }
                    }
                }
            }
        }
        let id = format!("checkpoint:rs3:{scope_id}:{point}");
        let record = json!({
            "id":id,"scopeId":scope_id,"threadId":thread,"runId":(!before).then_some(&run["id"]),
            "nodeId":node,"parentCheckpointId":prior.and_then(|entry| entry["id"].as_str()),
            "ordinalWithinScope":point,"appRunOrdinal":(!before && is_root).then_some(ordinal),
            "ref":ref_name,"status":status,"files":files,"capturedAt":time,
        });
        captures.push((scope, record));
    }
    if captures.is_empty() {
        return Ok(());
    }
    let mut conn = state.db.conn.lock().unwrap();
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    for (scope, record) in captures {
        let scope_id = scope["id"].as_str();
        let scope_created = tx.execute(
            "INSERT OR IGNORE INTO orchestration_v2_projection_checkpoint_scopes
              (scope_id,thread_id,run_id,node_id,parent_scope_id,kind,ordinal_within_parent,advances_app_run_count,created_at,payload_json)
             VALUES (?1,?2,?3,?4,?5,?6,0,?7,?8,?9)",
            params![scope_id,thread,run["id"].as_str(),node,scope["parentScopeId"].as_str(),scope["kind"].as_str(),
                scope["advancesAppRunCount"].as_bool(),time,scope.to_string()],
        ).map_err(|error| error.to_string())?;
        if scope_created == 1 {
            crate::db::Database::append_thread_event(
                &tx,
                thread,
                "checkpoint-scope.created",
                "",
                &time,
                scope,
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "INSERT INTO orchestration_v2_projection_checkpoints
              (checkpoint_id,thread_id,scope_id,run_id,node_id,parent_checkpoint_id,ordinal_within_scope,app_run_ordinal,status,captured_at,payload_json)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(checkpoint_id) DO UPDATE SET status=excluded.status,captured_at=excluded.captured_at,payload_json=excluded.payload_json",
            params![record["id"].as_str(),thread,scope_id,record["runId"].as_str(),node,record["parentCheckpointId"].as_str(),
                record["ordinalWithinScope"].as_u64(),record["appRunOrdinal"].as_u64(),record["status"].as_str(),time,record.to_string()],
        ).map_err(|error| error.to_string())?;
        crate::db::Database::append_thread_event(
            &tx,
            thread,
            "checkpoint.captured",
            "",
            &time,
            &record,
        )
        .map_err(|e| e.to_string())?;
        if !before && scope["kind"] == "root_run" {
            tx.execute(
                "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.checkpointId',?2) WHERE run_id=?1",
                params![run["id"].as_str(),record["id"].as_str()],
            ).map_err(|error| error.to_string())?;
        }
    }
    tx.commit().map_err(|error| error.to_string())
}

struct Restore {
    cwd: std::path::PathBuf,
    working_dir: std::path::PathBuf,
    expected: String,
    target: String,
    excluded: Vec<String>,
}

impl Restore {
    fn apply(&self, expected: &str, source: &str) -> Result<(), String> {
        let (index, current) =
            indexed_tree_excluding(&self.cwd, &self.working_dir, &self.excluded)?;
        if current != expected {
            return Err("Workspace changed since the latest checkpoint".into());
        }
        let mut restore = index.git(&self.cwd);
        restore
            .args(["restore", "--worktree", &format!("--source={source}"), "--"])
            .args(pathspecs(&self.excluded));
        git_text(restore)?;
        Ok(())
    }

    fn forward(&self) -> Result<(), String> {
        self.apply(&self.expected, &self.target)
    }

    fn reverse(&self) -> Result<(), String> {
        self.apply(&self.target, &self.expected)
    }
}

fn checkpoint_tree(cwd: &Path, checkpoint: &Value) -> Result<String, String> {
    let reference = required(checkpoint, "ref")?;
    if !reference.starts_with("refs/t3/") {
        return Err("Invalid checkpoint reference".into());
    }
    let mut git = git(cwd);
    git.args(["rev-parse", "--verify", "--end-of-options"])
        .arg(format!("{reference}^{{tree}}"));
    git_text(git)
}

fn restoration_plan(
    state: &AppState,
    projection: &Value,
    root: &Value,
    point: &Value,
    ordinal: u64,
) -> Result<Vec<Restore>, String> {
    let scopes = list(projection, "checkpointScopes");
    let checkpoints = list(projection, "checkpoints");
    let working_dir = state.t3_home.join("checkpoint-indexes");
    let mut plan = Vec::new();
    for scope in scopes {
        let root_scope = scope["id"] == root["id"];
        if !root_scope && !scope["repositoryPath"].is_string() {
            continue;
        }
        let entries = || {
            checkpoints
                .iter()
                .filter(|entry| entry["scopeId"] == scope["id"] && entry["status"] == "ready")
        };
        let target = if root_scope {
            (point["status"] == "ready").then_some(point)
        } else {
            entries()
                .filter(|entry| {
                    entry["ordinalWithinScope"]
                        .as_u64()
                        .is_some_and(|count| count >= ordinal)
                })
                .min_by_key(|entry| entry["ordinalWithinScope"].as_u64())
        };
        let Some(target) = target else {
            continue;
        };
        let latest = entries()
            .max_by_key(|entry| entry["ordinalWithinScope"].as_u64())
            .ok_or("Latest checkpoint is unavailable")?;
        if target["id"] == latest["id"] {
            continue;
        }
        let cwd = Path::new(required(scope, "cwd")?);
        let expected = checkpoint_tree(cwd, latest)?;
        let target = checkpoint_tree(cwd, target)?;
        let excluded = nested_paths(cwd, scopes);
        let (_, current) = indexed_tree_excluding(cwd, &working_dir, &excluded)?;
        if current != expected {
            return Err("Workspace changed since the latest checkpoint".into());
        }
        plan.push(Restore {
            cwd: cwd.to_owned(),
            working_dir: working_dir.clone(),
            expected,
            target,
            excluded,
        });
    }
    Ok(plan)
}

pub(crate) fn rollback(state: &AppState, cmd: &Value) -> Result<i64, String> {
    use crate::orchestration_commands::{lookup_receipt, receipt};
    use rusqlite::params;
    let thread = required(cmd, "threadId")?;
    let command = required(cmd, "commandId")?;
    let id = required(cmd, "checkpointId")?;
    let scope_id = required(cmd, "scopeId")?;
    if let Some(seq) = lookup_receipt(
        &state.db.conn.lock().unwrap(),
        command,
        "checkpoint.rollback",
        thread,
    )? {
        return Ok(seq);
    }
    let projection = state
        .db
        .thread_projection(thread)
        .ok_or("Thread not found")?;
    let runs = list(&projection, "runs");
    if runs.iter().any(|run| {
        matches!(
            run["status"].as_str(),
            Some("preparing" | "queued" | "starting" | "running" | "waiting")
        )
    }) {
        return Err("Stop the thread and clear its queue before rolling back".into());
    }
    let checkpoint = list(&projection, "checkpoints")
        .iter()
        .find(|entry| entry["id"] == id && entry["scopeId"] == scope_id)
        .ok_or("Checkpoint not found")?;
    let scope = list(&projection, "checkpointScopes")
        .iter()
        .find(|entry| entry["id"] == scope_id)
        .ok_or("Checkpoint scope not found")?;
    if scope["kind"] != "root_run" {
        return Err("Checkpoint is outside the root turn scope".into());
    }
    let ordinal = checkpoint["appRunOrdinal"].as_u64().unwrap_or(0);

    let instance = projection["thread"]["providerInstanceId"]
        .as_str()
        .unwrap_or_default();
    let driver = crate::orchestration::provider_driver(state, instance);
    let native = state.db.native_thread_id(thread).filter(|native| {
        matches!(driver, Some("codex" | "cursor" | "opencode" | "pi"))
            && runs
                .iter()
                .any(|run| run["rs3NativeThreadId"] == native.as_str())
    });
    for run in runs.iter().filter(|run| {
        run["ordinal"].as_u64().is_some_and(|count| count > ordinal)
            && run["status"] != "rolled_back"
            && !run["startedAt"].is_null()
    }) {
        if run["rs3NativeThreadId"].is_null() && run["providerThreadId"].is_null() {
            continue;
        }
        if native
            .as_deref()
            .is_none_or(|id| run["rs3NativeThreadId"] != id)
            || run["rs3NativeTurnId"].is_null()
        {
            return Err(
                "The provider conversation cannot be rolled back to this checkpoint".into(),
            );
        }
    }
    let known_removed: Vec<_> = runs
        .iter()
        .filter(|run| {
            run["ordinal"].as_u64().is_some_and(|count| count > ordinal)
                && run["status"] != "rolled_back"
                && native
                    .as_deref()
                    .is_some_and(|id| run["rs3NativeThreadId"] == id)
        })
        .filter_map(|run| run["rs3NativeTurnId"].as_str().map(str::to_owned))
        .collect();
    let kept = runs
        .iter()
        .rev()
        .filter(|run| {
            run["ordinal"]
                .as_u64()
                .is_some_and(|count| count <= ordinal)
                && native
                    .as_deref()
                    .is_some_and(|id| run["rs3NativeThreadId"] == id)
        })
        .find_map(|run| run["rs3NativeTurnId"].as_str());
    let time = crate::threads::now();
    let native_cwd = native
        .as_ref()
        .map(|_| crate::threads::thread_cwd(state, &projection["thread"]));
    let cursor_key = if driver == Some("cursor") && !known_removed.is_empty() {
        let config = crate::providers::instance_config(state, instance, "cursor");
        crate::providers::cursor_api_key(state, &config)
    } else {
        None
    };
    let _workspace = state.turns.checkpoints.lock().unwrap();
    let mut conn = state.db.conn.lock().unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    if let Some(seq) = lookup_receipt(&tx, command, "checkpoint.rollback", thread)? {
        return Ok(seq);
    }

    let mut restored: Vec<&Restore> = Vec::new();
    let plan = if cmd["restoreFiles"] != false {
        if !matches!(checkpoint["status"].as_str(), Some("ready" | "missing")) {
            return Err("Checkpoint files are unavailable".into());
        }
        restoration_plan(state, &projection, scope, checkpoint, ordinal)?
    } else {
        Vec::new()
    };

    tx.execute(
        "UPDATE orchestration_v2_projection_runs SET status='rolled_back',
            payload_json=json_set(payload_json,'$.status','rolled_back') WHERE thread_id=?1 AND ordinal>?2",
        params![thread,ordinal],
    ).map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id=?3,updated_at=?2,
           payload_json=json_set(payload_json,'$.activeProviderThreadId',NULL,'$.updatedAt',?2) WHERE thread_id=?1",
        params![thread,time,native.as_ref().map(|id|format!("rs3-native:{id}"))],
    ).map_err(|error| error.to_string())?;
    tx.execute(
        "UPDATE orchestration_v2_projection_checkpoints SET status='stale',
          payload_json=json_set(payload_json,'$.status','stale')
          WHERE thread_id=?1 AND ordinal_within_scope>?2",
        params![thread, ordinal],
    )
    .map_err(|error| error.to_string())?;
    for run in runs
        .iter()
        .filter(|run| run["ordinal"].as_u64().is_some_and(|count| count > ordinal))
    {
        let mut record = run.clone();
        record["status"] = json!("rolled_back");
        crate::db::Database::append_thread_event(
            &tx,
            thread,
            "run.updated",
            command,
            &time,
            &record,
        )
        .map_err(|error| error.to_string())?;
    }
    let mut thread_record = projection["thread"].clone();
    thread_record["activeProviderThreadId"] = Value::Null;
    thread_record["updatedAt"] = json!(time);
    let seq = crate::db::Database::append_thread_event(
        &tx,
        thread,
        "thread.metadata-updated",
        command,
        &time,
        &thread_record,
    )
    .map_err(|error| error.to_string())?;
    receipt(&tx, command, "checkpoint.rollback", thread, &time, seq)?;

    for repo in &plan {
        if let Err(error) = repo.forward() {
            for completed in restored.into_iter().rev() {
                let _ = completed.reverse();
            }
            return Err(error);
        }
        restored.push(repo);
    }

    if let (Some(native), Some(first_removed)) = (&native, known_removed.first()) {
        let result = tokio::runtime::Handle::try_current()
            .map_err(|error| error.to_string())
            .and_then(|runtime| {
                let cwd = native_cwd.as_deref().unwrap_or_default();
                if driver == Some("pi") {
                    let cfg = crate::providers::instance_config(state, instance,"pi");
                    runtime.block_on(crate::providers::rewind_pi(&cfg.binary("pi"),cwd,native,first_removed))
                        .map(Some)
                } else if driver == Some("opencode") {
                    let cfg = crate::providers::instance_config(state, instance,"opencode");
                    runtime.block_on(crate::providers::rewind_opencode(&cfg,cwd,native,first_removed))
                } else if driver == Some("cursor") {
                    runtime.block_on(crate::providers::rewind_cursor(cwd,thread,instance,cursor_key,native,kept))
                } else {
                    runtime.block_on(crate::codex_session::rewind(cwd,native,kept,&known_removed))
                        .map(|_| None)
                }
            })
            .and_then(|fork| {
                if let Some(fork) = fork {
                    tx.execute("UPDATE orchestration_v2_projection_threads SET active_provider_thread_id=?2 WHERE thread_id=?1",
                        params![thread,format!("rs3-native:{fork}")]).map_err(|error|error.to_string())?;
                    tx.execute(
                        "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.rs3NativeThreadId',?4)
                         WHERE thread_id=?1 AND ordinal<=?2 AND json_extract(payload_json,'$.rs3NativeThreadId')=?3",
                        params![thread,ordinal,native,fork],
                    ).map_err(|error|error.to_string())?;
                }
                Ok(())
            });
        if let Err(error) = result {
            for completed in restored.into_iter().rev() {
                let _ = completed.reverse();
            }
            return Err(error);
        }
    }
    if let Err(error) = tx.commit() {
        for completed in restored.into_iter().rev() {
            let _ = completed.reverse();
        }
        return Err(error.to_string());
    }
    Ok(seq)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_snapshots_without_replacing_the_users_index() {
        let cwd = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("checkpoint-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let mut init = git(&cwd);
        init.args(["init", "-q"]);
        git_text(init).unwrap();
        git_text({
            let mut command = git(&cwd);
            command.args(["config", "core.autocrlf", "false"]);
            command
        })
        .unwrap();
        std::fs::write(cwd.join("example.txt"), "before\n").unwrap();
        let (_, before) = indexed_tree(&cwd, &cwd.join(".git").join("rs3-indexes")).unwrap();
        std::fs::write(cwd.join("example.txt"), "after\n").unwrap();
        let (_, after) = indexed_tree(&cwd, &cwd.join(".git").join("rs3-indexes")).unwrap();
        let patch_text = patch(&cwd, &before, &after, true, 1000).unwrap();
        assert!(patch_text.contains("-before\n") && patch_text.contains("+after\n"));
        let small = patch(&cwd, &before, &after, false, 32).unwrap();
        assert!(!small.is_empty());
        assert!(truncate_diff(&small, 32).ends_with(TRUNCATED));
        assert!(patch(&cwd, "refs/nonexistent/t3-checkpoint", &after, true, 1000).is_err());
        let mut status = git(&cwd);
        status.args(["status", "--short"]);
        assert_eq!(git_text(status).unwrap(), "?? example.txt");
        let restore = Restore {
            cwd: cwd.clone(),
            working_dir: cwd.join(".git").join("rs3-indexes"),
            expected: after,
            target: before,
            excluded: vec![],
        };
        restore.forward().unwrap();
        assert_eq!(
            std::fs::read_to_string(cwd.join("example.txt")).unwrap(),
            "before\n"
        );
        assert!(restore.forward().is_err());
        restore.reverse().unwrap();
        assert_eq!(
            std::fs::read_to_string(cwd.join("example.txt")).unwrap(),
            "after\n"
        );
        std::fs::remove_dir_all(cwd).unwrap();
    }
}
