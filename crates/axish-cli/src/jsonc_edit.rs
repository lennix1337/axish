//! Comment- and format-preserving JSONC parser and surgical span-based editor.
//!
//! Supports standard JSON plus `//` line comments, `/* */` block comments, and
//! trailing commas in objects and arrays. Edits splice only the targeted byte
//! spans so unrelated comments, indentation, key order, and line endings stay
//! intact.

use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMember {
    pub key: String,
    pub key_span: Span,
    pub value: JsoncValue,
    /// Byte index of the `,` immediately following this member's value, if any.
    pub comma: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsoncObject {
    pub open_brace: usize,
    pub close_brace: usize,
    pub members: Vec<ObjectMember>,
}

impl JsoncObject {
    pub fn find_member(&self, key: &str) -> Option<(usize, &ObjectMember)> {
        self.members.iter().enumerate().find(|(_, m)| m.key == key)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsoncKind {
    Object(JsoncObject),
    Array(Vec<JsoncValue>),
    String(String),
    Number,
    Bool(bool),
    Null,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsoncValue {
    pub span: Span,
    pub kind: JsoncKind,
}

impl JsoncValue {
    pub fn as_object(&self) -> Option<&JsoncObject> {
        match &self.kind {
            JsoncKind::Object(obj) => Some(obj),
            _ => None,
        }
    }

    pub fn to_serde_value(&self, src: &str) -> Result<Value, String> {
        match &self.kind {
            JsoncKind::Null => Ok(Value::Null),
            JsoncKind::Bool(b) => Ok(Value::Bool(*b)),
            JsoncKind::String(s) => Ok(Value::String(s.clone())),
            JsoncKind::Number => serde_json::from_str(&src[self.span.start..self.span.end])
                .map_err(|e| format!("invalid number: {e}")),
            JsoncKind::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(item.to_serde_value(src)?);
                }
                Ok(Value::Array(out))
            }
            JsoncKind::Object(obj) => {
                let mut map = Map::new();
                for m in &obj.members {
                    map.insert(m.key.clone(), m.value.to_serde_value(src)?);
                }
                Ok(Value::Object(map))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct JsoncDoc {
    pub root: JsoncValue,
}

impl JsoncDoc {
    pub fn parse(src: &str) -> Result<Self, String> {
        let mut p = Parser::new(src);
        p.skip_bom();
        p.skip_ws_and_comments()?;
        if p.is_eof() {
            return Err("unexpected end of JSON input".to_string());
        }
        let root = p.parse_value()?;
        p.skip_ws_and_comments()?;
        if !p.is_eof() {
            return Err(p.err_here("trailing characters after JSON value"));
        }
        Ok(Self { root })
    }
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_bom(&mut self) {
        if self.src.starts_with('\u{FEFF}') {
            self.pos = '\u{FEFF}'.len_utf8();
        }
    }

    fn line_col(&self, offset: usize) -> (usize, usize) {
        let clamped = offset.min(self.bytes.len());
        let mut line = 1usize;
        let mut col = 1usize;
        for &b in &self.bytes[..clamped] {
            if b == b'\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
        }
        (line, col)
    }

    fn err_here(&self, msg: &str) -> String {
        let (line, col) = self.line_col(self.pos);
        format!("{msg} at line {line} column {col}")
    }

    fn skip_ws_and_comments(&mut self) -> Result<(), String> {
        loop {
            while let Some(b) = self.peek() {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.pos + 1 < self.bytes.len() && self.bytes[self.pos] == b'/' {
                match self.bytes[self.pos + 1] {
                    b'/' => {
                        self.pos += 2;
                        while let Some(b) = self.peek() {
                            if b == b'\n' || b == b'\r' {
                                break;
                            }
                            self.pos += 1;
                        }
                        continue;
                    }
                    b'*' => {
                        let start = self.pos;
                        self.pos += 2;
                        let mut closed = false;
                        while self.pos + 1 < self.bytes.len() {
                            if self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/' {
                                self.pos += 2;
                                closed = true;
                                break;
                            }
                            self.pos += 1;
                        }
                        if !closed {
                            let (line, col) = self.line_col(start);
                            return Err(format!(
                                "unterminated block comment at line {line} column {col}"
                            ));
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            break;
        }
        Ok(())
    }

    fn parse_value(&mut self) -> Result<JsoncValue, String> {
        self.skip_ws_and_comments()?;
        let Some(b) = self.peek() else {
            return Err(self.err_here("unexpected end of JSON input"));
        };
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => {
                let (span, s) = self.parse_string()?;
                Ok(JsoncValue {
                    span,
                    kind: JsoncKind::String(s),
                })
            }
            b't' => self.parse_literal(b"true", JsoncKind::Bool(true)),
            b'f' => self.parse_literal(b"false", JsoncKind::Bool(false)),
            b'n' => self.parse_literal(b"null", JsoncKind::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(self.err_here(&format!("unexpected character '{}'", b as char))),
        }
    }

    fn parse_object(&mut self) -> Result<JsoncValue, String> {
        let open_brace = self.pos;
        self.pos += 1; // '{'
        let mut members = Vec::new();
        loop {
            self.skip_ws_and_comments()?;
            match self.peek() {
                Some(b'}') => {
                    let close_brace = self.pos;
                    self.pos += 1;
                    return Ok(JsoncValue {
                        span: Span {
                            start: open_brace,
                            end: close_brace + 1,
                        },
                        kind: JsoncKind::Object(JsoncObject {
                            open_brace,
                            close_brace,
                            members,
                        }),
                    });
                }
                Some(b'"') => {
                    let (key_span, key) = self.parse_string()?;
                    self.skip_ws_and_comments()?;
                    if self.peek() != Some(b':') {
                        return Err(self.err_here("expected ':' after object key"));
                    }
                    self.pos += 1;
                    let value = self.parse_value()?;
                    self.skip_ws_and_comments()?;
                    let comma = match self.peek() {
                        Some(b',') => {
                            let c = self.pos;
                            self.pos += 1;
                            Some(c)
                        }
                        Some(b'}') => None,
                        _ => return Err(self.err_here("expected ',' or '}' in object")),
                    };
                    members.push(ObjectMember {
                        key,
                        key_span,
                        value,
                        comma,
                    });
                }
                Some(_) => return Err(self.err_here("expected string key or '}' in object")),
                None => return Err(self.err_here("unterminated object")),
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsoncValue, String> {
        let start = self.pos;
        self.pos += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments()?;
            match self.peek() {
                Some(b']') => {
                    let end = self.pos + 1;
                    self.pos = end;
                    return Ok(JsoncValue {
                        span: Span { start, end },
                        kind: JsoncKind::Array(items),
                    });
                }
                None => return Err(self.err_here("unterminated array")),
                Some(_) => {
                    let item = self.parse_value()?;
                    items.push(item);
                    self.skip_ws_and_comments()?;
                    match self.peek() {
                        Some(b',') => {
                            self.pos += 1;
                        }
                        Some(b']') => {}
                        _ => return Err(self.err_here("expected ',' or ']' in array")),
                    }
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<(Span, String), String> {
        let start = self.pos;
        self.pos += 1; // opening '"'
        let mut escaped = false;
        while let Some(b) = self.peek() {
            self.pos += 1;
            if escaped {
                escaped = false;
                continue;
            }
            match b {
                b'\\' => escaped = true,
                b'"' => {
                    let end = self.pos;
                    let raw = &self.src[start..end];
                    let decoded: String = serde_json::from_str(raw).map_err(|e| {
                        let (line, col) = self.line_col(start);
                        format!("invalid string at line {line} column {col}: {e}")
                    })?;
                    return Ok((Span { start, end }, decoded));
                }
                0x00..=0x1F => {
                    return Err(self.err_here("unescaped control character in string"));
                }
                _ => {}
            }
        }
        Err(self.err_here("unterminated string"))
    }

    fn parse_literal(&mut self, expected: &[u8], kind: JsoncKind) -> Result<JsoncValue, String> {
        let start = self.pos;
        if self.bytes[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            Ok(JsoncValue {
                span: Span {
                    start,
                    end: self.pos,
                },
                kind,
            })
        } else {
            Err(self.err_here("invalid literal"))
        }
    }

    fn parse_number(&mut self) -> Result<JsoncValue, String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let end = self.pos;
        let raw = &self.src[start..end];
        serde_json::from_str::<Value>(raw).map_err(|e| {
            let (line, col) = self.line_col(start);
            format!("invalid number '{raw}' at line {line} column {col}: {e}")
        })?;
        Ok(JsoncValue {
            span: Span { start, end },
            kind: JsoncKind::Number,
        })
    }
}

/// Detects the dominant newline sequence (`\r\n` or `\n`) in `src`.
pub fn detect_newline(src: &str) -> &'static str {
    if src.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// Detects the indentation unit used inside `obj` (or falls back to `"  "`).
pub fn detect_indent_unit(src: &str, obj: &JsoncObject) -> String {
    let base = line_indent(src, obj.open_brace);
    for m in &obj.members {
        if has_newline_between(src, obj.open_brace, m.key_span.start) {
            let member_indent = line_indent(src, m.key_span.start);
            if let Some(unit) = member_indent.strip_prefix(base) {
                if !unit.is_empty() {
                    return unit.to_string();
                }
            }
        }
    }
    "  ".to_string()
}

/// Formats a `serde_json::Value` with the given `indent_unit`, `base_indent` for
/// subsequent lines, and `newline` sequence.
pub fn format_value_indented(
    val: &Value,
    base_indent: &str,
    indent_unit: &str,
    newline: &str,
) -> Result<String, String> {
    let pretty = serde_json::to_string_pretty(val).map_err(|e| format!("serialize JSON: {e}"))?;
    let mut out = String::with_capacity(pretty.len() + 32);
    for (idx, line) in pretty.lines().enumerate() {
        if idx > 0 {
            out.push_str(newline);
            out.push_str(base_indent);
        }
        if indent_unit == "  " {
            out.push_str(line);
        } else {
            // Replace leading 2-space indent levels produced by serde_json with `indent_unit`.
            let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
            let levels = leading_spaces / 2;
            let rem = leading_spaces % 2;
            for _ in 0..levels {
                out.push_str(indent_unit);
            }
            for _ in 0..rem {
                out.push(' ');
            }
            out.push_str(&line[leading_spaces..]);
        }
    }
    Ok(out)
}

/// Replaces the byte span of an existing value with `replacement`.
pub fn replace_span(src: &str, span: &Span, replacement: &str) -> String {
    let mut out = String::with_capacity(src.len() + replacement.len());
    out.push_str(&src[..span.start]);
    out.push_str(replacement);
    out.push_str(&src[span.end..]);
    out
}

/// Inserts a new `"key": value` member at the end of `obj`, preserving comments,
/// indentation, and existing trailing commas.
pub fn insert_object_member(
    src: &str,
    obj: &JsoncObject,
    key: &str,
    val: &Value,
    indent_unit: &str,
    newline: &str,
) -> Result<String, String> {
    let key_json = serde_json::to_string(key).map_err(|e| format!("serialize key: {e}"))?;
    let closing_indent = line_indent(src, obj.close_brace);
    let open_indent = line_indent(src, obj.open_brace);

    if obj.members.is_empty() {
        let member_indent = format!("{open_indent}{indent_unit}");
        let formatted_val = format_value_indented(val, &member_indent, indent_unit, newline)?;
        let inside = &src[obj.open_brace + 1..obj.close_brace];
        if !inside.contains('\n') && inside.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\r')) {
            let mut out = String::with_capacity(src.len() + formatted_val.len() + 32);
            out.push_str(&src[..=obj.open_brace]);
            out.push_str(newline);
            out.push_str(&member_indent);
            out.push_str(&key_json);
            out.push_str(": ");
            out.push_str(&formatted_val);
            out.push_str(newline);
            out.push_str(open_indent);
            out.push_str(&src[obj.close_brace..]);
            return Ok(out);
        }

        // Non-empty interior (e.g. comments or blank lines inside `{ ... }`).
        let close_line_ws = scan_back_horiz_ws(src, obj.close_brace);
        let starts_on_new_line = close_line_ws > 0 && src.as_bytes()[close_line_ws - 1] == b'\n';
        let mut out = String::with_capacity(src.len() + formatted_val.len() + 32);
        if starts_on_new_line {
            out.push_str(&src[..close_line_ws]);
            out.push_str(&member_indent);
            out.push_str(&key_json);
            out.push_str(": ");
            out.push_str(&formatted_val);
            out.push_str(newline);
            out.push_str(&src[close_line_ws..]);
        } else {
            out.push_str(&src[..obj.close_brace]);
            out.push_str(newline);
            out.push_str(&member_indent);
            out.push_str(&key_json);
            out.push_str(": ");
            out.push_str(&formatted_val);
            out.push_str(newline);
            out.push_str(closing_indent);
            out.push_str(&src[obj.close_brace..]);
        }
        return Ok(out);
    }

    let last = obj.members.last().expect("non-empty members");
    let is_multiline = has_newline_between(src, obj.open_brace, obj.close_brace);
    if !is_multiline {
        // Single-line object, e.g. `{"other": 1}` or `{"other": 1, }`.
        let compact_val = serde_json::to_string(val).map_err(|e| format!("serialize JSON: {e}"))?;
        let mut out = String::with_capacity(src.len() + compact_val.len() + 16);
        if let Some(comma_pos) = last.comma {
            out.push_str(&src[..=comma_pos]);
            out.push(' ');
            out.push_str(&key_json);
            out.push_str(": ");
            out.push_str(&compact_val);
            out.push_str(&src[comma_pos + 1..]);
        } else {
            out.push_str(&src[..last.value.span.end]);
            out.push_str(", ");
            out.push_str(&key_json);
            out.push_str(": ");
            out.push_str(&compact_val);
            out.push_str(&src[last.value.span.end..]);
        }
        return Ok(out);
    }

    let member_indent = if has_newline_between(src, obj.open_brace, last.key_span.start) {
        line_indent(src, last.key_span.start).to_string()
    } else {
        format!("{open_indent}{indent_unit}")
    };
    let formatted_val = format_value_indented(val, &member_indent, indent_unit, newline)?;
    let close_line_ws = scan_back_horiz_ws(src, obj.close_brace);
    let close_starts_line = close_line_ws > 0 && src.as_bytes()[close_line_ws - 1] == b'\n';

    let mut out = String::with_capacity(src.len() + formatted_val.len() + 32);
    if last.comma.is_none() {
        // Insert separating comma right after the last member's value so any inline
        // comment on the same line stays valid.
        let comma_insert = last.value.span.end;
        if close_starts_line && close_line_ws >= comma_insert {
            out.push_str(&src[..comma_insert]);
            out.push(',');
            out.push_str(&src[comma_insert..close_line_ws]);
            out.push_str(&member_indent);
            out.push_str(&key_json);
            out.push_str(": ");
            out.push_str(&formatted_val);
            out.push_str(newline);
            out.push_str(&src[close_line_ws..]);
        } else {
            // Closing brace is on the same line as the last value.
            out.push_str(&src[..comma_insert]);
            out.push(',');
            out.push_str(&src[comma_insert..obj.close_brace]);
            out.push_str(newline);
            out.push_str(&member_indent);
            out.push_str(&key_json);
            out.push_str(": ");
            out.push_str(&formatted_val);
            out.push_str(newline);
            out.push_str(open_indent);
            out.push_str(&src[obj.close_brace..]);
        }
    } else if close_starts_line {
        out.push_str(&src[..close_line_ws]);
        out.push_str(&member_indent);
        out.push_str(&key_json);
        out.push_str(": ");
        out.push_str(&formatted_val);
        out.push_str(newline);
        out.push_str(&src[close_line_ws..]);
    } else {
        out.push_str(&src[..obj.close_brace]);
        out.push_str(newline);
        out.push_str(&member_indent);
        out.push_str(&key_json);
        out.push_str(": ");
        out.push_str(&formatted_val);
        out.push_str(newline);
        out.push_str(open_indent);
        out.push_str(&src[obj.close_brace..]);
    }
    Ok(out)
}

/// Removes member at `idx` from `obj`, fixing any trailing comma on the previous
/// member when removing the last member, while preserving unrelated comments.
pub fn remove_object_member(src: &str, obj: &JsoncObject, idx: usize) -> String {
    let m = &obj.members[idx];
    let member_end = m.comma.map(|c| c + 1).unwrap_or(m.value.span.end);

    let key_line_ws = scan_back_horiz_ws(src, m.key_span.start);
    let key_starts_line = key_line_ws == 0 || src.as_bytes()[key_line_ws - 1] == b'\n';

    let after_end_ws = scan_fwd_horiz_ws(src, member_end);
    let end_finishes_line = after_end_ws < src.len() && src.as_bytes()[after_end_ws] == b'\n';

    let (del_start, del_end) = if key_starts_line && end_finishes_line {
        (key_line_ws, after_end_ws + 1)
    } else if key_starts_line && after_end_ws == src.len() {
        (key_line_ws, after_end_ws)
    } else {
        // Inline / single-line layout: consume trailing horizontal whitespace after comma
        // when another member follows on the same line.
        let end = if idx + 1 < obj.members.len() {
            scan_fwd_horiz_ws(src, member_end)
        } else {
            member_end
        };
        (m.key_span.start, end)
    };

    let is_last = idx + 1 == obj.members.len();
    if is_last && idx > 0 {
        let prev = &obj.members[idx - 1];
        if let Some(prev_comma) = prev.comma {
            // If `prev` and `m` are on the same line, remove from `prev_comma` through `del_end`.
            if !has_newline_between(src, prev_comma, m.key_span.start)
                && src[prev_comma + 1..m.key_span.start]
                    .bytes()
                    .all(|b| matches!(b, b' ' | b'\t'))
            {
                let mut out = String::with_capacity(src.len());
                out.push_str(&src[..prev_comma]);
                out.push_str(&src[del_end..]);
                return out;
            }
            // Otherwise remove the 1-byte comma on `prev` and the member span separately,
            // preserving any inline comment after `prev_comma` and comments between `prev` and `m`.
            let mut out = String::with_capacity(src.len());
            out.push_str(&src[..prev_comma]);
            out.push_str(&src[prev_comma + 1..del_start]);
            out.push_str(&src[del_end..]);
            return out;
        }
    }

    let mut out = String::with_capacity(src.len());
    out.push_str(&src[..del_start]);
    out.push_str(&src[del_end..]);
    out
}

fn has_newline_between(src: &str, start: usize, end: usize) -> bool {
    src.as_bytes()[start..end].contains(&b'\n')
}

fn scan_back_horiz_ws(src: &str, pos: usize) -> usize {
    let bytes = src.as_bytes();
    let mut i = pos;
    while i > 0 && matches!(bytes[i - 1], b' ' | b'\t') {
        i -= 1;
    }
    i
}

fn scan_fwd_horiz_ws(src: &str, pos: usize) -> usize {
    let bytes = src.as_bytes();
    let mut i = pos;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r') {
        i += 1;
    }
    i
}

fn line_indent(src: &str, pos: usize) -> &str {
    let bytes = src.as_bytes();
    let mut line_start = pos;
    while line_start > 0 && bytes[line_start - 1] != b'\n' {
        line_start -= 1;
    }
    let mut ws_end = line_start;
    while ws_end < bytes.len() && matches!(bytes[ws_end], b' ' | b'\t') {
        ws_end += 1;
    }
    &src[line_start..ws_end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_comments_trailing_commas_and_bom() {
        let raw = "\u{FEFF}// header comment\n{\n  /* block\n     comment */\n  \"servers\": {\n    \"other\": {\n      \"command\": \"other.exe\",\n      \"args\": [\"--flag\",],\n    },\n  },\n}\n";
        let doc = JsoncDoc::parse(raw).expect("valid jsonc");
        let val = doc.root.to_serde_value(raw).unwrap();
        assert_eq!(val["servers"]["other"]["command"], "other.exe");
        assert_eq!(val["servers"]["other"]["args"], json!(["--flag"]));
    }

    #[test]
    fn rejects_malformed_jsonc() {
        for bad in [
            "",
            "   // only comment",
            "{ not valid json",
            "{\"a\": 1} trailing",
            "{ /* unterminated",
            "{\"a\": [1,,2]}",
            "{\"a\": \"unterminated}",
        ] {
            assert!(
                JsoncDoc::parse(bad).is_err(),
                "expected error for malformed input: {bad:?}"
            );
        }
    }

    #[test]
    fn insert_and_remove_preserve_comments_and_indentation() {
        let raw = "// Top comment\n{\n    /* Keep block comment */\n    \"servers\": {\n        \"other\": {\n            \"command\": \"other.exe\"\n        } // inline comment\n    }\n}\n";
        let doc = JsoncDoc::parse(raw).unwrap();
        let root = doc.root.as_object().unwrap();
        let (_, servers_member) = root.find_member("servers").unwrap();
        let servers = servers_member.value.as_object().unwrap();
        let indent = detect_indent_unit(raw, servers);
        assert_eq!(indent, "    ");

        let inserted = insert_object_member(
            raw,
            servers,
            "axish",
            &json!({"type": "stdio", "command": "axish.exe", "args": ["--mcp"]}),
            &indent,
            "\n",
        )
        .unwrap();
        assert!(inserted.contains("// Top comment"));
        assert!(inserted.contains("/* Keep block comment */"));
        assert!(inserted.contains("// inline comment"));
        assert!(inserted.contains("        \"axish\": {"));

        let doc2 = JsoncDoc::parse(&inserted).unwrap();
        let val2 = doc2.root.to_serde_value(&inserted).unwrap();
        assert_eq!(val2["servers"]["axish"]["command"], "axish.exe");
        assert_eq!(val2["servers"]["other"]["command"], "other.exe");

        // Remove axish and verify comments and sibling remain intact
        let servers2 = doc2
            .root
            .as_object()
            .unwrap()
            .find_member("servers")
            .unwrap()
            .1
            .value
            .as_object()
            .unwrap();
        let (axish_idx, _) = servers2.find_member("axish").unwrap();
        let removed = remove_object_member(&inserted, servers2, axish_idx);
        assert!(removed.contains("// Top comment"));
        assert!(removed.contains("/* Keep block comment */"));
        assert!(removed.contains("// inline comment"));
        assert!(!removed.contains("axish"));

        let doc3 = JsoncDoc::parse(&removed).unwrap();
        let val3 = doc3.root.to_serde_value(&removed).unwrap();
        assert!(val3["servers"].get("axish").is_none());
        assert_eq!(val3["servers"]["other"]["command"], "other.exe");
    }
}
