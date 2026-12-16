//! HTTP/1 listener with a bounded header read deadline (`DW_HTTP_HEADER_READ_TIMEOUT_SECONDS`)
//! and graceful shutdown.
//!
//! `payload_limits::enforce` bounds request body reads once HTTP headers have
//! arrived; this listener bounds header arrival itself so an unauthenticated
//! slow-header client cannot hold sockets open indefinitely before reaching
//! middleware or authentication.
use std::{
    convert::Infallible,
    future::Future,
    net::SocketAddr,
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::Request,
};
use hyper::{
    body::Incoming,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::graceful::GracefulShutdown,
};
use tokio::net::TcpListener;
use tower::ServiceExt;

/// Default deadline for HTTP/1 request headers to arrive in full.
pub const DEFAULT_HEADER_READ_TIMEOUT_SECONDS: u64 = 30;

/// How long HTTP/1 request headers may take to arrive
/// (`DW_HTTP_HEADER_READ_TIMEOUT_SECONDS`, default 30).
pub fn header_read_timeout() -> Duration {
    header_read_timeout_from(std::env::var("DW_HTTP_HEADER_READ_TIMEOUT_SECONDS").ok().as_deref())
}

fn header_read_timeout_from(value: Option<&str>) -> Duration {
    value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map_or(
            Duration::from_secs(DEFAULT_HEADER_READ_TIMEOUT_SECONDS),
            Duration::from_secs,
        )
}

fn is_connection_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}

/// Serves `app` on `listener` over HTTP/1 with `header_read_timeout`, peer
/// `ConnectInfo<SocketAddr>`, and graceful shutdown when `shutdown` resolves.
pub async fn serve<F>(
    listener: TcpListener,
    app: Router,
    header_read_timeout: Duration,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send,
{
    let graceful = GracefulShutdown::new();
    tokio::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            result = listener.accept() => result,
            () = &mut shutdown => break,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(error) if is_connection_error(&error) => continue,
            Err(_) => {
                // Transient accept failure (such as file-descriptor pressure);
                // pause briefly instead of spinning.
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let service_app = app.clone();
        let service = service_fn(move |request: Request<Incoming>| {
            let mut request = request.map(Body::new);
            request.extensions_mut().insert(ConnectInfo(peer));
            let service_app = service_app.clone();
            async move {
                let response = service_app
                    .oneshot(request)
                    .await
                    .unwrap_or_else(|never| match never {});
                Ok::<_, Infallible>(response)
            }
        });
        let mut builder = http1::Builder::new();
        builder
            .timer(TokioTimer::new())
            .header_read_timeout(header_read_timeout);
        let connection = builder.serve_connection(TokioIo::new(stream), service);
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            let _ = connection.await;
        });
    }
    graceful.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    #[test]
    fn header_read_timeout_defaults_to_30_seconds_and_ignores_zero_or_invalid() {
        assert_eq!(header_read_timeout_from(None), Duration::from_secs(30));
        assert_eq!(header_read_timeout_from(Some("")), Duration::from_secs(30));
        assert_eq!(header_read_timeout_from(Some("0")), Duration::from_secs(30));
        assert_eq!(header_read_timeout_from(Some("-5")), Duration::from_secs(30));
        assert_eq!(header_read_timeout_from(Some("fast")), Duration::from_secs(30));
        assert_eq!(header_read_timeout_from(Some(" 15 ")), Duration::from_secs(15));
    }

    #[tokio::test]
    async fn stalled_http_headers_are_closed_when_header_read_timeout_elapses() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let app = Router::new().route("/api/health", get(|| async { "ok" }));
        let server = tokio::spawn(async move {
            serve(listener, app, Duration::from_millis(200), async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
        });

        let mut stream = TcpStream::connect(address).await.unwrap();
        // Send an incomplete HTTP/1 header block and never finish it.
        stream
            .write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .unwrap();
        let mut reply = Vec::new();
        let started = std::time::Instant::now();
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut reply))
            .await
            .expect("header_read_timeout closes the stalled connection");
        assert!(read.is_ok(), "unexpected read error: {read:?}");
        assert!(started.elapsed() < Duration::from_secs(2));

        let _ = stop_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("graceful shutdown completes")
            .unwrap();
    }

    #[tokio::test]
    async fn complete_requests_receive_connect_info_and_graceful_shutdown_completes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let app = Router::new().route(
            "/peer",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.ip().to_string() }),
        );
        let server = tokio::spawn(async move {
            serve(listener, app, Duration::from_secs(5), async {
                let _ = stop_rx.await;
            })
            .await
            .unwrap();
        });

        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /peer HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
        assert!(reply.ends_with("127.0.0.1"), "{reply}");

        let _ = stop_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("graceful shutdown completes")
            .unwrap();
    }
}
