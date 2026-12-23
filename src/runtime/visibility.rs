//! Bounded visibility reads from authoritative native runs. Persisted PHP
//! summary projections and Waterline consumption require their own fixtures.
use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use super::{Result, RuntimeError, backend::Backend, refuse, search_attribute_upserts::Typed, store::Store};

#[derive(Default, Deserialize)]
pub(super) struct VisibilityQuery {
    workflow_type: Option<String>,
    status: Option<String>,
    query: Option<String>,
    task_attention: Option<String>,
    page_size: Option<String>,
    next_page_token: Option<String>,
    count: Option<String>,
}

pub(super) struct VisibilityFilter {
    workflow_type: Option<String>,
    status: Option<String>,
    pattern: Option<String>,
    /// A structured query, which replaces the free-text `pattern`.
    visibility: Option<super::visibility_query::Parsed>,
    task_attention: Option<bool>,
    limit: i64,
    offset: i64,
    /// `count=bounded`: report a count of matching runs up to [`COUNT_LIMIT`].
    count: bool,
}

/// The most matching runs a bounded count reports exactly (Server #1691).
pub(super) const COUNT_LIMIT: i64 = 10_000;
/// The most candidate runs a bounded count of a structured query reads.
/// The database applies the query's narrowing; a query it cannot narrow
/// stops here with an inexact count rather than reading the namespace.
const COUNT_SCAN_LIMIT: i64 = 5 * COUNT_LIMIT;

impl VisibilityFilter {
    /// The run list for one workflow type, as a status bucket and page.
    pub(super) fn of_type(workflow_type: &str, status: Option<String>, limit: i64, offset: i64) -> Self {
        Self { workflow_type: Some(workflow_type.to_owned()), status, pattern: None, visibility: None, task_attention: None, limit, offset, count: false }
    }
}

/// Candidate runs read per page while a structured query filters them.
const QUERY_SCAN_PAGE: i64 = 500;

impl VisibilityQuery {
    pub(super) fn validate(self) -> Result<VisibilityFilter> {
        if self
            .status
            .as_deref()
            .is_some_and(|value| {
                !matches!(value, "running" | "completed" | "failed" | "cancelled" | "terminated")
            })
        {
            return Err(validation("status", "The selected status is invalid."));
        }
        let limit = match self.page_size {
            Some(value) => value
                .parse::<i64>()
                .ok()
                .filter(|value| (1..=200).contains(value))
                .ok_or_else(|| {
                    validation(
                        "page_size",
                        "The page size must be an integer between 1 and 200.",
                    )
                })?,
            None => 50,
        };
        let task_attention = match self.task_attention.as_deref() {
            None => None,
            Some("true" | "1") => Some(true),
            Some("false" | "0") => Some(false),
            Some(_) => return Err(validation("task_attention", "The task attention filter must be true or false.")),
        };
        let count = match self.count.as_deref().map(str::trim) {
            None | Some("") => false,
            Some("bounded") => true,
            Some(_) => return Err(validation("count", "The count must be bounded.")),
        };
        // `WorkflowVisibilityQuery::apply`; a plain term keeps the free-text
        // workflow ID and business key search.
        let term = self.query.as_deref().unwrap_or("").trim_matches([' ', '\t', '\n', '\r', '\0', '\x0b']);
        let visibility = if term.is_empty() {
            None
        } else {
            super::visibility_query::parse(term).map_err(query_failure)?
        };
        let offset = self
            .next_page_token
            .as_deref()
            .and_then(|token| STANDARD.decode(token.trim()).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
            .map_or(0, |value| value.parse::<i64>().unwrap_or(i64::MAX));
        Ok(VisibilityFilter {
            workflow_type: self.workflow_type,
            status: self.status,
            pattern: (!term.is_empty() && visibility.is_none()).then(|| format!("%{term}%")),
            visibility,
            task_attention,
            limit,
            offset,
            count,
        })
    }
}

pub(super) fn status_bucket(status: &str) -> Result<&'static str> {
    match status {
        "pending" | "running" | "waiting" => Ok("running"),
        "completed" => Ok("completed"),
        "failed" | "cancelled" | "terminated" => Ok("failed"),
        _ => Err(refuse(StatusCode::CONFLICT, "unsupported_run_status")),
    }
}

pub(super) fn request_contract() -> Value {
    json!({"schema":"durable-workflow.v2.control-plane-request.contract", "version":1,
        "operations":{"list":{"fields":{"status":{"canonical_values":["running","completed","failed"],
            "rejected_aliases":{"cancelled":"failed","terminated":"failed","pending":"running","waiting":"running"}}}},
            "update":{"fields":{"wait_for":{"canonical_values":["accepted","completed"]},
                "wait_timeout_seconds":{"minimum":1,"maximum":super::command_requests::UPDATE_WAIT_TIMEOUT_SECONDS_MAX}}}}})
}

fn response(body: Value) -> Value {
    super::control_plane::Operation::List.response(body)
}

fn query_failure(message: String) -> RuntimeError {
    RuntimeError::Protocol {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        response: response(json!({"reason":"validation_failed", "message":message,
            "errors":{"query":[message]}, "validation_errors":{"query":[message]}})),
    }
}

fn validation(field: &'static str, message: &'static str) -> RuntimeError {
    RuntimeError::Protocol {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        response: response(json!({"reason":"validation_failed", "message":message,
            "errors":{(field):[message]}, "validation_errors":{(field):[message]}})),
    }
}

/// Text values whose MySQL collation keys one statement reads.
const COLLATION_BATCH: usize = 64;

/// One statement giving each bound text's comparison key under the published
/// MySQL schema's `utf8mb4_unicode_ci`, which ignores case and accents and,
/// as a PAD SPACE collation, trailing spaces: the collation weight of the
/// value without trailing spaces. Unused positions are bound NULL.
static COLLATION_KEYS: LazyLock<String> = LazyLock::new(|| {
    (1..=COLLATION_BATCH)
        .map(|position| {
            format!("SELECT {position} AS position,HEX(WEIGHT_STRING(TRIM(TRAILING ' ' FROM CAST(${position} AS CHAR CHARACTER SET utf8mb4) COLLATE utf8mb4_unicode_ci))) AS collation_key")
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ")
});

/// A value bound to a built statement.
enum Bound {
    Text(String),
    Int(i64),
}

/// A statement built from fixed SQL text with every value bound: numbered
/// `$1`, `$2`, ... in order, or `?` on MySQL.
struct Statement {
    text: String,
    binds: Vec<Bound>,
    mysql: bool,
}

impl Statement {
    fn new(mysql: bool) -> Self {
        Self { text: String::new(), binds: Vec::new(), mysql }
    }

    fn push(&mut self, text: &str) -> &mut Self {
        self.text.push_str(text);
        self
    }

    fn bind(&mut self, value: Bound) -> &mut Self {
        self.binds.push(value);
        if self.mysql {
            self.text.push('?');
        } else {
            self.text.push_str(&format!("${}", self.binds.len()));
        }
        self
    }

    fn text(&mut self, value: &str) -> &mut Self {
        self.bind(Bound::Text(value.to_owned()))
    }

    fn int(&mut self, value: i64) -> &mut Self {
        self.bind(Bound::Int(value))
    }

    fn texts(&mut self, values: &[String]) -> &mut Self {
        self.push("(");
        for (index, value) in values.iter().enumerate() {
            if index > 0 {
                self.push(",");
            }
            self.text(value);
        }
        self.push(")")
    }

    fn ints(&mut self, values: &[i64]) -> &mut Self {
        self.push("(");
        for (index, value) in values.iter().enumerate() {
            if index > 0 {
                self.push(",");
            }
            self.int(*value);
        }
        self.push(")")
    }

    /// The query's narrowing (`Compiled::narrowing`) as one condition.
    fn narrowing(&mut self, groups: &[Vec<super::visibility_query::Narrowing>]) -> &mut Self {
        use super::visibility_query::{AttributeTest, Narrowing};
        let key = if self.mysql { "a.`key`" } else { "a.\"key\"" };
        self.push(" AND (");
        for (index, group) in groups.iter().enumerate() {
            if index > 0 {
                self.push(" OR ");
            }
            self.push("(");
            for (position, narrowing) in group.iter().enumerate() {
                if position > 0 {
                    self.push(" AND ");
                }
                match narrowing {
                    Narrowing::Status { bucket, value, equal } => {
                        self.push(if *bucket { STATUS_BUCKET } else { "r.status" });
                        self.push(if *equal { "=" } else { "<>" }).text(value);
                    }
                    Narrowing::Column { column, values } => {
                        self.push("r.").push(column).push(" IN ").texts(values);
                    }
                    Narrowing::Attribute { key: attribute, test } => {
                        self.push("EXISTS (SELECT 1 FROM workflow_search_attributes a WHERE a.workflow_run_id=r.id AND ");
                        self.push(key).push("=").text(attribute);
                        match test {
                            AttributeTest::Present => {}
                            AttributeTest::Keyword(values) => {
                                self.push(" AND a.value_keyword IN ").texts(values);
                            }
                            AttributeTest::Int { operator: "IN", values } => {
                                self.push(" AND a.value_int IN ").ints(values);
                            }
                            AttributeTest::Int { operator, values } => {
                                let operator = if *operator == "!=" { "<>" } else { operator };
                                self.push(" AND a.value_int ").push(operator).int(values[0]);
                            }
                        }
                        self.push(")");
                    }
                }
            }
            self.push(")");
        }
        self.push(")")
    }
}

/// A run's status bucket, as `status_bucket` gives it.
const STATUS_BUCKET: &str = "CASE WHEN r.status IN ('pending','running','waiting') THEN 'running' WHEN r.status='completed' THEN 'completed' ELSE 'failed' END";

/// The list's status filter: runs whose bucket ([`STATUS_BUCKET`]) or exact
/// status is `status`, as PHP's index filters them. It is written on
/// `r.status` alone so the database seeks the `(namespace, status)` index
/// instead of computing the bucket of every run in the namespace (Server
/// #1683): a list of running runs then reads the open runs, not the
/// retained ones. `r.status` is never NULL, so the `failed` bucket, which is
/// every status the other two buckets leave, is exactly the `NOT IN`.
fn status_condition(statement: &mut Statement, status: &str) {
    match status {
        "running" => statement.push("r.status IN ('pending','running','waiting')"),
        "completed" => statement.push("r.status='completed'"),
        "failed" => statement.push("r.status NOT IN ('pending','running','waiting','completed')"),
        exact => statement.push("r.status=").text(exact),
    };
}

impl<DB: Backend> Store<DB>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> Option<&'q str>: Encode<'q, DB>,
    for<'q> Option<DB::EncodedDocument>: Encode<'q, DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB>,
    usize: ColumnIndex<DB::Row>,
{
    /// Up to `limit` runs from the filter's offset, in the list's order.
    pub(super) async fn visibility_rows(&self, filter: &VisibilityFilter, limit: i64) -> Result<Vec<DB::Row>> {
        self.visibility_page(filter, limit, filter.offset).await
    }

    async fn visibility_page(&self, filter: &VisibilityFilter, limit: i64, offset: i64) -> Result<Vec<DB::Row>> {
        self.candidate_page(filter, None, limit, offset).await
    }

    /// One page of candidate runs for a structured query, in the list's
    /// order: the filter's runs that satisfy the query's narrowing. The
    /// statement is the plain list's page with the
    /// narrowing added.
    async fn candidate_page(
        &self,
        filter: &VisibilityFilter,
        narrowing: Option<&[Vec<super::visibility_query::Narrowing>]>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<DB::Row>> {
        let statement = self.candidate_statement(filter, narrowing, limit, offset);
        self.fetch_statement(statement).await
    }

    /// The statement [`candidate_page`](Self::candidate_page) runs.
    fn candidate_statement(
        &self,
        filter: &VisibilityFilter,
        narrowing: Option<&[Vec<super::visibility_query::Narrowing>]>,
        limit: i64,
        offset: i64,
    ) -> Statement {
        let sqlite = DB::NAME == "SQLite";
        let mut statement = Statement::new(DB::NAME == "MySQL");
        statement.push(if sqlite { "WITH runs AS (SELECT " } else { "SELECT " });
        statement.push("r.id,r.workflow_instance_id,r.workflow_type,r.queue,r.status,r.compatibility,r.started_at,r.closed_at,r.import_source,r.import_id,COALESCE(r.business_key,i.business_key) AS business_key");
        // An open run can carry timeout cleanup only through a cancellation
        // request or an import (`cleanup_candidates!`).
        statement.push(",CASE WHEN r.cancellation_request_command_id IS NOT NULL OR r.import_source IS NOT NULL THEN 1 ELSE 0 END AS _dw_cleanup_open");
        if sqlite {
            statement.push(",replace(replace(replace(COALESCE(s.sort_timestamp,r.started_at),'T',' '),'Z',''),'+00:00','') AS _dw_started_utc");
        }
        self.candidate_scope(&mut statement, filter, narrowing);
        if sqlite {
            statement.push(") SELECT *,rtrim(rtrim(CASE WHEN length(_dw_started_utc)=19 THEN _dw_started_utc||'.0' ELSE _dw_started_utc END,'0'),'.') AS _dw_started_order FROM runs ORDER BY _dw_started_order DESC,id DESC");
        } else {
            statement.push(" ORDER BY COALESCE(s.sort_timestamp,r.started_at) DESC,r.id DESC");
        }
        statement.push(" LIMIT ").int(limit).push(" OFFSET ").int(offset);
        statement
    }

    /// The candidate runs' tables and conditions, as `candidate_page` and a
    /// bounded count read them.
    fn candidate_scope(
        &self,
        statement: &mut Statement,
        filter: &VisibilityFilter,
        narrowing: Option<&[Vec<super::visibility_query::Narrowing>]>,
    ) {
        // SQLite otherwise drives the list from every instance of the
        // namespace; its CROSS JOIN, an inner join, keeps the runs first so a
        // status filter seeks the status index (Server #1683).
        statement.push(if DB::NAME == "SQLite" { " FROM workflow_runs r CROSS JOIN" } else { " FROM workflow_runs r JOIN" });
        statement.push(" workflow_instances i ON i.id=r.workflow_instance_id LEFT JOIN workflow_run_summaries s ON s.id=r.id AND r.import_source='waterline_v1_projection' WHERE r.namespace=");
        statement.text(self.namespace.as_ref()).push(" AND i.namespace=").text(self.namespace.as_ref());
        if let Some(workflow_type) = filter.workflow_type.as_deref() {
            statement.push(" AND r.workflow_type=").text(workflow_type);
        }
        if let Some(status) = filter.status.as_deref() {
            statement.push(" AND ");
            status_condition(statement, status);
        }
        if let Some(pattern) = filter.pattern.as_deref() {
            statement.push(" AND (r.workflow_instance_id LIKE ").text(pattern);
            statement.push(" OR COALESCE(r.business_key,i.business_key) LIKE ").text(pattern).push(")");
        }
        if let Some(task_attention) = filter.task_attention {
            statement.push(if task_attention { " AND " } else { " AND NOT " });
            statement.push("(r.status IN ('pending','running','waiting') AND EXISTS (SELECT 1 FROM workflow_tasks t WHERE t.workflow_run_id=r.id AND t.task_type='workflow' AND t.status IN ('ready','leased') AND (t.blocked_since IS NOT NULL OR t.lost_lease_count >= ");
            statement.int(self.workflow_task_lost_lease_attention_threshold).push(")))");
        }
        if let Some(groups) = narrowing {
            statement.narrowing(groups);
        }
    }

    /// `count=bounded` (Server #1691): how many runs the list's filters
    /// select, counted up to [`COUNT_LIMIT`]. `exact: false` means the count
    /// stopped there, or at [`COUNT_SCAN_LIMIT`] candidates of a structured
    /// query, and `value` is a lower bound.
    async fn bounded_count(&self, filter: &VisibilityFilter) -> Result<Value> {
        let (counted, exact) = match &filter.visibility {
            Some(parsed) => {
                let (matches, _, exhausted) = self
                    .query_matches_bounded(filter, parsed, COUNT_LIMIT as usize + 1, Some(COUNT_SCAN_LIMIT))
                    .await?;
                let counted = matches.len() as i64;
                (counted, exhausted && counted <= COUNT_LIMIT)
            }
            None => {
                let mut statement = Statement::new(DB::NAME == "MySQL");
                statement.push("SELECT COUNT(*) AS n FROM (SELECT r.id");
                self.candidate_scope(&mut statement, filter, None);
                statement.push(" LIMIT ").int(COUNT_LIMIT + 1).push(") counted");
                let rows = self.fetch_statement(statement).await?;
                let counted = rows.first().map(|row| DB::number(row, "n")).transpose()?.unwrap_or(0);
                (counted, counted <= COUNT_LIMIT)
            }
        };
        Ok(json!({"value":counted.min(COUNT_LIMIT),"exact":exact,"limit":COUNT_LIMIT}))
    }

    async fn fetch_statement(&self, statement: Statement) -> Result<Vec<DB::Row>> {
        let mut query = sqlx::query::<DB>(sqlx::AssertSqlSafe(statement.text));
        for bound in statement.binds {
            query = match bound {
                Bound::Text(text) => query.bind(text),
                Bound::Int(number) => query.bind(number),
            };
        }
        Ok(query.fetch_all(&self.pool).await?)
    }

    /// The queried attribute rows of the given runs, by run and key.
    async fn page_attributes(&self, keys: &[String], runs: &[String]) -> Result<BTreeMap<String, BTreeMap<String, Typed>>> {
        let mut attributes: BTreeMap<String, BTreeMap<String, Typed>> = BTreeMap::new();
        if keys.is_empty() || runs.is_empty() {
            return Ok(attributes);
        }
        // The columns `SEARCH_ATTRIBUTE_KEY_ROWS` reads, for these runs only.
        let columns = DB::SEARCH_ATTRIBUTE_KEY_ROWS.split(" FROM ").next().unwrap_or_default();
        let mysql = DB::NAME == "MySQL";
        let mut statement = Statement::new(mysql);
        statement.push(columns).push(" FROM workflow_search_attributes a WHERE ");
        statement.push(if mysql { "a.`key`" } else { "a.\"key\"" }).push(" IN ").texts(keys);
        statement.push(" AND a.workflow_run_id IN ").texts(runs);
        for row in self.fetch_statement(statement).await? {
            if let Some(value) = Self::typed_value(&row)? {
                attributes
                    .entry(DB::string(&row, "workflow_run_id")?)
                    .or_default()
                    .insert(DB::string(&row, "attribute_key")?, value);
            }
        }
        Ok(attributes)
    }

    /// Adds the MySQL collation key of each text not yet keyed. SQLite and
    /// PostgreSQL compare text exactly, as PHP's queries there do, and need
    /// no keys.
    async fn collation_keys(&self, texts: Vec<String>, keys: &mut HashMap<String, String>) -> Result<()> {
        if DB::NAME != "MySQL" {
            return Ok(());
        }
        let mut missing: Vec<String> = texts.into_iter().filter(|text| !keys.contains_key(text)).collect();
        missing.sort();
        missing.dedup();
        for chunk in missing.chunks(COLLATION_BATCH) {
            let mut query = Self::query(COLLATION_KEYS.as_str());
            for position in 0..COLLATION_BATCH {
                query = query.bind(chunk.get(position).map(String::as_str));
            }
            for row in query.fetch_all(&self.pool).await? {
                let position = DB::number(&row, "position")?;
                let text = usize::try_from(position).ok().and_then(|position| chunk.get(position.checked_sub(1)?));
                if let (Some(text), Some(key)) = (text, DB::optional_string(&row, "collation_key")?) {
                    keys.insert(text.clone(), key);
                }
            }
        }
        Ok(())
    }

    /// The runs a structured query selects, in list order, until one past
    /// the requested page, and how many candidate runs were read. The
    /// database applies the query's narrowing, so a selective query reads
    /// about as many runs as it selects; `matches` decides each one, with
    /// the attribute rows of that page's runs only.
    async fn query_matches(
        &self,
        filter: &VisibilityFilter,
        parsed: &super::visibility_query::Parsed,
    ) -> Result<(Vec<DB::Row>, i64)> {
        let wanted = (filter.offset.saturating_add(filter.limit).saturating_add(1)) as usize;
        let (matches, scanned, _) = self.query_matches_bounded(filter, parsed, wanted, None).await?;
        Ok((matches, scanned))
    }

    /// `query_matches` until `wanted` runs match, the candidates run out, or
    /// `scan_limit` candidates were read; also whether the candidates ran out.
    async fn query_matches_bounded(
        &self,
        filter: &VisibilityFilter,
        parsed: &super::visibility_query::Parsed,
        wanted: usize,
        scan_limit: Option<i64>,
    ) -> Result<(Vec<DB::Row>, i64, bool)> {
        let definitions = Self::query("SELECT name,type FROM search_attribute_definitions WHERE namespace=$1")
            .bind(self.namespace.as_ref())
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| Ok((DB::string(row, "name")?, DB::string(row, "type")?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let compiled = super::visibility_query::compile(parsed, &definitions, &self.namespace)
            .map_err(query_failure)?;
        let narrowing = compiled.narrowing();
        let attribute_keys = compiled.keys();
        // Text compares under the backend's collation (`collation_keys`).
        let mut keys = HashMap::new();
        self.collation_keys(compiled.text_literals(), &mut keys).await?;
        let none = BTreeMap::new();
        let mut matches = Vec::new();
        let mut scanned = 0;
        loop {
            let rows = self.candidate_page(filter, narrowing.as_deref(), QUERY_SCAN_PAGE, scanned).await?;
            let exhausted = (rows.len() as i64) < QUERY_SCAN_PAGE;
            scanned += rows.len() as i64;
            let mut page = Vec::with_capacity(rows.len());
            for row in rows {
                let status = DB::string(&row, "status")?;
                let run_id = DB::string(&row, "id")?;
                let fields = super::visibility_query::RunFields {
                    workflow_type: DB::string(&row, "workflow_type")?,
                    workflow_id: DB::string(&row, "workflow_instance_id")?,
                    run_id: run_id.clone(),
                    queue: DB::string(&row, "queue")?,
                    compatibility: DB::optional_string(&row, "compatibility")?,
                    started_at: DB::optional_instant(&row, "started_at")?,
                    closed_at: DB::optional_instant(&row, "closed_at")?,
                    status_bucket: status_bucket(&status)?.to_owned(),
                    status,
                };
                page.push((row, run_id, fields));
            }
            let runs: Vec<String> = page.iter().map(|(_, run_id, _)| run_id.clone()).collect();
            let attributes = self.page_attributes(&attribute_keys, &runs).await?;
            let mut texts: Vec<String> = page.iter().flat_map(|(_, _, fields)| compiled.run_texts(fields)).collect();
            for values in attributes.values() {
                for (attribute, value) in values {
                    if let (true, Typed::Keyword(text) | Typed::String(text)) = (compiled.compares_text(attribute), value) {
                        texts.push(text.clone());
                    }
                }
            }
            self.collation_keys(texts, &mut keys).await?;
            let key = |text: &str| keys.get(text).cloned().unwrap_or_else(|| text.to_owned());
            for (row, run_id, fields) in page {
                if compiled.matches(&fields, attributes.get(&run_id).unwrap_or(&none), &key) {
                    matches.push(row);
                    if matches.len() >= wanted {
                        return Ok((matches, scanned, false));
                    }
                }
            }
            if exhausted {
                return Ok((matches, scanned, true));
            }
            if scan_limit.is_some_and(|limit| scanned >= limit) {
                return Ok((matches, scanned, false));
            }
        }
    }

    pub(super) async fn list_workflows(&self, filter: &VisibilityFilter) -> Result<Value> {
        let rows = match &filter.visibility {
            Some(parsed) => self
                .query_matches(filter, parsed)
                .await?
                .0
                .into_iter()
                .skip(filter.offset.max(0) as usize)
                .collect(),
            None => self.visibility_page(filter, filter.limit + 1, filter.offset).await?,
        };
        let more = rows.len() > filter.limit as usize;
        let mut workflows = Vec::new();
        let page = &rows[..rows.len().min(filter.limit as usize)];
        let run_ids = page.iter().map(|row| DB::string(row, "id")).collect::<Result<Vec<_>>>()?;
        let mut open_run_ids = Vec::new();
        let mut cleanup_candidates = Vec::new();
        let mut pinned = false;
        for (row, run_id) in page.iter().zip(&run_ids) {
            pinned |= DB::optional_string(row, "compatibility")?.is_some_and(|build| !build.trim().is_empty());
            let status = DB::string(row, "status")?;
            let open = status_bucket(&status)? == "running";
            if open {
                open_run_ids.push(run_id.clone());
            }
            // Server #1683: only these runs can have recorded timeout
            // cleanup (`cleanup_candidates!`), so a page without one skips
            // that read.
            if !open || DB::number(row, "_dw_cleanup_open")? == 1 {
                cleanup_candidates.push((run_id.clone(), status));
            }
        }
        // Lease-loss attention exists only for open runs; one snapshot reads
        // it with the unsupported ready tasks (Server #1683).
        let (mut unsupported_ready, mut attention) =
            self.page_task_decorations(&open_run_ids, super::store::now()).await?;
        let mut connection = self.pool.acquire().await?;
        let mut timeout_cleanup = Self::timeout_cleanup_for_runs(&mut connection, &cleanup_candidates).await?;
        let mut search_attributes = Self::typed_rows_for_runs(&mut connection, &run_ids).await?;
        // Server #1791: one fleet read decides every build-pinned run of the
        // page, as describe decides one; a page without a pin skips it.
        let fleet = if pinned {
            self.fleet_snapshots_in(&mut connection, super::store::now()).await?
        } else {
            Vec::new()
        };
        for (row, run_id) in page.iter().zip(run_ids) {
            let status = DB::string(row, "status")?;
            let bucket = status_bucket(&status)?;
            let task_attention = attention.remove(&run_id).unwrap_or(Value::Null);
            // `getTypedSearchAttributes`; PHP renders an empty set as `[]`.
            let typed = search_attributes.remove(&run_id)
                .map(|rows| Value::Object(rows.into_iter().map(|(key, value)| (key, value.json())).collect()))
                .unwrap_or_else(|| json!([]));
            let queue = DB::optional_string(row, "queue")?;
            let compatibility = DB::optional_string(row, "compatibility")?;
            let (supported, fleet_reason) = list_compatibility(&fleet, compatibility.as_deref(), queue.as_deref());
            let mut workflow = json!({"workflow_id":DB::string(row,"workflow_instance_id")?, "run_id":run_id,
                "workflow_type":DB::string(row,"workflow_type")?, "business_key":DB::optional_string(row,"business_key")?,
                "status":status, "status_bucket":bucket, "task_queue":queue,
                "is_terminal":bucket!="running", "compatibility":compatibility,
                "compatibility_status":if supported { "compatible" } else { "no_compatible_worker" },
                "compatibility_supported_in_fleet":supported, "compatibility_fleet_reason":fleet_reason,
                "started_at":super::task_queues::json_time(DB::optional_instant(row,"started_at")?), "closed_at":super::task_queues::json_time(DB::optional_instant(row,"closed_at")?),
                "search_attributes":typed,"task_attention":task_attention});
            if let Some(task) = unsupported_ready.remove(&run_id) {
                workflow["unsupported_ready_task"] = task;
            }
            // workflow#863: the observation's value; absent when none was recorded.
            if let Some(cleanup) = timeout_cleanup.remove(&run_id) {
                workflow[super::timeout_cleanup::STARTED_KEY] = cleanup;
            }
            workflow.as_object_mut().expect("run entry").extend(super::workflow_import::provenance::<DB>(row)?);
            workflows.push(workflow);
        }
        let next =
            more.then(|| STANDARD.encode((filter.offset.saturating_add(filter.limit)).to_string()));
        let mut body = json!({"workflow_count":workflows.len(), "workflows":workflows, "next_page_token":next});
        if let Some(task_attention) = filter.task_attention {
            body["task_attention_filter"] = json!(task_attention);
        }
        if filter.count {
            body["count"] = self.bounded_count(filter).await?;
        }
        Ok(response(body))
    }
}

/// PHP's list `summaryCompatibilitySupportedInFleet` and
/// `summaryCompatibilityFleetReason` (Server #1791): whether the live fleet
/// supports a run's build pin, decided as describe decides it, and why not.
/// Unlike describe's, PHP's list reason names no advertised builds.
fn list_compatibility(
    fleet: &[(String, Option<String>, Vec<String>, chrono::DateTime<chrono::Utc>)],
    compatibility: Option<&str>,
    queue: Option<&str>,
) -> (bool, Option<String>) {
    let required = compatibility.map(str::trim).filter(|build| !build.is_empty());
    let (supported, _) = super::run_diagnostics::fleet_supports(fleet, required, queue);
    let reason = required.filter(|_| !supported).map(|required| format!(
        "No active worker heartbeat for task queue [{}] advertises compatibility [{required}].",
        queue.map(str::trim).filter(|queue| !queue.is_empty()).unwrap_or("default"),
    ));
    (supported, reason)
}

/// Server #1683: the list's status filters select exactly the runs the
/// status bucket does, and a running list seeks the open runs instead of
/// reading every retained run of the namespace.
#[cfg(test)]
store_methods! {
    pub(super) async fn qualify_list_status_filters(&self) {
        let statuses = ["pending", "running", "waiting", "completed", "failed", "cancelled", "terminated"];
        let started = super::store::now() - chrono::Duration::days(1);
        let mut runs = Vec::new();
        let mut tx = self.begin().await.unwrap();
        for index in 0..1200_usize {
            // Three of each open status; the rest closed, as a retained namespace is.
            let status = if index < 9 { statuses[index / 3] } else { statuses[3 + index % 4] };
            let workflow_type = if index % 5 == 4 { "other" } else { "list" };
            let (run, instance) = (super::store::id(), format!("list-status-{index}"));
            let at = started + chrono::Duration::milliseconds(index as i64);
            Self::query("INSERT INTO workflow_instances(id,workflow_class,workflow_type,namespace,current_run_id,run_count,started_at) VALUES ($1,'list',$2,$3,$4,1,$5)")
                .bind(&instance).bind(workflow_type).bind(self.namespace.as_ref()).bind(&run).bind(DB::bind_time(at))
                .execute(&mut *tx).await.unwrap();
            Self::query("INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_class,workflow_type,namespace,status,started_at) VALUES ($1,$2,1,'list',$3,$4,$5,$6)")
                .bind(&run).bind(&instance).bind(workflow_type).bind(self.namespace.as_ref()).bind(status).bind(DB::bind_time(at))
                .execute(&mut *tx).await.unwrap();
            runs.push((index, run, workflow_type, status));
        }
        tx.commit().await.unwrap();
        for table in ["workflow_runs", "workflow_instances"] {
            let refresh = match DB::NAME { "MySQL" => format!("ANALYZE TABLE {table}"), _ => format!("ANALYZE {table}") };
            sqlx::query::<DB>(sqlx::AssertSqlSafe(refresh)).fetch_all(&self.pool).await.unwrap();
        }
        for filter_status in [None, Some("running"), Some("completed"), Some("failed"), Some("cancelled"), Some("terminated")] {
            for workflow_type in [None, Some("list")] {
                let filter = VisibilityFilter { workflow_type: workflow_type.map(str::to_owned), status: filter_status.map(str::to_owned),
                    pattern: None, visibility: None, task_attention: None, limit: 2000, offset: 0, count: false };
                let listed: Vec<String> = self.visibility_rows(&filter, 2000).await.unwrap().iter()
                    .map(|row| DB::string(row, "id").unwrap()).collect();
                // PHP's index: the status bucket, or the exact status.
                let expected: Vec<String> = runs.iter().rev()
                    .filter(|(_, _, kind, status)| workflow_type.is_none_or(|wanted| wanted == *kind)
                        && filter_status.is_none_or(|wanted| status_bucket(status).unwrap() == wanted || *status == wanted))
                    .map(|(_, run, _, _)| run.clone()).collect();
                assert_eq!(listed, expected, "status {filter_status:?}, type {workflow_type:?}");
            }
        }
        let filter = VisibilityFilter { workflow_type: Some("list".into()), status: Some("running".into()), pattern: None,
            visibility: None, task_attention: None, limit: 201, offset: 0, count: false };
        let statement = self.candidate_statement(&filter, None, 201, 0);
        let explain = match DB::NAME { "SQLite" => "EXPLAIN QUERY PLAN ", "MySQL" => "EXPLAIN FORMAT=JSON ", _ => "EXPLAIN " };
        let mut query = sqlx::query::<DB>(sqlx::AssertSqlSafe(format!("{explain}{}", statement.text)));
        for bound in statement.binds {
            query = match bound { Bound::Text(text) => query.bind(text), Bound::Int(number) => query.bind(number) };
        }
        let plan: Vec<String> = query.fetch_all(&self.pool).await.unwrap().iter().map(|row| match DB::NAME {
            "SQLite" => DB::string(row, "detail").unwrap(),
            "PostgreSQL" => DB::string(row, "QUERY PLAN").unwrap(),
            _ => DB::string(row, "EXPLAIN").unwrap(),
        }).collect();
        fn mysql_reads_all_runs(node: &Value) -> bool {
            if let Some(table) = node.get("table")
                && table["table_name"] == "r" && matches!(table["access_type"].as_str(), Some("ALL" | "index"))
            {
                return true;
            }
            match node {
                Value::Object(fields) => fields.values().any(mysql_reads_all_runs),
                Value::Array(values) => values.iter().any(mysql_reads_all_runs),
                _ => false,
            }
        }
        let reads_all = match DB::NAME {
            "SQLite" => plan.iter().any(|line| line == "SCAN r" || line.starts_with("SCAN r ")),
            "PostgreSQL" => plan.iter().any(|line| line.contains("Seq Scan on workflow_runs")),
            _ => plan.iter().any(|line| mysql_reads_all_runs(&serde_json::from_str(line).unwrap())),
        };
        assert!(!reads_all, "the running list reads every retained run: {plan:?}");
        assert!(plan.iter().any(|line| line.contains("workflow_runs_namespace_status_quota_idx")), "{plan:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{Value as Payload, ValueCodec};

    #[tokio::test]
    async fn list_batches_attributes_and_preserves_the_legacy_per_run_limit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("visibility.sqlite");
        let store = Store::<sqlx::Sqlite>::new(
            super::super::sqlite::open(path.to_str().unwrap()).await.unwrap(),
        );
        let input = json!({"codec":"avro", "blob":ValueCodec::new().unwrap().encode(&Payload::Null).unwrap()});
        let mut runs = BTreeMap::new();
        for workflow_id in ["page-populated", "page-empty", "outside"] {
            let started = store.start(
                json!({"workflow_id":workflow_id,"workflow_type":"echo","task_queue":"test","input":input}),
                Default::default(), None, None,
            ).await.unwrap();
            runs.insert(workflow_id, started["run_id"].as_str().unwrap().to_owned());
        }
        // Older rows can exceed today's write limit. The list must retain the
        // first 1001 stored keys for each run, as the single-run read does.
        Store::<sqlx::Sqlite>::query(
            "WITH RECURSIVE positions(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM positions WHERE n < 1002) \
             INSERT INTO workflow_search_attributes(workflow_run_id,workflow_instance_id,\"key\",type,value_int,upserted_at_sequence) \
             SELECT $1,'page-populated',printf('Legacy%04d',n),'int',n,1 FROM positions",
        ).bind(runs["page-populated"].as_str()).execute(&store.pool).await.unwrap();
        Store::<sqlx::Sqlite>::query(
            "INSERT INTO workflow_search_attributes(workflow_run_id,workflow_instance_id,\"key\",type,value_string,upserted_at_sequence) \
             VALUES ($1,'outside','OutsideOnly','string','outside',1)",
        ).bind(runs["outside"].as_str()).execute(&store.pool).await.unwrap();

        let filter = VisibilityQuery { query: Some("page-".into()), ..Default::default() }.validate().unwrap();
        let (listed, counts) = super::super::sql_counts::measure(store.list_workflows(&filter)).await;
        assert_eq!(counts.count_prefix("WITH ranked_search_attributes AS"), 1);
        assert_eq!(counts.count(<sqlx::Sqlite as Backend>::SEARCH_ATTRIBUTE_ROWS), 0);
        let listed = listed.unwrap();
        assert_eq!(listed["workflow_count"], 2);
        let workflows: BTreeMap<_, _> = listed["workflows"].as_array().unwrap().iter()
            .map(|row| (row["workflow_id"].as_str().unwrap(), &row["search_attributes"])).collect();
        assert_eq!(workflows["page-empty"], &json!([]));
        let attributes = workflows["page-populated"].as_object().unwrap();
        assert_eq!(attributes.len(), 1001);
        assert_eq!(attributes["Legacy0001"], 1);
        assert_eq!(attributes["Legacy1001"], 1001);
        assert!(!attributes.contains_key("Legacy1002"));
        assert!(!attributes.contains_key("OutsideOnly"));
        store.close().await;
    }

    #[tokio::test]
    async fn sqlite_list_status_filters_seek_the_status_index() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::<sqlx::Sqlite>::new(
            super::super::sqlite::open(directory.path().join("status.sqlite").to_str().unwrap()).await.unwrap(),
        );
        store.qualify_list_status_filters().await;
        store.close().await;
    }

    #[tokio::test]
    async fn sqlite_visibility_preserves_nanosecond_ordering_and_id_ties() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("visibility.sqlite");
        let store = Store::<sqlx::Sqlite>::new(
            super::super::sqlite::open(path.to_str().unwrap())
                .await
                .unwrap(),
        );
        let input = json!({"codec":"avro", "blob":ValueCodec::new().unwrap().encode(&Payload::Array(vec![])).unwrap()});
        let mut runs = Vec::new();
        for id in ["ordering-a", "ordering-b"] {
            let started = store.start(json!({"workflow_id":id,"workflow_type":"echo","task_queue":"test","input":input}), Default::default(), None, None).await.unwrap();
            runs.push(started["run_id"].as_str().unwrap().to_owned());
        }
        // Storage representation regression only: these rows are not shared
        // authored-workflow qualification observations or adjusted deadlines.
        for (a, b, winner) in [
            (
                "2026-01-01T00:00:00.000001999Z",
                "2026-01-01 00:00:00.000002",
                "ordering-b",
            ),
            (
                "2026-01-01T00:00:00.000001001Z",
                "2026-01-01 00:00:00.000001",
                "ordering-a",
            ),
            (
                "2026-01-01T00:00:00.000002000+00:00",
                "2026-01-01 00:00:00.000002",
                if runs[0] > runs[1] {
                    "ordering-a"
                } else {
                    "ordering-b"
                },
            ),
        ] {
            Store::<sqlx::Sqlite>::query("UPDATE workflow_runs SET started_at=CASE WHEN workflow_instance_id='ordering-a' THEN $1 ELSE $2 END")
                .bind(a).bind(b).execute(&store.pool).await.unwrap();
            let filter = VisibilityQuery {
                query: Some("ordering-".into()),
                page_size: Some("1".into()),
                ..Default::default()
            }
            .validate()
            .unwrap();
            let page = store.list_workflows(&filter).await.unwrap();
            assert_eq!(page["workflows"][0]["workflow_id"], winner);
            assert_eq!(page["next_page_token"], "MQ==");
        }
        store.close().await;
    }

    #[tokio::test]
    async fn a_selective_query_reads_its_candidates_not_the_whole_namespace() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("visibility.sqlite");
        let store = Store::<sqlx::Sqlite>::new(super::super::sqlite::open(path.to_str().unwrap()).await.unwrap());
        for (name, kind) in [("CustomerId", "keyword"), ("Attempt", "int")] {
            Store::<sqlx::Sqlite>::query("INSERT INTO search_attribute_definitions(namespace,name,type,created_at,updated_at) VALUES ('default',$1,$2,'2026-11-01 00:00:00','2026-11-01 00:00:00')")
                .bind(name).bind(kind).execute(&store.pool).await.unwrap();
        }
        let input = json!({"codec":"avro", "blob":ValueCodec::new().unwrap().encode(&Payload::Array(vec![])).unwrap()});
        // More runs than one scan page, three of them for one customer.
        let total = QUERY_SCAN_PAGE as usize + 150;
        for index in 0..total {
            let customer = if index % 200 == 7 { "acme" } else { "other" };
            store.start(json!({"workflow_id":format!("wf-{index:04}"),"workflow_type":"echo","task_queue":"test","input":input,
                "search_attributes":{"CustomerId":customer,"Attempt":index}}), Default::default(), None, None).await.unwrap();
        }
        let parse = |query: &str| super::super::visibility_query::parse(query).unwrap().unwrap();
        let filter = |query: &str| VisibilityQuery { query: Some(query.into()), ..Default::default() }.validate().unwrap();
        for (query, expected) in [
            ("CustomerId = \"acme\"", vec!["wf-0607", "wf-0407", "wf-0207", "wf-0007"]),
            ("CustomerId = \"acme\" AND Attempt > 300", vec!["wf-0607", "wf-0407"]),
            ("Attempt IN (5, 600)", vec!["wf-0600", "wf-0005"]),
        ] {
            let (rows, scanned) = store.query_matches(&filter(query), &parse(query)).await.unwrap();
            let ids: Vec<String> = rows.iter().map(|row| <sqlx::Sqlite as Backend>::string(row, "workflow_instance_id").unwrap()).collect();
            assert_eq!(ids, expected, "{query}");
            // The database leaves the other runs out: only candidates are read.
            assert_eq!(scanned as usize, expected.len(), "{query}");
        }
        // A query the database cannot narrow still answers every match.
        let query = "StartTime > \"2000-01-01\" AND CustomerId = \"acme\"";
        let (rows, scanned) = store.query_matches(&filter(query), &parse(query)).await.unwrap();
        assert_eq!(rows.len(), 4, "{query}");
        assert_eq!(scanned as usize, 4, "{query}: the customer narrows the group the time cannot");
        let query = "StartTime > \"2000-01-01\"";
        let page = store.list_workflows(&filter(query)).await.unwrap();
        assert_eq!(page["workflow_count"], 50);
        let (_, scanned) = store.query_matches(&filter(query), &parse(query)).await.unwrap();
        assert_eq!(scanned as usize, QUERY_SCAN_PAGE as usize, "{query}: one scan page holds the 51 wanted runs");
        store.close().await;
    }

    /// Server #1791: PHP's list decides a pin's support as describe does,
    /// with its own reason text.
    #[test]
    fn listed_pins_are_decided_like_php_s_list() {
        let heard = chrono::Utc::now();
        let fleet = vec![
            ("v1".to_owned(), Some("orders".to_owned()), vec!["v1".to_owned()], heard),
            ("any".to_owned(), Some("wildcard".to_owned()), vec!["*".to_owned()], heard),
        ];
        // No pin, or a blank one, is always compatible.
        assert_eq!(list_compatibility(&fleet, None, Some("orders")), (true, None));
        assert_eq!(list_compatibility(&fleet, Some("  "), Some("elsewhere")), (true, None));
        // A pin a live worker on the run's queue advertises, or `*`, is supported.
        assert_eq!(list_compatibility(&fleet, Some(" v1 "), Some("orders")), (true, None));
        assert_eq!(list_compatibility(&fleet, Some("v9"), Some("wildcard")), (true, None));
        // Without one: PHP's reason, naming no advertised builds, and the
        // default queue when the run has none.
        assert_eq!(list_compatibility(&fleet, Some("v2"), Some("orders")), (false,
            Some("No active worker heartbeat for task queue [orders] advertises compatibility [v2].".to_owned())));
        assert_eq!(list_compatibility(&[], Some(" v2 "), None), (false,
            Some("No active worker heartbeat for task queue [default] advertises compatibility [v2].".to_owned())));
        // Describe decides each case the same way.
        for (pin, queue) in [(Some("v1"), Some("orders")), (Some("v2"), Some("orders")), (Some("v9"), Some("wildcard"))] {
            assert_eq!(list_compatibility(&fleet, pin, queue).0,
                super::super::run_diagnostics::fleet_supports(&fleet, pin, queue).0, "{pin:?} on {queue:?}");
        }
    }
}
