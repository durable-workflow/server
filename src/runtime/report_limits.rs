//! How long the texts of an error report may be (Server #2210). An error report
//! always arrives. A text that its table can't hold is cut where the report is
//! taken in, the same on every database, and ends in a mark.
use serde_json::Value;
use std::borrow::Cow;

/// What the end of a cut text says.
const MARK: &str = " [truncated]";
/// Where the SDKs cut a message, too. MySQL's `TEXT` holds 65,535 bytes.
const MESSAGE_BYTES: usize = 62 * 1024;
/// The type of an error and a reason are in `VARCHAR(255)` columns, which count
/// characters.
const NAME: usize = 255;
/// What a cause may have (`docs/contracts/activity-failure-cause-chain.md`).
pub(super) const CAUSE_TYPE_BYTES: usize = 128;
pub(super) const CAUSE_MESSAGE_BYTES: usize = 2_048;

/// A report's text at `path`, cut if its field can't take it. `None`: it fits.
/// `grew`: the Server itself made it longer, by writing a NUL as `\0`. Only then
/// is a cause cut: a worker that sends a longer one gets the contract's refusal.
pub(super) fn fit(path: &str, text: &str, grew: bool) -> Option<String> {
    let mut names = path.rsplit('.');
    let (field, parent, list) = (names.next()?, names.next().unwrap_or_default(), names.next().unwrap_or_default());
    // Details and stack frames are JSON in the history, without a limit.
    if path.split('.').any(|name| matches!(name, "details" | "heartbeats" | "diagnostics" | "runtime_diagnostics" | "trace" | "stack_trace")) {
        return None;
    }
    let cause = list == "causes" || parent == "causes";
    let most = match field {
        "type" if cause => CAUSE_TYPE_BYTES,
        "message" if cause => CAUSE_MESSAGE_BYTES,
        "message" => MESSAGE_BYTES,
        "type" | "class" | "reason" | "exception_type" | "exception_class" => return (!name(text)).then(|| cut(text, NAME)),
        _ => return None,
    };
    (text.len() > most && (grew || !cause)).then(|| cut(text, most))
}

/// Whether a body could have a text that is too long. The search costs little,
/// and an ordinary body names no error.
pub(super) fn possible(body: &[u8]) -> bool {
    body.len() > NAME
        && std::str::from_utf8(body).is_ok_and(|text| ["\"failure\"", "\"message\"", "\"exception"].iter().any(|name| text.contains(name)))
}

/// Whether a retry policy names this error. A type that was cut is compared
/// with the policy's type, cut the same way.
pub(super) fn names(types: &Value, reported: &str) -> bool {
    types.as_array().into_iter().flatten().filter_map(Value::as_str)
        .any(|kind| reported == if name(kind) { Cow::Borrowed(kind) } else { Cow::Owned(cut(kind, NAME)) })
}

fn name(text: &str) -> bool {
    text.len() <= NAME || text.chars().count() <= NAME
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_text_is_cut_only_when_its_field_cant_take_it() {
        for (path, most) in [("failure.message", MESSAGE_BYTES), ("commands.0.message", MESSAGE_BYTES), ("commands.0.exception.message", MESSAGE_BYTES),
            ("commands.0.attempts.3.message", MESSAGE_BYTES), ("failure.type", NAME), ("failure.class", NAME), ("commands.0.exception_class", NAME)]
        {
            assert_eq!(fit(path, &"x".repeat(most), false), None, "{path}");
            let cut = fit(path, &"x".repeat(most + 1), false).unwrap();
            assert_eq!((cut.len(), cut.ends_with("x [truncated]")), (most, true), "{path}");
        }
        assert_eq!(fit("failure.type", &"界".repeat(NAME), false), None);
        assert!(fit("failure.type", &"界".repeat(NAME + 1), false).is_some());
        for path in ["failure.stack_trace", "failure.details.message", "failure.trace.0.class", "details.type", "heartbeats.0.details.message"] {
            assert_eq!(fit(path, &"x".repeat(100_000), true), None, "{path}");
        }
    }

    #[test]
    fn a_cause_is_cut_only_if_the_server_made_it_longer() {
        for (path, most) in [("failure.causes.0.type", CAUSE_TYPE_BYTES), ("failure.causes.7.message", CAUSE_MESSAGE_BYTES)] {
            let text = "\\0".repeat(most);
            assert_eq!(fit(path, &text, false), None);
            let cut = fit(path, &text, true).unwrap();
            assert!(cut.len() <= most && cut.ends_with("\\0 [truncated]"), "{cut}");
        }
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
    fn a_policy_names_a_type_that_was_cut() {
        let long = "Card".repeat(100);
        let reported = fit("failure.type", &long, false).unwrap();
        assert!(names(&json!(["Other", long]), &reported));
        assert!(names(&json!(["Card"]), "Card"));
        assert!(!names(&json!(["Card", "Other".repeat(100)]), &reported));
        assert!(!names(&Value::Null, "Card"));
    }
}
