//! Whether the storage is down or busy, so that everything has to wait, or an
//! error belongs to what was being done.
use super::RuntimeError;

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
