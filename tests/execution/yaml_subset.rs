//! The YAML the published OpenAPI documents are written in, read into JSON
//! values for the schema checks in `published_schemas`. The repository carries
//! no YAML crate, so this reads the subset the documents use: block mappings
//! and sequences, flow mappings and sequences, plain, single- and
//! double-quoted scalars, folded and literal block scalars, and comments. It
//! refuses everything else (anchors, aliases, tags, multiple documents, tabs,
//! YAML 1.1 booleans such as `yes`, duplicate keys) instead of guessing, so a
//! document can never be read differently from a full YAML parser without the
//! tests failing.

use serde_json::{Map, Number, Value};

pub(crate) fn parse(source: &str, file: &str) -> Value {
    let mut parser = Parser {
        file,
        lines: source.split('\n').map(|line| Line { indent: 0, text: line.trim_end_matches('\r').to_owned(), number: 0 }).collect(),
        at: 0,
    };
    for (index, line) in parser.lines.iter_mut().enumerate() {
        line.number = index + 1;
        assert!(!line.text.contains('\t'), "{file}:{}: tabs are not supported", line.number);
        line.indent = line.text.len() - line.text.trim_start_matches(' ').len();
    }
    parser.skip_blank();
    let value = match parser.peek() {
        Some(line) => {
            let indent = line.indent;
            parser.node(indent)
        }
        None => Value::Null,
    };
    parser.skip_blank();
    if let Some(line) = parser.peek() {
        parser.fail(line.number, "content after the document");
    }
    value
}

struct Line {
    indent: usize,
    text: String,
    number: usize,
}

struct Parser<'a> {
    file: &'a str,
    lines: Vec<Line>,
    at: usize,
}

impl Parser<'_> {
    fn fail(&self, line: usize, message: &str) -> ! {
        panic!("{}:{line}: {message}, which the YAML subset reader does not support", self.file)
    }

    /// The content of a line without its indentation or trailing comment.
    fn content(&self, line: &Line) -> String {
        strip_comment(&line.text[line.indent..]).trim_end().to_owned()
    }

    fn skip_blank(&mut self) {
        while let Some(line) = self.lines.get(self.at) {
            let content = self.content(line);
            if !content.is_empty() {
                if content == "---" || content == "..." || content.starts_with('%') {
                    self.fail(line.number, "a document marker or directive");
                }
                return;
            }
            self.at += 1;
        }
    }

    fn peek(&self) -> Option<&Line> {
        self.lines.get(self.at)
    }

    /// The node starting at the current line, which is indented by `indent`.
    fn node(&mut self, indent: usize) -> Value {
        let line = &self.lines[self.at];
        let content = self.content(line);
        if content == "-" || content.starts_with("- ") {
            self.sequence(indent)
        } else if split_key(&content).is_some() {
            self.mapping(indent)
        } else {
            let number = line.number;
            self.at += 1;
            let text = self.continued(content, indent.saturating_sub(1), number);
            scalar_or_flow(&text, self.file, number)
        }
    }

    fn sequence(&mut self, indent: usize) -> Value {
        let mut items = Vec::new();
        loop {
            self.skip_blank();
            let Some(line) = self.peek() else { break };
            if line.indent != indent {
                if line.indent > indent {
                    self.fail(line.number, "a sequence item indented past its siblings");
                }
                break;
            }
            let content = self.content(line);
            if !(content == "-" || content.starts_with("- ")) {
                break;
            }
            let number = line.number;
            let rest = content[1..].trim_start();
            if rest.is_empty() {
                self.at += 1;
                self.skip_blank();
                match self.peek() {
                    Some(next) if next.indent > indent => {
                        let child = next.indent;
                        items.push(self.node(child));
                    }
                    _ => items.push(Value::Null),
                }
                continue;
            }
            // `- key: value` or `- - item`: the rest of the line starts a
            // node at its own column.
            let column = indent + (content.len() - rest.len());
            let original = line.text.clone();
            self.lines[self.at].text = format!("{}{}", " ".repeat(column), &original[column..]);
            self.lines[self.at].indent = column;
            let nested = rest.starts_with("- ") || rest == "-" || split_key(rest).is_some();
            if nested {
                items.push(self.node(column));
            } else {
                self.at += 1;
                let text = self.continued(rest.to_owned(), indent, number);
                items.push(scalar_or_flow(&text, self.file, number));
            }
        }
        Value::Array(items)
    }

    fn mapping(&mut self, indent: usize) -> Value {
        let mut members = Map::new();
        loop {
            self.skip_blank();
            let Some(line) = self.peek() else { break };
            if line.indent != indent {
                if line.indent > indent {
                    self.fail(line.number, "a mapping key indented past its siblings");
                }
                break;
            }
            let content = self.content(line);
            let number = line.number;
            if content == "-" || content.starts_with("- ") {
                break;
            }
            let Some((key, rest)) = split_key(&content) else {
                self.fail(number, "a line that is neither a key nor a sequence item");
            };
            let key = match scalar_or_flow(key, self.file, number) {
                Value::String(key) => key,
                Value::Number(number) => number.to_string(),
                other => self.fail(number, &format!("the non-string key {other}")),
            };
            let rest = rest.trim().to_owned();
            self.at += 1;
            let value = if rest.is_empty() {
                self.skip_blank();
                match self.peek() {
                    Some(next) if next.indent > indent => {
                        let child = next.indent;
                        self.node(child)
                    }
                    // A sequence may sit at its key's indentation.
                    Some(next) if next.indent == indent && {
                        let next = self.content(next);
                        next == "-" || next.starts_with("- ")
                    } =>
                    {
                        self.sequence(indent)
                    }
                    _ => Value::Null,
                }
            } else if let Some(style) = block_scalar_style(&rest) {
                self.block_scalar(style, indent, number)
            } else {
                let text = self.continued(rest, indent, number);
                scalar_or_flow(&text, self.file, number)
            };
            if members.insert(key.clone(), value).is_some() {
                self.fail(number, &format!("the duplicate key {key:?}"));
            }
        }
        Value::Object(members)
    }

    /// A plain or flow value with the lines that continue it: flow
    /// collections until their brackets close, plain scalars over more
    /// indented lines, folded with single spaces.
    fn continued(&mut self, mut text: String, indent: usize, number: usize) -> String {
        if text.starts_with('{') || text.starts_with('[') {
            while !balanced(&text) {
                let Some(line) = self.lines.get(self.at) else { self.fail(number, "an unclosed flow collection") };
                text.push(' ');
                text.push_str(self.content(line).trim());
                self.at += 1;
            }
            return text;
        }
        if text.starts_with('"') || text.starts_with('\'') {
            return text;
        }
        loop {
            let Some(line) = self.lines.get(self.at) else { break };
            let content = self.content(line);
            if content.is_empty() || line.indent <= indent {
                break;
            }
            if split_key(&content).is_some() || content.starts_with("- ") || content.starts_with('#') {
                self.fail(line.number, "a continuation line that reads as structure");
            }
            text.push(' ');
            text.push_str(content.trim());
            self.at += 1;
        }
        text
    }

    fn block_scalar(&mut self, (folded, chomp): (bool, Chomp), indent: usize, number: usize) -> Value {
        let mut body: Vec<String> = Vec::new();
        let mut content_indent = None;
        while let Some(line) = self.lines.get(self.at) {
            let blank = line.text.trim().is_empty();
            if !blank && line.indent <= indent {
                break;
            }
            if blank {
                body.push(String::new());
            } else {
                let start = *content_indent.get_or_insert(line.indent);
                if line.indent < start {
                    self.fail(line.number, "a block scalar line indented less than its first line");
                }
                body.push(line.text[start..].to_owned());
            }
            self.at += 1;
        }
        if content_indent.is_none() {
            self.fail(number, "an empty block scalar");
        }
        let trailing = body.iter().rev().take_while(|line| line.is_empty()).count();
        body.truncate(body.len() - trailing);
        let mut text = String::new();
        if folded {
            let mut previous_blank = false;
            for (index, line) in body.iter().enumerate() {
                if line.starts_with(' ') {
                    self.fail(number, "a more indented line in a folded block scalar");
                }
                if line.is_empty() {
                    text.push('\n');
                    previous_blank = true;
                } else {
                    if index > 0 && !previous_blank {
                        text.push(' ');
                    }
                    text.push_str(line);
                    previous_blank = false;
                }
            }
        } else {
            text = body.join("\n");
        }
        match chomp {
            Chomp::Strip => {}
            Chomp::Clip => text.push('\n'),
            Chomp::Keep => self.fail(number, "a keep-chomping block scalar"),
        }
        Value::String(text)
    }
}

#[derive(Clone, Copy)]
enum Chomp {
    Clip,
    Strip,
    Keep,
}

fn block_scalar_style(text: &str) -> Option<(bool, Chomp)> {
    let folded = match text.as_bytes().first()? {
        b'>' => true,
        b'|' => false,
        _ => return None,
    };
    let chomp = match &text[1..] {
        "" => Chomp::Clip,
        "-" => Chomp::Strip,
        "+" => Chomp::Keep,
        _ => return None,
    };
    Some((folded, chomp))
}

/// `text` without a ` #` comment, ignoring `#` inside quotes.
fn strip_comment(text: &str) -> &str {
    let bytes = text.as_bytes();
    let mut quote = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(b'"') if byte == b'\\' => index += 1,
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None if byte == b'"' || byte == b'\'' => {
                // A quote opens a scalar only at a token start.
                let start = index == 0 || matches!(bytes[index - 1], b' ' | b'[' | b'{' | b',' | b':');
                if start {
                    quote = Some(byte);
                }
            }
            None if byte == b'#' && (index == 0 || bytes[index - 1] == b' ') => return &text[..index],
            None => {}
        }
        index += 1;
    }
    text
}

/// Splits `key: rest` at the first mapping indicator outside quotes and
/// brackets, or `None` when the line is not a mapping entry.
fn split_key(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    if matches!(bytes.first(), Some(b'{' | b'[' | b'|' | b'>')) {
        return None;
    }
    if matches!(bytes.first(), Some(b'"' | b'\'')) {
        let end = quoted_end(text)?;
        let rest = &text[end..];
        return if rest == ":" || rest.starts_with(": ") { Some((&text[..end], &rest[1..])) } else { None };
    }
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b':' && (index + 1 == bytes.len() || bytes[index + 1] == b' ') {
            return Some((&text[..index], &text[index + 1..]));
        }
        index += 1;
    }
    None
}

/// The byte index just past the quoted scalar that starts `text`.
fn quoted_end(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let open = bytes[0];
    let mut index = 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' if open == b'"' => index += 1,
            b'\'' if open == b'\'' && bytes.get(index + 1) == Some(&b'\'') => index += 1,
            byte if byte == open => return Some(index + 1),
            _ => {}
        }
        index += 1;
    }
    None
}

fn balanced(text: &str) -> bool {
    let mut depth = 0i32;
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' | b'\'' if index == 0 || matches!(bytes[index - 1], b' ' | b'[' | b'{' | b',' | b':') => {
                match quoted_end(&text[index..]) {
                    Some(end) => index += end - 1,
                    None => return false,
                }
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            _ => {}
        }
        index += 1;
    }
    depth <= 0
}

fn scalar_or_flow(text: &str, file: &str, line: usize) -> Value {
    let mut flow = Flow { text: text.as_bytes(), source: text, at: 0, file, line };
    let value = flow.value(false);
    flow.space();
    if flow.at != flow.text.len() {
        flow.fail("trailing content after a value");
    }
    value
}

struct Flow<'a> {
    text: &'a [u8],
    source: &'a str,
    at: usize,
    file: &'a str,
    line: usize,
}

impl Flow<'_> {
    fn fail(&self, message: &str) -> ! {
        panic!("{}:{}: {message} in {:?}, which the YAML subset reader does not support", self.file, self.line, self.source)
    }

    fn space(&mut self) {
        while self.text.get(self.at) == Some(&b' ') {
            self.at += 1;
        }
    }

    fn value(&mut self, in_flow: bool) -> Value {
        self.space();
        match self.text.get(self.at) {
            Some(b'{') => self.mapping(),
            Some(b'[') => self.sequence(),
            Some(b'"' | b'\'') => Value::String(self.quoted()),
            Some(_) => self.plain(in_flow),
            None => Value::Null,
        }
    }

    fn mapping(&mut self) -> Value {
        self.at += 1;
        let mut members = Map::new();
        loop {
            self.space();
            if self.text.get(self.at) == Some(&b'}') {
                self.at += 1;
                return Value::Object(members);
            }
            let key = match self.text.get(self.at) {
                Some(b'"' | b'\'') => self.quoted(),
                _ => {
                    let start = self.at;
                    while let Some(&byte) = self.text.get(self.at) {
                        if byte == b':' && matches!(self.text.get(self.at + 1), Some(b' ' | b',' | b'}') | None) {
                            break;
                        }
                        if matches!(byte, b',' | b'{' | b'}' | b'[' | b']') {
                            self.fail("a flow mapping key without a value");
                        }
                        self.at += 1;
                    }
                    self.source[start..self.at].trim().to_owned()
                }
            };
            self.space();
            if self.text.get(self.at) != Some(&b':') {
                self.fail("a flow mapping key without a value");
            }
            self.at += 1;
            let value = self.value(true);
            if members.insert(key.clone(), value).is_some() {
                self.fail(&format!("the duplicate key {key:?}"));
            }
            self.space();
            match self.text.get(self.at) {
                Some(b',') => self.at += 1,
                Some(b'}') => {}
                _ => self.fail("a flow mapping that does not continue"),
            }
        }
    }

    fn sequence(&mut self) -> Value {
        self.at += 1;
        let mut items = Vec::new();
        loop {
            self.space();
            if self.text.get(self.at) == Some(&b']') {
                self.at += 1;
                return Value::Array(items);
            }
            items.push(self.value(true));
            self.space();
            match self.text.get(self.at) {
                Some(b',') => self.at += 1,
                Some(b']') => {}
                _ => self.fail("a flow sequence that does not continue"),
            }
        }
    }

    fn quoted(&mut self) -> String {
        let open = self.text[self.at];
        let Some(end) = quoted_end(&self.source[self.at..]) else { self.fail("an unterminated quoted scalar") };
        let inner = &self.source[self.at + 1..self.at + end - 1];
        self.at += end;
        if open == b'\'' {
            return inner.replace("''", "'");
        }
        let mut text = String::new();
        let mut characters = inner.chars();
        while let Some(character) = characters.next() {
            if character != '\\' {
                text.push(character);
                continue;
            }
            match characters.next() {
                Some('\\') => text.push('\\'),
                Some('"') => text.push('"'),
                Some('/') => text.push('/'),
                Some('n') => text.push('\n'),
                Some('t') => text.push('\t'),
                Some('u') => {
                    let hex: String = characters.by_ref().take(4).collect();
                    let code = u32::from_str_radix(&hex, 16).unwrap_or_else(|_| self.fail("a malformed \\u escape"));
                    text.push(char::from_u32(code).unwrap_or_else(|| self.fail("a surrogate \\u escape")));
                }
                _ => self.fail("a double-quoted escape"),
            }
        }
        text
    }

    fn plain(&mut self, in_flow: bool) -> Value {
        let start = self.at;
        while let Some(&byte) = self.text.get(self.at) {
            if in_flow && matches!(byte, b',' | b']' | b'}') {
                break;
            }
            if in_flow && byte == b':' && matches!(self.text.get(self.at + 1), Some(b' ' | b',' | b'}' | b']') | None) {
                self.fail("a flow mapping entry inside a flow sequence");
            }
            self.at += 1;
        }
        let text = self.source[start..self.at].trim();
        if text.starts_with(['&', '*', '!', '@', '`', '%', '|', '>', '?']) {
            self.fail("an anchor, alias, tag or reserved indicator");
        }
        if !in_flow && (text.contains(['{', '}', '[', ']']) && text.starts_with(['{', '['])) {
            self.fail("a malformed flow collection");
        }
        resolve(text).unwrap_or_else(|| self.fail("an ambiguous plain scalar"))
    }
}

/// The JSON value of a plain scalar under the YAML 1.2 core schema, or `None`
/// for a scalar that YAML 1.1 readers resolve differently.
fn resolve(text: &str) -> Option<Value> {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Some(Value::Null),
        "true" | "True" | "TRUE" => return Some(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Some(Value::Bool(false)),
        _ => {}
    }
    let lower = text.to_ascii_lowercase();
    if ["yes", "no", "on", "off", "y", "n", ".inf", "-.inf", "+.inf", ".nan"].contains(&lower.as_str())
        || lower.starts_with("0x")
        || lower.starts_with("0o")
        || lower.starts_with("0b")
    {
        return None;
    }
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        if digits.len() > 1 && digits.starts_with('0') {
            return None;
        }
        return text.trim_start_matches('+').parse::<i64>().ok().map(Value::from).or_else(|| text.parse::<u64>().ok().map(Value::from));
    }
    let date = text.len() >= 10
        && text.as_bytes()[..10].iter().enumerate().all(|(index, byte)| if index == 4 || index == 7 { *byte == b'-' } else { byte.is_ascii_digit() });
    if date {
        return None;
    }
    let numeric = !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'-' | b'+'))
        && digits.bytes().next().is_some_and(|byte| byte.is_ascii_digit() || byte == b'.');
    if numeric {
        if let Ok(number) = text.parse::<f64>() {
            return Number::from_f64(number).map(Value::Number);
        }
    }
    Some(Value::String(text.to_owned()))
}
