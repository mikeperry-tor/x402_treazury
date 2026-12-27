//! Per-RPC progress, below protobuf decoding and above HTTP/2 multiplexing.
use http_body::{Body as HttpBody, Frame, SizeHint};
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tonic::{
    body::Body,
    codegen::{Bytes, Service, http},
    transport::Channel,
};

#[derive(Clone, Copy)]
enum ConnectionState {
    Connecting(tokio::time::Instant),
    Established(tokio::time::Instant),
}

/// Only a connector attempt or first stream dispatch changes this state. Other
/// responses and HTTP/2 keepalives cannot renew a queued RPC's readiness wait.
#[derive(Clone)]
pub(super) struct Readiness {
    state: tokio::sync::watch::Sender<ConnectionState>,
    connect_timeout: Duration,
}
impl Readiness {
    pub(super) fn new(connect_timeout: Duration) -> Self {
        let (state, _) =
            tokio::sync::watch::channel(ConnectionState::Established(tokio::time::Instant::now()));
        Self {
            state,
            connect_timeout,
        }
    }
    pub(super) fn established(&self) {
        self.state.send_if_modified(|state| {
            if matches!(state, ConnectionState::Connecting(_)) {
                *state = ConnectionState::Established(tokio::time::Instant::now());
                true
            } else {
                false
            }
        });
    }
    pub(super) fn connector<C>(&self, inner: C) -> Connector<C> {
        Connector {
            inner,
            readiness: self.clone(),
        }
    }
    async fn stalled(&self, inactivity: Duration) {
        let started = tokio::time::Instant::now();
        let mut state = self.state.subscribe();
        loop {
            let deadline = match *state.borrow_and_update() {
                // Tonic owns the connection timeout (including TLS). Until a
                // stream dispatch proves connection readiness, reserve its full
                // allowance, followed by the stream-capacity inactivity window.
                ConnectionState::Connecting(at) => {
                    started.max(at + self.connect_timeout) + inactivity
                }
                ConnectionState::Established(at) => started.max(at) + inactivity,
            };
            tokio::select! {
                biased;
                _ = state.changed() => {},
                _ = tokio::time::sleep_until(deadline) => return,
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct Connector<C> {
    inner: C,
    readiness: Readiness,
}
impl<C: Service<http::Uri>> Service<http::Uri> for Connector<C> {
    type Response = C::Response;
    type Error = C::Error;
    type Future = C::Future;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }
    fn call(&mut self, uri: http::Uri) -> Self::Future {
        self.readiness
            .state
            .send_replace(ConnectionState::Connecting(tokio::time::Instant::now()));
        self.inner.call(uri)
    }
}

#[derive(Clone)]
pub(super) struct ProgressChannel {
    inner: Channel,
    inactivity: Duration,
    readiness: Readiness,
}

impl ProgressChannel {
    pub(super) fn new(inner: Channel, inactivity: Duration, readiness: Readiness) -> Self {
        Self {
            inner,
            inactivity,
            readiness,
        }
    }
}

impl Service<http::Request<Body>> for ProgressChannel {
    type Response = http::Response<Body>;
    type Error = tonic::Status;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Channel buffer readiness is awaited inside the owned, bounded dispatch
        // stage too; otherwise a full buffer could bypass the readiness guard.
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut request: http::Request<Body>) -> Self::Future {
        // Upstream clients can supply durations. Do not send a total
        // deadline to the server or tonic's channel timeout layer.
        request.headers_mut().remove("grpc-timeout");
        let (sent, dispatched) = tokio::sync::oneshot::channel();
        let cancelled = tokio_util::sync::CancellationToken::new();
        let request = request.map(|inner| {
            Body::new(DispatchBody {
                inner,
                sent: Some(sent),
                readiness: self.readiness.clone(),
                cancelled: cancelled.clone(),
            })
        });
        let mut inner = self.inner.clone();
        let response = async move {
            std::future::poll_fn(|cx| inner.poll_ready(cx)).await?;
            inner.call(request).await
        };
        let inactivity = self.inactivity;
        let readiness = self.readiness.clone();
        Box::pin(async move {
            let cancel_on_drop = cancelled.drop_guard();
            tokio::pin!(response);
            // Channel::call includes its buffered reconnect/readiness wait. Hyper
            // polls the request body only after dispatch on an established stream.
            // Accepted limitation: header waiting includes a progressing upload.
            // The channel exposes no per-stream upload-consumption signal; do
            // not renew this timer using unrelated connection traffic.
            // Connection establishment retains the connector's own policy.
            let response = tokio::select! {
                biased;
                result = &mut response => result,
                result = dispatched => {
                    if result.is_ok() {
                        tokio::time::timeout(inactivity, &mut response)
                            .await
                            .map_err(|_| inactivity_failure("grpc_headers_inactivity", inactivity))?
                    } else {
                        response.await
                    }
                },
                _ = readiness.stalled(inactivity) => return Err(inactivity_failure("grpc_dispatch_inactivity", inactivity)),
            }.map_err(|e| tonic::Status::from_error(Box::new(e)))?;
            cancel_on_drop.disarm();
            // A non-200 HTTP response or trailers-only gRPC reply carries its
            // own HTTP/gRPC status in the response headers; only a normal 200
            // body requires a terminal `grpc-status` trailer frame.
            let answered = response.status() != http::StatusCode::OK
                || response.headers().contains_key(GRPC_STATUS);
            Ok(response.map(|inner| {
                Body::new(ProgressBody {
                    inner,
                    inactivity,
                    timer: Box::pin(tokio::time::sleep(inactivity)),
                    answered,
                    finished: false,
                })
            }))
        })
    }
}

fn inactivity_failure(stage: &'static str, inactivity: Duration) -> tonic::Status {
    tracing::debug!(
        stage,
        limit_ms = inactivity.as_millis(),
        setting = "network.read_timeout_seconds",
        "gRPC inactivity limit exceeded; affected RPC failed"
    );
    tonic::Status::deadline_exceeded(stage)
}

struct DispatchBody {
    inner: Body,
    sent: Option<tokio::sync::oneshot::Sender<()>>,
    readiness: Readiness,
    cancelled: tokio_util::sync::CancellationToken,
}

impl HttpBody for DispatchBody {
    type Data = Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        // Hyper can retain a pending-open stream after the response waiter is
        // dropped. If peer capacity returns later, never let it upload a stale
        // RPC body (especially a prepared transaction) on that waiter's behalf.
        if self.cancelled.is_cancelled() {
            return Poll::Ready(Some(Err(tonic::Status::cancelled(
                "grpc_dispatch_cancelled",
            ))));
        }
        if let Some(sent) = self.sent.take() {
            self.readiness.established();
            let _ = sent.send(());
        }
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        // Even an empty body must be polled once to observe actual dispatch.
        self.sent.is_none() && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

const GRPC_STATUS: &str = "grpc-status";

/// Terminal marker for an HTTP 200 gRPC response stream that reached EOF
/// without a `grpc-status` header or trailer (for example, a clean HTTP/2
/// stream cut or truncated body).
#[derive(Debug)]
pub(crate) struct StreamCut;

impl std::fmt::Display for StreamCut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("gRPC response stream ended without grpc-status")
    }
}

impl std::error::Error for StreamCut {}

struct ProgressBody {
    inner: Body,
    inactivity: Duration,
    timer: Pin<Box<tokio::time::Sleep>>,
    answered: bool,
    finished: bool,
}

impl HttpBody for ProgressBody {
    type Data = Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if self.finished {
            return Poll::Ready(None);
        }
        // Poll available data first: time spent with a backpressured consumer
        // is not proof of an idle origin. Only this response's nonempty DATA
        // renews its timer, never pings or progress on a sibling stream.
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(trailers) = frame.trailers_ref() {
                    if trailers.contains_key(GRPC_STATUS) {
                        self.answered = true;
                    } else if !self.answered {
                        self.finished = true;
                        return Poll::Ready(Some(Err(tonic::Status::from_error(Box::new(
                            StreamCut,
                        )))));
                    }
                }
                if frame.data_ref().is_some_and(|data| !data.is_empty()) {
                    let deadline = tokio::time::Instant::now() + self.inactivity;
                    self.timer.as_mut().reset(deadline);
                } else if frame.is_data() && self.timer.as_mut().poll(cx).is_ready() {
                    self.finished = true;
                    return Poll::Ready(Some(Err(inactivity_failure(
                        "grpc_body_inactivity",
                        self.inactivity,
                    ))));
                }
                return Poll::Ready(Some(Ok(frame)));
            }
            Poll::Ready(Some(Err(error))) => {
                self.finished = true;
                return Poll::Ready(Some(Err(error)));
            }
            Poll::Ready(None) => {
                self.finished = true;
                if self.answered {
                    return Poll::Ready(None);
                }
                return Poll::Ready(Some(Err(tonic::Status::from_error(Box::new(StreamCut)))));
            }
            Poll::Pending => {}
        }
        if self.timer.as_mut().poll(cx).is_ready() {
            self.finished = true;
            return Poll::Ready(Some(Err(inactivity_failure(
                "grpc_body_inactivity",
                self.inactivity,
            ))));
        }
        Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        self.finished || (self.answered && self.inner.is_end_stream())
    }
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Fixed connection details survive library boundaries without retaining the cause.
#[derive(Debug)]
pub(crate) struct ConnectionDiagnostic {
    pub(crate) category: &'static str,
    pub(crate) reason: &'static str,
}
impl ConnectionDiagnostic {
    pub(crate) fn route(&self) -> &'static str {
        if self.category == "tor_grpc_connection_failed" {
            "tor"
        } else {
            "direct"
        }
    }
}
impl std::fmt::Display for ConnectionDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: reason={}", self.category, self.reason)
    }
}
impl std::error::Error for ConnectionDiagnostic {}

/// Preserve typed causes without retaining transport prose, URLs or credentials.
pub(super) fn connection_failure(
    error: &(dyn std::error::Error + 'static),
    category: &'static str,
) -> anyhow::Error {
    let mut current = Some(error);
    let mut reason = "transport_error";
    while let Some(error) = current {
        if error.downcast_ref::<rustls::Error>().is_some() {
            reason = "tls_error";
            break;
        }
        if let Some(error) = error.downcast_ref::<std::io::Error>() {
            reason = match error.kind() {
                std::io::ErrorKind::ConnectionRefused => "connection_refused",
                std::io::ErrorKind::ConnectionReset => "connection_reset",
                std::io::ErrorKind::TimedOut => "connection_timeout",
                std::io::ErrorKind::NotFound => "address_not_found",
                std::io::ErrorKind::PermissionDenied => "permission_denied",
                _ => "io_error",
            };
        }
        current = error.source();
    }
    tracing::warn!(category, reason, "gRPC connection failed");
    ConnectionDiagnostic { category, reason }.into()
}

#[cfg(test)]
#[test]
fn connection_diagnostic_omits_upstream_secrets() {
    let error = std::io::Error::new(
        std::io::ErrorKind::ConnectionRefused,
        "https://secret:token@example.invalid/private",
    );
    let safe = connection_failure(&error, "grpc_connection_failed");
    assert_eq!(
        format!("{safe:#}"),
        "grpc_connection_failed: reason=connection_refused"
    );
    let diagnostic = safe.downcast_ref::<ConnectionDiagnostic>().unwrap();
    assert_eq!(diagnostic.reason, "connection_refused");
    assert_eq!(diagnostic.route(), "direct");
    assert_eq!(safe.chain().count(), 1);
    let tor = connection_failure(&error, "tor_grpc_connection_failed");
    assert_eq!(
        tor.downcast_ref::<ConnectionDiagnostic>().unwrap().route(),
        "tor"
    );
    let tls = rustls::Error::General("secret certificate details".into());
    assert_eq!(
        connection_failure(&tls, "grpc_connection_failed").to_string(),
        "grpc_connection_failed: reason=tls_error"
    );
}

#[cfg(test)]
#[tokio::test]
async fn stalled_response_body_reports_debug_without_warning() {
    use tracing::instrument::WithSubscriber;
    let logs = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.reopen().unwrap())
        .finish();
    let inactivity = Duration::from_millis(10);
    let inner = axum::body::Body::from_stream(futures_util::stream::pending::<
        Result<Bytes, std::convert::Infallible>,
    >());
    let mut body = ProgressBody {
        inner: Body::new(inner),
        inactivity,
        timer: Box::pin(tokio::time::sleep(inactivity)),
        answered: false,
        finished: false,
    };
    async {
        let error = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
        assert_eq!(error.message(), "grpc_body_inactivity");
        assert!(
            std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
                .await
                .is_none()
        );
    }
    .with_subscriber(subscriber)
    .await;
    let text = std::fs::read_to_string(logs.path()).unwrap();
    assert_eq!(
        text.lines().filter(|line| line.contains("DEBUG")).count(),
        1,
        "{text}"
    );
    assert!(!text.contains("WARN") && !text.contains("ERROR"), "{text}");
    for expected in [
        "grpc_body_inactivity",
        "limit_ms=10",
        "network.read_timeout_seconds",
    ] {
        assert!(text.contains(expected), "{text}");
    }
}

#[cfg(test)]
#[test]
fn connection_failure_warning_does_not_log_transport_prose() {
    if crate::test_log_capture::run_in_child(
        "network::grpc::connection_failure_warning_does_not_log_transport_prose",
    ) {
        return;
    }
    let logs = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.reopen().unwrap())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let error = std::io::Error::new(std::io::ErrorKind::TimedOut, "PRIVATE_URL_TOKEN");
        let result = connection_failure(&error, "tor_grpc_connection_failed");
        assert_eq!(
            result
                .downcast_ref::<ConnectionDiagnostic>()
                .unwrap()
                .reason,
            "connection_timeout"
        );
    });
    let text = std::fs::read_to_string(logs.path()).unwrap();
    for expected in ["WARN", "tor_grpc_connection_failed", "connection_timeout"] {
        assert!(text.contains(expected), "{text}");
    }
    assert!(!text.contains("PRIVATE_"), "{text}");
}
