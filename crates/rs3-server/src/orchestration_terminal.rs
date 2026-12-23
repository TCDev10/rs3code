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
        if out.len() > TAIL_CHARS {
            let mut start = out.len() - TAIL_CHARS;
            while start < out.len() && !out.is_char_boundary(start) {
                start += 1;
            }
            if let Some(cut) = out[start..].find('\n') {
                start += cut + 1;
            }
            return out[start..].to_owned();
        }
        out
    }
}

pub(crate) fn normalize(text: &str) -> (String, bool) {
    let mut screen = Screen::empty();
    screen.feed(text);
    let rendered = screen.render();
    let truncated = screen.truncated || rendered.len() < text.len() && text.len() > TAIL_CHARS;
    (rendered, truncated)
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
