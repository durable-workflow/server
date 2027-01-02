//! Statements whose text depends on the request, such as on how many values a
//! list has.
use super::backend::Backend;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{AssertSqlSafe, Encode, Type};

#[derive(Clone)]
enum Bind {
    Text(String),
    Time(DateTime<Utc>),
    Number(i64),
    Document(Value),
}

/// A statement built from fixed SQL text, with every value bound and numbered
/// for the backend.
#[derive(Clone)]
pub(super) struct Sql {
    text: String,
    binds: Vec<Bind>,
    mysql: bool,
}

impl Sql {
    pub(super) fn new(text: &str, mysql: bool) -> Self {
        Self { text: text.to_owned(), binds: Vec::new(), mysql }
    }

    pub(super) fn push(&mut self, text: &str) -> &mut Self {
        self.text.push_str(text);
        self
    }

    fn bind(&mut self, value: Bind) -> &mut Self {
        self.binds.push(value);
        if self.mysql {
            self.text.push('?');
        } else {
            self.text.push_str(&format!("${}", self.binds.len()));
        }
        self
    }

    pub(super) fn text(&mut self, value: &str) -> &mut Self {
        self.bind(Bind::Text(value.to_owned()))
    }

    pub(super) fn time(&mut self, value: DateTime<Utc>) -> &mut Self {
        self.bind(Bind::Time(value))
    }

    pub(super) fn number(&mut self, value: i64) -> &mut Self {
        self.bind(Bind::Number(value))
    }

    pub(super) fn document(&mut self, value: Value) -> &mut Self {
        self.bind(Bind::Document(value))
    }

    pub(super) fn list(&mut self, values: &[impl AsRef<str>]) -> &mut Self {
        self.push("(");
        for (index, value) in values.iter().enumerate() {
            if index > 0 {
                self.push(",");
            }
            self.text(value.as_ref());
        }
        self.push(")")
    }

    #[cfg(test)]
    pub(super) fn as_str(&self) -> &str {
        &self.text
    }

    /// Puts `text` in front of the statement.
    #[cfg(test)]
    pub(super) fn prefix(&mut self, text: &str) {
        self.text.insert_str(0, text);
    }

    pub(super) fn query<DB: Backend>(self) -> sqlx::query::Query<'static, DB, DB::Arguments>
    where
        String: for<'q> Encode<'q, DB> + Type<DB>,
        i64: for<'q> Encode<'q, DB> + Type<DB>,
    {
        let mut query = sqlx::query::<DB>(AssertSqlSafe(self.text));
        for bind in self.binds {
            query = match bind {
                Bind::Text(text) => query.bind(text),
                Bind::Time(time) => query.bind(DB::bind_time(time)),
                Bind::Number(number) => query.bind(number),
                Bind::Document(value) => query.bind(DB::document(&value)),
            };
        }
        query
    }
}
