//! Keyset pages for operator lists (Server #1691), as `GET /api/workers`
//! pages them (Server #553): `page_size` is refused outside its range with
//! `422 invalid_page_size`, and `next_page_token` is an opaque continuation
//! the server issued, refused otherwise with `400 invalid_page_token`. A
//! list whose `page_size` is omitted answers its largest page, so callers
//! that never page keep the listing they had up to that bound and learn of
//! more from a non-null `next_page_token`.
use axum::http::StatusCode;
use std::collections::HashMap;

use super::{Result, refuse, worker_management::{page_after, page_token}};

/// One requested page: its length and the key it continues after.
pub(crate) struct Page {
    pub(crate) size: usize,
    pub(crate) after: Option<String>,
}

impl Page {
    /// `page_size` (1 to `largest`, by default `largest`) and
    /// `next_page_token` from a request's query.
    pub(super) fn requested(query: &HashMap<String, String>, largest: usize) -> Result<Self> {
        let size = match query.get("page_size").map(|size| size.trim()).filter(|size| !size.is_empty()) {
            None => largest,
            Some(size) => size
                .parse::<usize>()
                .ok()
                .filter(|size| (1..=largest).contains(size))
                .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_page_size"))?,
        };
        let after = match query.get("next_page_token").filter(|token| !token.is_empty()) {
            None => None,
            Some(token) => Some(page_after(token).ok_or_else(invalid_token)?),
        };
        Ok(Self { size, after })
    }
}

/// The refusal of a continuation the server did not issue for this list.
pub(super) fn invalid_token() -> super::RuntimeError {
    refuse(StatusCode::BAD_REQUEST, "invalid_page_token")
}

/// The continuation after `key`.
pub(super) fn token(key: &str) -> String {
    page_token(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(key, value)| ((*key).to_owned(), (*value).to_owned())).collect()
    }

    fn reason(error: super::super::RuntimeError) -> (StatusCode, &'static str) {
        match error {
            super::super::RuntimeError::Refused { status, reason } => (status, reason),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn page_sizes_default_to_the_largest_page_and_refuse_the_rest() {
        assert_eq!(Page::requested(&query(&[]), 100).unwrap().size, 100);
        assert_eq!(Page::requested(&query(&[("page_size", " ")]), 100).unwrap().size, 100);
        assert_eq!(Page::requested(&query(&[("page_size", "1")]), 100).unwrap().size, 1);
        assert_eq!(Page::requested(&query(&[("page_size", "100")]), 100).unwrap().size, 100);
        for refused in ["0", "101", "-1", "ten", "1.5"] {
            let error = Page::requested(&query(&[("page_size", refused)]), 100).err().unwrap();
            assert_eq!(reason(error), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_page_size"), "{refused}");
        }
    }

    #[test]
    fn tokens_round_trip_and_foreign_tokens_are_refused() {
        let page = Page::requested(&query(&[("next_page_token", &token("orders/eu"))]), 10).unwrap();
        assert_eq!(page.after.as_deref(), Some("orders/eu"));
        assert!(Page::requested(&query(&[("next_page_token", "")]), 10).unwrap().after.is_none());
        for refused in ["not base64!", "%%%"] {
            let error = Page::requested(&query(&[("next_page_token", refused)]), 10).err().unwrap();
            assert_eq!(reason(error), (StatusCode::BAD_REQUEST, "invalid_page_token"), "{refused}");
        }
    }
}
