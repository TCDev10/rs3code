//! Usage summary from provider transcripts and LiteLLM rate refresh.

use crate::auth::{iso, now_ms};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const CONTRACT_VERSION: u64 = 6;
const LITELLM_RATES_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";

pub struct UsageState {
    rates: Mutex<RateCache>,
}

struct RateCache {
    status: String,
    fetched_at: Option<String>,
    models: HashMap<String, ModelRate>,
}

#[derive(Clone)]
struct ModelRate {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

impl UsageState {
    pub fn new() -> Self {
        Self {
            rates: Mutex::new(RateCache {
                status: "unavailable".into(),
                fetched_at: None,
                models: HashMap::new(),
            }),
        }
    }

    pub fn refresh_rates(&self) -> Value {
        match fetch_rates() {
            Ok(models) => {
                let known = models.len();
                let fetched = iso(now_ms());
                *self.rates.lock().unwrap() = RateCache {
                    status: "fresh".into(),
                    fetched_at: Some(fetched.clone()),
                    models,
                };
                json!({
                    "status": "fresh",
                    "source": LITELLM_RATES_URL,
                    "fetchedAt": fetched,
                    "knownModels": known,
                })
            }
            Err(_) => {
                let cache = self.rates.lock().unwrap();
                json!({
                    "status": if cache.models.is_empty() { "unavailable" } else { "cached" },
                    "source": LITELLM_RATES_URL,
                    "fetchedAt": cache.fetched_at,
                    "knownModels": cache.models.len(),
                })
            }
        }
    }

    pub fn summary(&self, input: &Value, settings: &Value) -> Result<Value, String> {
        let since = input.get("sinceDay").and_then(Value::as_str).unwrap_or("");
        let until = input.get("untilDay").and_then(Value::as_str).unwrap_or("");
        let tz = input.get("timeZone").and_then(Value::as_str).unwrap_or("");
        if !is_day(since) || !is_day(until) || tz.is_empty() {
            return Err("invalidWindow".into());
        }
        if self.rates.lock().unwrap().models.is_empty() {
            let _ = self.refresh_rates();
        }
        let started = now_ms();
        let rates = self.rates.lock().unwrap();
        let mut buckets = Vec::new();
        let mut sources = Vec::new();
        let (allowed, access_requests) = usage_instances(settings);
        for source in allowed {
            let scan = scan_source(&source, since, until, &rates.models);
            sources.push(scan.source);
            buckets.extend(scan.buckets);
        }
        apply_model_filter(&mut buckets, input.get("modelFilter"));
        let pricing = json!({
            "status": rates.status,
            "source": LITELLM_RATES_URL,
            "fetchedAt": rates.fetched_at,
            "knownModels": rates.models.len(),
        });
        drop(rates);
        let revision = format!("{:x}", buckets.len() as u64 ^ started as u64);
        if input.get("ifRevision").and_then(Value::as_str) == Some(revision.as_str()) {
            return Ok(json!({
                "contractVersion": CONTRACT_VERSION,
                "readAt": iso(now_ms()),
                "timeZone": tz,
                "sinceDay": since,
                "untilDay": until,
                "buckets": [],
                "sources": sources,
                "pricing": pricing,
                "scanDurationMs": (now_ms() - started).max(0) as u64,
                "accessRequests": access_requests,
                "revision": revision,
                "notModified": true,
            }));
        }
        Ok(json!({
            "contractVersion": CONTRACT_VERSION,
            "readAt": iso(now_ms()),
            "timeZone": tz,
            "sinceDay": since,
            "untilDay": until,
            "buckets": buckets,
            "sources": sources,
            "pricing": pricing,
            "scanDurationMs": (now_ms() - started).max(0) as u64,
            "accessRequests": access_requests,
            "revision": revision,
        }))
    }
}

fn is_day(value: &str) -> bool {
    value.len() == 10 && value.as_bytes()[4] == b'-' && value.as_bytes()[7] == b'-'
}

struct SourceScan {
    source: Value,
    buckets: Vec<Value>,
}

struct UsageSource {
    provider: &'static str,
    home: PathBuf,
    dir: PathBuf,
}

fn home_dir() -> PathBuf {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

const USAGE_DRIVERS: [&str; 8] = [
    "claude",
    "codex",
    "pi",
    "opencode",
    "muse",
    "antigravity",
    "cursor",
    "grok",
];

fn usage_instances(settings: &Value) -> (Vec<UsageSource>, Vec<Value>) {
    let home = home_dir();
    let instances = settings.get("providerInstances").and_then(Value::as_object);
    let mut allowed = Vec::new();
    let mut requests = Vec::new();
    for driver in USAGE_DRIVERS {
        let mut seen_default = false;
        if let Some(map) = instances {
            for (id, instance) in map {
                if instance.get("driver").and_then(Value::as_str) != Some(driver) {
                    continue;
                }
                if id == driver {
                    seen_default = true;
                }
                if instance.get("enabled").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                let source = source_for_driver(driver, &home);
                match instance.get("usageAccess").and_then(Value::as_str) {
                    Some("allowed") => allowed.push(source),
                    Some(_) => {}
                    None => requests.push(access_request(id, driver, &source)),
                }
            }
        }
        if !seen_default && driver != "grok" {
            let source = source_for_driver(driver, &home);
            requests.push(access_request(driver, driver, &source));
        }
    }
    (allowed, requests)
}

fn access_request(instance_id: &str, driver: &str, source: &UsageSource) -> Value {
    let paths = if source.dir.exists() {
        json!([source.dir.to_string_lossy()])
    } else {
        json!([])
    };
    json!({
        "instanceId": instance_id,
        "driver": driver,
        "provider": source.provider,
        "paths": paths,
    })
}

fn source_for_driver(driver: &str, home: &Path) -> UsageSource {
    match driver {
        "claude" => {
            let claude = std::env::var("CLAUDE_CONFIG_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"));
            UsageSource {
                provider: "claude",
                home: claude.clone(),
                dir: claude.join("projects"),
            }
        }
        "codex" => {
            let codex = std::env::var("CODEX_HOME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex"));
            UsageSource {
                provider: "codex",
                home: codex.clone(),
                dir: codex.join("sessions"),
            }
        }
        "grok" => UsageSource {
            provider: "grok",
            home: home.join(".grok"),
            dir: home.join(".grok").join("sessions"),
        },
        "cursor" => UsageSource {
            provider: "cursor",
            home: home.join(".cursor"),
            dir: home.join(".cursor"),
        },
        "pi" => UsageSource {
            provider: "pi",
            home: home.join(".pi"),
            dir: home.join(".pi"),
        },
        "opencode" => UsageSource {
            provider: "opencode",
            home: home.join(".opencode"),
            dir: home.join(".opencode"),
        },
        "muse" => UsageSource {
            provider: "muse",
            home: home.join(".muse"),
            dir: home.join(".muse"),
        },
        _ => UsageSource {
            provider: "antigravity",
            home: home.join(".antigravity"),
            dir: home.join(".antigravity"),
        },
    }
}

fn scan_source(
    source: &UsageSource,
    since: &str,
    until: &str,
    rates: &HashMap<String, ModelRate>,
) -> SourceScan {
    let fingerprint = json!({
        "hostId": hostname(),
        "provider": source.provider,
        "resolvedHomePath": source.home.to_string_lossy(),
        "volumeId": volume_id(&source.dir),
    });
    if !source.dir.exists() {
        return SourceScan {
            source: json!({
                "fingerprint": fingerprint,
                "status": "missing",
                "scannedFiles": 0,
                "skippedFiles": 0,
                "malformedRecords": 0,
                "distinctSessions": 0,
                "message": null,
            }),
            buckets: Vec::new(),
        };
    }
    let mut files = Vec::new();
    collect_jsonl(&source.dir, &mut files);
    let mut scanned = 0u64;
    let mut skipped = 0u64;
    let mut malformed = 0u64;
    let mut sessions = HashSet::new();
    let mut acc: HashMap<(String, String), BucketAcc> = HashMap::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            skipped += 1;
            continue;
        };
        scanned += 1;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(parsed) = serde_json::from_str::<Value>(line) else {
                malformed += 1;
                continue;
            };
            let Some(record) = usage_record(&parsed) else {
                continue;
            };
            if record.day.as_str() < since || record.day.as_str() > until {
                continue;
            }
            sessions.insert(record.session.clone());
            let key = (record.day.clone(), record.model.clone());
            let entry = acc
                .entry(key)
                .or_insert_with(|| BucketAcc::new(record.day.clone(), record.model.clone()));
            entry.add(&record, rates);
        }
    }
    SourceScan {
        source: json!({
            "fingerprint": fingerprint,
            "status": "ok",
            "scannedFiles": scanned,
            "skippedFiles": skipped,
            "malformedRecords": malformed,
            "distinctSessions": sessions.len(),
            "message": null,
        }),
        buckets: acc
            .into_values()
            .map(|b| b.into_json(source.provider))
            .collect(),
    }
}

struct UsageRec {
    day: String,
    model: String,
    session: String,
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
}

struct BucketAcc {
    day: String,
    model: String,
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
    cost: f64,
    savings: f64,
    records: u64,
    unpriced: u64,
    sessions: HashSet<String>,
}

impl BucketAcc {
    fn new(day: String, model: String) -> Self {
        Self {
            day,
            model,
            input: 0,
            cached: 0,
            cache_write: 0,
            output: 0,
            reasoning: 0,
            cost: 0.0,
            savings: 0.0,
            records: 0,
            unpriced: 0,
            sessions: HashSet::new(),
        }
    }

    fn add(&mut self, rec: &UsageRec, rates: &HashMap<String, ModelRate>) {
        self.input += rec.input;
        self.cached += rec.cached;
        self.cache_write += rec.cache_write;
        self.output += rec.output;
        self.reasoning += rec.reasoning;
        self.records += 1;
        self.sessions.insert(rec.session.clone());
        if let Some(rate) = rates
            .get(&rec.model)
            .or_else(|| rates.get(&rec.model.to_lowercase()))
        {
            self.cost += rec.input as f64 * rate.input
                + rec.cached as f64 * rate.cache_read
                + rec.cache_write as f64 * rate.cache_write
                + rec.output as f64 * rate.output;
            self.savings += rec.cached as f64 * (rate.input - rate.cache_read).max(0.0);
        } else {
            self.unpriced += 1;
        }
    }

    fn into_json(self, provider: &str) -> Value {
        json!({
            "day": self.day,
            "provider": provider,
            "model": self.model,
            "totals": {
                "uncachedInputTokens": self.input,
                "cachedInputTokens": self.cached,
                "cacheCreationTokens": self.cache_write,
                "outputTokens": self.output,
                "reasoningTokens": self.reasoning,
            },
            "costUsd": self.cost,
            "cacheSavingsUsd": self.savings,
            "costSource": if self.unpriced == self.records { "unpriced" } else { "modelPriced" },
            "records": self.records,
            "unpricedRecords": self.unpriced,
            "unpricedTokens": 0,
            "sessions": self.sessions.len(),
        })
    }
}

fn usage_record(parsed: &Value) -> Option<UsageRec> {
    let usage = parsed
        .get("usage")
        .or_else(|| parsed.pointer("/message/usage"))
        .or_else(|| parsed.get("tokenUsage"))
        .or_else(|| parsed.pointer("/payload/usage"))?;
    let input = num(
        usage,
        &[
            "input_tokens",
            "inputTokens",
            "prompt_tokens",
            "uncachedInputTokens",
        ],
    );
    let cached = num(
        usage,
        &[
            "cache_read_input_tokens",
            "cachedInputTokens",
            "cacheReadTokens",
        ],
    );
    let cache_write = num(
        usage,
        &[
            "cache_creation_input_tokens",
            "cacheCreationTokens",
            "cacheWriteTokens",
        ],
    );
    let output = num(
        usage,
        &["output_tokens", "outputTokens", "completion_tokens"],
    );
    let reasoning = num(usage, &["reasoning_tokens", "reasoningTokens"]);
    if input + cached + cache_write + output + reasoning == 0 {
        return None;
    }
    let ts = parsed
        .get("timestamp")
        .or_else(|| parsed.get("createdAt"))
        .or_else(|| parsed.get("time"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let day = if ts.len() >= 10 {
        ts[..10].to_string()
    } else {
        return None;
    };
    let model = parsed
        .get("model")
        .or_else(|| parsed.pointer("/message/model"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let session = parsed
        .get("sessionId")
        .or_else(|| parsed.get("session_id"))
        .and_then(Value::as_str)
        .unwrap_or("session")
        .to_string();
    Some(UsageRec {
        day,
        model,
        session,
        input,
        cached,
        cache_write,
        output,
        reasoning,
    })
}

fn num(value: &Value, keys: &[&str]) -> u64 {
    for key in keys {
        if let Some(n) = value.get(*key).and_then(Value::as_u64) {
            return n;
        }
        if let Some(n) = value.get(*key).and_then(Value::as_f64) {
            return n.max(0.0) as u64;
        }
    }
    0
}

fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for dirent in read.flatten() {
        let path = dirent.path();
        if path.is_dir() {
            collect_jsonl(&path, out);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("jsonl" | "json" | "ndjson")
        ) {
            out.push(path);
        }
    }
}

fn apply_model_filter(buckets: &mut Vec<Value>, filter: Option<&Value>) {
    let Some(filter) = filter else { return };
    if let Some(include) = filter.get("include").and_then(Value::as_array) {
        buckets.retain(|b| include.iter().any(|sel| selector_matches(sel, b)));
    }
    if let Some(exclude) = filter.get("exclude").and_then(Value::as_array) {
        buckets.retain(|b| !exclude.iter().any(|sel| selector_matches(sel, b)));
    }
}

fn selector_matches(sel: &Value, bucket: &Value) -> bool {
    let model_ok = sel.get("model") == bucket.get("model");
    let provider_ok = sel
        .get("provider")
        .map(|p| p == bucket.get("provider").unwrap_or(&Value::Null))
        .unwrap_or(true);
    model_ok && provider_ok
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "rs3code".into())
}

fn volume_id(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn fetch_rates() -> Result<HashMap<String, ModelRate>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get(LITELLM_RATES_URL)
        .send()
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err("rates unavailable".into());
    }
    let doc: Value = response.json().map_err(|e| e.to_string())?;
    let mut models = HashMap::new();
    if let Some(obj) = doc.as_object() {
        for (name, entry) in obj {
            let input = entry
                .get("input_cost_per_token")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let output = entry
                .get("output_cost_per_token")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if input == 0.0 && output == 0.0 {
                continue;
            }
            models.insert(
                name.clone(),
                ModelRate {
                    input,
                    output,
                    cache_read: entry
                        .get("cache_read_input_token_cost")
                        .and_then(Value::as_f64)
                        .unwrap_or(input),
                    cache_write: entry
                        .get("cache_creation_input_token_cost")
                        .and_then(Value::as_f64)
                        .unwrap_or(input),
                },
            );
        }
    }
    if models.is_empty() {
        Err("empty rates".into())
    } else {
        Ok(models)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_window() {
        let usage = UsageState::new();
        assert!(usage
            .summary(
                &json!({ "sinceDay": "nope", "untilDay": "2026-01-01", "timeZone": "UTC" }),
                &json!({ "providerInstances": {} }),
            )
            .is_err());
    }

    #[test]
    fn summary_has_contract_fields() {
        let usage = UsageState::new();
        let summary = usage
            .summary(
                &json!({ "sinceDay": "2026-01-01", "untilDay": "2026-01-02", "timeZone": "UTC" }),
                &json!({ "providerInstances": {} }),
            )
            .unwrap();
        assert_eq!(summary["contractVersion"], 6);
        assert!(summary["accessRequests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["driver"] == "claude"));
        assert!(summary["sources"].as_array().unwrap().is_empty());
    }

    #[test]
    fn allowed_instances_are_scanned() {
        let usage = UsageState::new();
        let summary = usage
            .summary(
                &json!({ "sinceDay": "2026-01-01", "untilDay": "2026-01-02", "timeZone": "UTC" }),
                &json!({ "providerInstances": { "claude": { "driver": "claude", "usageAccess": "allowed" } } }),
            )
            .unwrap();
        assert!(summary["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["fingerprint"]["provider"] == "claude"));
        assert!(!summary["accessRequests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["instanceId"] == "claude"));
    }
}
