//! The tasks that a poll can take, in the order in which it tries them.
//!
//! A queue also holds tasks that the worker can't take yet or at all: of other
//! types, of other builds, and for later. However many of them wait, a claim
//! doesn't read them (Server #2384). It asks `dw_workflow_tasks_type` first which
//! [`Lane`]s have a task that is due, and then reads only those.
//!
//! Why a task can't be handed out after all, such as a full worker session, only
//! the claim finds out. It gives up after [`PAGE`] such tasks, because it holds
//! the transition lock, and [`Places`] remembers where the worker's next claim
//! goes on.
use super::{Result, backend::Backend, priority_fairness::{FAIRNESS_BATCH, fairness_order}, sql_text::Sql};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{ColumnIndex, Decode};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

/// How many tasks a claim looks at beyond the first batch.
pub(super) const PAGE: usize = 100;

#[cfg(test)]
pub(super) const PROBE: &str = "where tasks are due";
#[cfg(test)]
pub(super) const FIRST_READ: &str = "the first batch of tasks";
#[cfg(test)]
pub(super) const NEXT_READ: &str = "a page of tasks behind it";

/// How many types or lanes one statement asks for. SQLite takes at most 500 parts.
const PARTS: usize = 100;

/// A lower number goes first. `start_request` lets no other in.
pub(super) const FIRST_PRIORITY: i64 = 0;
pub(super) const LAST_PRIORITY: i64 = 9;

/// The place of a task in the order of its queue.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Place {
    priority: i64,
    available_at: DateTime<Utc>,
    id: String,
}

impl Place {
    fn of<DB: Backend>(task: &DB::Row) -> Result<Self> {
        Ok(Self { priority: DB::number(task, "priority")?, available_at: DB::instant(task, "available_at")?, id: DB::string(task, "id")? })
    }
}

/// The ready tasks that one worker asks for.
pub(super) struct Wanted<'a> {
    pub(super) namespace: &'a str,
    pub(super) queue: &'a str,
    pub(super) kind: &'a str,
    pub(super) types: BTreeSet<&'a str>,
    pub(super) build: Option<&'a str>,
    pub(super) at: DateTime<Utc>,
}

/// Ready tasks of one type, build and priority. The index has them by the time
/// at which they are due.
pub(super) struct Lane<'a> {
    name: &'a str,
    build: Option<&'a str>,
    priority: i64,
}

/// Where tasks are due.
#[derive(Default)]
pub(super) struct Lanes<'a> {
    ready: Vec<Lane<'a>>,
    /// Types among which a workflow task's lease has run out. Nobody works on it
    /// any more.
    expired: Vec<&'a str>,
}

#[cfg(test)]
impl Lanes<'_> {
    pub(super) fn ready(&self) -> usize {
        self.ready.len()
    }
}

impl<'a> Wanted<'a> {
    pub(super) fn types(list: &'a Value) -> BTreeSet<&'a str> {
        list.as_array().into_iter().flatten().filter_map(Value::as_str).collect()
    }

    /// The worker's types, in portions for one [`probe`](Self::probe) each.
    pub(super) fn portions(&self) -> Vec<Vec<&'a str>> {
        let types: Vec<&str> = self.types.iter().copied().collect();
        types.chunks(PARTS).map(<[&str]>::to_vec).collect()
    }

    /// Each type with the builds that its tasks may be pinned to.
    fn pins(&self, types: &[&'a str]) -> Vec<(&'a str, Option<&'a str>)> {
        let builds = std::iter::once(None).chain(self.build.map(Some));
        builds.flat_map(|build| types.iter().map(move |name| (*name, build))).collect()
    }

    /// Asks the index which lanes have a task that is due, from `after` on. The
    /// answer has the number of the pin and the priority.
    ///
    /// For each priority, it takes the first task in the order of the index and
    /// then looks at the time. MySQL would otherwise read all tasks that are due
    /// later. PostgreSQL makes one plan for all types and assumes that most tasks
    /// match, so it only takes this index if nothing else has the order. That is
    /// why it asks from the priority on.
    pub(super) fn probe<DB: Backend>(&self, types: &[&'a str], after: Option<&Place>) -> Sql {
        let first = after.map_or(FIRST_PRIORITY, |after| after.priority.clamp(FIRST_PRIORITY, LAST_PRIORITY));
        let priorities: Vec<String> = (first..=LAST_PRIORITY).map(|priority| format!("SELECT {priority} AS priority")).collect();
        let mut sql = Sql::new(&format!("WITH p AS ({})", priorities.join(" UNION ALL ")), DB::NAME == "MySQL");
        let pins = self.pins(types);
        for (number, (name, build)) in pins.iter().enumerate() {
            sql.push(if number == 0 { " " } else { " UNION ALL " });
            sql.push(&format!("SELECT {number} AS pin,p.priority FROM p WHERE (SELECT CASE WHEN t.available_at<=")).time(self.at);
            sql.push(" THEN t.priority END FROM ").push(DB::TASKS_BY_TYPE).push(" WHERE ");
            self.tasks(&mut sql, "ready", &[name]);
            pinned(&mut sql, *build);
            let from = if DB::NAME == "PostgreSQL" { ">=" } else { "=" };
            sql.push(&format!(" AND t.priority{from}p.priority ORDER BY {} LIMIT 1)=p.priority", order::<DB>()));
        }
        if self.kind == "workflow" {
            sql.push(&format!(" UNION ALL SELECT {} AS pin,p.priority FROM p WHERE p.priority={} AND (SELECT 1 FROM ", pins.len(), LAST_PRIORITY));
            sql.push(DB::TASKS_BY_TYPE).push(" WHERE ");
            self.tasks(&mut sql, "leased", types);
            self.due(&mut sql);
            sql.push(" LIMIT 1) IS NOT NULL");
        }
        sql
    }

    /// Adds what the [`probe`](Self::probe) of these types has found.
    pub(super) fn found<DB: Backend>(&self, types: &[&'a str], rows: &[DB::Row], lanes: &mut Lanes<'a>) -> Result<()> {
        let pins = self.pins(types);
        for row in rows {
            match usize::try_from(DB::number(row, "pin")?).ok().and_then(|pin| pins.get(pin)) {
                Some((name, build)) => lanes.ready.push(Lane { name, build: *build, priority: DB::number(row, "priority")? }),
                None => lanes.expired.extend(types),
            }
        }
        Ok(())
    }

    /// The statements that read the first `limit` tasks of the lanes behind `after`.
    pub(super) fn statements<DB: Backend>(&self, lanes: &Lanes, limit: usize, after: Option<&Place>) -> Vec<Sql> {
        let mut statements = Vec::new();
        let ready: Vec<&[Lane]> = lanes.ready.chunks(PARTS).collect();
        let expired: Vec<&[&str]> = lanes.expired.chunks(PARTS).collect();
        for portion in 0..ready.len().max(expired.len()) {
            let mut sql = Sql::new("SELECT * FROM (", DB::NAME == "MySQL");
            let mut joint = "";
            for lane in ready.get(portion).copied().unwrap_or_default() {
                sql.push(joint);
                self.part::<DB>(&mut sql, &[lane.name], Some(lane), limit, after);
                joint = " UNION ALL ";
            }
            if let Some(types) = expired.get(portion) {
                sql.push(joint);
                self.part::<DB>(&mut sql, types, None, limit, after);
            }
            sql.push(&format!(") AS candidates ORDER BY priority,available_at,id LIMIT {limit}"));
            statements.push(sql);
        }
        statements
    }

    fn tasks(&self, sql: &mut Sql, status: &str, types: &[&str]) {
        sql.push("t.namespace=").text(self.namespace).push(" AND t.queue=").text(self.queue);
        sql.push(&format!(" AND t.task_type='{}' AND t.status='{status}' AND t.type", self.kind));
        match types {
            [name] => sql.push("=").text(name),
            types => sql.push(" IN ").list(types),
        };
        if status == "leased" {
            sql.push(" AND t.lease_expires_at<=").time(self.at);
        }
    }

    fn due(&self, sql: &mut Sql) {
        sql.push(" AND t.available_at<=").time(self.at);
    }

    /// The tasks of one lane, or without one the workflow tasks whose lease has run out.
    fn part<DB: Backend>(&self, sql: &mut Sql, types: &[&str], lane: Option<&Lane>, limit: usize, after: Option<&Place>) {
        // SQLite takes no LIMIT in a part of a UNION, only in a query inside it.
        let (open, close) = if DB::NAME == "SQLite" { ("SELECT * FROM (", ")") } else { ("(", ")") };
        sql.push(open).push("SELECT t.*,r.workflow_type FROM ").push(DB::TASKS_BY_TYPE).push(DB::WITH_RUNS).push(" ON r.id=t.workflow_run_id WHERE ");
        self.tasks(sql, if lane.is_some() { "ready" } else { "leased" }, types);
        self.due(sql);
        match lane {
            Some(lane) => {
                pinned(sql, lane.build);
                sql.push(" AND t.priority=").number(lane.priority);
                if let Some(after) = after.filter(|after| after.priority == lane.priority) {
                    sql.push(" AND t.available_at>=").time(after.available_at);
                }
            }
            None => match self.build {
                None => { sql.push(" AND t.compatibility IS NULL"); }
                Some(build) => { sql.push(" AND (t.compatibility IS NULL OR t.compatibility=").text(build).push(")"); }
            },
        }
        if let Some(after) = after {
            sql.push(" AND (t.priority>").number(after.priority).push(" OR (t.priority=").number(after.priority);
            sql.push(" AND (t.available_at>").time(after.available_at).push(" OR (t.available_at=").time(after.available_at);
            sql.push(" AND t.id>").text(&after.id).push("))))");
        }
        // A cancelled run still hands out the activities that it leaves behind.
        let open_run = "r.status IN ('pending','running','waiting')";
        sql.push(" AND ").push(&if self.kind == "workflow" { open_run.to_owned() } else { format!("({open_run} OR r.status='cancelled')") });
        // One live lease of a workflow task for each run (Server #1282).
        if self.kind == "workflow" {
            sql.push(" AND NOT EXISTS (SELECT 1 FROM workflow_tasks o WHERE o.workflow_run_id=t.workflow_run_id AND o.task_type='workflow' AND o.status='leased' AND o.id<>t.id AND o.lease_expires_at>")
                .time(self.at).push(")");
        }
        let order = if lane.is_some() { order::<DB>() } else { "t.priority,t.available_at,t.id" };
        sql.push(&format!(" ORDER BY {order} LIMIT {limit}")).push(close);
    }
}

/// The order of a lane. PostgreSQL would sort it without the column that it
/// knows to be NULL.
fn order<DB: Backend>() -> &'static str {
    if DB::NAME == "PostgreSQL" { "t.compatibility,t.priority,t.available_at,t.id" } else { "t.priority,t.available_at,t.id" }
}

fn pinned(sql: &mut Sql, build: Option<&str>) {
    match build {
        None => sql.push(" AND t.compatibility IS NULL"),
        Some(build) => sql.push(" AND t.compatibility=").text(build),
    };
}

/// Tasks in the order of the queue.
pub(super) struct Candidates<DB: Backend> {
    pub(super) tasks: Vec<DB::Row>,
    /// The last one, if there may be more behind it.
    pub(super) last: Option<Place>,
}

impl<DB: Backend> Candidates<DB>
where
    usize: ColumnIndex<DB::Row>,
    for<'r> i64: Decode<'r, DB>,
{
    /// The first `limit` of what the [`Wanted::statements`] have read.
    pub(super) fn of(mut rows: Vec<DB::Row>, statements: usize, limit: usize) -> Result<Self> {
        if statements > 1 {
            let mut placed = rows.into_iter().map(|row| Ok((Place::of::<DB>(&row)?, row))).collect::<Result<Vec<_>>>()?;
            placed.sort_by(|(left, _), (right, _)| left.cmp(right));
            rows = placed.into_iter().map(|(_, row)| row).take(limit).collect();
        }
        let last = match rows.last() {
            // The claim reports a task whose stored times are damaged.
            Some(row) if rows.len() == limit => Place::of::<DB>(row).ok(),
            _ => None,
        };
        Ok(Self { tasks: Self::in_turn(rows)?, last })
    }

    /// Within each [`FAIRNESS_BATCH`], the fairness keys take turns.
    fn in_turn(tasks: Vec<DB::Row>) -> Result<Vec<DB::Row>> {
        let mut ordered = Vec::with_capacity(tasks.len());
        let mut remaining = tasks.into_iter();
        loop {
            let batch: Vec<DB::Row> = remaining.by_ref().take(FAIRNESS_BATCH).collect();
            if batch.is_empty() {
                return Ok(ordered);
            }
            let keys = batch.iter()
                .map(|task| Ok((DB::optional_number(task, "priority")?, DB::optional_string(task, "fairness_key")?, DB::optional_number(task, "fairness_weight")?)))
                .collect::<Result<Vec<_>>>()?;
            let mut slots: Vec<Option<DB::Row>> = batch.into_iter().map(Some).collect();
            for index in fairness_order(&keys) {
                ordered.extend(slots[index].take());
            }
        }
    }
}

/// Where the next claim of a worker goes on, for each kind of task. Only a
/// worker that had to skip a whole page has an entry.
#[derive(Clone, Default)]
pub(super) struct Places(Arc<Mutex<HashMap<[String; 3], Place>>>);

impl Places {
    /// More workers than this are forgotten: they start at the front again.
    const WORKERS: usize = 10_000;

    pub(super) fn of(&self, key: &[String; 3]) -> Option<Place> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).get(key).cloned()
    }

    pub(super) fn set(&self, key: [String; 3], place: Option<Place>) {
        let mut places = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match place {
            Some(place) => {
                if places.len() >= Self::WORKERS {
                    places.clear();
                }
                places.insert(key, place);
            }
            None => { places.remove(&key); }
        }
    }
}
