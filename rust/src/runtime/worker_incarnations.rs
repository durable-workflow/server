//! Registration authority, original-task recovery and immutable shutdown receipts.
use super::transaction::Transaction;
use super::{
    Result, RuntimeError,
    backend::Backend,
    refuse,
    store::{Store, id, now},
    text,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::sync::Arc;
use tokio::sync::Semaphore;

/// The prefix the vendored PostgreSQL and MySQL drivers put on a protocol
/// failure raised while a connection is being set up. During a failover a
/// proxy or a starting server can answer the handshake with bytes the driver
/// cannot parse; that is a passing backend condition. A protocol failure on an
/// established connection (for example a client-side encoding limit) carries
/// no prefix and stays a request fault.
const CONNECTION_SETUP_PROTOCOL_PREFIX: &str = "connection setup: ";

pub(super) fn transient_reason(error: &RuntimeError) -> Option<&'static str> {
    match error {
        RuntimeError::TransitionQueueTimeout => Some("backend_unavailable"),
        RuntimeError::Database(
            sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed
            | sqlx::Error::Io(_)
            | sqlx::Error::Tls(_),
        ) => Some("backend_unavailable"),
        RuntimeError::Database(sqlx::Error::Protocol(message))
            if message.starts_with(CONNECTION_SETUP_PROTOCOL_PREFIX) =>
        {
            Some("backend_unavailable")
        }
        RuntimeError::Database(sqlx::Error::Database(error)) => {
            if let Some(mysql) = error.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
                // An unlisted number still falls back to its SQLSTATE class,
                // so a connection-class refusal is never schedule-local.
                return mysql_transient_reason(mysql.number())
                    .or_else(|| mysql.code().and_then(sqlstate_transient_reason));
            }
            let code = error.code()?;
            if error.try_downcast_ref::<sqlx::sqlite::SqliteError>().is_some()
                && code
                    .parse::<u32>()
                    .is_ok_and(|code| matches!(code & 0xff, 5 | 6))
            {
                Some("backend_lock_pressure")
            } else {
                sqlstate_transient_reason(code.as_ref())
            }
        }
        _ => None,
    }
}

#[test]
fn only_connection_setup_protocol_failures_are_transient() {
    // Both vendored drivers tag setup failures with the prefix this check reads.
    assert_eq!(sqlx::postgres::CONNECTION_SETUP_PROTOCOL_PREFIX, CONNECTION_SETUP_PROTOCOL_PREFIX);
    assert_eq!(sqlx::mysql::CONNECTION_SETUP_PROTOCOL_PREFIX, CONNECTION_SETUP_PROTOCOL_PREFIX);
    let protocol = |message: &str| RuntimeError::Database(sqlx::Error::Protocol(message.into()));
    assert_eq!(transient_reason(&protocol("connection setup: Packet empty")), Some("backend_unavailable"));
    for established in ["too many parameter format codes (40000)", "execute: unexpected message: DataRow", "Packet empty"] {
        assert_eq!(transient_reason(&protocol(established)), None, "{established}");
    }
}

/// A server that answers the opening of a connection with bytes no driver
/// accepts, as a proxy can while its backend fails over. It returns the
/// error each driver raises from a real connection attempt.
#[cfg(test)]
async fn garbled_handshake(reply: &'static [u8]) -> (tokio::task::JoinHandle<()>, u16) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        // PostgreSQL clients speak first (SSLRequest); MySQL clients wait.
        let mut request = [0u8; 8];
        let _ = tokio::time::timeout(std::time::Duration::from_millis(200), socket.read(&mut request)).await;
        socket.write_all(reply).await.unwrap();
        let _ = socket.flush().await;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    });
    (server, port)
}

#[tokio::test]
async fn a_garbled_postgres_handshake_is_transient() {
    use sqlx::{ConnectOptions, postgres::{PgConnectOptions, PgSslMode}};
    // `X` is neither `S` nor `N` in reply to the SSLRequest.
    let (server, port) = garbled_handshake(b"X").await;
    let error = PgConnectOptions::new().host("127.0.0.1").port(port).username("dw")
        .ssl_mode(PgSslMode::Prefer).connect().await.err().expect("refused");
    server.abort();
    assert!(matches!(&error, sqlx::Error::Protocol(message) if message.starts_with(CONNECTION_SETUP_PROTOCOL_PREFIX)), "{error:?}");
    assert_eq!(transient_reason(&RuntimeError::Database(error)), Some("backend_unavailable"));
}

#[tokio::test]
async fn a_garbled_mysql_handshake_is_transient() {
    use sqlx::{ConnectOptions, mysql::{MySqlConnectOptions, MySqlSslMode}};
    // An empty first packet where the server greeting belongs.
    let (server, port) = garbled_handshake(&[0, 0, 0, 0]).await;
    let error = MySqlConnectOptions::new().host("127.0.0.1").port(port).username("dw")
        .ssl_mode(MySqlSslMode::Disabled).connect().await.err().expect("refused");
    server.abort();
    assert!(matches!(&error, sqlx::Error::Protocol(message) if message.starts_with(CONNECTION_SETUP_PROTOCOL_PREFIX)), "{error:?}");
    assert_eq!(transient_reason(&RuntimeError::Database(error)), Some("backend_unavailable"));
}

/// SQLSTATE values that describe a passing backend condition. Class 08 is a
/// connection exception and class 53 is PostgreSQL's insufficient resources
/// (disk full, out of memory, too many connections, configuration limit
/// exceeded): both are backend-wide, never one schedule's fault (#955).
pub(super) fn sqlstate_transient_reason(code: &str) -> Option<&'static str> {
    if matches!(code, "55P03" | "40P01" | "40001") {
        Some("backend_lock_pressure")
    } else if code.starts_with("08") || code.starts_with("53") || matches!(code, "57P01" | "57P02" | "57P03") {
        Some("backend_unavailable")
    } else {
        None
    }
}

#[test]
fn backend_resource_sqlstates_are_transient() {
    for code in ["53000", "53100", "53200", "53300", "53400", "08004", "08006", "57P01"] {
        assert_eq!(sqlstate_transient_reason(code), Some("backend_unavailable"), "{code}");
    }
    for code in ["55P03", "40P01", "40001"] {
        assert_eq!(sqlstate_transient_reason(code), Some("backend_lock_pressure"), "{code}");
    }
    for code in ["23505", "22001", "42P01", "HY000", "42S02"] {
        assert_eq!(sqlstate_transient_reason(code), None, "{code}");
    }
}

/// MySQL server and client error numbers that describe a passing backend
/// condition rather than a request fault. Beyond lock waits and lost
/// connections, an InnoDB Cluster primary switch behind MySQL Router can
/// surface: 1053 server shutdown in progress, 1290 a write reaching a member
/// that is (now) `super_read_only`, 1927 connection killed, 2055 connection
/// lost, 3100 a Group Replication commit hook refusal while the member has no
/// quorum, 4031 a server-side disconnect; and 3101 a transaction rolled back
/// at commit by group certification, which a retry can pass. Server resource
/// exhaustion is backend-wide too: 1021 disk full, 1037 out of memory, 1040
/// too many connections, 1041 out of resources, 1135 cannot create a thread,
/// 1203 the account's connection limit.
pub(super) fn mysql_transient_reason(number: u16) -> Option<&'static str> {
    match number {
        1205 | 1213 | 3101 => Some("backend_lock_pressure"),
        1053 | 1290 | 1927 | 2002 | 2003 | 2006 | 2013 | 2055 | 3100 | 4031 => Some("backend_unavailable"),
        1021 | 1037 | 1040 | 1041 | 1135 | 1203 => Some("backend_unavailable"),
        _ => None,
    }
}

#[test]
fn mysql_cluster_failover_errors_are_transient() {
    for number in [1053, 1290, 1927, 2002, 2003, 2006, 2013, 2055, 3100, 4031, 1021, 1037, 1040, 1041, 1135, 1203] {
        assert_eq!(mysql_transient_reason(number), Some("backend_unavailable"), "{number}");
    }
    for number in [1205, 1213, 3101] {
        assert_eq!(mysql_transient_reason(number), Some("backend_lock_pressure"), "{number}");
    }
    for number in [1062, 1146, 1452] {
        assert_eq!(mysql_transient_reason(number), None, "{number}");
    }
}

fn failure(status: StatusCode, reason: &'static str, worker_id: &str, token: &str) -> RuntimeError {
    RuntimeError::Protocol {
        status,
        response: json!({"reason":reason,"worker_id":worker_id,
        "registration_token":token,"retryable":false}),
    }
}

pub(super) async fn repair_payload(
    codec: Arc<Semaphore>,
    task_id: String,
    liveness_state: &'static str,
    wait_kind: Option<&'static str>,
) -> Result<String> {
    repair_command_payload(
        codec,
        Some(liveness_state.to_owned()),
        wait_kind.map(str::to_owned),
        Some((task_id, "workflow".to_owned())),
    )
    .await
}

/// A repair command's payload: the run's liveness and wait kind, and the
/// task the repair dispatched, each null when absent.
pub(super) async fn repair_command_payload(
    codec: Arc<Semaphore>,
    liveness_state: Option<String>,
    wait_kind: Option<String>,
    task: Option<(String, String)>,
) -> Result<String> {
    let permit = codec
        .acquire_owned()
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "repair_codec_unavailable"))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let codec = crate::codec::ValueCodec::new()
            .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "repair_codec_unavailable"))?;
        let text = |value: Option<String>| value.map_or(crate::codec::Value::Null, crate::codec::Value::String);
        let (task_id, task_type) = task.unzip();
        let value = crate::codec::Value::Map(std::collections::BTreeMap::from([
            ("liveness_state".into(), text(liveness_state)),
            ("wait_kind".into(), text(wait_kind)),
            ("task_id".into(), text(task_id)),
            ("task_type".into(), text(task_type)),
        ]));
        codec
            .encode(&value)
            .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "repair_codec_unavailable"))
    })
    .await
    .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "repair_codec_unavailable"))?
}

pub(super) async fn token() -> Result<String> {
    // The OS entropy source may block during boot. Keep it off request executors,
    // and refuse registration rather than substitute a weaker identity.
    tokio::task::spawn_blocking(|| {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| {
            refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "worker_registration_identity_unavailable",
            )
        })?;
        Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
    })
    .await
    .map_err(|_| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "worker_registration_identity_unavailable",
        )
    })?
}

#[cfg(test)]
mod tests {
    use crate::runtime::{Runtime, RuntimeError};
    use serde_json::json;

    #[tokio::test]
    async fn failed_incarnation_insert_rolls_back_worker_and_prior_authority() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.sqlite");
        let runtime = Runtime::open(path.to_str().unwrap(), "test-token".into())
            .await
            .unwrap();
        let definition = json!({"worker_id":"original-worker","task_queue":"original-queue",
            "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]});
        runtime.register_unversioned(definition.clone()).await.unwrap();
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        let before: Vec<(String,String,String,String,Option<i64>,Option<String>,String,String)> =
            sqlx::query_as("SELECT token,namespace,worker_id,status,recovered_workflow_task_count,finished_at,created_at,updated_at FROM dw_worker_registration_incarnations ORDER BY token")
                .fetch_all(&pool).await.unwrap();
        sqlx::raw_sql("CREATE TRIGGER reject_incarnation BEFORE INSERT ON dw_worker_registration_incarnations BEGIN SELECT RAISE(ABORT,'qualification storage fault'); END")
            .execute(&pool).await.unwrap();
        let mut replacement = definition;
        replacement["task_queue"] = json!("replacement-queue");
        assert!(matches!(
            runtime.register_unversioned(replacement).await,
            Err(RuntimeError::Database(_))
        ));
        let after: Vec<(String,String,String,String,Option<i64>,Option<String>,String,String)> =
            sqlx::query_as("SELECT token,namespace,worker_id,status,recovered_workflow_task_count,finished_at,created_at,updated_at FROM dw_worker_registration_incarnations ORDER BY token")
                .fetch_all(&pool).await.unwrap();
        assert_eq!(after, before);
        let queue: String = sqlx::query_scalar("SELECT task_queue FROM workflow_worker_registrations WHERE namespace='default' AND worker_id='original-worker'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(queue, "original-queue");
        sqlx::raw_sql("DROP TRIGGER reject_incarnation")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        runtime.close().await;
    }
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
    pub(crate) async fn deregister_fenced(
        &self,
        worker_id: &str,
        body: Value,
        codec: Arc<Semaphore>,
    ) -> Result<Value> {
        let token = text(&body, "registration_token")?;
        if token.len() != 32
            || !token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"));
        }
        // One physical transaction owns the registration, tasks, repair history
        // and receipt. The backend lock also fences independent server nodes.
        let mut tx = self.begin().await?;
        let receipt = Self::query("SELECT * FROM dw_worker_registration_incarnations WHERE namespace=$1 AND worker_id=$2 AND token=$3")
            .bind(self.namespace.as_ref()).bind(worker_id).bind(token).fetch_optional(&mut *tx).await?
            .ok_or_else(|| failure(StatusCode::NOT_FOUND,"worker_registration_token_not_found",worker_id,token))?;
        // Reconcile the completed original token before inspecting any newer
        // registration or lease belonging to the same worker ID.
        if DB::string(&receipt, "status")? == "deregistered" {
            let response = Self::replay_receipt(&receipt, worker_id, token)?;
            tx.commit().await?;
            return Ok(response);
        }
        let worker = Self::query("SELECT worker_id FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(self.namespace.as_ref()).bind(worker_id).fetch_optional(&mut *tx).await?;
        if DB::string(&receipt, "status")? != "active" || worker.is_none() {
            return Err(failure(
                StatusCode::CONFLICT,
                "worker_registration_lost_authority",
                worker_id,
                token,
            ));
        }
        Self::query("UPDATE workflow_worker_registrations SET status='superseded' WHERE namespace=$1 AND worker_id=$2")
            .bind(self.namespace.as_ref()).bind(worker_id).execute(&mut *tx).await?;
        Self::revoke_worker_activity_leases(&mut tx, self.namespace.as_ref(), worker_id, Some(token)).await?;
        let tasks = Self::query("SELECT * FROM workflow_tasks WHERE namespace=$1 AND lease_owner=$2 AND task_type='workflow' AND status='leased' ORDER BY available_at,id")
            .bind(self.namespace.as_ref()).bind(worker_id).fetch_all(&mut *tx).await?;
        let recovered = i64::try_from(tasks.len())
            .map_err(|_| refuse(StatusCode::CONFLICT, "task_count_exhausted"))?;
        for task in tasks {
            self.repair_abandoned_task(&mut tx, &task, codec.clone())
                .await?;
        }
        Self::query(
            "DELETE FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2",
        )
        .bind(self.namespace.as_ref())
        .bind(worker_id)
        .execute(&mut *tx)
        .await?;
        let timestamp = now();
        Self::query("UPDATE dw_worker_registration_incarnations SET status='deregistered',recovered_workflow_task_count=$1,finished_at=$2,updated_at=$3 WHERE token=$4")
            .bind(recovered).bind(DB::bind_time(timestamp)).bind(DB::bind_time(timestamp)).bind(token).execute(&mut *tx).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(
            json!({"worker_id":worker_id,"registration_token":token,"outcome":"deregistered","recovered_workflow_task_count":recovered}),
        )
    }

    fn replay_receipt(receipt: &DB::Row, worker_id: &str, token: &str) -> Result<Value> {
        if DB::optional_instant(receipt, "finished_at")?
            .is_none_or(|finished| finished <= now() - chrono::Duration::seconds(600))
        {
            return Err(failure(
                StatusCode::GONE,
                "worker_registration_receipt_expired",
                worker_id,
                token,
            ));
        }
        Ok(
            json!({"worker_id":worker_id,"registration_token":token,"outcome":"deregistered",
            "recovered_workflow_task_count":DB::number(receipt,"recovered_workflow_task_count")?}),
        )
    }

    pub(super) async fn repair_abandoned_task(
        &self,
        tx: &mut Transaction<'_, DB>,
        task: &DB::Row,
        codec: Arc<Semaphore>,
    ) -> Result<()> {
        let task_id = DB::string(task, "id")?;
        let run_id = DB::string(task, "workflow_run_id")?;
        let run = Self::query("SELECT r.*,i.current_run_id FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE r.id=$1 AND r.namespace=$2")
            .bind(&run_id).bind(self.namespace.as_ref()).fetch_one(&mut **tx).await?;
        if !matches!(
            DB::string(&run, "status")?.as_str(),
            "pending" | "running" | "waiting"
        ) || DB::string(&run, "current_run_id")? != run_id
        {
            // Closed/historical work cannot be made runnable by shutdown.
            Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE id=$2")
                .bind(DB::bind_time(now()))
                .bind(&task_id)
                .execute(&mut **tx)
                .await?;
            return Ok(());
        }
        let repair_count = DB::number(task, "repair_count")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "repair_count_exhausted"))?;
        let command_sequence = DB::number(&run, "last_command_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        let payload = repair_payload(
            codec,
            task_id.clone(),
            "repair_needed",
            Some("workflow-task"),
        )
        .await?;
        let timestamp = now();
        let command_id = id();
        let workflow_id = DB::string(&run, "workflow_instance_id")?;
        let context = json!({"metadata":{"trigger":"expired_workflow_task_lease","task_id":task_id,
            "lease_owner":DB::optional_string(task,"lease_owner")?,"workflow_task_attempt":DB::number(task,"attempt_count")?}});
        Self::record_workflow_lease_loss(tx, &task_id, timestamp).await?;
        Self::query("UPDATE workflow_tasks SET status='ready',leased_at=NULL,lease_owner=NULL,lease_expires_at=NULL,repair_count=$1,repair_available_at=NULL,last_error=NULL,ready_origin_at=$2 WHERE id=$3")
            .bind(repair_count).bind(DB::bind_time(timestamp)).bind(&task_id).execute(&mut **tx).await?;
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,requested_workflow_run_id,resolved_workflow_run_id,command_type,source,target_scope,status,outcome,workflow_type,payload_codec,payload,command_sequence,accepted_at,applied_at,context) VALUES ($1,$2,$3,$4,$5,'repair','control_plane','run','accepted','repair_dispatched',$6,'avro',$7,$8,$9,$10,$11)")
            .bind(&command_id).bind(&workflow_id).bind(&run_id).bind(&run_id).bind(&run_id).bind(DB::string(&run,"workflow_type")?)
            .bind(&payload).bind(command_sequence).bind(DB::bind_time(timestamp)).bind(DB::bind_time(timestamp)).bind(DB::document(&context))
            .execute(&mut **tx).await?;
        Self::query(
            "UPDATE workflow_runs SET last_command_sequence=$1,last_progress_at=$2 WHERE id=$3",
        )
        .bind(command_sequence)
        .bind(DB::bind_time(timestamp))
        .bind(&run_id)
        .execute(&mut **tx)
        .await?;
        let repaired = Self::query("SELECT * FROM workflow_tasks WHERE id=$1")
            .bind(&task_id)
            .fetch_one(&mut **tx)
            .await?;
        Self::append(tx,&run_id,"RepairRequested",json!({"workflow_command_id":command_id,"workflow_instance_id":workflow_id,
            "workflow_run_id":run_id,"command_type":"repair","outcome":"repair_dispatched","liveness_state":"repair_needed",
            "wait_kind":"workflow-task","task_id":task_id,"task_type":"workflow","task":Self::task_snapshot(&repaired)?}),
            Some(&task_id),Some(&command_id)).await?;
        Ok(())
    }

    pub(super) fn task_snapshot(task: &DB::Row) -> Result<Value> {
        // PHP's sibling Eloquent history model reads its protected storage
        // connection property, independently of the nullable queue column.
        let mut snapshot = json!({"id":DB::string(task,"id")?,"type":DB::string(task,"task_type")?,
            "status":DB::string(task,"status")?,"attempt_count":DB::number(task,"attempt_count")?,
            "repair_count":DB::number(task,"repair_count")?,"queue":DB::string(task,"queue")?,
            "connection":DB::PHP_CONNECTION});
        // `WorkflowHistoryEvent::taskSnapshot` keeps every field that is set.
        for field in [
            "available_at",
            "leased_at",
            "lease_expires_at",
            "last_dispatch_attempt_at",
            "last_dispatched_at",
            "last_claim_failed_at",
            "repair_available_at",
        ] {
            // PHP's snapshot times are UTC with microseconds.
            if let Some(value) = DB::optional_instant(task, field)? {
                snapshot[field] = json!(super::query_authority::wire(value));
            }
        }
        for field in ["lease_owner", "compatibility", "last_dispatch_error", "last_claim_error"] {
            if let Some(value) = DB::optional_string(task, field)? {
                snapshot[field] = json!(value);
            }
        }
        Ok(snapshot)
    }
    pub(super) async fn retire_incarnation(
        &self,
        tx: &mut Transaction<'_, DB>,
        worker_id: &str,
    ) -> Result<()> {
        let timestamp = now();
        Self::query("UPDATE dw_worker_registration_incarnations SET status='superseded',finished_at=$1,updated_at=$2 WHERE namespace=$3 AND worker_id=$4 AND status='active'")
            .bind(DB::bind_time(timestamp)).bind(DB::bind_time(timestamp))
            .bind(self.namespace.as_ref()).bind(worker_id)
            .execute(&mut **tx).await?;
        Ok(())
    }

    pub(super) async fn rotate_incarnation(
        &self,
        tx: &mut Transaction<'_, DB>,
        worker_id: &str,
        token: &str,
    ) -> Result<()> {
        // The registration transaction holds the backend's cross-node write
        // fence. Retirement, insertion and registration upsert commit together.
        self.retire_incarnation(tx, worker_id).await?;
        let timestamp = now();
        Self::query("INSERT INTO dw_worker_registration_incarnations(token,namespace,worker_id,status,created_at,updated_at) VALUES ($1,$2,$3,'active',$4,$5)")
            .bind(token).bind(self.namespace.as_ref()).bind(worker_id)
            .bind(DB::bind_time(timestamp)).bind(DB::bind_time(timestamp))
            .execute(&mut **tx).await?;
        // Bound retirement bookkeeping during registration churn. Keep the
        // complete ten-minute interval; active identities are never selected.
        // The derived table also supports MySQL's self-table DELETE rules.
        Self::query("DELETE FROM dw_worker_registration_incarnations WHERE token IN (SELECT token FROM (SELECT token FROM dw_worker_registration_incarnations WHERE namespace=$1 AND status IN ('superseded','deregistered') AND finished_at<=$2 ORDER BY finished_at,token LIMIT 64) AS expired_incarnations)")
            .bind(self.namespace.as_ref())
            .bind(DB::bind_time(timestamp - chrono::Duration::seconds(600)))
            .execute(&mut **tx).await?;
        Ok(())
    }
}
