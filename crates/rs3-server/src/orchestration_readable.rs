//! Message text as thread search reads it, ported from the TypeScript server's
//! messageSearchIndex.ts (decodeSearchText), assistantCitations.ts
//! (assistantCitationsToPlainText) and markdownLinks.ts
//! (markdownLinkDestinationScanner).
//!
//! Scanning works on UTF-16 units, as JavaScript string offsets do.

const TICK: char = '\u{60}';

type Units = [u16];

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn text_of(units: &Units) -> String {
    String::from_utf16_lossy(units)
}

fn at(text: &Units, index: usize) -> Option<u16> {
    text.get(index).copied()
}

fn is_ascii(unit: u16, c: char) -> bool {
    unit == c as u16
}

fn is_js_space(unit: u16) -> bool {
    char::from_u32(unit as u32).is_some_and(|c| c.is_whitespace() || c == '\u{feff}')
}

fn starts_with(text: &Units, index: usize, prefix: &str) -> bool {
    let prefix = units(prefix);
    index + prefix.len() <= text.len() && text[index..index + prefix.len()] == prefix[..]
}

const CITATION_PREFIX: &str = "t3-citation://v1/";

fn max_citation_href_length() -> usize {
    9 * (8_000 + 8_000 + 3 * 4_096 + 2 * 32) + 1_000
}

fn hex(unit: u16) -> Option<u8> {
    match u8::try_from(unit).ok()? {
        c @ b'0'..=b'9' => Some(c - b'0'),
        c @ b'a'..=b'f' => Some(c - b'a' + 10),
        c @ b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn push_units_as_utf8(input: &Units, i: &mut usize, bytes: &mut Vec<u8>) {
    let unit = input[*i];
    let pair = (0xd800..0xdc00).contains(&unit)
        && input
            .get(*i + 1)
            .is_some_and(|next| (0xdc00..0xe000).contains(next));
    if pair {
        bytes.extend_from_slice(String::from_utf16_lossy(&input[*i..*i + 2]).as_bytes());
        *i += 2;
    } else {
        bytes.extend_from_slice(String::from_utf16_lossy(&[unit]).as_bytes());
        *i += 1;
    }
}

/// Percent-decodes as decodeURIComponent does: invalid escapes or UTF-8 fail.
fn decode_uri_component(input: &Units) -> Option<String> {
    let mut bytes = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if is_ascii(input[i], '%') {
            let high = hex(*input.get(i + 1)?)?;
            let low = hex(*input.get(i + 2)?)?;
            bytes.push(high * 16 + low);
            i += 3;
        } else if (0xd800..0xe000).contains(&input[i]) {
            let pair = (0xd800..0xdc00).contains(&input[i])
                && input
                    .get(i + 1)
                    .is_some_and(|next| (0xdc00..0xe000).contains(next));
            if !pair {
                return None;
            }
            push_units_as_utf8(input, &mut i, &mut bytes);
        } else {
            push_units_as_utf8(input, &mut i, &mut bytes);
        }
    }
    String::from_utf8(bytes).ok()
}

/// Percent-decodes as URLSearchParams does: plus signs are spaces and bad escapes stay literal.
fn decode_form_component(input: &Units) -> String {
    let mut bytes = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if is_ascii(input[i], '+') {
            bytes.push(b' ');
            i += 1;
        } else if is_ascii(input[i], '%')
            && input.get(i + 1).copied().and_then(hex).is_some()
            && input.get(i + 2).copied().and_then(hex).is_some()
        {
            bytes.push(hex(input[i + 1]).unwrap() * 16 + hex(input[i + 2]).unwrap());
            i += 3;
        } else {
            push_units_as_utf8(input, &mut i, &mut bytes);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// JavaScript trim, which treats U+FEFF as whitespace and U+0085 as not.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

struct Citation {
    text: String,
    comment: Option<String>,
}

fn parse_citation_href(href: &Units) -> Option<Citation> {
    if !starts_with(href, 0, CITATION_PREFIX) || href.len() > max_citation_href_length() {
        return None;
    }
    if href.contains(&(b'#' as u16)) {
        return None;
    }
    let rest = &href["t3-citation://".len()..];
    let authority_end = rest
        .iter()
        .position(|unit| is_ascii(*unit, '/') || is_ascii(*unit, '?'))
        .unwrap_or(rest.len());
    if rest[..authority_end] != units("v1")[..] {
        return None;
    }
    let parsed = url::Url::parse(&text_of(href)).ok()?;
    if parsed.scheme() != "t3-citation" || parsed.host_str() != Some("v1") {
        return None;
    }
    let query_at = rest.iter().position(|unit| is_ascii(*unit, '?'));
    let path = &rest[authority_end + 1..query_at.unwrap_or(rest.len())];
    let parts: Vec<&Units> = path.split(|unit| is_ascii(*unit, '/')).collect();
    if parts.len() != 3 {
        return None;
    }
    for part in parts {
        let id = decode_uri_component(part)?;
        if js_trim(&id) != id || id.is_empty() || utf16_len(&id) > 4_096 {
            return None;
        }
    }
    let query = query_at.map(|index| &rest[index + 1..]).unwrap_or(&[]);
    let mut entries: Vec<(String, String)> = Vec::new();
    if query_at.is_some() {
        for pair in query.split(|unit| is_ascii(*unit, '&')) {
            if pair.is_empty() {
                continue;
            }
            let eq = pair.iter().position(|unit| is_ascii(*unit, '='));
            let (key, value) = match eq {
                Some(index) => (&pair[..index], &pair[index + 1..]),
                None => (pair, &pair[0..0]),
            };
            entries.push((decode_form_component(key), decode_form_component(value)));
        }
    }
    let required = ["text", "start", "end", "prefix", "suffix"];
    let values = |key: &str| -> Vec<String> {
        entries
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .collect()
    };
    let comment = values("comment");
    if entries.len() != required.len() + usize::from(!comment.is_empty())
        || required.iter().any(|key| values(key).len() != 1)
        || comment.len() > 1
    {
        return None;
    }
    let start = values("start")[0].clone();
    let end = values("end")[0].clone();
    let digits =
        |value: &str| (1..=16).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit());
    if !digits(&start) || !digits(&end) {
        return None;
    }
    let start: f64 = start.parse().ok()?;
    let end: f64 = end.parse().ok()?;
    let safe = 9_007_199_254_740_991f64;
    if start > safe || end > safe || end <= start {
        return None;
    }
    let text = values("text")[0].clone();
    if text.is_empty() || utf16_len(&text) > 8_000 || js_trim(&text).is_empty() {
        return None;
    }
    if utf16_len(&values("prefix")[0]) > 32 || utf16_len(&values("suffix")[0]) > 32 {
        return None;
    }
    let comment = comment.first().cloned();
    if comment.as_ref().is_some_and(|c| utf16_len(c) > 8_000) {
        return None;
    }
    Some(Citation { text, comment })
}

/// Replaces assistant quote citation links with the quote and its comment.
fn citations_to_plain_text(text: &Units) -> Vec<u16> {
    let label = "[Assistant quote](";
    let label_len = label.len();
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if starts_with(text, i, label) {
            let href_start = i + label_len;
            if starts_with(text, href_start, CITATION_PREFIX) {
                let limit = max_citation_href_length() - CITATION_PREFIX.len();
                let mut end = href_start;
                while end < text.len()
                    && !is_js_space(text[end])
                    && !is_ascii(text[end], ')')
                    && end - href_start < limit
                {
                    end += 1;
                }
                if end > href_start + CITATION_PREFIX.len() && at(text, end) == Some(b')' as u16) {
                    if let Some(citation) = parse_citation_href(&text[href_start..end]) {
                        out.extend(units(&citation.text));
                        if let Some(comment) = citation.comment {
                            out.extend(units("\nComment: "));
                            out.extend(units(&comment));
                        }
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        out.push(text[i]);
        i += 1;
    }
    out
}

fn is_punctuation(unit: u16) -> bool {
    unit < 128 && matches!(unit as u8, 0x21..=0x2f | 0x3a..=0x40 | 0x5b..=0x60 | 0x7b..=0x7e)
}

fn decode_link_label(label: &Units) -> Vec<u16> {
    let mut out = Vec::with_capacity(label.len());
    let mut i = 0;
    while i < label.len() {
        if is_ascii(label[i], '\\') && label.get(i + 1).is_some_and(|next| is_punctuation(*next)) {
            out.push(label[i + 1]);
            i += 2;
            continue;
        }
        if starts_with(label, i, "&#91;") {
            out.push(b'[' as u16);
            i += 5;
            continue;
        }
        if starts_with(label, i, "&#93;") {
            out.push(b']' as u16);
            i += 5;
            continue;
        }
        out.push(label[i]);
        i += 1;
    }
    out
}

/// A blank line, newline then optional spaces then newline; returns the match end.
fn blank_line_at(text: &Units, index: usize) -> Option<usize> {
    if at(text, index) != Some(b'\n' as u16) {
        return None;
    }
    let mut j = index + 1;
    while matches!(at(text, j), Some(u) if is_ascii(u, ' ') || is_ascii(u, '\t') || is_ascii(u, '\r'))
    {
        j += 1;
    }
    (at(text, j) == Some(b'\n' as u16)).then_some(j + 1)
}

#[derive(Clone, Copy)]
enum Finder {
    Whitespace,
    DoubleQuote,
    SingleQuote,
    Parenthesis,
    Angle,
}

/// Index of the first delimiter at or after start, skipping escape pairs.
fn run_end(text: &Units, start: usize, finder: Finder) -> usize {
    let mut i = start;
    while i < text.len() {
        let unit = text[i];
        let next = at(text, i + 1);
        let escape = is_ascii(unit, '\\')
            && next.is_some_and(|n| match finder {
                Finder::Whitespace => false,
                Finder::DoubleQuote => is_ascii(n, '\\') || is_ascii(n, '"'),
                Finder::SingleQuote => is_ascii(n, '\\') || is_ascii(n, '\''),
                Finder::Parenthesis => is_ascii(n, '\\') || is_ascii(n, '(') || is_ascii(n, ')'),
                Finder::Angle => is_ascii(n, '\\') || is_ascii(n, '<') || is_ascii(n, '>'),
            });
        if escape {
            i += 2;
            continue;
        }
        if !matches!(finder, Finder::Angle) && blank_line_at(text, i).is_some() {
            return i;
        }
        let matched = match finder {
            Finder::Whitespace => {
                !(is_ascii(unit, ' ')
                    || is_ascii(unit, '\t')
                    || is_ascii(unit, '\r')
                    || is_ascii(unit, '\n')
                    || unit == 0x0c
                    || unit == 0x0b)
            }
            Finder::DoubleQuote => is_ascii(unit, '"'),
            Finder::SingleQuote => is_ascii(unit, '\''),
            Finder::Parenthesis => is_ascii(unit, '(') || is_ascii(unit, ')'),
            Finder::Angle => {
                is_ascii(unit, '<')
                    || is_ascii(unit, '>')
                    || is_ascii(unit, '\r')
                    || is_ascii(unit, '\n')
            }
        };
        if matched {
            return i;
        }
        i += 1;
    }
    text.len()
}

fn link_tail(text: &Units, start: usize) -> Option<usize> {
    let end = run_end(text, start, Finder::Whitespace);
    let quote = at(text, end);
    if quote == Some(b')' as u16) {
        return Some(end + 1);
    }
    if end == start
        || !(quote == Some(b'"' as u16)
            || quote == Some(b'\'' as u16)
            || quote == Some(b'(' as u16))
    {
        return None;
    }
    let finder = if quote == Some(b'"' as u16) {
        Finder::DoubleQuote
    } else if quote == Some(b'\'' as u16) {
        Finder::SingleQuote
    } else {
        Finder::Parenthesis
    };
    let quote_end = run_end(text, end + 1, finder);
    let closer = if quote == Some(b'(' as u16) {
        b')' as u16
    } else {
        quote.unwrap()
    };
    if at(text, quote_end) != Some(closer) {
        return None;
    }
    let close = run_end(text, quote_end + 1, Finder::Whitespace);
    (at(text, close) == Some(b')' as u16)).then_some(close + 1)
}

fn bare_destination_end(text: &Units, start: usize) -> Option<usize> {
    let mut depth = 0;
    let mut i = start;
    loop {
        if i >= text.len() {
            return (depth == 0).then_some(text.len());
        }
        let unit = text[i];
        let delimiter = matches!(unit, 0x01..=0x20 | 0x7f)
            || is_ascii(unit, '(')
            || is_ascii(unit, ')')
            || is_ascii(unit, '\\');
        if !delimiter {
            i += 1;
        } else if is_ascii(unit, '\\') {
            if matches!(at(text, i + 1), Some(n) if is_ascii(n, '(') || is_ascii(n, ')') || is_ascii(n, '\\'))
            {
                i += 2;
            } else {
                i += 1;
            }
        } else if is_ascii(unit, '(') {
            if depth == 32 {
                return None;
            }
            depth += 1;
            i += 1;
        } else if is_ascii(unit, ')') && depth > 0 {
            depth -= 1;
            i += 1;
        } else {
            return (depth == 0).then_some(i);
        }
    }
}

struct Destination {
    href_start: usize,
    href_end: usize,
    end: usize,
}

fn scan_destination(text: &Units, start: usize) -> Option<Destination> {
    if at(text, start) != Some(b'(' as u16) {
        return None;
    }
    let href_start = run_end(text, start + 1, Finder::Whitespace);
    if at(text, href_start) == Some(b'<' as u16) {
        let href_end = run_end(text, href_start + 1, Finder::Angle);
        if href_end > href_start + 1 && at(text, href_end) == Some(b'>' as u16) {
            if let Some(end) = link_tail(text, href_end + 1) {
                return Some(Destination {
                    href_start: href_start + 1,
                    href_end,
                    end,
                });
            }
        }
    }
    let href_end = bare_destination_end(text, href_start)?;
    let end = link_tail(text, href_end)?;
    Some(Destination {
        href_start,
        href_end,
        end,
    })
}

struct Token {
    text: Vec<u16>,
    raw: bool,
}

struct Frame {
    image: bool,
    token_index: usize,
    active: bool,
}

/// The message text as it reads, and whether that differs from the stored text.
pub fn decode_search_text(text: &str) -> (String, bool) {
    let original = units(text);
    let base = citations_to_plain_text(&original);
    if !base.contains(&(b'[' as u16)) {
        let changed = base != original;
        return (text_of(&base), changed);
    }
    let mut tokens: Vec<Token> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut active_links: Vec<usize> = Vec::new();
    let mut decoded_link = false;
    let mut slice_start = 0usize;
    let mut line_backticks: Option<Vec<(usize, usize)>> = None;
    let line_end = |from: usize| -> usize {
        let mut j = from;
        while j < base.len() && !is_ascii(base[j], '\n') && !is_ascii(base[j], '\r') {
            j += 1;
        }
        j
    };
    let mut i = 0usize;
    while i < base.len() {
        let ch = base[i];
        if is_ascii(ch, '\\')
            && i + 1 < base.len()
            && !is_ascii(base[i + 1], '\n')
            && !is_ascii(base[i + 1], '\r')
        {
            i += 2;
            continue;
        }
        if is_ascii(ch, '\n') || is_ascii(ch, '\r') {
            stack.clear();
            active_links.clear();
            line_backticks = None;
            i += 1;
            continue;
        }
        if is_ascii(ch, TICK) {
            let mut open_end = i + 1;
            while open_end < base.len() && is_ascii(base[open_end], TICK) {
                open_end += 1;
            }
            let ticks = open_end - i;
            if line_backticks.is_none() {
                let limit = line_end(open_end);
                let mut runs = Vec::new();
                let mut j = open_end;
                while j < limit {
                    if is_ascii(base[j], TICK) {
                        let mut end = j + 1;
                        while end < limit && is_ascii(base[end], TICK) {
                            end += 1;
                        }
                        runs.push((end - j, j));
                        j = end;
                    } else {
                        j += 1;
                    }
                }
                line_backticks = Some(runs);
            }
            let close = line_backticks
                .as_ref()
                .unwrap()
                .iter()
                .find(|(len, pos)| *len == ticks && *pos >= open_end)
                .map(|(_, pos)| *pos);
            if let Some(close_start) = close {
                let close_end = close_start + ticks;
                if i > slice_start {
                    tokens.push(Token {
                        text: base[slice_start..i].to_vec(),
                        raw: true,
                    });
                }
                tokens.push(Token {
                    text: base[i..close_end].to_vec(),
                    raw: false,
                });
                i = close_end;
                slice_start = i;
                continue;
            }
            i = open_end;
            continue;
        }
        let image = is_ascii(ch, '!') && at(&base, i + 1) == Some(b'[' as u16);
        if is_ascii(ch, '[') || image {
            if i > slice_start {
                tokens.push(Token {
                    text: base[slice_start..i].to_vec(),
                    raw: true,
                });
            }
            stack.push(Frame {
                image,
                token_index: tokens.len(),
                active: true,
            });
            if !image {
                active_links.push(tokens.len());
            }
            let width = if image { 2 } else { 1 };
            tokens.push(Token {
                text: base[i..i + width].to_vec(),
                raw: true,
            });
            i += width;
            slice_start = i;
            continue;
        }
        if is_ascii(ch, ']') && !stack.is_empty() {
            if i > slice_start {
                tokens.push(Token {
                    text: base[slice_start..i].to_vec(),
                    raw: true,
                });
            }
            let frame = stack.pop().unwrap();
            if !frame.image && frame.active {
                active_links.pop();
            }
            let destination = if frame.active && at(&base, i + 1) == Some(b'(' as u16) {
                scan_destination(&base, i + 1)
            } else {
                None
            };
            let destination = destination.filter(|destination| {
                destination.end <= line_end(i + 1)
                    && (at(&base, destination.href_start) != Some(b'<' as u16)
                        || base[destination.href_start..destination.href_end] == units("<>")[..])
            });
            if let Some(destination) = destination {
                let mut resolved = Vec::new();
                for token in &tokens[frame.token_index + 1..] {
                    if token.raw {
                        let decoded = decode_link_label(&token.text);
                        if decoded != token.text {
                            decoded_link = true;
                        }
                        resolved.extend(decoded);
                    } else {
                        resolved.extend(token.text.iter().copied());
                    }
                }
                tokens.truncate(frame.token_index);
                tokens.push(Token {
                    text: resolved,
                    raw: false,
                });
                if !frame.image {
                    for index in &active_links {
                        if let Some(ancestor) =
                            stack.iter_mut().find(|frame| frame.token_index == *index)
                        {
                            ancestor.active = false;
                        }
                    }
                    active_links.clear();
                }
                i = destination.end;
                slice_start = i;
                continue;
            }
            tokens.push(Token {
                text: vec![b']' as u16],
                raw: true,
            });
            i += 1;
            slice_start = i;
            continue;
        }
        i += 1;
    }
    if base.len() > slice_start {
        tokens.push(Token {
            text: base[slice_start..].to_vec(),
            raw: true,
        });
    }
    let plain: Vec<u16> = tokens.into_iter().flat_map(|token| token.text).collect();
    let stored = base != original || decoded_link;
    (text_of(&plain), stored)
}

/// A message's text as it reads, for thread search.
pub fn plain_search_text(text: &str) -> String {
    decode_search_text(text).0
}

/// What search_text holds: the readable text, or None when it is the stored text.
pub fn readable_search_text(text: &str) -> Option<String> {
    let (plain, stored) = decode_search_text(text);
    stored.then_some(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_labels_read_as_they_render_like_typescript() {
        let cases = [
            (
                "See [the heron plan](https://x.dev/a) now",
                "See the heron plan now",
            ),
            (
                r"Fix [\_\_init\_\_.py](pkg/__init__.py), [\_café\_.py](pkg/_caf%C3%A9_.py), [\~\~draft\~\~.md](./notes/~~draft~~.md), [&#91;TODO&#93;.md](notes/%5BTODO%5D.md), and [\&#91;lit\&#93;.md](./notes/%26%2391;lit%26%2393;.md)",
                r"Fix __init__.py, _café_.py, ~~draft~~.md, [TODO].md, and &#91;lit&#93;.md",
            ),
            (
                r"Updated [posts.\$postId.tsx](<src/routes/posts.$postId.tsx#L12>) and [\[\[...slug\]\].tsx](<src/pages/[[...slug]].tsx#L1>)",
                "Updated posts.$postId.tsx and [[...slug]].tsx",
            ),
            (
                r"See \[kept](https://esc.dev/x), [v1\.2 \#3](https://release.dev/n) and [\[fix\](retention)](t3-thread://v1/t2)",
                r"See \[kept](https://esc.dev/x), v1.2 #3 and [fix](retention)",
            ),
            (
                r"Open [![\_badge\_](https://img.example/badge-artwork.png)](https://docs.example/releases) now",
                "Open _badge_ now",
            ),
            (
                "Open [\\_caption\\_ `[sample](literalneedle)` now](https://example.test/outerneedle).",
                "Open _caption_ `[sample](literalneedle)` now.",
            ),
            (
                r#"Inspect [\_\_nested\_\_.py](https://example.test/Foo_(bar_(baz))) and [quoted-plan](https://example.test/double-hidden "say \"v2\"") now"#,
                "Inspect __nested__.py and quoted-plan now",
            ),
            (
                "Keep [c](https://x.dev/multi-kept\n)",
                "Keep [c](https://x.dev/multi-kept\n)",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(plain_search_text(input), expected, "{input}");
        }
        let cr = "See [\\_first\\_ `one](https://example.test/firsthidden).\r\rSee [\\_secondparagraph\\_ `two](https://example.test/secondhidden).";
        let plain = plain_search_text(cr);
        assert!(plain.contains("_first_"), "{plain}");
        assert!(plain.contains("_secondparagraph_"), "{plain}");
    }

    #[test]
    fn assistant_quote_citations_read_as_their_quote() {
        let href = "t3-citation://v1/a/b/c?text=A+quote+%26+a+newline.%0A&start=0&end=21&prefix=&suffix=+Next.";
        let input = format!("Before [Assistant quote]({href}) after");
        assert_eq!(
            plain_search_text(&input),
            "Before A quote & a newline.\n after"
        );
        let commented =
            "t3-citation://v1/a/b/c?text=Quoted&start=0&end=6&prefix=&suffix=&comment=Note";
        assert_eq!(
            plain_search_text(&format!("[Assistant quote]({commented})")),
            "Quoted\nComment: Note"
        );
        // An invalid citation stays a link, which reads as its label.
        let invalid = "[Assistant quote](t3-citation://v1/a/b/c?text=x)";
        assert_eq!(plain_search_text(invalid), "Assistant quote");
        assert_eq!(readable_search_text("plain text"), None);
    }
}
