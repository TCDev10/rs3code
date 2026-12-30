//! Terminal screen fold used by command-output subscriptions.

const TAIL_CHARS: usize = 64 * 1024;
const LIVE_LINES: usize = 64;
const MAX_PENDING: usize = 64;

#[derive(Clone)]
struct Line {
    text: String,
    pen: String,
}

#[derive(Clone)]
struct Screen {
    settled: String,
    lines: Vec<Line>,
    row: usize,
    col: usize,
    pen: String,
    saved: Option<(usize, usize, String)>,
    pending: String,
    truncated: bool,
}

impl Screen {
    fn empty() -> Self {
        Self {
            settled: String::new(),
            lines: vec![Line {
                text: String::new(),
                pen: String::new(),
            }],
            row: 0,
            col: 0,
            pen: String::new(),
            saved: None,
            pending: String::new(),
            truncated: false,
        }
    }

    fn line_mut(&mut self) -> &mut Line {
        if self.row >= self.lines.len() {
            self.lines.resize(
                self.row + 1,
                Line {
                    text: String::new(),
                    pen: self.pen.clone(),
                },
            );
        }
        &mut self.lines[self.row]
    }

    fn ensure_col(&mut self) {
        let col = self.col;
        let line = self.line_mut();
        if line.text.len() < col {
            line.text.push_str(&" ".repeat(col - line.text.len()));
        }
    }

    fn write_char(&mut self, ch: char) {
        self.ensure_col();
        let col = self.col;
        let pen = self.pen.clone();
        let line = self.line_mut();
        line.pen = pen;
        if col < line.text.len() {
            let end = line
                .text
                .char_indices()
                .nth(col + 1)
                .map(|(index, _)| index)
                .unwrap_or(line.text.len());
            let start = line
                .text
                .char_indices()
                .nth(col)
                .map(|(index, _)| index)
                .unwrap_or(line.text.len());
            line.text.replace_range(start..end, &ch.to_string());
        } else {
            line.text.push(ch);
        }
        self.col += 1;
    }

    fn newline(&mut self) {
        self.row += 1;
        self.col = 0;
        while self.lines.len() <= self.row {
            self.lines.push(Line {
                text: String::new(),
                pen: self.pen.clone(),
            });
        }
        if self.lines.len() > LIVE_LINES {
            let dropped = self.lines.remove(0);
            if !self.settled.is_empty() {
                self.settled.push('\n');
            }
            self.settled.push_str(&dropped.text);
            self.row = self.row.saturating_sub(1);
            self.truncated = true;
        }
        self.trim();
    }

    fn trim(&mut self) {
        let mut size = self.settled.len();
        for line in &self.lines {
            size += line.text.len() + 1;
        }
        while size > TAIL_CHARS && !self.settled.is_empty() {
            if let Some(cut) = self.settled.find('\n') {
                size -= cut + 1;
                self.settled.drain(..=cut);
            } else {
                self.settled.clear();
            }
            self.truncated = true;
        }
    }

    fn erase_line(&mut self, mode: i64) {
        self.ensure_col();
        let col = self.col;
        let line = self.line_mut();
        match mode {
            1 => {
                let end = col.min(line.text.len());
                line.text.replace_range(..end, &" ".repeat(end));
            }
            2 => line.text.clear(),
            _ => {
                if col < line.text.len() {
                    line.text.truncate(col);
                }
            }
        }
    }

    fn erase_display(&mut self, mode: i64) {
        match mode {
            1 => {
                for row in 0..self.row {
                    self.lines[row].text.clear();
                }
                self.erase_line(1);
            }
            2 | 3 => {
                self.lines = vec![Line {
                    text: String::new(),
                    pen: self.pen.clone(),
                }];
                self.row = 0;
                self.col = 0;
                if mode == 3 {
                    self.settled.clear();
                }
            }
            _ => {
                self.erase_line(0);
                for row in (self.row + 1)..self.lines.len() {
                    self.lines[row].text.clear();
                }
            }
        }
    }

    fn csi(&mut self, params: &str, command: char) {
        let values: Vec<i64> = params
            .split(';')
            .map(|part| part.parse().unwrap_or(0))
            .collect();
        let n = *values.first().unwrap_or(&0);
        let count = if n == 0 { 1 } else { n as usize };
        match command {
            'A' => self.row = self.row.saturating_sub(count),
            'B' => self.row += count,
            'C' => self.col += count,
            'D' => self.col = self.col.saturating_sub(count),
            'G' => self.col = count.saturating_sub(1),
            'H' | 'f' => {
                let row = *values.first().unwrap_or(&1);
                let col = *values.get(1).unwrap_or(&1);
                self.row = (row.max(1) as usize).saturating_sub(1);
                self.col = (col.max(1) as usize).saturating_sub(1);
            }
            'J' => self.erase_display(n),
            'K' => self.erase_line(n),
            'm' => {
                if params.is_empty() || params == "0" {
                    self.pen.clear();
                } else {
                    self.pen = params.to_owned();
                }
            }
            's' => self.saved = Some((self.row, self.col, self.pen.clone())),
            'u' => {
                if let Some((row, col, pen)) = self.saved.clone() {
                    self.row = row;
                    self.col = col;
                    self.pen = pen;
                }
            }
            _ => {}
        }
        while self.lines.len() <= self.row {
            self.lines.push(Line {
                text: String::new(),
                pen: self.pen.clone(),
            });
        }
    }

    fn feed(&mut self, input: &str) {
        let text = format!("{}{input}", self.pending);
        self.pending.clear();
        let bytes = text.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            let rest = &text[index..];
            if rest.starts_with('\u{1b}') {
                if rest.len() == 1 {
                    self.pending = rest.to_owned();
                    break;
                }
                let next = rest[1..].chars().next().unwrap();
                if next == '[' {
                    let body = &rest[2..];
                    if let Some(end) = body.find(|ch: char| ('@'..='~').contains(&ch)) {
                        let command = body[end..].chars().next().unwrap();
                        self.csi(&body[..end], command);
                        index += 2 + end + command.len_utf8();
                        continue;
                    }
                    if rest.len() > MAX_PENDING {
                    } else {
                        self.pending = rest.to_owned();
                    }
                    break;
                }
                if next == ']' || next == 'P' || next == 'X' || next == '^' || next == '_' {
                    let body = &rest[2..];
                    if let Some(end) = body.find('\u{7}') {
                        index += 2 + end + 1;
                        continue;
                    }
                    if let Some(end) = body.find("\u{1b}\\") {
                        index += 2 + end + 2;
                        continue;
                    }
                    if rest.len() > MAX_PENDING {
                    } else {
                        self.pending = rest.to_owned();
                    }
                    break;
                }
                if next == '7' {
                    self.saved = Some((self.row, self.col, self.pen.clone()));
                    index += 2;
                    continue;
                }
                if next == '8' {
                    if let Some((row, col, pen)) = self.saved.clone() {
                        self.row = row;
                        self.col = col;
                        self.pen = pen;
                    }
                    index += 2;
                    continue;
                }
                index += 1 + next.len_utf8();
                continue;
            }
            let ch = rest.chars().next().unwrap();
            index += ch.len_utf8();
            match ch {
                '\n' => self.newline(),
                '\r' => self.col = 0,
                '\u{8}' => self.col = self.col.saturating_sub(1),
                '\t' => {
                    let next = ((self.col / 8) + 1) * 8;
                    while self.col < next {
                        self.write_char(' ');
                    }
                }
                c if c.is_control() || c == '\u{7f}' => {}
                c => self.write_char(c),
            }
        }
        self.trim();
    }

    fn render(&self) -> String {
        let mut out = String::new();
        if !self.settled.is_empty() {
            out.push_str(&self.settled);
            out.push('\n');
        }
        let mut pen = String::new();
        for (index, line) in self.lines.iter().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            if line.pen != pen {
                if !pen.is_empty() {
                    out.push_str("\u{1b}[0m");
                }
                if !line.pen.is_empty() {
                    out.push_str("\u{1b}[0;");
                    out.push_str(&line.pen);
                    out.push('m');
                }
                pen = line.pen.clone();
            }
            out.push_str(&line.text);
        }
        if !pen.is_empty() {
            out.push_str("\u{1b}[0m");
        }
        let (tail, cut) = terminal_output_tail(&out, TAIL_CHARS);
        RENDER_CUT.with(|flag| flag.store(cut, std::sync::atomic::Ordering::Relaxed));
        tail
    }
}

thread_local! {
    static RENDER_CUT: std::sync::atomic::AtomicBool = const { std::sync::atomic::AtomicBool::new(false) };
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn byte_of_utf16(text: &str, index: usize) -> usize {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        if units >= index {
            return byte;
        }
        let next = units + ch.len_utf16();
        if index < next {
            return byte;
        }
        units = next;
    }
    text.len()
}

fn style_at(text: &str, index: usize) -> (usize, String) {
    let line_start = text[..index].rfind('\n').map(|at| at + 1).unwrap_or(0);
    let mut prefix = String::new();
    let mut cursor = line_start;
    while cursor < index {
        let Some(rel) = text[cursor..].find("\u{1b}[") else {
            break;
        };
        let found = cursor + rel;
        if found >= index {
            break;
        }
        let Some(end_rel) = text[found..].find('m') else {
            break;
        };
        let end = found + end_rel;
        if end >= index {
            return (end + 1, text[found..=end].to_owned());
        }
        prefix = text[found..=end].to_owned();
        cursor = end + 1;
    }
    if prefix == "\u{1b}[0m" {
        prefix.clear();
    }
    (index, prefix)
}

fn previous_chars(text: &str, end: usize) -> Vec<char> {
    let mut chars = Vec::new();
    let mut end = end;
    while end > 0 {
        if text.as_bytes()[end - 1] == b'm' {
            let mut start = end - 1;
            while start > 0 && matches!(text.as_bytes()[start - 1], b'0'..=b'9' | b';' | b':') {
                start -= 1;
            }
            if start >= 2
                && text.as_bytes()[start - 2] == 0x1b
                && text.as_bytes()[start - 1] == b'['
            {
                end = start - 2;
                continue;
            }
        }
        let Some(ch) = text[..end].chars().next_back() else {
            break;
        };
        chars.push(ch);
        end -= ch.len_utf8();
        if chars.len() > 16 {
            break;
        }
    }
    chars
}

fn detached_tail_start(ch: char, preceding: &[char]) -> bool {
    use std::sync::OnceLock;
    static MARK: OnceLock<regex::Regex> = OnceLock::new();
    static MOD: OnceLock<regex::Regex> = OnceLock::new();
    static BASE: OnceLock<regex::Regex> = OnceLock::new();
    static VS: OnceLock<regex::Regex> = OnceLock::new();
    static RI: OnceLock<regex::Regex> = OnceLock::new();
    let mark = MARK
        .get_or_init(|| regex::Regex::new(r"[\p{Mark}\p{Default_Ignorable_Code_Point}]").unwrap());
    let modifier = MOD.get_or_init(|| regex::Regex::new(r"\p{Emoji_Modifier}").unwrap());
    let base = BASE.get_or_init(|| regex::Regex::new(r"\p{Emoji_Modifier_Base}").unwrap());
    let vs = VS.get_or_init(|| regex::Regex::new(r"\p{Variation_Selector}").unwrap());
    let ri = RI.get_or_init(|| regex::Regex::new(r"\p{Regional_Indicator}").unwrap());
    let text = ch.to_string();
    if mark.is_match(&text) {
        return true;
    }
    if modifier.is_match(&text) {
        for prev in preceding {
            if !vs.is_match(&prev.to_string()) {
                return base.is_match(&prev.to_string());
            }
        }
        return false;
    }
    if ri.is_match(&text) {
        let mut odd = false;
        for prev in preceding {
            if !ri.is_match(&prev.to_string()) {
                break;
            }
            odd = !odd;
        }
        return odd;
    }
    false
}

fn terminal_output_tail(text: &str, max_chars: usize) -> (String, bool) {
    let total = utf16_len(text);
    if total <= max_chars {
        return (text.to_owned(), false);
    }
    let start_units = total - max_chars;
    let mut start = byte_of_utf16(text, start_units);
    if start > 0 && text.as_bytes().get(start - 1) == Some(&b'\n') {
        return (text[start..].to_owned(), true);
    }
    if let Some(cut) = text[start..].find('\n') {
        let newline_units = text[..start + cut].encode_utf16().count();
        if newline_units.saturating_sub(start_units) < max_chars / 4 {
            return (text[start + cut + 1..].to_owned(), true);
        }
    }
    let (styled, mut prefix) = style_at(text, start);
    start = styled;
    while start < text.len() {
        if text[start..].starts_with("\u{1b}[") {
            let Some(end_rel) = text[start + 2..].find('m') else {
                break;
            };
            let end = start + 2 + end_rel;
            let seq = &text[start..=end];
            prefix = if seq == "\u{1b}[0m" {
                String::new()
            } else {
                seq.to_owned()
            };
            start = end + 1;
            continue;
        }
        let ch = text[start..].chars().next().unwrap();
        if !detached_tail_start(ch, &previous_chars(text, start)) {
            break;
        }
        start += ch.len_utf8();
    }
    let tail = if start < text.len() {
        format!("{prefix}{}", &text[start..])
    } else {
        String::new()
    };
    (tail, true)
}

pub(crate) fn normalize(text: &str) -> (String, bool) {
    let mut screen = Screen::empty();
    screen.feed(text);
    RENDER_CUT.with(|flag| flag.store(false, std::sync::atomic::Ordering::Relaxed));
    let rendered = screen.render();
    let cut = RENDER_CUT.with(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
    (rendered, screen.truncated || cut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carriage_return_overwrites_the_current_line() {
        let (text, truncated) = normalize("progress 10%\rprogress 90%");
        assert!(!truncated);
        assert_eq!(text, "progress 90%");
    }

    #[test]
    fn sgr_is_preserved_and_reset() {
        let (text, _) = normalize("\u{1b}[31mred\u{1b}[0m plain");
        assert!(text.contains("red"));
        assert!(text.contains("plain"));
        assert!(!text.contains('\u{1b}') || text.contains("[31m") || text.contains("[0;31m"));
    }

    #[test]
    fn erase_line_and_cursor_rewrites_are_folded() {
        let (text, _) = normalize("hello\u{1b}[2K\rworld");
        assert_eq!(text, "world");
        let (moved, _) = normalize("abc\u{1b}[1D\u{1b}[1Dx");
        assert_eq!(moved, "axc");
    }
}
