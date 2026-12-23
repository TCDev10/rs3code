use crate::orchestration::list;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

fn remove_if(row: &mut Map<String, Value>, key: &str, expected: &Value) {
    if row.get(key) == Some(expected) {
        row.remove(key);
    }
}

fn compact_thread(row: &mut Value) {
    let Some(row) = row.as_object_mut() else {
        return;
    };
    let items = row
        .get("itemCount")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let updated = row
        .get("settledAt")
        .filter(|value| value.is_string())
        .or_else(|| row.get("createdAt"))
        .cloned();
    let id = row.get("id").cloned().unwrap_or(Value::Null);
    let provider = row
        .get("modelSelection")
        .and_then(|value| value["instanceId"].as_str())
        .map(|value| json!(value));
    for field in [
        "branch",
        "worktreePath",
        "forkedFrom",
        "activeProviderThreadId",
        "latestRunId",
        "latestRunRequestedAt",
        "latestRunStartedAt",
        "latestRunCompletedAt",
        "activeRunId",
        "activityRunStartedAt",
        "activityRunStatus",
        "lastError",
        "lastErrorClass",
        "lastErrorCode",
        "usageLimitResetAt",
        "pendingRuntimeRequest",
        "latestVisibleMessage",
        "latestUserMessageAt",
        "latestUserAuthoredMessageAt",
        "goal",
        "archivedAt",
        "settledOverride",
        "settledAt",
        "unsettledAt",
        "snoozedUntil",
        "snoozedAt",
        "limitRecovery",
        "pinnedAt",
        "autoSettleDisabledAt",
        "pinOrderKey",
        "lastVisitedAt",
        "opens",
        "titleRegeneration",
        "lastTitleRegeneration",
        "deletedAt",
    ] {
        remove_if(row, field, &Value::Null);
    }
    for (field, default) in [
        ("createdBy", json!("user")),
        ("creationSource", json!("web")),
        ("runtimeMode", json!("full-access")),
        ("interactionMode", json!("default")),
        ("latestRunStopRequested", json!(false)),
        ("latestRunBackgroundWake", json!(false)),
        ("blockedOnThreadWait", json!(false)),
        ("status", json!("idle")),
        ("pendingGuestMessageCount", json!(0)),
        ("hasActionableProposedPlan", json!(false)),
        ("pendingBackgroundTasks", json!([])),
        ("providerInstanceHistory", json!([])),
        ("itemCount", json!(0)),
        ("visibleItemCount", json!(items)),
    ] {
        remove_if(row, field, &default);
    }
    if let Some(value) = updated {
        remove_if(row, "updatedAt", &value);
    }
    if let Some(value) = provider {
        remove_if(row, "providerInstanceId", &value);
    }
    if let Some(lineage) = row.get_mut("lineage").and_then(Value::as_object_mut) {
        remove_if(lineage, "parentThreadId", &Value::Null);
        remove_if(lineage, "relationshipToParent", &Value::Null);
        remove_if(lineage, "rootThreadId", &id);
        if lineage.is_empty() {
            row.remove("lineage");
        }
    }
}

fn compact_project(row: &mut Value) {
    let Some(row) = row.as_object_mut() else {
        return;
    };
    remove_if(row, "defaultModelSelection", &Value::Null);
    remove_if(row, "scripts", &json!([]));
    if let Some(created) = row.get("createdAt").cloned() {
        remove_if(row, "updatedAt", &created);
    }
}

fn visit_shell_ids(value: &mut Value, mut visit: impl FnMut(&mut Value)) {
    fn fields(row: &mut Value, keys: &[&str], visit: &mut impl FnMut(&mut Value)) {
        for key in keys {
            if let Some(value) = row.get_mut(key) {
                visit(value);
            }
        }
    }
    if let Some(projects) = value.get_mut("projects").and_then(Value::as_array_mut) {
        for row in projects {
            fields(row, &["id", "workspaceRoot"], &mut visit);
            if let Some(selection) = row.get_mut("defaultModelSelection") {
                fields(selection, &["instanceId", "model"], &mut visit);
            }
        }
    }
    for field in ["threads", "archivedThreads"] {
        if let Some(rows) = value.get_mut(field).and_then(Value::as_array_mut) {
            for row in rows {
                fields(
                    row,
                    &[
                        "id",
                        "projectId",
                        "providerInstanceId",
                        "branch",
                        "worktreePath",
                        "activeProviderThreadId",
                        "latestRunId",
                        "activeRunId",
                    ],
                    &mut visit,
                );
                if let Some(selection) = row.get_mut("modelSelection") {
                    fields(selection, &["instanceId", "model"], &mut visit);
                }
                if let Some(lineage) = row.get_mut("lineage") {
                    fields(lineage, &["parentThreadId", "rootThreadId"], &mut visit);
                }
                if let Some(history) = row
                    .get_mut("providerInstanceHistory")
                    .and_then(Value::as_array_mut)
                {
                    for id in history {
                        visit(id);
                    }
                }
            }
        }
    }
    if let Some(counts) = value
        .get_mut("olderSettled")
        .and_then(|row| row.get_mut("counts"))
        .and_then(Value::as_array_mut)
    {
        for row in counts {
            fields(row, &["projectId"], &mut visit);
        }
    }
    if let Some(counts) = value.get_mut("counts").and_then(Value::as_array_mut) {
        for row in counts {
            fields(row, &["projectId"], &mut visit);
        }
    }
}

pub(crate) fn shell(mut value: Value, compact: bool, use_ids: bool, arrays: &[&str]) -> Value {
    if compact {
        for field in ["threads", "archivedThreads", "projects"] {
            if let Some(rows) = value.get_mut(field).and_then(Value::as_array_mut) {
                for row in rows {
                    if field == "projects" {
                        compact_project(row);
                    } else {
                        compact_thread(row);
                    }
                }
            }
        }
        let object = value.as_object_mut().unwrap();
        for field in arrays {
            remove_if(object, field, &json!([]));
        }
        object.insert("compactShell".to_owned(), json!(true));
    }
    if use_ids {
        let mut counts = HashMap::<String, usize>::new();
        visit_shell_ids(&mut value, |value| {
            if let Some(id) = value.as_str().filter(|id| id.encode_utf16().count() >= 2) {
                *counts.entry(id.to_owned()).or_default() += 1;
            }
        });
        let mut table = Table::default();
        visit_shell_ids(&mut value, |value| {
            if value
                .as_str()
                .is_some_and(|id| counts.get(id).copied().unwrap_or_default() >= 2)
            {
                table.replace(value);
            }
        });
        if !table.ids.is_empty() {
            value["ids"] = json!(table.ids);
        }
    }
    value
}

#[derive(Default)]
struct Table {
    ids: Vec<Value>,
    positions: HashMap<Value, usize>,
}

impl Table {
    fn replace(&mut self, value: &mut Value) {
        if !value.is_string() && !value.is_number() {
            return;
        }
        let position = self.positions.entry(value.clone()).or_insert_with(|| {
            let index = self.ids.len();
            self.ids.push(value.clone());
            index
        });
        *value = json!(*position);
    }

    fn record(&mut self, row: &mut Value) {
        let Some(row) = row.as_object_mut() else {
            return;
        };
        for (key, value) in row {
            if key == "id" || key.ends_with("Id") {
                self.replace(value);
            } else if key.ends_with("Ids") {
                if let Some(values) = value.as_array_mut() {
                    for value in values {
                        self.replace(value);
                    }
                }
            } else if key == "item" {
                self.record(value);
            }
        }
    }
}

pub(crate) fn record_ids(mut result: Value, projection: bool) -> Value {
    let mut table = Table::default();
    let container = if projection {
        &mut result["projection"]
    } else {
        &mut result
    };
    if let Some(fields) = container.as_object_mut() {
        for value in fields.values_mut() {
            if let Some(rows) = value.as_array_mut() {
                for row in rows {
                    table.record(row);
                }
            } else {
                table.record(value);
            }
        }
    }
    result["ids"] = json!(table.ids);
    result
}

fn preview(row: &mut Value, field: &str, marker: &str, limit: usize) {
    if let Some(text) = row[field]
        .as_str()
        .filter(|text| text.encode_utf16().count() > limit)
    {
        let mut count = 0;
        let text: String = text
            .chars()
            .take_while(|character| {
                count += character.len_utf16();
                count <= limit
            })
            .collect();
        row[field] = json!(format!("{}\u{2026}", text.trim_end()));
        row[marker] = json!(true);
    }
}

fn omit(row: &mut Value, field: &str, marker: &str, value: Value) {
    row[field] = value;
    row[marker] = json!(true);
}

pub(crate) fn item_body(item: &mut Value, container: &Value, compact: bool, dedupe: bool) {
    if dedupe
        && matches!(
            item["type"].as_str(),
            Some("user_message" | "assistant_message")
        )
        && !item["text"].as_str().unwrap_or_default().is_empty()
        && list(container, "messages")
            .iter()
            .any(|message| message["id"] == item["messageId"] && message["text"] == item["text"])
    {
        omit(item, "text", "textOmitted", json!(""));
    }
    if compact
        && matches!(
            item["status"].as_str(),
            Some("completed" | "failed" | "cancelled" | "interrupted")
        )
    {
        match item["type"].as_str() {
            Some("reasoning")
                if item["streaming"] != true
                    && item["text"]
                        .as_str()
                        .is_some_and(|text| text.encode_utf16().count() > 240) =>
            {
                preview(item, "text", "textOmitted", 200);
            }
            Some("subagent") if item["status"] != "failed" => subagent_body(item),
            Some("checkpoint") if !list(item, "files").is_empty() => {
                let files = list(item, "files");
                if item["filesTotal"].is_null() {
                    let totals = json!({"count":files.len(),"additions":files.iter().filter_map(|file| file["additions"].as_u64()).sum::<u64>(),
                        "deletions":files.iter().filter_map(|file| file["deletions"].as_u64()).sum::<u64>()});
                    item["filesTotal"] = totals;
                }
                omit(item, "files", "filesOmitted", json!([]));
            }
            _ => {}
        }
    }
}

pub(crate) fn subagent_body(row: &mut Value) {
    if matches!(
        row["status"].as_str(),
        Some("completed" | "cancelled" | "interrupted")
    ) {
        preview(row, "prompt", "promptOmitted", 280);
        preview(row, "result", "resultOmitted", 320);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_id_table_preserves_repeated_shell_fields_and_nested_items() {
        let result = shell(
            json!({"threads":[{"id":"thread","projectId":"project","modelSelection":{"instanceId":"codex","model":"small"},
            "providerInstanceId":"codex","lineage":{"rootThreadId":"thread","parentThreadId":null,"relationshipToParent":null}}],
            "projects":[{"id":"project","scripts":[]}]}),
            true,
            true,
            &["projects", "threads"],
        );
        let project_id = result["projects"][0]["id"].as_u64().unwrap() as usize;
        assert_eq!(result["threads"][0]["projectId"], project_id);
        assert_eq!(result["ids"][project_id], "project");
        assert!(result["threads"][0]["lineage"].is_null());
        let history = record_ids(
            json!({"items":[{"sourceItemId":"item","item":{"id":"item","text":"item"}}]}),
            false,
        );
        assert_eq!(
            history["items"][0]["sourceItemId"],
            history["items"][0]["item"]["id"]
        );
        assert_eq!(history["items"][0]["item"]["text"], "item");
    }
}
