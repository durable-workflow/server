//! Namespace metadata in a verified native database.
use super::transaction::Transaction;
use super::{
    Result, RuntimeError,
    backend::Backend,
    refuse,
    store::{Store, now},
    text,
    workflow_deadline_limits::{EXECUTION_FIELD, RUN_FIELD, Limits, Update},
};
use axum::http::StatusCode;
use chrono::SecondsFormat;
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

pub(super) const DEFAULT_ACTIVITY_START_TO_CLOSE: i64 = 3600;
const ACTIVITY_DEFAULT_FIELD: &str = "default_activity_start_to_close_timeout_seconds";

fn requested_activity_default(body: &Value) -> Result<Option<Option<i64>>> {
    match body.get(ACTIVITY_DEFAULT_FIELD) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => {
            let command = json!({"start_to_close_timeout": value});
            let timeout = super::activity_deadlines::timeout_options(&command).map_err(|_| invalid_definition())?[0];
            Ok(Some(timeout))
        }
    }
}

macro_rules! namespace_metadata_sql {
    ($suffix:literal) => {
        concat!(
            "SELECT n.*,d.start_to_close_timeout_seconds AS activity_start_to_close_default,",
            "l.execution_limit_seconds,l.run_limit_seconds FROM workflow_namespaces n ",
            "LEFT JOIN dw_namespace_activity_defaults d ON d.namespace=n.name ",
            "LEFT JOIN dw_namespace_workflow_deadline_limits l ON l.namespace=n.name", $suffix,
        )
    };
}

fn invalid_definition() -> RuntimeError {
    refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_namespace_definition")
}

/// The retention fields a request names, under `NamespaceController::update`'s
/// rules: the mode, and the days (`Some(None)` for an explicit null). An
/// absent field keeps the stored value. A retention plan validates its
/// proposed policy with the same rules (Server #522).
pub(super) fn requested_retention(body: &Value) -> Result<(Option<&str>, Option<Option<i64>>)> {
    let mode = match body.get("retention_mode") {
        None => None,
        Some(Value::String(mode)) if matches!(mode.as_str(), "bounded" | "forever") => Some(mode.as_str()),
        Some(_) => return Err(invalid_definition()),
    };
    let days = match body.get("retention_days") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(value) => Some(Some(value.as_i64().filter(|days| (1..=365).contains(days)).ok_or_else(invalid_definition)?)),
    };
    Ok((mode, days))
}

/// The policy the requested fields leave over the stored one: its mode, and
/// its days unless the mode is `forever`. `forever` takes no days and
/// `bounded` needs them.
pub(super) fn resolved_retention(
    (requested_mode, requested_days): (Option<&str>, Option<Option<i64>>),
    stored_mode: String,
    stored_days: Option<i64>,
) -> Result<(String, Option<i64>)> {
    let mode = requested_mode.map_or(stored_mode, str::to_owned);
    let days = requested_days.unwrap_or(stored_days);
    let forever = mode == "forever";
    if forever && requested_days.is_some_and(|days| days.is_some())
        || !forever && (requested_days == Some(None) || days.is_none())
    {
        return Err(invalid_definition());
    }
    Ok((mode, if forever { None } else { days }))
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
    pub(super) async fn namespace_exists(&self, name: &str) -> Result<bool> {
        Ok(
            Self::scalar("SELECT COUNT(*) FROM workflow_namespaces WHERE name=$1")
                .bind(name)
                .fetch_one(&self.pool)
                .await?
                > 0,
        )
    }

    pub(super) async fn initialize_namespace_registry(&self) -> Result<()> {
        // Domain seed data; ownership and catalog preflight precede Runtime open.
        let mut tx = self.begin().await?;
        if Self::scalar("SELECT COUNT(*) FROM workflow_namespaces WHERE name='default'")
            .fetch_one(&mut *tx)
            .await?
            == 0
        {
            Self::insert_namespace(
                &mut tx, "default", Some("Default namespace"), "bounded", self.default_history_retention_days,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn insert_namespace(
        tx: &mut Transaction<'_, DB>,
        name: &str,
        description: Option<&str>,
        mode: &str,
        days: i64,
    ) -> Result<()> {
        let timestamp = now();
        Self::query("INSERT INTO workflow_namespaces(name,description,retention_mode,retention_days,status,created_at,updated_at) VALUES ($1,$2,$3,NULLIF($4,0),'active',$5,$6)")
            .bind(name).bind(description).bind(mode).bind(days).bind(DB::bind_time(timestamp)).bind(DB::bind_time(timestamp)).execute(&mut **tx).await?;
        Ok(())
    }

    pub(super) async fn activity_start_to_close_default(&self, tx: &mut Transaction<'_, DB>) -> Result<i64> {
        if let Some(seconds) = tx.activity_start_to_close_default {
            return Ok(seconds);
        }
        let seconds = Self::scalar("SELECT start_to_close_timeout_seconds FROM dw_namespace_activity_defaults WHERE namespace=$1")
            .bind(self.namespace.as_ref())
            .fetch_optional(&mut **tx).await?.unwrap_or(DEFAULT_ACTIVITY_START_TO_CLOSE);
        tx.activity_start_to_close_default = Some(seconds);
        Ok(seconds)
    }

    async fn set_activity_default(tx: &mut Transaction<'_, DB>, name: &str, value: Option<Option<i64>>) -> Result<()> {
        match value {
            None => {}
            Some(None) => {
                Self::query("DELETE FROM dw_namespace_activity_defaults WHERE namespace=$1")
                    .bind(name).execute(&mut **tx).await?;
            }
            Some(Some(value)) => {
                let sql = if DB::PHP_CONNECTION == "mysql" {
                    "INSERT INTO dw_namespace_activity_defaults(namespace,start_to_close_timeout_seconds) VALUES ($1,$2) ON DUPLICATE KEY UPDATE start_to_close_timeout_seconds=VALUES(start_to_close_timeout_seconds)"
                } else {
                    "INSERT INTO dw_namespace_activity_defaults(namespace,start_to_close_timeout_seconds) VALUES ($1,$2) ON CONFLICT(namespace) DO UPDATE SET start_to_close_timeout_seconds=excluded.start_to_close_timeout_seconds"
                };
                Self::query(sql).bind(name).bind(value).execute(&mut **tx).await?;
            }
        }
        Ok(())
    }

    pub(super) fn workflow_deadline_limits_from(row: &DB::Row) -> Result<Limits> {
        Ok(Limits {
            execution: DB::optional_number(row, "execution_limit_seconds")?,
            run: DB::optional_number(row, "run_limit_seconds")?,
        })
    }

    /// The namespace's optional ceilings for new workflow timeouts (server#1473).
    pub(super) async fn workflow_deadline_limits(tx: &mut Transaction<'_, DB>, name: &str) -> Result<Limits> {
        let row = Self::query("SELECT execution_limit_seconds,run_limit_seconds FROM dw_namespace_workflow_deadline_limits WHERE namespace=$1")
            .bind(name).fetch_optional(&mut **tx).await?;
        row.as_ref().map(Self::workflow_deadline_limits_from).transpose()
            .map(Option::unwrap_or_default)
    }

    async fn set_workflow_deadline_limits(tx: &mut Transaction<'_, DB>, name: &str, limits: Limits) -> Result<()> {
        if limits.execution.is_none() && limits.run.is_none() {
            Self::query("DELETE FROM dw_namespace_workflow_deadline_limits WHERE namespace=$1")
                .bind(name).execute(&mut **tx).await?;
            return Ok(());
        }
        let sql = if DB::PHP_CONNECTION == "mysql" {
            "INSERT INTO dw_namespace_workflow_deadline_limits(namespace,execution_limit_seconds,run_limit_seconds) VALUES ($1,NULLIF($2,0),NULLIF($3,0)) ON DUPLICATE KEY UPDATE execution_limit_seconds=VALUES(execution_limit_seconds),run_limit_seconds=VALUES(run_limit_seconds)"
        } else {
            "INSERT INTO dw_namespace_workflow_deadline_limits(namespace,execution_limit_seconds,run_limit_seconds) VALUES ($1,NULLIF($2,0),NULLIF($3,0)) ON CONFLICT(namespace) DO UPDATE SET execution_limit_seconds=excluded.execution_limit_seconds,run_limit_seconds=excluded.run_limit_seconds"
        };
        Self::query(sql).bind(name).bind(limits.execution.unwrap_or(0)).bind(limits.run.unwrap_or(0))
            .execute(&mut **tx).await?;
        Ok(())
    }

    fn namespace_metadata(row: &DB::Row) -> Result<Value> {
        let mut display = json!({"name":DB::string(row,"name")?,"description":DB::optional_string(row,"description")?,
            "retention_mode":DB::string(row,"retention_mode")?,"retention_days":DB::optional_number(row,"retention_days")?,
            "status":DB::string(row,"status")?,"external_payload_storage":DB::optional_document_row(row,"external_payload_storage")?,
            "default_activity_start_to_close_timeout_seconds":DB::optional_number(row,"activity_start_to_close_default")?.unwrap_or(DEFAULT_ACTIVITY_START_TO_CLOSE),
            "created_at":DB::optional_instant(row,"created_at")?.map(|t|t.to_rfc3339_opts(SecondsFormat::Secs,false)),
            "updated_at":DB::optional_instant(row,"updated_at")?.map(|t|t.to_rfc3339_opts(SecondsFormat::Secs,false))});
        let limits = Self::workflow_deadline_limits_from(row)?;
        if let Some(seconds) = limits.execution {
            display[EXECUTION_FIELD] = json!(seconds);
        }
        if let Some(seconds) = limits.run {
            display[RUN_FIELD] = json!(seconds);
        }
        Ok(display)
    }

    pub(super) async fn list_namespaces(&self) -> Result<Value> {
        let rows = Self::query(namespace_metadata_sql!(" ORDER BY n.id"))
            .fetch_all(&self.pool)
            .await?;
        Ok(
            json!({"namespaces":rows.iter().map(Self::namespace_metadata).collect::<Result<Vec<_>>>()?}),
        )
    }

    pub(super) async fn describe_namespace(&self, name: &str) -> Result<Value> {
        let name = name.to_ascii_lowercase();
        let row = Self::query(namespace_metadata_sql!(" WHERE n.name=$1")).bind(&name).fetch_optional(&self.pool).await?
            .ok_or_else(||RuntimeError::Protocol {status:StatusCode::NOT_FOUND,
                response:json!({"reason":"namespace_not_found","namespace":name,"message":format!("Namespace [{name}] not found.")})})?;
        Self::namespace_metadata(&row)
    }

    /// PHP's NamespaceController::update: a description replaces the stored
    /// one only when given, and retention follows retentionForUpdate.
    pub(super) async fn update_namespace(&self, name: &str, body: Value) -> Result<Value> {
        let name = name.to_ascii_lowercase();
        let description = match body.get("description") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if text.chars().count() <= 1000 => Some(text.as_str()),
            Some(_) => return Err(invalid_definition()),
        };
        let requested = requested_retention(&body)?;
        let activity_default = requested_activity_default(&body)?;
        let deadline_limits = Update::parse(&body)?;
        let mut tx = self.begin().await?;
        let row = Self::query(namespace_metadata_sql!(" WHERE n.name=$1"))
            .bind(&name)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| RuntimeError::Protocol {
                status: StatusCode::NOT_FOUND,
                response: json!({"reason":"namespace_not_found","namespace":name,"message":format!("Namespace [{name}] not found.")}),
            })?;
        let (mode, days) = resolved_retention(
            requested,
            DB::string(&row, "retention_mode")?,
            DB::optional_number(&row, "retention_days")?,
        )?;
        let days = days.unwrap_or_default();
        Self::query("UPDATE workflow_namespaces SET description=COALESCE($1,description),retention_mode=$2,retention_days=NULLIF($3,0),updated_at=$4 WHERE name=$5")
            .bind(description).bind(&mode).bind(days).bind(DB::bind_time(now())).bind(&name)
            .execute(&mut *tx).await?;
        Self::set_activity_default(&mut tx, &name, activity_default).await?;
        if let Some(limits) = deadline_limits.resolve(Self::workflow_deadline_limits_from(&row)?) {
            Self::set_workflow_deadline_limits(&mut tx, &name, limits).await?;
        }
        let row = Self::query(namespace_metadata_sql!(" WHERE n.name=$1"))
            .bind(&name)
            .fetch_one(&mut *tx)
            .await?;
        let response = Self::namespace_metadata(&row)?;
        tx.commit().await?;
        Ok(response)
    }

    pub(super) async fn set_external_policy(&self, name: &str, body: Value) -> Result<Value> {
        let explicit_location = body.get("config").and_then(|config| config.get("uri"))
            .is_some_and(|uri| !uri.is_null() && uri != "");
        let mut policy = super::external_transport::local_policy(body)?;
        let name = name.to_ascii_lowercase();
        let mut tx = self.begin().await?;
        let (original, generation) = Self::external_storage_policy(&mut tx, &name).await?;
        if policy["enabled"] == false && !explicit_location && original["driver"] == "local" {
            if let Some(config) = original.get("config") { policy["config"] = config.clone(); }
        }
        let next = generation.checked_add(1).ok_or_else(super::external_storage_binding::unavailable)?;
        Self::pin_legacy_payloads(&mut tx, &name, explicit_location.then_some((&policy, next))).await?;
        Self::query("UPDATE workflow_namespaces SET external_payload_storage=$1,updated_at=$2,external_payload_storage_generation=$3 WHERE name=$4")
            .bind(DB::document(&policy)).bind(DB::bind_time(now())).bind(next).bind(&name).execute(&mut *tx).await?;
        tx.commit().await?;
        self.describe_namespace(&name).await
    }

    pub(super) async fn create_namespace(&self, body: Value) -> Result<Value> {
        let name = text(&body, "name")?;
        let activity_default = requested_activity_default(&body)?;
        let deadline_limits = Update::parse(&body)?;
        let description = body.get("description").filter(|v| !v.is_null());
        let mode = body
            .get("retention_mode")
            .map_or(Some("bounded"), Value::as_str);
        let days = match body.get("retention_days") {
            None => {
                if mode == Some("forever") {
                    Some(0)
                } else {
                    Some(self.default_history_retention_days)
                }
            }
            Some(Value::Null) if mode == Some("forever") => Some(0),
            Some(value) => value.as_i64().filter(|n| (1..=365).contains(n)),
        };
        if name.len() > 128
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            || description.is_some_and(|v| v.as_str().is_none_or(|s| s.chars().count() > 1000))
            || !matches!(mode, Some("bounded" | "forever"))
            || days.is_none()
            || mode == Some("forever") && days != Some(0)
        {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_namespace_definition",
            ));
        }
        let name = name.to_ascii_lowercase();
        let mut tx = self.begin().await?;
        if Self::scalar("SELECT COUNT(*) FROM workflow_namespaces WHERE name=$1")
            .bind(&name)
            .fetch_one(&mut *tx)
            .await?
            > 0
        {
            return Err(RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: json!({"reason":"namespace_already_exists","namespace":name,"message":"Namespace already exists."}),
            });
        }
        Self::insert_namespace(
            &mut tx,
            &name,
            description.and_then(Value::as_str),
            mode.unwrap(),
            days.unwrap(),
        )
        .await?;
        Self::set_activity_default(&mut tx, &name, activity_default).await?;
        if let Some(limits) = deadline_limits.resolve(Limits::default()) {
            Self::set_workflow_deadline_limits(&mut tx, &name, limits).await?;
        }
        let row = Self::query(namespace_metadata_sql!(" WHERE n.name=$1"))
            .bind(&name)
            .fetch_one(&mut *tx)
            .await?;
        let response = Self::namespace_metadata(&row)?;
        tx.commit().await?;
        Ok(response)
    }
}
