//! The passes that the Server runs by itself, such as due timers and time
//! limits, handle many runs in one go. A run that fails there never stops the
//! others (Server #2210): the pass goes on, the log names the run, and it is
//! left out for a while. Only if the storage is down or busy does the pass end.
use super::{Result, RuntimeError, storage_faults::transient_reason};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Rows that this process looks at less and less often.
#[derive(Default)]
pub(super) struct Waiting(HashMap<String, (Instant, Instant)>);

impl Waiting {
    const FIRST: Duration = Duration::from_secs(1);
    const LONGEST: Duration = Duration::from_secs(300);

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn skips(&self, id: &str, at: Instant) -> bool {
        self.0.get(id).is_some_and(|(_, next)| *next > at)
    }

    /// Looks again after a quarter of the time the row has waited here.
    pub(super) fn wait(&mut self, id: &str, at: Instant) {
        let since = self.0.get(id).map_or(at, |(since, _)| *since);
        let pause = (at.saturating_duration_since(since) / 4).clamp(Self::FIRST, Self::LONGEST);
        self.0.insert(id.to_owned(), (since, at + pause));
    }

    /// The rows that waited here come after all others.
    fn choose<T>(&self, rows: &mut Vec<T>, batch: usize, id: impl Fn(&T) -> &str) {
        let at = Instant::now();
        rows.retain(|row| !self.skips(id(row), at));
        rows.sort_by_key(|row| self.0.contains_key(id(row)));
        rows.truncate(batch);
    }

    pub(super) fn retain(&mut self, due: &[Due]) {
        let due: HashSet<&str> = due.iter().map(|row| row.id.as_str()).collect();
        self.0.retain(|id, _| due.contains(id.as_str()));
    }
}

/// A row that is due, and the run it belongs to. A schedule belongs to none.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Due {
    pub(super) id: String,
    pub(super) run_id: Option<String>,
}

impl Due {
    pub(super) fn run(id: String) -> Self {
        Self { run_id: Some(id.clone()), id }
    }
}

/// The rows that failed, for each pass.
#[derive(Default)]
pub(super) struct Failed(Mutex<HashMap<&'static str, Waiting>>);

impl Failed {
    fn passes(&self) -> MutexGuard<'_, HashMap<&'static str, Waiting>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many rows to read for a batch, so that the ones left out don't
    /// crowd out the others.
    pub(super) fn limit(&self, pass: &'static str, batch: usize) -> i64 {
        i64::try_from(batch + self.passes().get(pass).map_or(0, Waiting::len)).unwrap_or(i64::MAX)
    }

    pub(super) fn skips(&self, pass: &'static str, id: &str) -> bool {
        self.passes().get(pass).is_some_and(|waiting| waiting.skips(id, Instant::now()))
    }

    /// The rows of `due` to handle now.
    pub(super) fn select(&self, pass: &'static str, mut due: Vec<Due>, batch: usize) -> Vec<Due> {
        let mut passes = self.passes();
        let Some(waiting) = passes.get_mut(pass) else {
            due.truncate(batch);
            return due;
        };
        if due.len() < batch + waiting.len() {
            waiting.retain(&due);
        }
        waiting.choose(&mut due, batch, |row| &row.id);
        due
    }

    /// The rows of `pages` to handle now. Each page was read with its own limit.
    pub(super) fn select_pages(&self, pass: &'static str, pages: Vec<Vec<String>>, batch: usize) -> Vec<Vec<String>> {
        let mut passes = self.passes();
        let Some(waiting) = passes.get_mut(pass) else { return pages };
        if pages.iter().all(|page| page.len() < batch + waiting.len()) {
            waiting.retain(&pages.iter().flatten().cloned().map(Due::run).collect::<Vec<_>>());
        }
        pages.into_iter().map(|mut page| {
            waiting.choose(&mut page, batch, |id| id);
            page
        }).collect()
    }

    /// Notes whether a pass got on with a row. If not, it is left out for a
    /// while, so that it doesn't keep the ones behind it waiting.
    pub(super) fn went_on(&self, pass: &'static str, id: &str, went_on: bool) {
        let mut passes = self.passes();
        if !went_on {
            passes.entry(pass).or_default().wait(id, Instant::now());
        } else if let Some(waiting) = passes.get_mut(pass) {
            waiting.0.remove(id);
        }
    }

    /// The outcome for one row. A failure of its own is logged and leaves the
    /// row out for a while; the error is one that ends the pass.
    pub(super) fn settle<T>(&self, pass: &'static str, row: &Due, outcome: Result<T>) -> Result<Option<T>> {
        match outcome {
            Ok(value) => {
                if let Some(waiting) = self.passes().get_mut(pass) {
                    waiting.0.remove(&row.id);
                }
                Ok(Some(value))
            }
            Err(error) if transient_reason(&error).is_some() => Err(error),
            Err(error) => {
                eprintln!("{}", json!({"event": "background_row_failed", "pass": pass, "id": row.id, "run_id": row.run_id, "error": error.bounded()}));
                self.passes().entry(pass).or_default().wait(&row.id, Instant::now());
                Ok(None)
            }
        }
    }
}

/// Whether a batch has to be repeated row by row, because one of them failed.
pub(super) fn one_by_one(batch: Result<()>) -> Result<bool> {
    match batch {
        Ok(()) => Ok(false),
        Err(error) if transient_reason(&error).is_some() => Err(error),
        Err(_) => Ok(true),
    }
}

/// A pass that fails as a whole doesn't keep the next ones from running. The
/// error is one that would end them as well.
pub(super) fn goes_on(pass: &'static str, outcome: Result<()>) -> Result<()> {
    match outcome {
        Err(error) if transient_reason(&error).is_none() => {
            eprintln!("{}", json!({"event": "background_pass_failed", "pass": pass, "error": error.bounded()}));
            Ok(())
        }
        outcome => outcome,
    }
}

impl RuntimeError {
    /// The error for the log, without anything that is stored.
    pub(super) fn bounded(&self) -> serde_json::Value {
        self.storage_diagnostic().unwrap_or_else(|| json!(self.safe_reason()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn broken() -> RuntimeError {
        serde_json::from_str::<serde_json::Value>("{").unwrap_err().into()
    }

    fn down() -> RuntimeError {
        RuntimeError::Database(sqlx::Error::PoolTimedOut)
    }

    #[test]
    fn a_waiting_row_is_looked_at_less_and_less_often() {
        let start = Instant::now();
        let mut waiting = Waiting::default();
        waiting.wait("timer", start);
        assert!(waiting.skips("timer", start));
        assert!(!waiting.skips("timer", start + Waiting::FIRST));
        assert!(!waiting.skips("other", start));
        waiting.wait("timer", start + Duration::from_secs(400));
        assert!(waiting.skips("timer", start + Duration::from_secs(499)));
        assert!(!waiting.skips("timer", start + Duration::from_secs(500)));
        waiting.wait("timer", start + Duration::from_secs(86_400));
        assert!(!waiting.skips("timer", start + Duration::from_secs(86_400) + Waiting::LONGEST));
        waiting.retain(&[Due::run("other".into())]);
        assert_eq!(waiting.len(), 0);
    }

    #[test]
    fn a_failed_row_is_left_out_and_makes_room_for_another() {
        let failed = Failed::default();
        let due = |ids: &[&str]| ids.iter().map(|id| Due::run((*id).to_owned())).collect::<Vec<_>>();
        assert_eq!(failed.select("timers", due(&["a", "b", "c"]), 2), due(&["a", "b"]));
        assert!(matches!(failed.settle::<()>("timers", &due(&["a"])[0], Err(broken())), Ok(None)));
        assert_eq!((failed.limit("timers", 2), failed.limit("leases", 2)), (3, 2));
        assert_eq!(failed.select("timers", due(&["a", "b", "c"]), 2), due(&["b", "c"]));
        assert_eq!(failed.select("leases", due(&["a"]), 2), due(&["a"]), "each pass has its own");
        // It isn't due any more.
        assert_eq!(failed.select("timers", due(&["b"]), 2), due(&["b"]));
        assert_eq!(failed.limit("timers", 2), 2);
    }

    #[test]
    fn only_the_storage_ends_a_pass() {
        assert!(Failed::default().settle::<()>("timers", &Due::run("a".into()), Err(down())).is_err());
        assert!(one_by_one(Err(down())).is_err() && one_by_one(Err(broken())).unwrap() && !one_by_one(Ok(())).unwrap());
        assert!(goes_on("timers", Err(down())).is_err() && goes_on("timers", Err(broken())).is_ok());
    }
}
