//! Palette field scoring for older settled threads, adapted from Ferrum's
//! thread search (MIT, Copyright (c) 2026 ttulttul, Portions Copyright (c) 2026 T3 Tools Inc.).
#![allow(dead_code)]
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

static SYMBOL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{So}").unwrap());

fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.chars()
        .map(|c| {
            let folded = c
                .to_string()
                .nfkd()
                .filter(|c| !is_combining_mark(*c))
                .flat_map(char::to_lowercase)
                .map(|x| match x {
                    'ς' => 'σ',
                    '‘' | '’' => '\'',
                    _ => x,
                })
                .collect::<String>();
            if folded.encode_utf16().count() == 1 && c.len_utf16() == 1 {
                folded
            } else {
                c.to_lowercase().collect()
            }
        })
        .collect()
}
fn cjk(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30ff}'|'\u{3400}'..='\u{4dbf}'|'\u{4e00}'..='\u{9fff}'|'\u{f900}'..='\u{faff}')
}
fn starts(text: &[char], i: usize) -> bool {
    let c = text[i];
    let prev = i.checked_sub(1).map(|n| text[n]).unwrap_or('\0');
    let before = i.checked_sub(2).map(|n| text[n]).unwrap_or('\0');
    let next = text.get(i + 1).copied().unwrap_or('\0');
    (!c.is_alphanumeric() && !SYMBOL.is_match(c.encode_utf8(&mut [0; 4])))
        || (!(matches!(prev, '\'' | '’') && before.is_alphanumeric())
            && (!prev.is_alphanumeric()
                || prev.is_lowercase() && c.is_uppercase()
                || prev.is_uppercase() && c.is_uppercase() && next.is_lowercase()
                || prev.is_numeric() != c.is_numeric()
                || cjk(c)))
}

struct Field {
    chars: Vec<char>,
    starts: Vec<bool>,
    weight: f64,
    context: bool,
}
impl Field {
    fn new(s: &str, weight: f64, context: bool) -> Self {
        let original = s.chars().collect::<Vec<_>>();
        Self {
            chars: fold(s).chars().collect(),
            starts: (0..original.len())
                .map(|i| starts(&original, i) && original[i].is_alphanumeric())
                .collect(),
            weight,
            context,
        }
    }
    fn word_end(&self, i: usize) -> usize {
        let mut end = i + 1;
        while end < self.chars.len() && self.chars[end].is_alphanumeric() && !self.starts[end] {
            end += 1
        }
        end
    }
    fn token(&self, t: &[char], primary: bool, typos: bool) -> f64 {
        if t.is_empty() {
            return 0.;
        }
        let mut best: f64 = 0.;
        let s = &self.chars;
        for (i, part) in s.windows(t.len()).enumerate().filter(|(_, p)| *p == t) {
            let end = i + part.len();
            if self.starts[i] || !t[0].is_alphanumeric() {
                if end == s.len() || self.starts[end] || !s[end].is_alphanumeric() {
                    return 1.;
                }
                let run = s[end..].iter().take_while(|c| c.is_alphanumeric()).count() + t.len();
                best = best.max(0.7 + 0.2 * t.len() as f64 / run as f64);
            } else if primary && t.len() >= 4 {
                best = best.max(0.3);
            }
        }
        if best > 0.3 {
            return best;
        }
        for i in (0..s.len()).filter(|i| self.starts[*i]) {
            if primary && s[i] == t[0] {
                let (mut at, mut rest, mut runs, mut long) = (i, t, 0, true);
                while !rest.is_empty() && at < s.len() {
                    let end = self.word_end(at);
                    let word = &s[at..end];
                    if word.starts_with(rest) {
                        if runs > 0
                            && (word == rest
                                || rest.len() >= 3
                                || Some(i) == self.starts.iter().position(|b| *b)
                                || long)
                        {
                            return 0.6;
                        }
                        break;
                    }
                    let Some(tail) = rest.strip_prefix(word) else {
                        break;
                    };
                    long &= word.len() >= 3;
                    runs += 1;
                    rest = tail;
                    at = end;
                    while at < s.len() && !self.starts[at] {
                        at += 1
                    }
                }
            }
        }
        if !typos || t.len() < 3 || !t.iter().any(|c| c.is_alphabetic()) {
            return best;
        }
        for i in (0..s.len()).filter(|i| self.starts[*i]) {
            if s[i] != t[0] && !(t.len() > 3 && s[i] == t[1] && s.get(i + 1) == Some(&t[0])) {
                continue;
            }
            let run = s[i..].iter().take_while(|c| c.is_alphanumeric()).count();
            for len in [t.len(), t.len() + 1, t.len() - 1] {
                if len > run || len < t.len() && t.len() <= 4 {
                    continue;
                }
                let a = &s[i..i + len];
                let same = a.iter().zip(t).take_while(|(a, b)| a == b).count();
                let (a, b) = (&a[same..], &t[same..]);
                if (a.len() > 1 && b.len() > 1 && a[0] == b[1] && a[1] == b[0] && a[2..] == b[2..])
                    || (!(len == t.len() && t.len() <= 4)
                        && (a.get(1..) == Some(b)
                            || b.get(1..) == Some(a)
                            || a.get(1..) == b.get(1..)))
                {
                    return 0.45;
                }
            }
        }
        best
    }
}
static BRANCH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:t3code|t3)/(.+)|^t3-([0-9a-f]{8})$").unwrap());
static PR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:pr|pull request|pull)\s*(#?\d)").unwrap());
static FLAT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^| )t3-([0-9a-f]{1,8})( |$)").unwrap());
fn branch(s: &str) -> String {
    BRANCH.replace(s, "$1$2").into_owned()
}
impl Field {
    /// Where the words sit side by side as whole words, whatever whitespace is between them.
    fn whole_phrase(&self, words: &[Vec<char>]) -> Option<(usize, usize)> {
        let first = words.first()?;
        if first.is_empty() || self.chars.is_empty() {
            return None;
        }
        let own_boundary = !first[0].is_alphanumeric() && !SYMBOL.is_match(&first[0].to_string());
        for start in 0..self.chars.len() {
            if self.chars[start] != first[0] || (!self.starts[start] && !own_boundary) {
                continue;
            }
            let mut end = start;
            let mut ok = true;
            for (index, word) in words.iter().enumerate() {
                if index > 0 {
                    let separator = end;
                    while end < self.chars.len() && self.chars[end].is_whitespace() {
                        end += 1;
                    }
                    if end == separator {
                        ok = false;
                        break;
                    }
                }
                if end + word.len() > self.chars.len()
                    || self.chars[end..end + word.len()] != word[..]
                {
                    ok = false;
                    break;
                }
                end += word.len();
            }
            if !ok {
                continue;
            }
            let ends_word =
                end >= self.chars.len() || self.starts[end] || !self.chars[end].is_alphanumeric();
            if ends_word {
                return Some((start, end));
            }
        }
        None
    }
}

struct Subject {
    id: String,
    project: String,
    title: String,
    fields: Vec<Field>,
    refs: Vec<String>,
    boost: f64,
    pick: i64,
    exact: bool,
    usage: f64,
    pull_requests: Vec<(String, Vec<String>)>,
    issues: Vec<Issue>,
}

struct Issue {
    display_key: String,
    scope: String,
    url: String,
}
struct Rank {
    linked: bool,
    strong: bool,
    class: i32,
    whole: bool,
    score: f64,
}
impl Subject {
    fn rank(
        &self,
        query: &str,
        field_query: &str,
        typos: bool,
        phrase: Option<&str>,
    ) -> Option<Rank> {
        let linked = self.linked_item(phrase.unwrap_or(query));
        if let Some(phrase) = phrase {
            return self.rank_exact(phrase, linked);
        }
        let words = field_query.split_whitespace().collect::<Vec<_>>();
        let filler = |w: &str| {
            matches!(
                w,
                "a" | "an" | "and" | "for" | "in" | "of" | "on" | "the" | "to" | "with"
            )
        };
        let optional = words.iter().any(|w| !filler(w));
        let (mut total, mut count, mut whole, mut strong, mut primary) =
            (0., 0, optional, true, false);
        let mut explains = vec![true; self.fields.len()];
        let mut after_context = explains.clone();
        for word in &words {
            let t = word.chars().collect::<Vec<_>>();
            let mut best: f64 = 0.;
            let mut at_start = false;
            let mut matched = Vec::new();
            for (i, f) in self.fields.iter().enumerate() {
                let score = f.token(&t, i == 0, typos);
                primary |= i == 0 && score > 0.;
                best = best.max(score * f.weight);
                at_start |= !f.context && score >= 0.7;
                matched.push(score > 0.);
            }
            if best == 0. {
                if optional && filler(word) {
                    continue;
                }
                count = 0;
                break;
            }
            if !filler(word) {
                whole &= word.encode_utf16().count() >= 3 && best >= 1.;
            }
            let context = self
                .fields
                .iter()
                .zip(&matched)
                .any(|(f, b)| f.context && *b);
            for (i, b) in matched.into_iter().enumerate() {
                if !filler(word) || !optional {
                    explains[i] &= b;
                    after_context[i] &= context || b;
                }
            }
            strong &= at_start;
            total += best;
            count += 1;
        }
        let quality = if linked {
            whole = true;
            strong = true;
            1.5
        } else if count > 0 {
            if !primary
                && words.len() > 1
                && !explains.contains(&true)
                && !after_context.contains(&true)
            {
                return None;
            }
            let title = self.fields[0].chars.iter().collect::<String>();
            total / count as f64
                + if title == field_query {
                    0.5
                } else if words.len() > 1 && title.contains(field_query) {
                    0.25
                } else {
                    0.
                }
        } else {
            let digit = query.chars().any(char::is_numeric);
            let found = query.encode_utf16().count() >= 8
                && self.refs.iter().any(|r| {
                    let r = r.to_lowercase();
                    if !digit {
                        return r.starts_with(query);
                    }
                    let uncut = |s: &str| !s.chars().next().is_some_and(char::is_numeric);
                    r.find(query).is_some_and(|i| uncut(&r[i + query.len()..]))
                        || query.strip_prefix(&r).is_some_and(uncut)
                });
            if !found {
                return None;
            }
            whole = false;
            strong = true;
            0.6
        };
        Some(Rank {
            linked,
            strong,
            whole,
            class: if quality >= 1.5 {
                3
            } else if quality >= 0.7 {
                2
            } else if quality >= 0.4 {
                1
            } else {
                0
            },
            score: quality * self.boost,
        })
    }
}
impl Subject {
    /// An exact query: one field must hold its words together as typed, as whole words.
    fn rank_exact(&self, phrase: &str, linked: bool) -> Option<Rank> {
        let words = phrase
            .split(' ')
            .filter(|word| !word.is_empty())
            .map(|word| word.chars().collect::<Vec<_>>())
            .collect::<Vec<_>>();
        if words.is_empty() && !linked {
            return None;
        }
        let mut best: f64 = 0.;
        let mut primary = None;
        if !words.is_empty() {
            for (position, field) in self.fields.iter().enumerate() {
                let Some(range) = field.whole_phrase(&words) else {
                    continue;
                };
                best = best.max(field.weight);
                if position == 0 {
                    primary = Some(range);
                }
            }
        }
        let (quality, whole, strong) = if linked {
            (1.5, true, true)
        } else if best > 0. {
            let title_len = self.fields[0].chars.len();
            let whole_name = primary == Some((0, title_len));
            let bonus = if whole_name {
                0.5
            } else if primary.is_some() && words.len() > 1 {
                0.25
            } else {
                0.
            };
            (best + bonus, best >= 1., true)
        } else {
            let digit = phrase.chars().any(char::is_numeric);
            let found = phrase.encode_utf16().count() >= 8
                && self.refs.iter().any(|r| {
                    let r = r.to_lowercase();
                    if !digit {
                        return r.starts_with(phrase);
                    }
                    let uncut = |s: &str| !s.chars().next().is_some_and(char::is_numeric);
                    r.find(phrase)
                        .is_some_and(|i| uncut(&r[i + phrase.len()..]))
                        || phrase.strip_prefix(&r).is_some_and(uncut)
                });
            if !found {
                return None;
            }
            (0.6, false, true)
        };
        Some(Rank {
            linked,
            strong,
            whole,
            class: if quality >= 1.5 {
                3
            } else if quality >= 0.7 {
                2
            } else if quality >= 0.4 {
                1
            } else {
                0
            },
            score: quality * self.boost,
        })
    }

    /// Whether the whole query names a pull request or issue this thread is linked to.
    fn linked_item(&self, query: &str) -> bool {
        if self.pull_requests.is_empty() && self.issues.is_empty() {
            return false;
        }
        let query = query.trim();
        let number = LINKED_NUMBER.captures(query);
        let names = |key: &str, kind: &str, references: &[String]| {
            if let Some(number) = &number {
                let asked = number
                    .get(1)
                    .map(|k| if k.as_str() == "issue" { "issue" } else { "pr" });
                number[2] == *key && asked.unwrap_or(kind) == kind
            } else if LINKED_KEY.is_match(query) {
                kind == "issue" && query == key
            } else if LINKED_SCOPED.is_match(query)
                && !(LINK_SHAPE.is_match(query) && HAS_ITEM_ROUTE.is_match(query))
            {
                references.iter().any(|r| r.to_lowercase() == query)
            } else if LINK_SHAPE.is_match(query) {
                let link = canonical_link(query);
                references.iter().any(|r| canonical_link(r) == link)
            } else {
                false
            }
        };
        self.pull_requests
            .iter()
            .any(|(number, references)| names(number, "pr", references))
            || self.issues.iter().any(|issue| {
                let key = issue
                    .display_key
                    .to_lowercase()
                    .trim_start_matches('#')
                    .to_owned();
                let mut references = vec![issue.url.clone()];
                if issue.display_key.starts_with('#') {
                    references.push(format!("{}{}", issue.scope, issue.display_key));
                }
                names(&key, "issue", &references)
            })
    }
}

static LINKED_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:(pr|pull request|pull|issue)\s*)?#?\s*(\d+)$").unwrap());
static LINKED_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_]*-\d+$").unwrap());
static LINKED_SCOPED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\w.-]+(?:/[\w.-]+)+#\d+$").unwrap());
static LINK_SHAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:https?://[^\s/]+|[^\s/]+\.[^\s/]+)/\S+$").unwrap());
const ITEM_ROUTE: &str =
    r"/(?:pulls?|pull-requests|issues?|merge_requests)/(?:\d+|[a-z][a-z0-9_]*-\d+)(?:[/?#]|$)";
static HAS_ITEM_ROUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(ITEM_ROUTE).unwrap());
static THROUGH_LAST_ITEM_ROUTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^.*{ITEM_ROUTE}")).unwrap());

/// A link without its scheme and anything past the item.
fn canonical_link(link: &str) -> String {
    let bare = link.to_lowercase();
    let bare = bare
        .strip_prefix("https://")
        .or_else(|| bare.strip_prefix("http://"))
        .unwrap_or(&bare);
    let bare = bare.split(['?', '#']).next().unwrap_or_default();
    let bare = bare.trim_end_matches('/');
    match THROUGH_LAST_ITEM_ROUTE.find(bare) {
        Some(found) => found.as_str().trim_end_matches(['/', '?', '#']).to_owned(),
        None => bare.to_owned(),
    }
}

/// A thread the palette scores, with its project title and latest user message time.
pub(crate) struct Candidate<'a> {
    pub thread: &'a Value,
    pub project_title: &'a str,
    pub latest_user_message_at: Option<String>,
    pub has_user_role_message: bool,
}

fn epoch_ms(value: Option<&str>) -> Option<i64> {
    let value = value?;
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// Palette picks: the latest pick within 21 days whose query is this one, or a longer one it starts.
fn active_pick(opens: &Value, query: &str, now: i64) -> (i64, bool) {
    let query: String = query
        .trim_matches('"')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .chars()
        .take(32)
        .collect();
    let query = query.trim();
    let mut best = (false, 0);
    for pick in opens["picks"].as_array().into_iter().flatten() {
        let at = pick["at"].as_i64().unwrap_or_default();
        let stored = pick["query"].as_str().unwrap_or_default();
        if now.saturating_sub(at) <= 21 * 86_400_000
            && (stored == query || query.encode_utf16().count() >= 3 && stored.starts_with(query))
        {
            best = best.max((stored == query, at));
        }
    }
    (best.1, best.0)
}

fn decay(age: i64) -> f64 {
    2f64.powf(-(age.max(0) as f64) / (14.0 * 86_400_000.0))
}

fn subjects(
    candidates: &[Candidate],
    normalized: &str,
    environment_label: Option<&str>,
    now: i64,
    picks: bool,
) -> Vec<Subject> {
    let mut subjects = Vec::new();
    for candidate in candidates {
        let t = candidate.thread;
        let id = t["id"].as_str().unwrap_or_default().to_owned();
        let mut fields = vec![Field::new(
            t["title"].as_str().unwrap_or_default(),
            1.,
            false,
        )];
        let mut refs = vec![id.clone()];
        let mut pull_requests = Vec::new();
        let mut add_pr = |pr: &Value, title: Option<&str>, extra: Option<&str>| {
            if let Some(n) = pr["number"].as_u64() {
                fields.push(Field::new(&format!("#{n}"), 1., false));
                if let Some(s) = title {
                    fields.push(Field::new(s, 0.5, false));
                }
                let mut references = Vec::new();
                if let Some(repo) = pr["repository"].as_str() {
                    references.push(format!("{repo}#{n}"));
                }
                if let Some(url) = pr["url"].as_str() {
                    references.push(url.to_owned());
                }
                references.extend(extra.map(str::to_owned));
                refs.extend(references.iter().cloned());
                pull_requests.push((n.to_string(), references));
            }
        };
        let branch_pr = &t["branchPullRequest"];
        let host = |url: &Value| {
            url.as_str()
                .and_then(|url| url::Url::parse(url).ok())
                .and_then(|url| url.host_str().map(str::to_owned))
        };
        if let Some(prs) = t["pullRequests"].as_array().filter(|prs| !prs.is_empty()) {
            let branch_link = branch_pr["number"].as_u64().and_then(|_| {
                let branch_host = host(&branch_pr["url"])?;
                prs.iter().find(|link| {
                    link["number"] == branch_pr["number"]
                        && link["repository"].as_str().map(str::to_lowercase)
                            == branch_pr["repository"].as_str().map(str::to_lowercase)
                        && host(&link["url"]) == Some(branch_host.clone())
                })
            });
            if branch_link.is_none() {
                add_pr(branch_pr, None, None);
            }
            let mut newest = prs
                .iter()
                .filter(|p| p["source"] != "stack-dismissed")
                .collect::<Vec<_>>();
            newest.sort_by_key(|p| {
                std::cmp::Reverse(
                    p["snapshot"]["updatedAt"]
                        .as_str()
                        .or(p["linkedAt"].as_str())
                        .unwrap_or_default(),
                )
            });
            for (i, p) in newest.into_iter().enumerate() {
                let is_branch = branch_link.is_some_and(|link| std::ptr::eq(link, p));
                let extra = branch_pr["url"]
                    .as_str()
                    .filter(|_| is_branch && p["url"] != branch_pr["url"]);
                add_pr(p, p["snapshot"]["title"].as_str().filter(|_| i < 3), extra);
            }
        } else {
            add_pr(branch_pr, None, None);
            add_pr(&t["linkedPullRequest"], None, None);
        }
        let issues = t["issues"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|issue| Issue {
                display_key: issue["displayKey"].as_str().unwrap_or_default().to_owned(),
                scope: issue["scope"].as_str().unwrap_or_default().to_owned(),
                url: issue["url"].as_str().unwrap_or_default().to_owned(),
            })
            .collect::<Vec<_>>();
        if let Some(s) = t["branch"].as_str() {
            fields.push(Field::new(&branch(s), 0.6, false));
        }
        fields.push(Field::new(candidate.project_title, 0.25, true));
        if let Some(s) = environment_label {
            fields.push(Field::new(s, 0.25, true));
        }
        let opens = &t["opens"];
        let latest = candidate.latest_user_message_at.as_deref();
        let untouched = latest.is_none()
            && opens.is_null()
            && (t["createdBy"].as_str().is_some_and(|by| by != "user")
                || candidate.has_user_role_message);
        let activity = epoch_ms(latest).or_else(|| epoch_ms(t["createdAt"].as_str()));
        let boost = if untouched {
            0.65
        } else {
            let recency = activity.map(|at| decay(now - at)).unwrap_or(0.0);
            let opened = opens["score"].as_f64().unwrap_or(0.0)
                * decay(
                    now - epoch_ms(opens["scoredAt"].as_str())
                        .or_else(|| opens["openedAt"].as_i64())
                        .unwrap_or(now),
                );
            // Every older settled thread is settled.
            let lifecycle = if !t["pinnedAt"].is_null() { 0.15 } else { 0.0 } - 0.15;
            (1.0 + recency + 0.5 * (1.0 + opened).log2() + lifecycle).min(2.5)
        };
        let (pick, exact) = active_pick(opens, normalized, now);
        let usage = if untouched {
            0.65
        } else {
            let recency = activity.map(|at| decay(now - at)).unwrap_or(0.0);
            let opened = opens["score"].as_f64().unwrap_or(0.0)
                * decay(
                    now - epoch_ms(opens["scoredAt"].as_str())
                        .or_else(|| opens["openedAt"].as_i64())
                        .unwrap_or(now),
                );
            1.0 + recency
                + 0.5 * (1.0 + opened).log2()
                + if !t["pinnedAt"].is_null() { 0.15 } else { 0.0 }
                - 0.15
        };
        subjects.push(Subject {
            id,
            project: t["projectId"].as_str().unwrap_or_default().to_owned(),
            title: t["title"].as_str().unwrap_or_default().to_owned(),
            fields,
            refs,
            boost,
            pick: if picks { pick } else { 0 },
            exact: picks && exact,
            usage,
            pull_requests,
            issues,
        });
    }
    subjects
}

/// Thread ids matching the query by title, branch, pull request, project or environment, best first.
pub(crate) fn rank_titles(
    candidates: &[Candidate],
    query: &str,
    environment_label: Option<&str>,
    now: i64,
    picks: bool,
) -> Vec<String> {
    let normalized = fold_search_query(query);
    let subjects = subjects(candidates, &normalized, environment_label, now, picks);
    ranked(&subjects, &normalized)
        .into_iter()
        .map(|s| s.id.clone())
        .collect()
}

fn is_double_quote(c: char) -> bool {
    matches!(c, '"' | '\u{201c}' | '\u{201d}')
}

/// Folded query; an exact query keeps straight double quotes around its words.
fn fold_search_query(query: &str) -> String {
    let trimmed = query.trim();
    let chars = trimmed.chars().collect::<Vec<_>>();
    let exact = trimmed.encode_utf16().count() > 2
        && is_double_quote(chars[0])
        && is_double_quote(chars[chars.len() - 1]);
    let unwrapped = trimmed.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '\u{60}' | '\u{201c}' | '\u{201d}' | '\u{2018}' | '\u{2019}'
            )
    });
    let words = fold(unwrapped)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !words.is_empty() && exact {
        format!("\"{words}\"")
    } else {
        words
    }
}

fn exact_phrase(normalized: &str) -> Option<&str> {
    (normalized.encode_utf16().count() > 2
        && normalized.starts_with('"')
        && normalized.ends_with('"'))
    .then(|| &normalized[1..normalized.len() - 1])
}

fn ranked<'a>(subjects: &'a [Subject], normalized: &str) -> Vec<&'a Subject> {
    let phrase = exact_phrase(normalized);
    let base = phrase.unwrap_or(normalized);
    let stripped = branch(PR.replace(base, "$1").trim_start_matches('#').trim_start())
        .trim_start_matches('#')
        .to_owned();
    let field_query = FLAT.replace_all(&stripped, " $1$2").trim().to_owned();
    let rank = |typos| {
        subjects
            .iter()
            .filter_map(|s| s.rank(base, &field_query, typos, phrase).map(|r| (s, r)))
            .collect::<Vec<_>>()
    };
    let mut ranked = rank(false);
    if !ranked.iter().any(|(_, r)| r.strong) {
        ranked = rank(true);
    }
    ranked.sort_by(|(a, x), (b, y)| {
        let key = |s: &Subject, r: &Rank| {
            (
                r.linked,
                r.class.min(2),
                if s.exact { s.pick } else { 0 },
                r.class,
                s.pick,
                r.whole,
            )
        };
        key(b, y)
            .cmp(&key(a, x))
            .then(y.score.total_cmp(&x.score))
            .then(b.usage.total_cmp(&a.usage))
    });
    ranked.into_iter().map(|(s, _)| s).collect()
}
