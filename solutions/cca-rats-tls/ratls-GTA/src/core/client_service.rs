//! HTTP(S) ingress and a single owner for the reusable attested connection.
use super::client::{AttestationOptions, AttestedConnection, Client};
use crate::common::{
    config::ClientConfig,
    http_proxy::{HttpRequest, HttpResponse, RequestHead, header_list, strip_hop_headers},
    logging,
    memory::SensitiveBytes,
    protocol::PeerRejection,
    tls,
};
use anyhow::{Context, Result};
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::{Notify, Semaphore, mpsc, oneshot},
    time::{Instant, sleep_until, timeout},
};
use tokio_rustls::TlsAcceptor;

const HEARTBEAT_SECS: u64 = 30;
const RETRY_SECS: [u64; 3] = [5, 10, 30];

#[derive(Clone, Copy, Debug)]
struct Outcome(StatusCode, &'static str);
const UNAVAILABLE: Outcome = Outcome(StatusCode::SERVICE_UNAVAILABLE, "server_unavailable");
const UNKNOWN: Outcome = Outcome(StatusCode::BAD_GATEWAY, "response_unknown");
const BUSY: Outcome = Outcome(StatusCode::SERVICE_UNAVAILABLE, "client_busy");

fn rejection(error: &anyhow::Error) -> Option<Outcome> {
    error.downcast_ref::<PeerRejection>().map(|reason| {
        Outcome(
            StatusCode::SERVICE_UNAVAILABLE,
            match reason {
                PeerRejection::ConnectionsFull => "connections_full",
            },
        )
    })
}
struct PendingRequest {
    request: HttpRequest,
    attempt: u64,
    reply: oneshot::Sender<Result<HttpResponse, Outcome>>,
}

pub async fn serve(config: ClientConfig, options: AttestationOptions) -> Result<()> {
    config.validate()?;
    let (listen, acceptor) = match (&config.http, &config.https) {
        (Some(http), None) => (http.listen.clone(), None),
        (None, Some(https)) => (
            https.listen.clone(),
            Some(TlsAcceptor::from(Arc::new(tls::https_tls(
                &https.tls_cert,
                &https.tls_key,
            )?))),
        ),
        _ => anyhow::bail!("client service requires exactly one ingress: http or https"),
    };
    let listener = TcpListener::bind(&listen)
        .await
        .context("bind client ingress listener failed")?;
    let capacity = config.max_pending_requests;
    let (sender, receiver) = mpsc::channel(capacity);
    let attempts = Arc::new(AtomicU64::new(0));
    let connections = Arc::new(Semaphore::new(capacity.saturating_add(8)));
    let duration = Duration::from_secs(config.timeout_secs);
    let max_bytes = config.max_body_bytes;
    tracing::info!(listen = %listen, scheme = if acceptor.is_some() { "https" } else { "http" }, connection_ttl_secs = config.connection_ttl_secs, "HTTP ingress client service started");
    let client = Client::new(config).with_attestation_options(options);
    let mut worker = tokio::task::JoinSet::new();
    worker.spawn(connection_worker(client, receiver, attempts.clone()));
    let mut sessions = tokio::task::JoinSet::new();
    let result = loop {
        tokio::select! {
            signal = tokio::signal::ctrl_c() => { break signal.map_err(Into::into); }
            result = worker.join_next() => { break match result {
                Some(Err(error)) => Err(error.into()),
                _ => Err(anyhow::anyhow!("client connection worker stopped")),
            }; }
            Some(_) = sessions.join_next(), if !sessions.is_empty() => {}
            accepted = listener.accept() => {
                let (tcp, _) = match accepted { Ok(socket) => socket, Err(error) => break Err(error.into()) };
                let Ok(permit) = connections.clone().try_acquire_owned() else {
                    tracing::warn!("HTTP ingress connection rejected: client busy");
                    continue;
                };
                let acceptor = acceptor.clone();
                let sender = sender.clone();
                let attempts = attempts.clone();
                sessions.spawn(async move {
                    let _permit = permit;
                    if let Some(acceptor) = acceptor {
                        let Ok(Ok(stream)) = timeout(duration, acceptor.accept(tcp)).await else { return; };
                        serve_http(stream, sender, attempts, max_bytes, duration).await;
                    } else {
                        serve_http(tcp, sender, attempts, max_bytes, duration).await;
                    }
                });
            }
        }
    };
    worker.shutdown().await;
    sessions.shutdown().await;
    tracing::info!("HTTP ingress client service stopped");
    result
}

/// Give the response its own write deadline after ingress finishes processing.
/// Earlier phases retain their existing header/body/result deadlines.
async fn serve_http<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: S,
    sender: mpsc::Sender<PendingRequest>,
    attempts: Arc<AtomicU64>,
    max_bytes: usize,
    duration: Duration,
) {
    let response_ready = Arc::new(Notify::new());
    let ready = response_ready.clone();
    let service = service_fn(move |request| {
        let ready = ready.clone();
        let response = ingress(
            request,
            sender.clone(),
            attempts.clone(),
            max_bytes,
            duration,
        );
        async move {
            let response = response.await;
            ready.notify_one();
            response
        }
    });
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .keep_alive(false)
        .header_read_timeout(duration)
        .timer(hyper_util::rt::TokioTimer::new());
    let connection = builder.serve_connection(TokioIo::new(stream), service);
    tokio::pin!(connection);
    tokio::select! {
        _ = &mut connection => {},
        _ = response_ready.notified() => {
            if timeout(duration, &mut connection).await.is_err() {
                // Dropping Hyper closes the socket and releases the body and connection permit.
                tracing::warn!("HTTP ingress response write deadline exceeded; connection closed");
            }
        }
    }
}

fn response(outcome: Outcome) -> Response<Full<Bytes>> {
    let body = format!("{{\"status\":\"{}\"}}\n", outcome.1);
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = outcome.0;
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    response
}
async fn ingress(
    request: Request<Incoming>,
    sender: mpsc::Sender<PendingRequest>,
    attempts: Arc<AtomicU64>,
    max_bytes: usize,
    duration: Duration,
) -> std::result::Result<Response<Full<Bytes>>, Infallible> {
    let method = request.method().clone();
    if method == hyper::Method::CONNECT || request.headers().contains_key("upgrade") {
        return Ok(response(Outcome(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported_protocol",
        )));
    }
    let uri = request
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/")
        .to_owned();
    let mut headers = request.headers().clone();
    strip_hop_headers(&mut headers);
    headers.remove("host");
    headers.remove("content-length");
    headers.remove("expect");
    let head = RequestHead {
        method: method.to_string(),
        uri,
        headers: header_list(&headers),
    };
    if head.validate().is_err() {
        return Ok(response(Outcome(
            StatusCode::BAD_REQUEST,
            "invalid_request_metadata",
        )));
    }
    let Ok(permit) = sender.try_reserve_owned() else {
        tracing::warn!("HTTP ingress request rejected: client busy");
        return Ok(response(BUSY));
    };
    let read = async {
        let mut body = request.into_body();
        // Avoid growing/reallocating confidential payload storage.
        let mut bytes = SensitiveBytes::new(vec![0; max_bytes]);
        let mut length = 0;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| Outcome(StatusCode::BAD_REQUEST, "invalid_body"))?;
            if let Ok(data) = frame.into_data() {
                if data.len() > max_bytes - length {
                    return Err(Outcome(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large"));
                }
                bytes[length..length + data.len()].copy_from_slice(&data);
                length += data.len();
            }
        }
        bytes.truncate(length);
        Ok(bytes)
    };
    let body = match timeout(duration, read).await {
        Ok(Ok(body)) => body,
        Ok(Err(outcome)) => return Ok(response(outcome)),
        Err(_) => {
            return Ok(response(Outcome(
                StatusCode::REQUEST_TIMEOUT,
                "body_timeout",
            )));
        }
    };
    let (reply, result) = oneshot::channel();
    permit.send(PendingRequest {
        request: HttpRequest { head, body },
        attempt: attempts.load(Ordering::Acquire),
        reply,
    });
    let result = match timeout(duration, result).await {
        Ok(Ok(Ok(result))) => result
            .into_http(&method)
            .unwrap_or_else(|_| response(UNKNOWN)),
        Ok(Ok(Err(outcome))) => response(outcome),
        Ok(Err(_)) => response(UNKNOWN),
        Err(_) => response(Outcome(StatusCode::GATEWAY_TIMEOUT, "proxy_timeout")),
    };
    Ok(result)
}

struct Reconnect {
    failures: usize,
    next: Instant,
    last_failure: Outcome,
}
impl Reconnect {
    async fn connect(
        &mut self,
        client: &Client,
        attempts: &AtomicU64,
    ) -> Option<AttestedConnection> {
        let result = client.connect().await;
        attempts.fetch_add(1, Ordering::AcqRel);
        match result {
            Ok(connection) => {
                self.failures = 0;
                tracing::info!("RATLS connection established and attestation verified");
                Some(connection)
            }
            Err(error) => {
                let delay = RETRY_SECS[self.failures.min(RETRY_SECS.len() - 1)];
                self.failures = self.failures.saturating_add(1);
                self.next = Instant::now() + Duration::from_secs(delay);
                self.last_failure = rejection(&error).unwrap_or(UNAVAILABLE);
                tracing::warn!(retry_secs = delay, category = %logging::error_category(&error), reason = %logging::error_summary(&error), "RATLS connection failed; retry scheduled");
                None
            }
        }
    }
}

async fn connection_worker(
    client: Client,
    mut receiver: mpsc::Receiver<PendingRequest>,
    attempts: Arc<AtomicU64>,
) {
    let mut connection: Option<AttestedConnection> = None;
    let mut reconnect = Reconnect {
        failures: 0,
        next: Instant::now(),
        last_failure: UNAVAILABLE,
    };
    let mut heartbeat = Instant::now();
    loop {
        let deadline = connection
            .as_ref()
            .map(|c| c.expires.min(heartbeat))
            .unwrap_or(reconnect.next);
        tokio::select! {
            request = receiver.recv() => {
                let Some(request) = request else { return; };
                if request.reply.is_closed() { continue; }
                if connection.as_ref().is_some_and(|c| Instant::now() >= c.expires) {
                    tracing::info!("RATLS connection lifetime expired; reconnecting");
                    connection = None;
                }
                if connection.is_none() {
                    // Requests submitted during the same failed connection attempt share its result.
                    if request.attempt < attempts.load(Ordering::Acquire) && reconnect.failures > 0 {
                        let _ = request.reply.send(Err(reconnect.last_failure));
                        continue;
                    }
                    connection = reconnect.connect(&client, &attempts).await;
                    heartbeat = Instant::now() + Duration::from_secs(HEARTBEAT_SECS);
                }
                let Some(active) = connection.as_mut() else {
                    let _ = request.reply.send(Err(reconnect.last_failure));
                    continue;
                };
                if request.reply.is_closed() { continue; }
                match active.request(&request.request).await {
                    Ok(response) => { let _ = request.reply.send(Ok(response)); }
                    Err(error) => {
                        let known = rejection(&error);
                        let outcome = known.unwrap_or(UNKNOWN);
                        tracing::warn!(outcome = outcome.1, category = %logging::error_category(&error), reason = %logging::error_summary(&error), "RATLS exchange failed; request will not be retried");
                        let _ = request.reply.send(Err(outcome));
                        if known.is_none() {
                            connection = None;
                            reconnect.next = Instant::now() + Duration::from_secs(RETRY_SECS[0]);
                        }
                    }
                }
            }
            _ = sleep_until(deadline) => {
                if connection.as_ref().is_some_and(|c| Instant::now() >= c.expires) {
                    tracing::info!("RATLS connection lifetime expired; reconnecting");
                    connection = None;
                }
                if let Some(active) = connection.as_mut() {
                    if let Err(error) = active.ping().await {
                        tracing::warn!(category = %logging::error_category(&error), reason = %logging::error_summary(&error), "RATLS heartbeat failed; reconnecting");
                        connection = None;
                        reconnect.next = Instant::now() + Duration::from_secs(RETRY_SECS[0]);
                    }
                } else {
                    connection = reconnect.connect(&client, &attempts).await;
                }
                heartbeat = Instant::now() + Duration::from_secs(HEARTBEAT_SECS);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::http_proxy::ResponseHead;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn stalled_response_write_times_out_and_releases_connection_capacity() {
        let duration = Duration::from_secs(5);
        let (mut caller, stream) = tokio::io::duplex(128);
        let (sender, mut requests) = mpsc::channel(1);
        let slots = Arc::new(Semaphore::new(1));
        let permit = slots.clone().acquire_owned().await.unwrap();
        let session = tokio::spawn(async move {
            let _permit = permit;
            serve_http(stream, sender, Arc::new(AtomicU64::new(0)), 65536, duration).await;
        });
        caller
            .write_all(b"GET /large HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let pending = requests.recv().await.unwrap();
        // Processing time must not consume the separate response-write allowance.
        tokio::time::advance(Duration::from_secs(4)).await;
        assert!(
            pending
                .reply
                .send(Ok(HttpResponse {
                    head: ResponseHead {
                        status: 200,
                        headers: vec![]
                    },
                    body: SensitiveBytes::new(vec![b'x'; 65536]),
                }))
                .is_ok()
        );
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert!(
            !session.is_finished(),
            "response write was cut short by processing time"
        );
        assert_eq!(slots.available_permits(), 0);
        // Caller never reads: the body cannot fit into the bounded transport buffer.
        tokio::time::advance(Duration::from_secs(2)).await;
        timeout(Duration::from_millis(1), session)
            .await
            .expect("stalled response must close within its write deadline")
            .unwrap();
        assert_eq!(slots.available_permits(), 1);
        let mut delivered = Vec::new();
        caller.read_to_end(&mut delivered).await.unwrap();
        assert!(delivered.len() < 65536);
    }
}
