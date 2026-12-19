//! Published PHP's `WorkflowVisibilityQuery`: a Temporal-style filter over a
//! run's system fields and its typed search attributes. A plain term is not
//! a query; the caller keeps its free-text search for it.
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use super::search_attribute_upserts::{Typed, parse_datetime};

/// A parsed literal, as PHP's `parseLiteral` returns it.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Literal {
    Text(String),
    Bool(bool),
    Int(i64),
    Float(f64),
    List(Vec<Literal>),
}

#[derive(Clone, Debug, PartialEq)]
struct Comparison {
    field: String,
    operator: &'static str,
    literal: Literal,
    bare: bool,
}

/// A query's comparisons: groups joined by `OR`, each joined by `AND`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Parsed(Vec<Vec<Comparison>>);

fn invalid(message: impl Into<String>) -> String {
    message.into()
}

fn identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// PHP's `looksLikeVisibilityQuery`.
fn looks_like_query(query: &str) -> bool {
    let bytes = query.as_bytes();
    let starts_identifier = |index: usize| {
        bytes[index].is_ascii_alphabetic() && (index == 0 || !word(bytes[index - 1]))
    };
    for start in 0..bytes.len() {
        if !starts_identifier(start) {
            continue;
        }
        let mut end = start;
        while end < bytes.len() && word(bytes[end]) {
            end += 1;
        }
        let rest = query[end..].trim_start();
        if rest.starts_with(['=', '<', '>']) || rest.starts_with("!=") {
            return true;
        }
        if end < bytes.len() && bytes[end].is_ascii_whitespace() {
            let after = rest;
            if after.as_bytes().get(..2).is_some_and(|head| head.eq_ignore_ascii_case(b"IN"))
                && after[2..].trim_start().starts_with('(')
            {
                return true;
            }
        }
        let name = &query[start..end];
        if name.eq_ignore_ascii_case("NOT")
            && end < bytes.len()
            && bytes[end].is_ascii_whitespace()
            && rest.chars().next().is_some_and(|first| first.is_ascii_alphabetic())
        {
            let before = query[..start].trim_end();
            let before_bytes = before.as_bytes();
            if before_bytes.is_empty()
                || (before_bytes.len() >= 3
                    && before_bytes[before_bytes.len() - 3..].eq_ignore_ascii_case(b"AND")
                    && (before_bytes.len() == 3 || !word(before_bytes[before_bytes.len() - 4]))
                    && start > before.len())
            {
                return true;
            }
        }
    }
    false
}

/// PHP's `splitConditionsByKeyword`: `None` for an empty part, an
/// unbalanced parenthesis or an unterminated quote.
fn split_by_keyword(query: &str, keyword: &str) -> Option<Vec<String>> {
    if query.is_empty() {
        return None;
    }
    let bytes = query.as_bytes();
    let mut parts = Vec::new();
    let mut current = Vec::new();
    let mut quote = None;
    let mut depth = 0i64;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(open) = quote {
            current.push(byte);
            if byte == b'\\' && index + 1 < bytes.len() {
                index += 1;
                current.push(bytes[index]);
            } else if byte == open {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            b'"' | b'\'' => quote = Some(byte),
            _ => {}
        }
        let keyword_here = depth == 0
            && !matches!(byte, b'(' | b')' | b'"' | b'\'')
            && bytes.len() >= index + keyword.len()
            && query.is_char_boundary(index)
            && query.is_char_boundary(index + keyword.len())
            && query[index..index + keyword.len()].eq_ignore_ascii_case(keyword)
            && (index == 0 || !word(bytes[index - 1]))
            && bytes.get(index + keyword.len()).is_none_or(|after| !word(*after));
        if keyword_here {
            let part = String::from_utf8_lossy(&current).trim().to_owned();
            if part.is_empty() {
                return None;
            }
            parts.push(part);
            current.clear();
            index += keyword.len();
            continue;
        }
        current.push(byte);
        index += 1;
    }
    let part = String::from_utf8_lossy(&current).trim().to_owned();
    if quote.is_some() || depth != 0 || part.is_empty() {
        return None;
    }
    parts.push(part);
    Some(parts)
}

/// PHP's `stripcslashes` for the escapes a query literal can carry.
fn strip_c_slashes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('a') => out.push('\x07'),
            Some('v') => out.push('\x0b'),
            Some('b') => out.push('\x08'),
            Some('f') => out.push('\x0c'),
            Some('x') => {
                let mut digits = String::new();
                while digits.len() < 2 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
                    digits.push(chars.next().expect("peeked"));
                }
                match u8::from_str_radix(&digits, 16) {
                    Ok(value) if !digits.is_empty() => out.push(char::from(value)),
                    _ => out.push('x'),
                }
            }
            Some(digit @ '0'..='7') => {
                let mut digits = digit.to_string();
                while digits.len() < 3 && chars.peek().is_some_and(|next| ('0'..='7').contains(next)) {
                    digits.push(chars.next().expect("peeked"));
                }
                out.push(char::from(u8::from_str_radix(&digits, 8).unwrap_or(0)));
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// PHP's `parseLiteral`; `None` is its invalid literal.
fn parse_literal(raw: &str) -> Option<Literal> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let first = raw.as_bytes()[0];
    if (first == b'"' || first == b'\'') && raw.len() >= 2 && raw.as_bytes()[raw.len() - 1] == first {
        return Some(Literal::Text(strip_c_slashes(&raw[1..raw.len() - 1])));
    }
    if raw.eq_ignore_ascii_case("true") {
        return Some(Literal::Bool(true));
    }
    if raw.eq_ignore_ascii_case("false") {
        return Some(Literal::Bool(false));
    }
    let unsigned = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    if !unsigned.is_empty() && unsigned.bytes().all(|byte| byte.is_ascii_digit()) {
        // PHP's (int) saturates an out-of-range decimal string.
        return Some(Literal::Int(raw.parse::<i64>().unwrap_or(if raw.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        })));
    }
    if float_literal(unsigned) {
        return raw.parse::<f64>().ok().map(Literal::Float);
    }
    if raw.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte)) {
        return Some(Literal::Text(raw.to_owned()));
    }
    None
}

/// `\d+\.\d*`, `\.\d+`, and either with an exponent, or `\d+[eE][+-]?\d+`.
fn float_literal(text: &str) -> bool {
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, fraction)) => {
            (digits(whole) && (fraction.is_empty() || digits(fraction))) || (whole.is_empty() && digits(fraction))
        }
        None => exponent.is_some() && digits(mantissa),
    };
    mantissa_ok && exponent.is_none_or(|exponent| digits(exponent.strip_prefix(['+', '-']).unwrap_or(exponent)))
}

/// PHP's `splitCommaList`: `None` for an empty item or an unterminated quote.
fn split_commas(raw: &str) -> Option<Vec<String>> {
    let bytes = raw.as_bytes();
    let mut parts = Vec::new();
    let mut current = Vec::new();
    let mut quote = None;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(open) = quote {
            current.push(byte);
            if byte == b'\\' && index + 1 < bytes.len() {
                index += 1;
                current.push(bytes[index]);
            } else if byte == open {
                quote = None;
            }
        } else if byte == b'"' || byte == b'\'' {
            quote = Some(byte);
            current.push(byte);
        } else if byte == b',' {
            let part = String::from_utf8_lossy(&current).trim().to_owned();
            if part.is_empty() {
                return None;
            }
            parts.push(part);
            current.clear();
        } else {
            current.push(byte);
        }
        index += 1;
    }
    let part = String::from_utf8_lossy(&current).trim().to_owned();
    if quote.is_some() || part.is_empty() {
        return None;
    }
    parts.push(part);
    Some(parts)
}

const OPERATORS: [&str; 6] = ["!=", ">=", "<=", "=", ">", "<"];

fn apply_negations(cmp: Comparison, negations: usize) -> Comparison {
    if negations == 0 {
        return cmp;
    }
    if (cmp.bare && cmp.operator == "=") || negations % 2 == 1 {
        return invert(cmp);
    }
    cmp
}

fn parse_predicate(part: &str) -> Result<Option<Comparison>, String> {
    let mut part = part.trim();
    let mut negations = 0usize;
    while part.as_bytes().len() > 4
        && part.as_bytes()[..3].eq_ignore_ascii_case(b"NOT")
        && part.as_bytes()[3].is_ascii_whitespace()
    {
        negations += 1;
        part = part[3..].trim_start();
    }
    let name_end = part.find(|character: char| !(character.is_ascii_alphanumeric() || character == '_')).unwrap_or(part.len());
    let name = &part[..name_end];
    if !identifier(name) {
        return Ok(None);
    }
    let rest = part[name_end..].trim_start();
    if let Some(operator) = OPERATORS.iter().find(|operator| rest.starts_with(**operator)) {
        let literal_text = rest[operator.len()..].trim_start();
        if literal_text.is_empty() {
            return Ok(None);
        }
        let literal = parse_literal(literal_text)
            .ok_or_else(|| invalid(format!("Visibility query literal [{}] is not valid.", literal_text.trim())))?;
        return Ok(Some(apply_negations(Comparison { field: name.to_owned(), operator, literal, bare: false }, negations)));
    }
    if name_end < part.len()
        && part.as_bytes()[name_end].is_ascii_whitespace()
        && rest.as_bytes().get(..2).is_some_and(|head| head.eq_ignore_ascii_case(b"IN"))
    {
        let list = rest[2..].trim_start();
        if let Some(inner) = list.strip_prefix('(').and_then(|list| list.strip_suffix(')')) {
            let literals = split_commas(inner)
                .and_then(|parts| parts.iter().map(|part| parse_literal(part)).collect::<Option<Vec<_>>>())
                .filter(|literals| !literals.is_empty())
                .ok_or_else(|| invalid(format!("Visibility query literal list [{}] is not valid.", inner.trim())))?;
            return Ok(Some(apply_negations(
                Comparison {
                    field: name.to_owned(),
                    operator: "IN",
                    literal: Literal::List(literals),
                    bare: false,
                },
                negations,
            )));
        }
    }
    if rest.is_empty() {
        return Ok(Some(apply_negations(
            Comparison {
                field: name.to_owned(),
                operator: "=",
                literal: Literal::Bool(true),
                bare: true,
            },
            negations,
        )));
    }
    Ok(None)
}

fn invert(mut comparison: Comparison) -> Comparison {
    if comparison.bare && comparison.operator == "=" {
        comparison.literal = Literal::Bool(false);
        return comparison;
    }
    comparison.operator = match comparison.operator {
        "=" => "!=",
        "!=" => "=",
        ">" => "<=",
        ">=" => "<",
        "<" => ">=",
        "<=" => ">",
        "IN" => "NOT IN",
        "NOT IN" => "IN",
        other => other,
    };
    comparison
}

/// PHP's `parse`: `Ok(None)` for a plain search term.
pub(super) fn parse(query: &str) -> Result<Option<Parsed>, String> {
    let query = query.trim();
    if !looks_like_query(query) {
        return Ok(None);
    }
    let predicates = || invalid("Visibility query predicates must use: Field = literal.");
    let mut groups = Vec::new();
    for group in split_by_keyword(query, "OR").ok_or_else(predicates)? {
        let mut comparisons = Vec::new();
        for part in split_by_keyword(&group, "AND").ok_or_else(predicates)? {
            comparisons.push(parse_predicate(&part)?.ok_or_else(predicates)?);
        }
        groups.push(comparisons);
    }
    Ok(Some(Parsed(groups)))
}

/// A system column of a run, as `SYSTEM_COLUMNS` maps it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Column {
    WorkflowType,
    WorkflowId,
    RunId,
    TaskQueue,
    Compatibility,
    StartedAt,
    ClosedAt,
}

impl Column {
    fn named(field: &str) -> Option<(Self, &'static str)> {
        Some(match field {
            "WorkflowType" => (Self::WorkflowType, "keyword"),
            "WorkflowId" => (Self::WorkflowId, "keyword"),
            "RunId" => (Self::RunId, "keyword"),
            "TaskQueue" => (Self::TaskQueue, "keyword"),
            "BuildId" | "BuildIds" => (Self::Compatibility, "keyword"),
            "StartTime" | "ExecutionTime" => (Self::StartedAt, "datetime"),
            "CloseTime" => (Self::ClosedAt, "datetime"),
            _ => return None,
        })
    }
}

/// A coerced comparison value.
#[derive(Clone, Debug, PartialEq)]
enum Coerced {
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Time(DateTime<Utc>),
}

#[derive(Clone, Debug, PartialEq)]
enum Check {
    /// `status` or `status_bucket` compared for equality.
    Status { bucket: bool, value: String, equal: bool },
    Column { column: Column, operator: &'static str, values: Vec<Coerced> },
    Attribute { key: String, kind: &'static str, operator: &'static str, values: Vec<Coerced> },
}

/// A query checked against the namespace's definitions.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Compiled(Vec<Vec<Check>>);

fn value_error(field: &str, expected: &str) -> String {
    format!("[{field}] must be compared with {expected}.")
}

fn equality(operator: &str, field: &str) -> Result<(), String> {
    if matches!(operator, "=" | "!=") {
        Ok(())
    } else {
        Err(format!("[{field}] only supports equality comparisons."))
    }
}

/// PHP's `normalizeSearchAttributeType`.
fn query_type(kind: &str) -> Result<&'static str, String> {
    Ok(match kind {
        "keyword" => "keyword",
        "keyword_list" => "keyword_list",
        "string" | "text" => "text",
        "int" => "int",
        "bool" => "bool",
        "datetime" => "datetime",
        "double" | "float" => "double",
        other => return Err(format!("Search attribute type [{other}] is not supported in visibility queries.")),
    })
}

fn coerce(literal: &Literal, kind: &str, field: &str) -> Result<Coerced, String> {
    Ok(match kind {
        "keyword" | "keyword_list" | "text" => Coerced::Text(match literal {
            Literal::Bool(flag) => if *flag { "true" } else { "false" }.to_owned(),
            Literal::Text(text) => text.clone(),
            Literal::Int(number) => number.to_string(),
            Literal::Float(number) => php_float_string(*number),
            Literal::List(_) => return Err(value_error(field, "a string literal")),
        }),
        "int" => match literal {
            Literal::Int(number) => Coerced::Int(*number),
            _ => return Err(value_error(field, "an integer literal")),
        },
        "double" => match literal {
            Literal::Int(number) => Coerced::Float(*number as f64),
            Literal::Float(number) => Coerced::Float(*number),
            _ => return Err(value_error(field, "a numeric literal")),
        },
        "bool" => match literal {
            Literal::Bool(flag) => Coerced::Bool(*flag),
            _ => return Err(value_error(field, "a boolean literal")),
        },
        "datetime" => match literal {
            Literal::Text(text) => Coerced::Time(parse_datetime(text).ok_or_else(|| value_error(field, "a datetime literal"))?),
            _ => return Err(value_error(field, "a datetime literal")),
        },
        other => return Err(format!("Search attribute type [{other}] is not supported in visibility queries.")),
    })
}

/// PHP's `(string)` of a float: up to 14 significant digits.
fn php_float_string(number: f64) -> String {
    if number.fract() == 0.0 && number.abs() < 1e15 {
        return format!("{}", number as i64);
    }
    let text = format!("{:.*e}", 13, number);
    let parsed: f64 = text.parse().unwrap_or(number);
    format!("{parsed}")
}

fn coerce_list(literal: &Literal, kind: &str, field: &str) -> Result<Vec<Coerced>, String> {
    match literal {
        Literal::List(items) if !items.is_empty() => items.iter().map(|item| coerce(item, kind, field)).collect(),
        _ => Err(value_error(field, "a non-empty literal list")),
    }
}

/// PHP's `applyComparison` checks, in query order. `definitions` holds the
/// namespace's custom registered types.
pub(super) fn compile(parsed: &Parsed, definitions: &BTreeMap<String, String>, namespace: &str) -> Result<Compiled, String> {
    let mut groups = Vec::new();
    for group in &parsed.0 {
        let mut checks = Vec::new();
        for comparison in group {
            let field = comparison.field.as_str();
            let operator = comparison.operator;
            let list = matches!(operator, "IN" | "NOT IN");
            if field == "Status" || field == "ExecutionStatus" {
                let value = match &comparison.literal {
                    Literal::List(_) => return Err(value_error("Status", "a string literal")),
                    literal => match coerce(literal, "keyword", "Status")? {
                        Coerced::Text(text) => text.to_lowercase(),
                        _ => unreachable!("keyword coercion is text"),
                    },
                };
                equality(operator, "Status")?;
                let bucket = matches!(value.as_str(), "running" | "completed" | "failed");
                checks.push(Check::Status { bucket, value, equal: operator == "=" });
                continue;
            }
            if let Some((column, kind)) = Column::named(field) {
                let values = if list {
                    coerce_list(&comparison.literal, kind, field)?
                } else {
                    let value = coerce(&comparison.literal, kind, field)?;
                    if kind == "keyword" {
                        equality(operator, field)?;
                    }
                    vec![value]
                };
                checks.push(Check::Column { column, operator, values });
                continue;
            }
            let Some(definition) = definitions.get(field) else {
                return Err(format!("Search attribute [{field}] is not defined in namespace [{namespace}]."));
            };
            let kind = query_type(definition)?;
            if comparison.bare && kind != "bool" {
                return Err(value_error(field, "an explicit comparison"));
            }
            let values = if list {
                let values = coerce_list(&comparison.literal, kind, field)?;
                if kind == "keyword_list" && operator == "NOT IN" {
                    return Err("keyword_list search attributes do not support NOT IN comparisons.".to_owned());
                }
                values
            } else {
                let value = coerce(&comparison.literal, kind, field)?;
                match kind {
                    "keyword" => equality(operator, "keyword search attribute")?,
                    "text" => equality(operator, "text search attribute")?,
                    "keyword_list" if operator != "=" => {
                        return Err("keyword_list search attributes only support membership equality comparisons.".to_owned());
                    }
                    _ => {}
                }
                vec![value]
            };
            checks.push(Check::Attribute { key: field.to_owned(), kind, operator, values });
        }
        groups.push(checks);
    }
    Ok(Compiled(groups))
}

impl Compiled {
    /// The search attribute keys the query reads.
    pub(super) fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .0
            .iter()
            .flatten()
            .filter_map(|check| match check {
                Check::Attribute { key, .. } => Some(key.clone()),
                _ => None,
            })
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }

    /// Whether the run matches. `key` gives the comparison key of a text
    /// value: the value itself on SQLite and PostgreSQL, whose equality is
    /// exact, and its collation key on MySQL (`utf8mb4_unicode_ci`).
    pub(super) fn matches(&self, run: &RunFields, attributes: &BTreeMap<String, Typed>, key: &dyn Fn(&str) -> String) -> bool {
        self.0.iter().any(|group| group.iter().all(|check| check.matches(run, attributes, key)))
    }

    /// The text values the query compares against, which need collation keys.
    pub(super) fn text_literals(&self) -> Vec<String> {
        let mut texts = Vec::new();
        for check in self.0.iter().flatten() {
            let values = match check {
                Check::Column { values, .. } => values,
                Check::Attribute { kind, values, .. } if matches!(*kind, "keyword" | "text") => values,
                _ => continue,
            };
            texts.extend(values.iter().filter_map(|value| match value {
                Coerced::Text(text) => Some(text.clone()),
                _ => None,
            }));
        }
        texts
    }

    /// The run's text columns the query compares, which need collation keys.
    pub(super) fn run_texts(&self, run: &RunFields) -> Vec<String> {
        let mut texts = Vec::new();
        for check in self.0.iter().flatten() {
            if let Check::Column { column, .. } = check {
                match column {
                    Column::WorkflowType => texts.push(run.workflow_type.clone()),
                    Column::WorkflowId => texts.push(run.workflow_id.clone()),
                    Column::RunId => texts.push(run.run_id.clone()),
                    Column::TaskQueue => texts.push(run.queue.clone()),
                    Column::Compatibility => texts.extend(run.compatibility.clone()),
                    Column::StartedAt | Column::ClosedAt => {}
                }
            }
        }
        texts
    }

    /// Whether the query compares the attribute key as text.
    pub(super) fn compares_text(&self, attribute: &str) -> bool {
        self.0.iter().flatten().any(|check| {
            matches!(check, Check::Attribute { key, kind, .. } if key == attribute && matches!(*kind, "keyword" | "text"))
        })
    }

    /// Conditions every matching run satisfies, for the database to apply
    /// before the run is read: each group's narrowings, joined by `OR`. Each
    /// narrowing holds whenever its check matches, so the database can only
    /// leave out runs the query does not select, and `matches` still decides
    /// every run it reads. `None` when a group has no narrowing, as then any
    /// run can match.
    pub(super) fn narrowing(&self) -> Option<Vec<Vec<Narrowing>>> {
        let mut groups = Vec::new();
        for group in &self.0 {
            let narrowings: Vec<Narrowing> = group.iter().filter_map(Check::narrowing).collect();
            if narrowings.is_empty() {
                return None;
            }
            groups.push(narrowings);
        }
        Some(groups)
    }
}

/// A condition the database applies to candidate runs (`Compiled::narrowing`).
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Narrowing {
    /// The run's exact status, or its status bucket, compared for equality.
    Status { bucket: bool, value: String, equal: bool },
    /// A run text column holding one of the values: `id`,
    /// `workflow_instance_id`, `workflow_type` or `queue`.
    Column { column: &'static str, values: Vec<String> },
    /// The run has a row for the attribute key, and that row's value passes
    /// the test.
    Attribute { key: String, test: AttributeTest },
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum AttributeTest {
    /// Any row for the key.
    Present,
    /// A keyword row holding one of the values.
    Keyword(Vec<String>),
    /// An integer row compared with the operator, or `IN` the values.
    Int { operator: &'static str, values: Vec<i64> },
}

fn texts(values: &[Coerced]) -> Option<Vec<String>> {
    values
        .iter()
        .map(|value| match value {
            Coerced::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

impl Check {
    /// A database condition implied by this check, or `None`. Text compares
    /// under the column's own collation in the database, the same collation
    /// `matches` reads through its comparison keys, so an equal pair in
    /// `matches` is equal there too. Comparisons whose database form could
    /// differ (times, floats, booleans, keyword lists, long text,
    /// inequality of text) narrow only to the attribute being present, or
    /// not at all for a run column.
    fn narrowing(&self) -> Option<Narrowing> {
        match self {
            Self::Status { bucket, value, equal } => {
                Some(Narrowing::Status { bucket: *bucket, value: value.clone(), equal: *equal })
            }
            Self::Column { column, operator, values } => {
                let column = match column {
                    Column::WorkflowType => "workflow_type",
                    Column::WorkflowId => "workflow_instance_id",
                    Column::RunId => "id",
                    Column::TaskQueue => "queue",
                    _ => return None,
                };
                matches!(*operator, "=" | "IN")
                    .then(|| texts(values))
                    .flatten()
                    .map(|values| Narrowing::Column { column, values })
            }
            Self::Attribute { key, kind, operator, values } => {
                let test = match (*kind, *operator) {
                    ("keyword", "=" | "IN") => texts(values).map(AttributeTest::Keyword),
                    ("int", "=" | "!=" | ">" | ">=" | "<" | "<=" | "IN") => values
                        .iter()
                        .map(|value| match value {
                            Coerced::Int(number) => Some(*number),
                            _ => None,
                        })
                        .collect::<Option<Vec<i64>>>()
                        .map(|values| AttributeTest::Int { operator, values }),
                    _ => None,
                };
                Some(Narrowing::Attribute { key: key.clone(), test: test.unwrap_or(AttributeTest::Present) })
            }
        }
    }
}

/// The run columns PHP's summary query compares.
pub(super) struct RunFields {
    pub(super) workflow_type: String,
    pub(super) workflow_id: String,
    pub(super) run_id: String,
    pub(super) queue: String,
    pub(super) compatibility: Option<String>,
    pub(super) started_at: Option<DateTime<Utc>>,
    pub(super) closed_at: Option<DateTime<Utc>>,
    pub(super) status: String,
    pub(super) status_bucket: String,
}

fn ordered<T: PartialOrd>(left: &T, operator: &str, right: &T) -> bool {
    match operator {
        "=" => left == right,
        "!=" => left != right,
        ">" => left > right,
        ">=" => left >= right,
        "<" => left < right,
        "<=" => left <= right,
        _ => false,
    }
}

/// SQL `IN` or `NOT IN` with a non-null value.
fn membership(found: bool, operator: &str) -> bool {
    if operator == "NOT IN" { !found } else { found }
}

/// The value compared under the backend's text collation.
fn collated(value: &Coerced, key: &dyn Fn(&str) -> String) -> Coerced {
    match value {
        Coerced::Text(text) => Coerced::Text(key(text)),
        other => other.clone(),
    }
}

impl Check {
    fn matches(&self, run: &RunFields, attributes: &BTreeMap<String, Typed>, fold: &dyn Fn(&str) -> String) -> bool {
        match self {
            Self::Status { bucket, value, equal } => {
                let stored = if *bucket { &run.status_bucket } else { &run.status };
                (stored == value) == *equal
            }
            Self::Column { column, operator, values } => {
                let text = |text: &str| -> bool {
                    let candidate = Coerced::Text(fold(text));
                    let values: Vec<Coerced> = values.iter().map(|value| collated(value, fold)).collect();
                    match *operator {
                        "IN" | "NOT IN" => membership(values.contains(&candidate), operator),
                        _ => values.first().is_some_and(|value| compare(&candidate, operator, value)),
                    }
                };
                let time = |time: Option<DateTime<Utc>>| -> bool {
                    // SQL comparisons with a NULL column never match.
                    let Some(time) = time else { return false };
                    let candidate = Coerced::Time(time);
                    match *operator {
                        "IN" | "NOT IN" => membership(values.contains(&candidate), operator),
                        _ => values.first().is_some_and(|value| compare(&candidate, operator, value)),
                    }
                };
                match column {
                    Column::WorkflowType => text(&run.workflow_type),
                    Column::WorkflowId => text(&run.workflow_id),
                    Column::RunId => text(&run.run_id),
                    Column::TaskQueue => text(&run.queue),
                    Column::Compatibility => run.compatibility.as_deref().is_some_and(text),
                    Column::StartedAt => time(run.started_at),
                    Column::ClosedAt => time(run.closed_at),
                }
            }
            Self::Attribute { key, kind, operator, values } => {
                // `whereHas`: the run needs a row for the key whose value matches.
                let Some(row) = attributes.get(key) else { return false };
                let collated_values: Vec<Coerced>;
                let mut values = values;
                let candidates: Vec<Coerced> = match (*kind, row) {
                    ("keyword", Typed::Keyword(text)) | ("text", Typed::String(text) | Typed::Keyword(text)) => {
                        collated_values = values.iter().map(|value| collated(value, fold)).collect();
                        values = &collated_values;
                        vec![Coerced::Text(fold(text))]
                    }
                    ("int", Typed::Int(number)) => vec![Coerced::Int(*number)],
                    ("double", Typed::Float(number)) => vec![Coerced::Float(*number)],
                    ("double", Typed::Int(number)) => vec![Coerced::Float(*number as f64)],
                    ("bool", Typed::Bool(flag)) => vec![Coerced::Bool(*flag)],
                    ("datetime", Typed::Datetime(time)) => vec![Coerced::Time(*time)],
                    ("keyword_list", Typed::KeywordList(items)) => {
                        let items: Vec<Coerced> = items.iter().cloned().map(Coerced::Text).collect();
                        // `whereJsonContains`: the list holds the value.
                        return match *operator {
                            "IN" => values.iter().any(|value| items.contains(value)),
                            _ => values.first().is_some_and(|value| items.contains(value)),
                        };
                    }
                    _ => return false,
                };
                candidates.iter().any(|candidate| match *operator {
                    "IN" | "NOT IN" => membership(values.contains(candidate), operator),
                    _ => values.first().is_some_and(|value| compare(candidate, operator, value)),
                })
            }
        }
    }
}

fn compare(left: &Coerced, operator: &str, right: &Coerced) -> bool {
    match (left, right) {
        (Coerced::Text(left), Coerced::Text(right)) => ordered(left, operator, right),
        (Coerced::Int(left), Coerced::Int(right)) => ordered(left, operator, right),
        (Coerced::Float(left), Coerced::Float(right)) => ordered(left, operator, right),
        (Coerced::Bool(left), Coerced::Bool(right)) => ordered(left, operator, right),
        (Coerced::Time(left), Coerced::Time(right)) => ordered(left, operator, right),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definitions() -> BTreeMap<String, String> {
        [("SearchKeyword", "keyword"), ("SearchCount", "int"), ("SearchRatio", "double"), ("SearchFlag", "bool"),
            ("SearchTags", "keyword_list"), ("SearchTime", "datetime"), ("SearchText", "string")]
            .into_iter()
            .map(|(name, kind)| (name.to_owned(), kind.to_owned()))
            .collect()
    }

    fn exact(text: &str) -> String {
        text.to_owned()
    }

    fn compiled(query: &str) -> Result<Compiled, String> {
        compile(&parse(query)?.expect("a visibility query"), &definitions(), "default")
    }

    fn run() -> RunFields {
        RunFields {
            workflow_type: "sample".into(),
            workflow_id: "wf-1".into(),
            run_id: "run-1".into(),
            queue: "q".into(),
            compatibility: None,
            started_at: parse_datetime("2026-10-08T12:00:00Z"),
            closed_at: None,
            status: "waiting".into(),
            status_bucket: "running".into(),
        }
    }

    fn attributes() -> BTreeMap<String, Typed> {
        BTreeMap::from([
            ("SearchKeyword".into(), Typed::Keyword("界界".into())),
            ("SearchCount".into(), Typed::Int(9_007_199_254_740_993)),
            ("SearchRatio".into(), Typed::Float(1.25)),
            ("SearchFlag".into(), Typed::Bool(true)),
            ("SearchTags".into(), Typed::KeywordList(vec!["urgent".into(), "x".into()])),
            ("SearchTime".into(), Typed::Datetime(parse_datetime("2026-10-08T12:34:56.123456Z").unwrap())),
            ("SearchText".into(), Typed::String("two words".into())),
        ])
    }

    #[test]
    fn plain_terms_are_not_queries() {
        assert_eq!(parse("order-123").unwrap(), None);
        assert_eq!(parse("  ").unwrap(), None);
        assert!(parse("NOT SearchFlag").unwrap().is_some());
        assert_eq!(parse("SearchFlag").unwrap(), None);
        assert!(parse("SearchCount IN (1, 2)").unwrap().is_some());
    }

    #[test]
    fn the_sample_app_queries_match_like_php() {
        for query in [
            "SearchKeyword = \"界界\"",
            "SearchCount > 9007199254740992 AND SearchCount <= 9007199254740993",
            "SearchRatio > 1.0 AND SearchRatio < 2.0",
            "SearchFlag = true",
            // A bare field is a boolean comparison only inside a query; on
            // its own PHP treats it as a free-text term.
            "SearchFlag AND SearchCount > 1",
            "SearchTags = \"urgent\"",
            "SearchTime >= \"2026-10-08T12:34:56Z\" AND SearchTime < \"2026-10-08T12:34:57Z\"",
            "SearchText = 'two words' OR SearchKeyword = missing",
            "Status = Running AND WorkflowType = sample",
            "SearchCount IN (1, 9007199254740993)",
            "StartTime < \"2026-10-09\"",
        ] {
            let compiled = compiled(query).unwrap_or_else(|error| panic!("{query}: {error}"));
            assert!(compiled.matches(&run(), &attributes(), &exact), "{query}");
        }
        for query in [
            "SearchKeyword = \"missing\"",
            "NOT SearchFlag",
            "SearchTags = \"done\"",
            "CloseTime < \"2030-01-01\"",
            "NOT SearchRatio IN (1.25)",
            "Status = completed",
        ] {
            let compiled = compiled(query).unwrap_or_else(|error| panic!("{query}: {error}"));
            assert!(!compiled.matches(&run(), &attributes(), &exact), "{query}");
        }
        // A run without the attribute never matches, not even `!=`.
        assert!(!compiled("SearchKeyword != \"x\"").unwrap().matches(&run(), &BTreeMap::new(), &exact));
    }

    #[test]
    fn text_compares_by_the_backend_s_collation_key() {
        // A stand-in for MySQL's utf8mb4_unicode_ci key: case-insensitive.
        let folded = |text: &str| text.trim_end_matches(' ').to_lowercase();
        for query in ["SearchKeyword = \"界界\"", "WorkflowType = \"SAMPLE\"", "SearchText IN ('TWO WORDS')"] {
            let compiled = compiled(query).unwrap();
            assert!(!compiled.matches(&run(), &attributes(), &exact) || query.contains('界'), "{query} exact");
            assert!(compiled.matches(&run(), &attributes(), &folded), "{query} folded");
        }
        let compiled = compiled("WorkflowType = \"SAMPLE\" AND SearchKeyword = \"x\"").unwrap();
        assert_eq!(compiled.text_literals(), vec!["SAMPLE".to_owned(), "x".to_owned()]);
        assert_eq!(compiled.run_texts(&run()), vec![run().workflow_type]);
        assert!(compiled.compares_text("SearchKeyword"));
        assert!(!compiled.compares_text("SearchCount"));
    }

    #[test]
    fn narrowing_holds_for_every_match_and_stays_open_when_a_group_cannot_narrow() {
        let narrowing = |query: &str| compiled(query).unwrap().narrowing();
        assert_eq!(narrowing("SearchKeyword = \"a\" AND SearchCount > 3"), Some(vec![vec![
            Narrowing::Attribute { key: "SearchKeyword".into(), test: AttributeTest::Keyword(vec!["a".into()]) },
            Narrowing::Attribute { key: "SearchCount".into(), test: AttributeTest::Int { operator: ">", values: vec![3] } },
        ]]));
        assert_eq!(narrowing("WorkflowType = sample OR Status = completed"), Some(vec![
            vec![Narrowing::Column { column: "workflow_type", values: vec!["sample".into()] }],
            vec![Narrowing::Status { bucket: true, value: "completed".into(), equal: true }],
        ]));
        // Times, floats, booleans, lists and text only narrow to presence.
        for query in ["SearchTime > \"2026-10-08\"", "SearchRatio > 1.0", "SearchFlag = true", "SearchTags = a",
            "SearchText = 'two words'", "SearchKeyword != a", "NOT SearchCount IN (1)"] {
            let groups = narrowing(query).unwrap();
            assert!(matches!(&groups[0][0], Narrowing::Attribute { test: AttributeTest::Present, .. }), "{query}");
        }
        // A group of run times alone cannot narrow, so nothing is narrowed.
        assert_eq!(narrowing("StartTime < \"2026-10-09\" OR SearchKeyword = a"), None);
        assert_eq!(narrowing("WorkflowType != sample"), None);
    }

    #[test]
    fn refusals_use_php_messages() {
        for (query, message) in [
            ("SearchCount = ", "Visibility query predicates must use: Field = literal."),
            ("SearchCount = 1 AND", "Visibility query predicates must use: Field = literal."),
            ("SearchCount = $5", "Visibility query literal [$5] is not valid."),
            ("SearchCount IN ()", "Visibility query literal list [] is not valid."),
            ("Unknown = 1", "Search attribute [Unknown] is not defined in namespace [default]."),
            ("SearchKeyword > a", "[keyword search attribute] only supports equality comparisons."),
            ("SearchTags != a", "keyword_list search attributes only support membership equality comparisons."),
            // PHP has no `Field NOT IN (...)` form; `NOT Field IN (...)` negates.
            ("SearchTags NOT IN (a)", "Visibility query predicates must use: Field = literal."),
            ("NOT SearchTags IN (a)", "keyword_list search attributes do not support NOT IN comparisons."),
            ("SearchCount = 1.5", "[SearchCount] must be compared with an integer literal."),
            ("SearchRatio = x", "[SearchRatio] must be compared with a numeric literal."),
            ("SearchFlag = 1", "[SearchFlag] must be compared with a boolean literal."),
            ("SearchTime > soon", "[SearchTime] must be compared with a datetime literal."),
            ("SearchCount AND SearchFlag = true", "[SearchCount] must be compared with an explicit comparison."),
            ("Status > running", "[Status] only supports equality comparisons."),
            ("WorkflowType > a", "[WorkflowType] only supports equality comparisons."),
        ] {
            assert_eq!(compiled(query).unwrap_err(), message, "{query}");
        }
    }

    #[test]
    fn multibyte_utf8_and_deep_negations_never_panic() {
        for input in [
            "a €",
            "a 😀",
            "€a NOT b",
            "😀 NOT b",
            "😀a = 1",
            "a€ = 1",
            "Field € = 1",
            "Field 😀 AND SearchCount = 1",
            "SearchKeyword = \"€\" AND 😀 NOT SearchFlag",
            "NOT 😀 = 1",
            "SearchCount IN (\"€\", \"😀\")",
            "界界 NOT SearchFlag",
            "x 界",
        ] {
            let _ = parse(input);
        }
        let deep_not = format!("{}SearchFlag = true", "NOT ".repeat(4000));
        let parsed = parse(&deep_not).unwrap().expect("deep NOT query");
        let compiled = compile(&parsed, &definitions(), "default").unwrap();
        assert!(compiled.matches(&run(), &attributes(), &exact));
        let deep_not_odd = format!("{}SearchFlag = true", "NOT ".repeat(4001));
        let compiled_odd = compile(&parse(&deep_not_odd).unwrap().unwrap(), &definitions(), "default").unwrap();
        assert!(!compiled_odd.matches(&run(), &attributes(), &exact));
    }

    #[test]
    fn fuzz_random_visibility_queries_never_panic_and_preserve_determinism() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn pick<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
                &slice[(self.next() as usize) % slice.len()]
            }
        }
        let tokens = [
            "SearchKeyword", "SearchCount", "SearchRatio", "SearchFlag", "SearchTags",
            "SearchTime", "SearchText", "WorkflowType", "WorkflowId", "RunId", "Status",
            "StartTime", "CloseTime", "BuildId", "Unknown", "NOT", "AND", "OR", "IN",
            "=", "!=", ">", ">=", "<", "<=", "(", ")", ",", "\"", "'", "\\", "\\x41",
            "\\077", "true", "false", "0", "-1", "9007199254740993", "1.25", "1e999",
            "\"界界\"", "'two words'", "€", "😀", "a€", "€a", "😀a", " ", "\t", "\n",
            "2026-10-08T12:00:00Z", "", "$5",
        ];
        let defs = definitions();
        let sample_run = run();
        let sample_attrs = attributes();
        let mut rng = Rng(0x51a7_c0de_f00d_babe);
        for _ in 0..3000 {
            let count = 1 + (rng.next() as usize % 12);
            let mut query = String::new();
            for i in 0..count {
                if i > 0 && rng.next() % 3 != 0 {
                    query.push(' ');
                }
                query.push_str(rng.pick(&tokens));
            }
            let first = parse(&query);
            let second = parse(&query);
            assert_eq!(first, second, "non-deterministic parse for {query:?}");
            if let Ok(Some(parsed)) = first {
                if let Ok(comp) = compile(&parsed, &defs, "default") {
                    let m1 = comp.matches(&sample_run, &sample_attrs, &exact);
                    let m2 = comp.matches(&sample_run, &sample_attrs, &exact);
                    assert_eq!(m1, m2, "non-deterministic match for {query:?}");
                    let _ = comp.narrowing();
                    let _ = comp.text_literals();
                    let _ = comp.run_texts(&sample_run);
                }
            }
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(12)]
    fn looks_like_query_never_panics_on_any_utf8() {
        let bytes: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        if let Ok(query) = std::str::from_utf8(&bytes[..len]) {
            let _ = looks_like_query(query);
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn split_by_keyword_never_panics_on_any_utf8() {
        let bytes: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= bytes.len());
        if let Ok(query) = std::str::from_utf8(&bytes[..len]) {
            let _ = split_by_keyword(query, "AND");
            let _ = split_by_keyword(query, "OR");
        }
    }
}
