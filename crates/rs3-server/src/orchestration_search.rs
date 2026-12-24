use crate::orchestration::{list, required};
use crate::state::AppState;
use pulldown_cmark::{Event, Options, Parser, TagEnd};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};
use unicode_segmentation::UnicodeSegmentation;

fn fold_character(character: char) -> char {
    match character {
        '\u{3c2}' => '\u{3c3}',
        '\u{2018}' | '\u{2019}' => '\'',
        '\u{201c}' | '\u{201d}' => '"',
        _ => character,
    }
}

fn fold(text: &str, accents: bool) -> (String, Vec<usize>) {
    let mut result = String::new();
    let mut offsets = Vec::new();
    let mut whitespace = false;
    for (offset, point) in text.char_indices() {
        let c = fold_character(point);
        if c.is_whitespace() {
            if !whitespace {
                result.push(' ');
                offsets.push(offset);
            }
            whitespace = true;
        } else {
            whitespace = false;
            let lower = c.to_lowercase().collect::<String>();
            let normalized = if accents {
                lower
                    .nfd()
                    .filter(|point| !is_combining_mark(*point))
                    .collect::<String>()
            } else if c == '\u{130}' {
                "i".into()
            } else {
                lower
            };
            result.push_str(&normalized);
            offsets.extend(std::iter::repeat_n(offset, normalized.len()));
        }
    }
    offsets.push(text.len());
    (result, offsets)
}

/// Like fold, but keeps every whitespace character, so line breaks stay visible.
fn fold_keeping_whitespace(text: &str) -> (String, Vec<usize>) {
    let mut result = String::new();
    let mut offsets = Vec::new();
    for (offset, point) in text.char_indices() {
        let c = fold_character(point);
        if c.is_whitespace() {
            result.push(c);
            offsets.push(offset);
            continue;
        }
        let lower = c.to_lowercase().collect::<String>();
        let normalized = lower
            .nfd()
            .filter(|point| !is_combining_mark(*point))
            .collect::<String>();
        result.push_str(&normalized);
        offsets.extend(std::iter::repeat_n(offset, normalized.len()));
    }
    offsets.push(text.len());
    (result, offsets)
}

/// Where the Markdown headings outside fenced code end, as byte offsets in the text.
fn heading_line_ends(text: &str) -> Vec<usize> {
    let fence = |line: &str| -> Option<(char, usize)> {
        let trimmed = line.trim_start_matches(' ');
        if line.len() - trimmed.len() > 3 {
            return None;
        }
        let marker = trimmed
            .chars()
            .next()
            .filter(|c| *c == '\u{60}' || *c == '~')?;
        let length = trimmed.chars().take_while(|c| *c == marker).count();
        (length >= 3).then_some((marker, length))
    };
    let heading = |line: &str| {
        let trimmed = line.trim_start_matches(' ');
        if line.len() - trimmed.len() > 3 {
            return false;
        }
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        (1..=6).contains(&hashes)
            && trimmed[hashes..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
    };
    let mut ends = Vec::new();
    let mut open: Option<(char, usize)> = None;
    let mut start = 0;
    for line in text.split('\n') {
        let opener = fence(line);
        match open {
            Some((marker, length)) => {
                if opener.is_some_and(|(m, l)| m == marker && l >= length) {
                    open = None;
                }
            }
            None => {
                if opener.is_some() {
                    open = opener;
                } else if heading(line) {
                    ends.push(start + line.len());
                }
            }
        }
        start += line.len() + 1;
    }
    ends
}

fn blank_line(between: &str) -> bool {
    let mut newlines = 0;
    for c in between.chars() {
        if c == '\n' {
            newlines += 1;
            if newlines > 1 {
                return true;
            }
        } else if !matches!(c, ' ' | '\t' | '\r' | '\u{b}' | '\u{c}') && newlines == 1 {
            newlines = 0;
        }
    }
    false
}

fn markdown(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut block = String::new();
    let options = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    for event in Parser::new_ext(text, options) {
        match event {
            Event::Text(text)
            | Event::Code(text)
            | Event::InlineMath(text)
            | Event::DisplayMath(text) => block.push_str(&text),
            Event::SoftBreak | Event::HardBreak => block.push(' '),
            Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::Item
                | TagEnd::TableCell
                | TagEnd::CodeBlock,
            ) if !block.trim().is_empty() => {
                parts.push(std::mem::take(&mut block));
            }
            _ => {}
        }
    }
    if !block.trim().is_empty() {
        parts.push(block);
    }
    parts
}

fn skill_labels(text: &str, skills: &[Value]) -> String {
    let mut rendered = String::new();
    let mut offset = 0;
    while let Some(dollar) = text[offset..].find('$') {
        let start = offset + dollar;
        rendered.push_str(&text[offset..start]);
        let rest = &text[start + 1..];
        let end = rest
            .find(|point: char| !point.is_alphanumeric() && point != '-' && point != '_')
            .unwrap_or(rest.len());
        let slug = &rest[..end];
        if let Some(label) = skills
            .iter()
            .find(|skill| skill["name"] == slug)
            .and_then(|skill| {
                skill["displayName"]
                    .as_str()
                    .or_else(|| skill["name"].as_str())
            })
        {
            rendered.push_str(label);
        } else {
            rendered.push('$');
            rendered.push_str(slug);
        }
        offset = start + 1 + end;
    }
    rendered.push_str(&text[offset..]);
    rendered
}

struct Document {
    entry: Value,
    run: Value,
    segments: Vec<String>,
}

fn fold_points(text: &str, backwards: bool) -> Vec<char> {
    let mut points: Vec<_> = text
        .chars()
        .filter(|point| point.is_alphanumeric())
        .map(|point| point.to_lowercase().next().unwrap_or(point))
        .collect();
    if backwards {
        points.reverse();
    }
    points
}

fn shared_context(text: &str, nearby: &str, backwards: bool) -> usize {
    fold_points(text, backwards)
        .into_iter()
        .zip(fold_points(nearby, backwards))
        .take_while(|(a, b)| a == b)
        .count()
}

fn scan_document(
    document: &Document,
    query: &str,
    near: Option<&Value>,
    fallback: usize,
) -> (usize, usize) {
    let mut total = 0;
    let mut best = (0, fallback);
    for segment in &document.segments {
        let (text, offsets) = fold(segment, false);
        for (start, matched) in text.match_indices(query) {
            if let Some(near) = near {
                let left = offsets[start];
                let end = start + matched.len();
                let right = offsets[end];
                let score = shared_context(
                    &segment[..left],
                    near["before"].as_str().unwrap_or_default(),
                    true,
                ) + shared_context(
                    &segment[right..],
                    near["after"].as_str().unwrap_or_default(),
                    false,
                );
                if score > best.0 {
                    best = (score, total);
                }
            }
            total += 1;
        }
    }
    (total, best.1.min(total))
}

fn documents(state: &AppState, request: &Value) -> Result<(i64, Vec<Document>, String), String> {
    let thread = required(request, "threadId")?;
    let query = required(request, "query")?.trim();
    if query.encode_utf16().count() > 200 {
        return Err("Search query is too long".into());
    }
    let projection = state
        .db
        .thread_projection(thread)
        .ok_or("Thread not found")?;
    let sequence = state.db.max_sequence();
    let rows = list(&projection, "visibleTurnItems");
    let embedded_runs: HashSet<_> = rows
        .iter()
        .filter(|row| {
            row["item"]["type"] == "dynamic_tool"
                && row["item"]["status"] == "completed"
                && (row["item"].get("mcpApp").is_some() || row["item"].get("htmlRender").is_some())
        })
        .filter_map(|row| row["item"]["runId"].as_str())
        .collect();
    let folded_answers: HashSet<_> = rows
        .iter()
        .filter_map(|row| {
            let item = &row["item"];
            let id = (item["type"] == "user_input_request")
                .then(|| item["questionAnswer"]["requestId"].as_str())
                .flatten()?;
            Some((format!("async-answer:{id}"), item["runId"].as_str()))
        })
        .collect();
    let docs = rows
        .iter()
        .filter_map(|row| {
            let item = &row["item"];
            let (text, skills) = match item["type"].as_str()? {
                "user_message" => {
                    let id = item["messageId"].as_str()?;
                    if folded_answers.contains(&(id.to_owned(), item["runId"].as_str())) {
                        return None;
                    }
                    (item["text"].as_str()?, list(request, "skills"))
                }
                "assistant_message" => {
                    let text = item["text"].as_str()?;
                    if text.trim().is_empty() && item["streaming"] != true {
                        if item["runId"]
                            .as_str()
                            .is_some_and(|run| embedded_runs.contains(run))
                        {
                            return None;
                        }
                        ("(empty response)", list(request, "skills"))
                    } else {
                        (text, list(request, "skills"))
                    }
                }
                "proposed_plan" => (item["markdown"].as_str()?, &[] as &[Value]),
                _ => return None,
            };
            let mut segments = markdown(text);
            if item["type"] == "proposed_plan" && !text.trim_start().starts_with('#') {
                segments.insert(0, "Proposed plan".into());
            }
            if !skills.is_empty() {
                for part in &mut segments {
                    *part = skill_labels(part, skills);
                }
            }
            Some(Document {
                entry: item
                    .get("messageId")
                    .unwrap_or(&row["sourceItemId"])
                    .clone(),
                run: item["runId"].clone(),
                segments,
            })
        })
        .collect();
    Ok((sequence, docs, fold(query, false).0))
}

fn final_result(request: &Value, seq: i64, docs: &[Document], query: &str) -> Value {
    let mut entries = Vec::new();
    let mut total = 0usize;
    let mut start = 0usize;
    for doc in docs {
        let near = (doc.entry == request["start"]["entryId"])
            .then(|| request["start"].get("near"))
            .flatten();
        let fallback = request["start"]["occurrence"].as_u64().unwrap_or(0) as usize;
        let (count, occurrence) = scan_document(doc, query, near, fallback);
        if doc.entry == request["start"]["entryId"] {
            start = total + occurrence;
        }
        if count == 0 {
            continue;
        }
        entries.push(json!({"entryId":doc.entry,"runId":doc.run,"startIndex":total,"count":count}));
        total += count;
    }
    let active = if let Some(index) = request["index"].as_u64() {
        (index as usize).min(total.saturating_sub(1))
    } else {
        (start as i128 + request["offset"].as_i64().unwrap_or(0) as i128)
            .rem_euclid(total.max(1) as i128) as usize
    };
    let active_row = entries
        .iter()
        .rposition(|row| row["startIndex"].as_u64().unwrap() as usize <= active);
    let found = active_row.map(|index| {
        let row = &entries[index];
        json!({"entryId":row["entryId"],"runId":row["runId"],"occurrence":active - row["startIndex"].as_u64().unwrap() as usize})
    });
    let nearby = if entries.len() <= 17 {
        entries.iter().collect::<Vec<_>>()
    } else {
        (0..17)
            .map(|pos| {
                &entries[(active_row.unwrap_or(0) + entries.len() + pos - 8) % entries.len()]
            })
            .collect()
    };
    json!({"complete":true,"snapshotSequence":seq,"totalMatches":total,"activeIndex":active,"match":found,"navigation":nearby})
}

pub(crate) fn search_thread(state: &AppState, input: &Value) -> Result<Value, String> {
    let (sequence, docs, query) = documents(state, input)?;
    Ok(final_result(input, sequence, &docs, &query))
}

pub(crate) fn stream(
    state: &AppState,
    input: &Value,
    mut emit: impl FnMut(Value) -> bool,
) -> Result<(), String> {
    let (seq, docs, query) = documents(state, input)?;
    if input["index"].is_null() && input["offset"].as_i64().unwrap_or_default() == 0 {
        let anchor = docs
            .iter()
            .position(|doc| doc.entry == input["start"]["entryId"])
            .unwrap_or(0);
        for offset in 0..docs.len() {
            let doc = &docs[(anchor + offset) % docs.len()];
            let start =
                (offset == 0 && doc.entry == input["start"]["entryId"]).then(|| &input["start"]);
            let (total, occurrence) = scan_document(
                doc,
                &query,
                start.and_then(|start| start.get("near")),
                start
                    .and_then(|start| start["occurrence"].as_u64())
                    .unwrap_or_default() as usize,
            );
            if total > occurrence {
                if !emit(
                    json!({"complete":false,"snapshotSequence":seq,"totalMatches":1,"activeIndex":0,
                    "match":{"entryId":doc.entry,"runId":doc.run,"occurrence":occurrence}}),
                ) {
                    return Ok(());
                }
                break;
            }
        }
    }
    emit(final_result(input, seq, &docs, &query));
    Ok(())
}

/// Message search tokens: searchable ("long") words, and shorter ones that only narrow.
fn message_tokens(query: &str) -> (Vec<String>, Vec<String>, Vec<String>, bool) {
    let trimmed = query.trim();
    let quote = |c: char| matches!(c, '"' | '\u{201c}' | '\u{201d}');
    let chars = trimmed.chars().collect::<Vec<_>>();
    let exact = trimmed.encode_utf16().count() > 2
        && chars.first().copied().is_some_and(quote)
        && chars.last().copied().is_some_and(quote);
    let unwrapped = trimmed.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | '\u{60}' | '\u{201c}' | '\u{201d}' | '\u{2018}' | '\u{2019}'
            )
    });
    let words = fold(unwrapped, true)
        .0
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let cjk = |c: char| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ac00}'..='\u{d7af}');
    let searchable = |token: &String| {
        let length = token.chars().count();
        length >= 3 || (length == 2 && token.chars().any(cjk))
    };
    let long = words.iter().filter(|w| searchable(w)).cloned().collect();
    let short = words.iter().filter(|w| !searchable(w)).cloned().collect();
    (long, short, words, exact)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric()
}

/// A commit SHA or UUID part: seven or more hex characters with a digit.
fn hex_id(run: &str) -> bool {
    run.chars().count() >= 7
        && run.chars().all(|c| c.is_ascii_hexdigit())
        && run.chars().any(|c| c.is_ascii_digit())
}

/// Places of a token in folded text, with the best quality: 1 whole word, 0.8 prefix, 0.3 inside.
fn token_places(text: &str, token: &str) -> Option<(Vec<usize>, f64)> {
    let mut places = Vec::new();
    let mut quality: f64 = 0.;
    for (index, _) in text.match_indices(token) {
        let end = index + token.len();
        // A hit inside a hex id, past its start, is not a word.
        let mut run_start = index;
        while let Some(c) = text[..run_start]
            .chars()
            .next_back()
            .filter(|c| is_word_char(*c))
        {
            run_start -= c.len_utf8();
        }
        let mut run_end = end;
        while let Some(c) = text[run_end..].chars().next().filter(|c| is_word_char(*c)) {
            run_end += c.len_utf8();
        }
        if run_start < index && hex_id(&text[run_start..run_end]) {
            continue;
        }
        let before = text[..index].chars().next_back().is_some_and(is_word_char);
        let after = text[end..].chars().next().is_some_and(is_word_char);
        let found = if before {
            0.3
        } else if after {
            0.8
        } else {
            1.0
        };
        if found > quality {
            quality = found;
            places.clear();
        }
        if found == quality {
            places.push(index);
        }
    }
    (!places.is_empty()).then_some((places, quality))
}

/// The shortest stretch holding one place of each word.
fn shortest_span(places: &[Vec<usize>]) -> (usize, usize) {
    let mut hits = places
        .iter()
        .enumerate()
        .flat_map(|(word, at)| at.iter().map(move |index| (*index, word)))
        .collect::<Vec<_>>();
    hits.sort();
    let mut counts = vec![0usize; places.len()];
    let mut covered = 0;
    let mut best = (hits.first().map_or(0, |hit| hit.0), usize::MAX);
    let mut left = 0;
    for &(index, word) in &hits {
        counts[word] += 1;
        if counts[word] == 1 {
            covered += 1;
        }
        while covered == places.len() {
            let (first, first_word) = hits[left];
            if index - first < best.1 {
                best = (first, index - first);
            }
            counts[first_word] -= 1;
            if counts[first_word] == 0 {
                covered -= 1;
            }
            left += 1;
        }
    }
    best
}

/// Where the words sit side by side as whole words; an exact query allows up to 16
/// whitespace characters between two words, without a blank line.
fn phrase_start(text: &str, words: &[String], exact: bool) -> Option<usize> {
    if words.len() < 2 {
        return None;
    }
    let headings = heading_line_ends(text);
    let first = &words[0];
    for (start, _) in text.match_indices(first.as_str()) {
        if text[..start].chars().next_back().is_some_and(is_word_char) {
            continue;
        }
        let mut end = start + first.len();
        let mut ok = true;
        for word in &words[1..] {
            let rest = &text[end..];
            let gap = rest.len() - rest.trim_start_matches(char::is_whitespace).len();
            let between = &rest[..gap];
            // An exact query allows up to 16 whitespace characters between two words; any
            // phrase stays within its paragraph.
            if gap == 0
                || blank_line(between)
                || (exact && between.chars().count() > 16)
                || (!exact && between.matches('\n').count() > 1)
            {
                ok = false;
                break;
            }
            let next = end + gap;
            if !text[next..].starts_with(word.as_str()) {
                ok = false;
                break;
            }
            end = next + word.len();
        }
        // A heading renders as its own block, so a phrase cannot run from it into the next line.
        let crosses_heading = text[start..end]
            .match_indices('\n')
            .any(|(index, _)| headings.contains(&(start + index)));
        if ok && !crosses_heading && !text[end..].chars().next().is_some_and(is_word_char) {
            return Some(start);
        }
    }
    None
}

/// Grades a message against the query like the TypeScript message matcher.
fn quality(text: &str, query: &str) -> Option<(f64, usize)> {
    let (long, short, words, exact) = message_tokens(query);
    if long.is_empty() {
        return None;
    }
    let (spaced, spaced_offsets) = fold_keeping_whitespace(text);
    let (text, offsets) = fold(text, true);
    let mut quality: f64 = 1.;
    let mut positions = Vec::new();
    for token in long.iter().chain(short.iter()) {
        let (places, found) = token_places(&text, token)?;
        if found == 0.3 && token.chars().count() < 4 {
            return None;
        }
        if long.contains(token) {
            quality = quality.min(found);
        }
        positions.push(places);
    }
    let byte_offset = |index: usize| offsets[index.min(offsets.len() - 1)];
    if let Some(start) = phrase_start(&spaced, &words, exact) {
        return Some((
            quality + 0.25,
            spaced_offsets[start.min(spaced_offsets.len() - 1)],
        ));
    }
    if exact && (words.len() > 1 || quality < 1.) {
        return None;
    }
    let near = shortest_span(&positions);
    let graded = if long.len() > 1 && near.1 <= 60 {
        quality + 0.1
    } else {
        quality
    };
    let start = if !short.is_empty() && near.1 > 60 {
        shortest_span(&positions[..long.len()]).0
    } else {
        near.0
    };
    Some((graded, byte_offset(start)))
}

/// A message as thread search reads it: its text as it reads, with webhook URL tokens withheld.
/// Brings stored readable search text in line with the TypeScript projection, which
/// stores it when a message settles. Messages Rust wrote keep NULL or the raw text.
fn refresh_readable_search_text(connection: &rusqlite::Connection) -> Result<(), String> {
    let check = |error: rusqlite::Error| error.to_string();
    let has_column: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('orchestration_v2_projection_messages') WHERE name='search_text')",
            [],
            |row| row.get(0),
        )
        .map_err(check)?;
    if !has_column {
        return Ok(());
    }
    let mut statement = connection
        .prepare(
            "SELECT message_id,streaming,json_extract(payload_json,'$.text'),search_text
               FROM orchestration_v2_projection_messages
              WHERE json_valid(payload_json)
                AND (streaming<>0 OR search_text IS NOT NULL
                     OR instr(json_extract(payload_json,'$.text'),'[')>0)",
        )
        .map_err(check)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(check)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(check)?;
    drop(statement);
    for (id, streaming, text, stored) in rows {
        let wanted = if streaming != 0 {
            None
        } else {
            text.as_deref()
                .and_then(crate::orchestration_readable::readable_search_text)
        };
        if wanted != stored {
            connection
                .execute(
                    "UPDATE orchestration_v2_projection_messages SET search_text=?2 WHERE message_id=?1",
                    rusqlite::params![id, wanted],
                )
                .map_err(check)?;
        }
    }
    Ok(())
}

fn safe_search_text(text: &str) -> String {
    let withheld =
        regex::Regex::new(r#"(/(?:v1/hooks/[0-9a-f]{16}|api/hooks)/[^/\s"'\\]+/)[A-Za-z0-9_-]+"#)
            .unwrap();
    withheld
        .replace_all(text, |captures: &regex::Captures| {
            format!("{}[withheld]", &captures[1])
        })
        .into_owned()
}

fn snippet(text: &str, offset: usize) -> String {
    let mut left = text[..offset]
        .grapheme_indices(true)
        .rev()
        .nth(23)
        .map_or(0, |(index, _)| index);
    if left > 0 {
        if let Some((index, _)) = text[left..offset]
            .char_indices()
            .find(|(_, point)| point.is_whitespace())
        {
            left += index + 1;
        }
    }
    let collapsed = text[left..]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut size = 0;
    let short: String = collapsed
        .graphemes(true)
        .take_while(|part| {
            size += part.encode_utf16().count();
            size <= 238
        })
        .collect();
    format!(
        "{}{}{}",
        if left > 0 { "\u{2026}" } else { "" },
        short,
        if short.len() < collapsed.len() {
            "\u{2026}"
        } else {
            ""
        }
    )
}

const DROPPED_ACCENTS: [char; 25] = [
    '\u{300}', '\u{301}', '\u{302}', '\u{303}', '\u{304}', '\u{306}', '\u{307}', '\u{308}',
    '\u{309}', '\u{30a}', '\u{30b}', '\u{30c}', '\u{30f}', '\u{311}', '\u{31b}', '\u{323}',
    '\u{324}', '\u{325}', '\u{326}', '\u{327}', '\u{328}', '\u{32d}', '\u{32e}', '\u{330}',
    '\u{331}',
];

/// A letter as the palette fold reads it: lowercase, without its accents.
fn fold_letter(c: char) -> String {
    c.to_lowercase()
        .nfd()
        .filter(|point| !is_combining_mark(*point))
        .collect()
}

/// Latin letters that fold to each ASCII letter, as TypeScript lists them.
fn accented_forms(letter: char) -> Vec<char> {
    (0xc0..0x250)
        .chain(0x1e00..0x1f00)
        .filter_map(char::from_u32)
        .filter(|c| fold_letter(*c) == letter.to_string())
        .collect()
}

fn is_latin_substring_token(token: &str) -> bool {
    token.chars().all(|c| {
        c.is_ascii()
            || ((0xc0..0x250).contains(&(c as u32)) || (0x1e00..0x1f00).contains(&(c as u32)))
                && fold_letter(c).chars().all(|f| f.is_ascii_lowercase())
                && fold_letter(c).chars().count() == 1
    })
}

fn sql_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A GLOB pattern for the token anywhere, in any case and with or without Latin accents.
fn accent_insensitive_glob(token: &str) -> String {
    let mut pattern = String::from("*");
    for c in token.chars() {
        let folded = fold_letter(c);
        let mut letters = folded.chars();
        match (letters.next(), letters.next()) {
            (Some(letter), None) if letter.is_ascii_lowercase() => {
                pattern.push('[');
                pattern.push(letter);
                pattern.push(letter.to_ascii_uppercase());
                pattern.extend(accented_forms(letter));
                pattern.push(']');
            }
            _ => {
                if matches!(c, '*' | '?' | '[') {
                    pattern.push('[');
                    pattern.push(c);
                    pattern.push(']');
                } else {
                    pattern.push(c);
                }
            }
        }
    }
    pattern.push('*');
    pattern
}

/// SQLite's lower() folds ASCII only, so a short word is checked as each spelling it can match.
fn short_token_spellings(token: &str) -> Vec<String> {
    let chars: Vec<char> = token.chars().collect();
    let mut spellings: Vec<String> = vec![String::new()];
    for (index, &c) in chars.iter().enumerate() {
        let forms: Vec<String> = if c == '\u{3c3}' || c == '\u{3c2}' {
            if index > 0 && index == chars.len() - 1 {
                vec!["\u{3c3}".into(), "\u{3c2}".into(), "\u{3a3}".into()]
            } else {
                vec![c.to_string(), "\u{3a3}".into()]
            }
        } else {
            let plain = c
                .nfd()
                .filter(|p| !is_combining_mark(*p))
                .collect::<String>();
            let mut forms = vec![
                c.to_string(),
                c.to_uppercase().collect(),
                plain.clone(),
                plain.to_uppercase(),
            ];
            if c.is_ascii_lowercase() {
                forms.extend(accented_forms(c).into_iter().map(|f| f.to_string()));
            }
            forms
        };
        spellings = spellings
            .iter()
            .flat_map(|prefix| forms.iter().map(move |form| format!("{prefix}{form}")))
            .collect();
    }
    let mut all = Vec::new();
    for spelling in spellings {
        let nfc = spelling.nfc().collect::<String>();
        for form in [spelling, nfc] {
            if !all.contains(&form) {
                all.push(form);
            }
        }
    }
    all
}

/// SQL conditions that keep only candidates holding every narrowing word, as the
/// TypeScript substring and spelling filters do.
fn narrowing_filters(long: &[&str], short: &[&str], indexed: bool) -> String {
    let narrowing: Vec<&&str> = short
        .iter()
        .filter(|token| is_latin_substring_token(token))
        .collect();
    let mut substrings: Vec<&str> = Vec::new();
    if !indexed {
        substrings.extend(long.iter().copied());
    }
    substrings.extend(narrowing.iter().map(|token| **token));
    let spellings: Vec<Vec<String>> = short
        .iter()
        .filter(|token| !is_latin_substring_token(token))
        .map(|token| short_token_spellings(token))
        .collect();
    let readable = "replace(replace(COALESCE(m.search_text, json_extract(m.payload_json,'$.text')), char(8217), ''''), char(8216), '''')";
    let stripped = DROPPED_ACCENTS
        .iter()
        .fold(readable.to_string(), |inner, accent| {
            format!("replace({inner}, char({}), '')", *accent as u32)
        });
    let holds_dropped = DROPPED_ACCENTS
        .iter()
        .map(|accent| format!("instr({readable}, char({})) > 0", *accent as u32))
        .collect::<Vec<_>>()
        .join(" OR ");
    let text = format!("(SELECT CASE WHEN {holds_dropped} THEN {stripped} ELSE {readable} END)");
    let mut leads: Vec<String> = Vec::new();
    for letter in 'a'..='z' {
        for form in accented_forms(letter) {
            let mut buffer = [0u8; 4];
            let bytes = form.encode_utf8(&mut buffer).as_bytes();
            let lead = format!("x'{:02X}'", bytes[0]);
            if !leads.contains(&lead) {
                leads.push(lead);
            }
        }
    }
    let holds_accented = leads
        .iter()
        .map(|lead| format!("instr(CAST({text} AS BLOB), {lead}) > 0"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let mut sql = String::new();
    for token in substrings {
        let accented = token.chars().any(|c| {
            !c.is_ascii()
                && ((0xc0..0x250).contains(&(c as u32)) || (0x1e00..0x1f00).contains(&(c as u32)))
                && is_latin_substring_token(&c.to_string())
        });
        sql.push_str(&format!(
            " AND NOT EXISTS (SELECT 1 FROM (SELECT {text} AS text) AS message WHERE instr(lower(message.text), {}) = 0 AND NOT (({} OR {holds_accented}) AND message.text GLOB {}))",
            sql_literal(&token.to_lowercase()),
            if accented { "1" } else { "0" },
            sql_literal(&accent_insensitive_glob(token)),
        ));
    }
    for forms in spellings {
        let any = forms
            .iter()
            .map(|form| format!("instr(message.text, {}) > 0", sql_literal(form)))
            .collect::<Vec<_>>()
            .join(" OR ");
        sql.push_str(&format!(
            " AND NOT EXISTS (SELECT 1 FROM (SELECT {text} AS text) AS message WHERE NOT ({any}))"
        ));
    }
    sql
}

fn search_rows(
    db: &crate::db::Database,
    projects: &Value,
    terms: &[&str],
    exact: bool,
) -> Result<Vec<Value>, String> {
    use rusqlite::params;
    let connection = db.conn.lock().unwrap();
    let check = |error: rusqlite::Error| error.to_string();
    refresh_readable_search_text(&connection)?;
    let index: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='orchestration_v2_message_search')",
        [],|row| row.get(0),
    ).map_err(check)?;
    let cjk = |c: char| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ac00}'..='\u{d7af}');
    let searchable = |word: &&str| {
        let length = word.chars().count();
        length >= 3 || (length == 2 && word.chars().any(cjk))
    };
    let long: Vec<&str> = terms
        .iter()
        .copied()
        .filter(|word| searchable(&word))
        .collect();
    let short: Vec<&str> = terms
        .iter()
        .copied()
        .filter(|word| !searchable(word))
        .collect();
    // Two-character CJK words are too short for trigrams, so such a query scans instead.
    let trigrams = long.iter().all(|word| word.chars().count() >= 3);
    let phrases = long
        .iter()
        .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    // An exact query's words sit together, so the index reads only hits that hold
    // them that close, as the TypeScript NEAR query does.
    let search = if exact && long.len() > 1 {
        let distance = terms
            .iter()
            .map(|word| word.encode_utf16().count())
            .sum::<usize>()
            + terms.len().saturating_sub(1)
            + (terms.len() - 1) * (16 + 3);
        format!("NEAR({phrases}, {distance})")
    } else {
        phrases
    };
    let indexed = index && trigrams && !search.is_empty();
    let (source, condition) = if indexed {
        ("orchestration_v2_message_search f JOIN orchestration_v2_projection_messages m ON m.rowid=f.rowid",
            "f.text MATCH ?2 AND f.rowid >= coalesce((SELECT c.rowid FROM orchestration_v2_message_search c WHERE c.text MATCH ?2 ORDER BY c.rowid DESC LIMIT 1 OFFSET 9999), 0)")
    } else {
        ("orchestration_v2_projection_messages m",
            "?2 IS NOT NULL AND m.rowid>(SELECT COALESCE(MAX(rowid),0)-20000 FROM orchestration_v2_projection_messages)")
    };
    let hit_limit = if exact && terms.len() > 1 {
        10000
    } else {
        2000
    };
    let filters = narrowing_filters(&long, &short, indexed);
    let sql = format!(
        "SELECT m.message_id,m.thread_id,t.project_id,m.role,m.created_at,COALESCE(m.search_text,json_extract(m.payload_json,'$.text'))
          FROM {source} JOIN orchestration_v2_projection_threads t ON t.thread_id=m.thread_id
          JOIN projection_projects p ON p.project_id=t.project_id
          LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=m.run_id
          WHERE {condition} AND p.deleted_at IS NULL AND t.deleted_at IS NULL AND t.archived_at IS NULL
           AND json_extract(t.payload_json,'$.lineage.relationshipToParent') IS NOT 'subagent'
           AND json_extract(t.payload_json,'$.lineage.sideChat') IS NOT 1
           AND json_extract(t.payload_json,'$.lineage.workflowStep') IS NOT 1
           AND json_type(t.payload_json,'$.delegatedFrom') IS NOT 'object'
           AND json_extract(t.payload_json,'$.handoff.state') IS NOT 'departed'
           AND (m.role != 'user' OR COALESCE(json_extract(m.payload_json,'$.createdBy'),'user') = 'user')
           AND m.role IN ('user','assistant') AND m.streaming=0 AND r.status IS NOT 'rolled_back'
           AND m.message_id NOT LIKE 'async-answer:%'
           AND NOT (r.status = 'cancelled' AND NOT EXISTS (
               SELECT 1 FROM orchestration_v2_projection_turn_items items
               WHERE items.thread_id = m.thread_id AND items.run_id = r.run_id
               AND items.type IN ('user_message','assistant_message') AND json_valid(items.payload_json)
               AND json_extract(items.payload_json,'$.messageId') = +m.message_id
               AND (json_extract(items.payload_json,'$.inputIntent') IS NOT 'queued_turn'
                    OR json_extract(r.payload_json,'$.startedAt') IS NOT NULL)))
           AND (?1='null' OR t.project_id IN (SELECT value FROM json_each(?1))){filters}
          ORDER BY m.rowid DESC LIMIT {hit_limit}"
    );
    let mut statement = connection.prepare(&sql).map_err(check)?;
    let rows = statement.query_map(params![projects.to_string(),search],|row| Ok(json!({
        "messageId":row.get::<_,String>(0)?,"threadId":row.get::<_,String>(1)?,"projectId":row.get::<_,String>(2)?,
        "source":row.get::<_,String>(3)?,"messageCreatedAt":row.get::<_,Option<String>>(4)?,
        "text":row.get::<_,Option<String>>(5)?,
    }))).map_err(check)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(check)
}

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const PICK_WINDOW_MS: i64 = 21 * DAY_MS;
const HALF_LIFE_MS: f64 = (14 * DAY_MS) as f64;

fn decay(age_ms: i64) -> f64 {
    2f64.powf(-(age_ms.max(0) as f64) / HALF_LIFE_MS)
}

fn epoch_ms(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|date| date.timestamp_millis())
}

fn active_pick(thread: &Value, query: &str, now: i64) -> i64 {
    let query: String = query.chars().take(32).collect();
    let prefix = query.chars().count() >= 3;
    let mut exact = 0;
    let mut latest = 0;
    for pick in list(&thread["opens"], "picks") {
        let Some(at) = pick["at"].as_i64().or_else(|| epoch_ms(&pick["at"])) else {
            continue;
        };
        if now - at > PICK_WINDOW_MS {
            continue;
        }
        let stored = pick["query"].as_str().unwrap_or_default();
        if stored == query {
            exact = exact.max(at);
        }
        if stored == query || (prefix && stored.starts_with(&query)) {
            latest = latest.max(at);
        }
    }
    if exact > 0 {
        exact
    } else {
        latest
    }
}

fn thread_usage_boost(thread: &Value, now: i64) -> f64 {
    let created_by = thread["createdBy"].as_str().unwrap_or("user");
    let opened = !thread["opens"].is_null() || thread["lastVisitedAt"].is_string();
    if created_by != "user" && !opened {
        return 0.65;
    }
    let activity = epoch_ms(&thread["lastVisitedAt"])
        .or_else(|| epoch_ms(&thread["updatedAt"]))
        .or_else(|| epoch_ms(&thread["createdAt"]));
    let recency = activity.map(|at| decay(now - at)).unwrap_or(0.0);
    let opens = thread["opens"]["score"].as_f64().unwrap_or(0.0)
        * decay(
            now - epoch_ms(&thread["opens"]["scoredAt"])
                .or_else(|| epoch_ms(&thread["opens"]["openedAt"]))
                .unwrap_or(now),
        );
    let lifecycle = if thread["pinnedAt"].is_string() {
        0.15
    } else {
        0.0
    } - if thread["settledOverride"] == "settled" {
        0.15
    } else {
        0.0
    };
    (1.0 + recency + 0.5 * (1.0 + opens).log2() + lifecycle).min(2.5)
}

/// Thread use for message matches: the user's last message, else when the thread began.
fn message_usage_boost(thread: &Value, latest: Option<&str>, any_user: bool, now: i64) -> f64 {
    let opens = &thread["opens"];
    let created_by = thread["createdBy"].as_str();
    let untouched = latest.is_none()
        && opens.is_null()
        && (created_by.is_some_and(|by| by != "user") || any_user);
    if untouched {
        return 0.65;
    }
    let activity = latest
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.timestamp_millis())
        .or_else(|| epoch_ms(&thread["createdAt"]));
    let recency = activity.map(|at| decay(now - at)).unwrap_or(0.0);
    let opened = opens["score"].as_f64().unwrap_or(0.0)
        * decay(
            now - epoch_ms(&opens["scoredAt"])
                .or_else(|| epoch_ms(&opens["openedAt"]))
                .unwrap_or(now),
        );
    let lifecycle = if !thread["pinnedAt"].is_null() {
        0.15
    } else {
        0.0
    } - if thread["settledOverride"] == "settled" {
        0.15
    } else {
        0.0
    };
    (1.0 + recency + 0.5 * (1.0 + opened).log2() + lifecycle).min(2.5)
}

/// Latest message the user wrote in each thread, and whether any user-role message exists.
fn latest_user_messages(
    db: &crate::db::Database,
) -> Result<HashMap<String, (Option<String>, bool)>, String> {
    let conn = db.conn.lock().unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT threads.thread_id,
               (SELECT messages.updated_at FROM orchestration_v2_projection_messages AS messages
                 WHERE messages.thread_id = threads.thread_id AND messages.role = 'user'
                   AND COALESCE(json_extract(messages.payload_json, '$.createdBy'), 'user') = 'user'
                   AND json_extract(messages.payload_json, '$.scheduledTaskId') IS NULL
                 ORDER BY messages.updated_at DESC, messages.message_id DESC LIMIT 1),
               EXISTS (SELECT 1 FROM orchestration_v2_projection_messages AS messages
                 WHERE messages.thread_id = threads.thread_id AND messages.role = 'user')
             FROM orchestration_v2_projection_threads AS threads",
        )
        .map_err(|error| error.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                (row.get::<_, Option<String>>(1)?, row.get::<_, bool>(2)?),
            ))
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<HashMap<_, _>, _>>()
        .map_err(|error| error.to_string())
}

pub(crate) fn search_threads(state: &AppState, input: &Value) -> Result<Value, String> {
    let raw = required(input, "query")?.trim();
    if !(2..=200).contains(&raw.encode_utf16().count()) {
        return Err("Invalid search query length".into());
    }
    let limit = input["limit"].as_u64().unwrap_or(50);
    if !(1..=50).contains(&limit) {
        return Err("Invalid search limit".into());
    }
    let exact = raw.starts_with('"') && raw.ends_with('"');
    let query = fold(raw.trim_matches('"'), true).0;
    let words: Vec<_> = query.split_whitespace().collect();
    let mut matches = HashMap::<String, Value>::new();
    if input["titlesOnly"] != true
        && words
            .iter()
            .any(|word| word.chars().count() >= if word.is_ascii() { 3 } else { 2 })
    {
        for mut row in search_rows(&state.db, &input["projectIds"], &words, exact)? {
            let id = required(&row, "threadId")?.to_owned();
            let raw = row
                .as_object_mut()
                .unwrap()
                .remove("text")
                .unwrap_or_default();
            let text = safe_search_text(&crate::orchestration_readable::plain_search_text(
                raw.as_str().unwrap_or_default(),
            ));
            let Some((score, offset)) = quality(&text, required(input, "query")?) else {
                continue;
            };
            let current = matches.get_mut(&id);
            let mut hits = 1u64;
            if let Some(current) = current {
                let old_score = current["quality"].as_f64().unwrap_or_default();
                if old_score > score {
                    continue;
                }
                if old_score == score {
                    hits = current["hits"].as_u64().unwrap_or_default() + 1;
                    current["hits"] = json!(hits);
                    let source_rank = |row: &Value| u8::from(row["source"] == "user");
                    if source_rank(current) > source_rank(&row)
                        || (source_rank(current) == source_rank(&row)
                            && current["messageCreatedAt"].as_str()
                                >= row["messageCreatedAt"].as_str())
                    {
                        continue;
                    }
                }
            }
            row["quality"] = json!(score);
            row["hits"] = json!(hits);
            row["snippet"] = json!(snippet(&text, offset));
            matches.insert(id, row);
        }
    }
    let mut rows: Vec<_> = matches.into_values().collect();
    let shells = state.db.threads(false);
    let by_id: HashMap<_, _> = shells
        .iter()
        .filter_map(|row| row["id"].as_str().map(|id| (id, row)))
        .collect();
    let now = crate::auth::now_ms();
    let activity = latest_user_messages(&state.db)?;
    let rank = |row: &Value| {
        let quality = row["quality"].as_f64().unwrap_or(1.0);
        let hits = row["hits"].as_u64().unwrap_or(1);
        let shell = row["threadId"].as_str().and_then(|id| by_id.get(id));
        let picked_at = shell
            .map(|shell| active_pick(shell, &query, now))
            .unwrap_or(0);
        // Use follows what the user last wrote, as the clients rank messages.
        let usage = shell
            .map(|shell| {
                let (latest, any_user) = shell["id"]
                    .as_str()
                    .and_then(|id| activity.get(id).cloned())
                    .unwrap_or((None, false));
                message_usage_boost(shell, latest.as_deref(), any_user, now)
            })
            .unwrap_or(1.0);
        let source = if row["source"] == "user" { 1.35 } else { 1.0 };
        let tier = if quality >= 1.25 {
            2
        } else if quality >= 0.8 {
            1
        } else {
            0
        };
        (
            tier,
            picked_at,
            quality,
            (1.0 + (hits as f64 + 1.0).log2()) * usage * source,
        )
    };
    rows.sort_by(|a, b| {
        let left = rank(b);
        let right = rank(a);
        left.0
            .cmp(&right.0)
            .then(left.1.cmp(&right.1))
            .then(left.2.total_cmp(&right.2))
            .then(left.3.total_cmp(&right.3))
            .then(
                b["messageCreatedAt"]
                    .as_str()
                    .cmp(&a["messageCreatedAt"].as_str()),
            )
    });
    rows.truncate(limit as usize);
    let Some(before) = input["olderSettledBefore"].as_str() else {
        return Ok(json!({"matches":rows}));
    };
    let projects: HashMap<_, _> = state
        .db
        .projects()
        .into_iter()
        .filter_map(|project| {
            Some((
                project["id"].as_str()?.to_owned(),
                project["title"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let older_threads: Vec<_> = shells
        .iter()
        .filter(|thread| {
            crate::orchestration::settled_before(thread, before, None)
                && thread["lineage"]["workflowStep"] != true
                && thread["handoff"]["state"] != "departed"
                && input["projectIds"]
                    .as_array()
                    .is_none_or(|ids| ids.contains(&thread["projectId"]))
        })
        .collect();
    let candidates: Vec<_> = older_threads
        .iter()
        .filter_map(|thread| {
            let id = thread["id"].as_str().unwrap_or_default();
            // Title candidates come from live projects only.
            if !thread["projectId"]
                .as_str()
                .is_some_and(|id| projects.contains_key(id))
            {
                return None;
            }
            let (latest, any_user) = activity.get(id).cloned().unwrap_or((None, false));
            Some(crate::orchestration_palette::Candidate {
                thread,
                project_title: thread["projectId"]
                    .as_str()
                    .and_then(|id| projects.get(id).map(String::as_str))
                    .unwrap_or_default(),
                latest_user_message_at: latest,
                has_user_role_message: any_user,
            })
        })
        .collect();
    let ranked = crate::orchestration_palette::rank_titles(
        &candidates,
        raw,
        input["environmentLabel"].as_str(),
        now,
        true,
    );
    let find = |id: &str| {
        older_threads
            .iter()
            .find(|thread| thread["id"] == id)
            .copied()
    };
    let mut older: Vec<&Value> = ranked.iter().take(15).filter_map(|id| find(id)).collect();
    for row in &rows {
        let Some(id) = row["threadId"].as_str() else {
            continue;
        };
        if let Some(thread) = find(id) {
            if !older.iter().any(|old| old["id"] == thread["id"]) {
                older.push(thread);
            }
        }
    }
    Ok(json!({"matches":rows,"snapshotSequence":state.db.max_sequence(),"threads":older}))
}

pub(crate) fn subscribe(
    state: &std::sync::Arc<AppState>,
    tx: &tokio::sync::mpsc::UnboundedSender<crate::rpc::Out>,
    streams: &mut HashMap<crate::rpc::ReqId, tokio::task::JoinHandle<()>>,
    id: crate::rpc::ReqId,
    input: Value,
) {
    use crate::rpc::{chunk, failure, success};
    use std::sync::atomic::{AtomicBool, Ordering};
    struct StreamGuard(std::sync::Arc<AtomicBool>);
    impl Drop for StreamGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let state = std::sync::Arc::clone(state);
    let tx = tx.clone();
    let request = id.clone();
    let stopped = std::sync::Arc::new(AtomicBool::new(false));
    let guard = StreamGuard(stopped.clone());
    streams.insert(
        id,
        tokio::spawn(async move {
            let _guard = guard;
            let _ = tokio::task::spawn_blocking(move || {
                let result = stream(&state, &input, |value| {
                    !stopped.load(Ordering::Relaxed)
                        && tx.send(chunk(&request, vec![value])).is_ok()
                });
                if !stopped.load(Ordering::Relaxed) {
                    let _ = tx.send(match result {
                        Ok(()) => success(&request, Value::Null),
                        Err(message) => failure(
                            &request,
                            crate::orchestration::query_error(
                                "orchestration.searchThreadStream",
                                &input,
                                message,
                            ),
                        ),
                    });
                }
            })
            .await;
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn phrases_stop_at_headings_and_blank_lines_like_typescript() {
        let phrase = |text: &str| quality(text, "alpha beta").map(|found| found.0);
        assert_eq!(phrase("alpha beta"), Some(1.25));
        assert_eq!(phrase("alpha\nbeta"), Some(1.25));
        // A heading renders as its own block.
        assert_eq!(phrase("# alpha\nbeta"), Some(1.1));
        assert_eq!(
            phrase(
                "intro
alpha\n## beta"
            ),
            Some(1.1)
        );
        // Inside fenced code a hash line is a comment, not a heading.
        assert_eq!(
            phrase("\u{60}\u{60}\u{60}\n# alpha\nbeta\n\u{60}\u{60}\u{60}"),
            Some(1.25)
        );
        // A blank line ends the paragraph.
        assert_eq!(phrase("alpha\n\nbeta"), Some(1.1));
        // Markdown markers stay in the text search reads, and webhook tokens are withheld.
        assert_eq!(
            safe_search_text("see [coffee](https://private.example/path)"),
            "see [coffee](https://private.example/path)"
        );
        assert_eq!(
            safe_search_text("https://t3.example/api/hooks/abc/SECRET123"),
            "https://t3.example/api/hooks/abc/[withheld]"
        );
    }

    fn search_finds_rendered_labels_and_skips_markdown_urls() {
        let parts =
            markdown("Try **fresh** [coffee](https://private.example/path)\n\nParagraph two");
        assert_eq!(parts, ["Try fresh coffee", "Paragraph two"]);
        assert_eq!(quality("Have caf\u{e9} today", "cafe"), Some((1.0, 5)));
        assert!(quality(&parts.join(" "), "private").is_none());
    }
    #[test]
    #[test]
    fn search_finds_link_labels_as_they_read_like_typescript() {
        let db = crate::db::Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.mutate_project(
            &json!({"type":"project.create","commandId":"p","projectId":"project",
            "workspaceRoot":".","title":"Project"}),
            now,
        )
        .unwrap();
        db.create_thread(
            &json!({"id":"thread","projectId":"project","title":"Test thread",
            "providerInstanceId":"codex","runtimeMode":"full-access","interactionMode":"default",
            "createdAt":now,"updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        db.add_user_message(
            "thread",
            "message",
            &json!({"text":r"Fix [\_\_init\_\_.py](pkg/__init__.py) and [&#91;TODO&#93;.md](notes/x)"}),
            "dispatch",
            "queued",
            now,
        )
        .unwrap();
        let stored = || -> Option<String> {
            db.with_conn(|conn| {
                conn.query_row(
                    "SELECT search_text FROM orchestration_v2_projection_messages WHERE message_id='message'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
            })
        };
        assert_eq!(stored(), None);
        // The escaped label is indexed as it reads, so the trigram index finds the name as typed.
        let rows = search_rows(&db, &Value::Null, &["__init__.py"], false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(stored().as_deref(), Some("Fix __init__.py and [TODO].md"));
        let text =
            crate::orchestration_readable::plain_search_text(rows[0]["text"].as_str().unwrap());
        assert_eq!(quality(&text, "[TODO].md").map(|found| found.0), Some(1.0));
    }
    fn search_index_tracks_persisted_messages_and_project_filters() {
        let db = crate::db::Database::open_in_memory();
        let now = "2026-01-01T10:00:00Z";
        db.mutate_project(
            &json!({"type":"project.create","commandId":"p","projectId":"project",
            "workspaceRoot":".","title":"Project"}),
            now,
        )
        .unwrap();
        db.create_thread(
            &json!({"id":"thread","projectId":"project","title":"Test thread",
            "providerInstanceId":"codex","runtimeMode":"full-access","interactionMode":"default",
            "createdAt":now,"updatedAt":now}),
            "create",
            now,
        )
        .unwrap();
        db.add_user_message(
            "thread",
            "message",
            &json!({"text":"Fresh caf\u{e9} today"}),
            "dispatch",
            "queued",
            now,
        )
        .unwrap();
        let rows = search_rows(&db, &json!(["project"]), &["fresh", "cafe"], false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["messageId"], "message");
        assert!(search_rows(&db, &json!(["other"]), &["fresh"], false)
            .unwrap()
            .is_empty());
        assert!(search_rows(&db, &Value::Null, &["unrelated"], false)
            .unwrap()
            .is_empty());
    }
    #[test]
    fn find_starts_at_the_matching_context() {
        let doc = Document {
            entry: json!("message"),
            run: Value::Null,
            segments: vec!["first caf\u{e9}, second caf\u{e9} done".into()],
        };
        assert_eq!(
            scan_document(
                &doc,
                "caf\u{e9}",
                Some(&json!({"before":"second ","after":" done"})),
                0
            ),
            (2, 1)
        );
    }

    #[test]
    fn ranking_prefers_phrase_matches_and_recent_picks() {
        assert!(decay(0) > decay(HALF_LIFE_MS as i64));
        let now = 1_000_000;
        let thread = json!({
            "opens":{"picks":[{"query":"fresh cafe","at":now - 10}], "score":1.0, "scoredAt":now},
            "lastVisitedAt":"2026-01-01T10:00:00Z",
            "createdBy":"user",
            "pinnedAt":"2026-01-01T10:00:00Z"
        });
        assert_eq!(active_pick(&thread, "fresh cafe", now), now - 10);
        assert!(thread_usage_boost(&thread, now) > 1.0);
    }
}
