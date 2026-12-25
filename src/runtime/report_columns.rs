//! The text of an error report in a column (Server #2210).
//!
//! The history keeps every error report exactly as it was sent: a replay
//! compares with it, or passes the text on. A column can't always hold it.
//! PostgreSQL's text refuses a NUL character, and on every database a column
//! has a limit. So each write of a report's text into a column goes through
//! [`text`] or [`name`], and each copy of a whole request or answer through
//! [`receipt`].
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;

/// What the end of a cut text says.
const MARK: &str = " [truncated]";
/// MySQL's `TEXT`, in bytes.
const TEXT: usize = 65_535;
/// `VARCHAR(255)`, in characters.
const NAME: usize = 255;

/// A message for a `TEXT` column.
pub(super) fn text(sent: &str) -> Cow<'_, str> {
    let written = written(sent);
    if written.len() <= TEXT { written } else { Cow::Owned(cut(&written, TEXT)) }
}

/// The type, class or reason of an error for a `VARCHAR(255)` column.
pub(super) fn name(sent: &str) -> Cow<'_, str> {
    let written = written(sent);
    if written.len() <= NAME || written.chars().count() <= NAME { written } else { Cow::Owned(cut(&written, NAME)) }
}

/// A NUL as the two characters `\0`, for a column without a limit.
pub(super) fn written(sent: &str) -> Cow<'_, str> {
    if sent.contains('\0') { Cow::Owned(sent.replace('\0', "\\0")) } else { Cow::Borrowed(sent) }
}

/// At most `most` bytes of a text with the mark. It splits neither a character
/// nor the two that stand for a NUL.
fn cut(text: &str, most: usize) -> String {
    let mut end = most - MARK.len();
    while !text.is_char_boundary(end) || text[..end].ends_with('\\') && text[end..].starts_with('0') {
        end -= 1;
    }
    format!("{}{MARK}", &text[..end])
}

/// A request or an answer that the Server keeps to compare or to repeat. The
/// columns are `jsonb` on PostgreSQL, which takes no NUL. A document with one
/// is written as a string that contains the JSON. [`received`] reads both.
pub(super) fn receipt(document: &Value) -> Cow<'_, Value> {
    if has_nul(document) { Cow::Owned(Value::String(document.to_string())) } else { Cow::Borrowed(document) }
}

pub(super) fn received(stored: Value) -> Value {
    match &stored {
        Value::String(document) => nested(document).unwrap_or(stored),
        _ => stored,
    }
}

/// A document of any depth: the Server wrote it itself.
fn nested(document: &str) -> serde_json::Result<Value> {
    let mut deserializer = serde_json::Deserializer::from_str(document);
    deserializer.disable_recursion_limit();
    Value::deserialize(&mut deserializer)
}

fn has_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(items) => items.iter().any(has_nul),
        Value::Object(fields) => fields.iter().any(|(key, value)| key.contains('\0') || has_nul(value)),
        _ => false,
    }
}

/// A PostgreSQL `json` column that may hold an error report, for a query that
/// reads into it (Server #2210). The column keeps a NUL as `\u0000`, but then
/// reading any field of the document fails. Only for the query, the NUL becomes
/// U+FFFD. A written `\\u0000` stays, so a value compares as it was sent. An
/// ordinary document costs one search.
macro_rules! json_with_nul {
    ($payload:literal) => {
        concat!("(CASE WHEN strpos(CAST(", $payload, " AS text),'\\u0000')=0 THEN ", $payload, " ELSE CAST(regexp_replace(CAST(", $payload,
            " AS text),'(?<!\\\\)((?:\\\\\\\\)*)\\\\u0000','\\1\\\\ufffd','g') AS json) END)")
    };
}
pub(super) use json_with_nul;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_text_is_cut_only_when_its_column_cant_take_it() {
        assert!(matches!(text("boom"), Cow::Borrowed("boom")) && matches!(name("Boom"), Cow::Borrowed("Boom")));
        assert_eq!((text("a\0b"), name("a\0b")), ("a\\0b".into(), "a\\0b".into()));
        assert_eq!(text(&"x".repeat(TEXT)), "x".repeat(TEXT));
        assert_eq!(text(&"x".repeat(TEXT + 1)), format!("{}{MARK}", "x".repeat(TEXT - MARK.len())));
        assert_eq!(name(&"界".repeat(NAME)), "界".repeat(NAME));
        assert!(name(&"界".repeat(NAME + 1)).ends_with(MARK));
        assert!(text(&"\0".repeat(40_000)).len() <= TEXT);
    }

    #[test]
    fn a_cut_splits_no_character_and_no_written_nul() {
        for text in ["\\0".repeat(50), "🦀".repeat(50), "\\0界🦀".repeat(50)] {
            for most in 20..60 {
                let cut = cut(&text, most);
                let kept = cut.strip_suffix(MARK).unwrap();
                assert!(cut.len() <= most && most - cut.len() < 4, "{most} {cut}");
                assert!(text.starts_with(kept) && !kept.ends_with('\\'), "{most} {cut}");
            }
        }
    }

    #[test]
    fn a_receipt_reads_back_as_it_was_written() {
        for document in [json!({"failure": {"message": "a\0b\\u0000", "a\0": [1.5, null]}}), json!({"message": "written out: \\u0000"}), json!({})] {
            let stored = receipt(&document).into_owned();
            assert!(!has_nul(&stored));
            assert_eq!(received(stored), document);
        }
    }
}
