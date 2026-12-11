//! Server lifecycle, attestation exchange and HTTP forwarding.
use super::state::ServerState;
use crate::common::{
    config::ServerConfig,
    gta::GtaServer,
    http_proxy::{HttpRequest, RequestHead, Upstream, encode_head},
    logging,
    protocol::*,
    tls,
};
use anyhow::{Context, Result, ensure};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};
use tokio_rustls::TlsAcceptor;

/// A server that owns its listener, attestation and upstream configuration.
pub struct Server {
    config: ServerConfig,
}

impl Server {
    pub fn new(config: ServerConfig) -> Self {
        Self { config }
    }

    /// Run until shutdown. Consumes the server so each instance starts once.
    pub async fn serve(self) -> Result<()> {
        let config = self.config;
        config.validate()?;
        let tls = TlsAcceptor::from(Arc::new(tls::server_tls(&config)?));
        let listener = TcpListener::bind(&config.listen)
            .await
            .context(logging::Step("bind RATLS TCP listener failed"))?;
        let upstream = Arc::new(Upstream::new(
            &config.upstream_url,
            config.upstream_ca.as_deref(),
            Duration::from_secs(config.upstream_timeout_secs),
        )?);
        let slots = Arc::new(Semaphore::new(config.max_connections));
        // Bound TLS rejection work as well as admitted long-lived sessions.
        let rejection_slots = Arc::new(Semaphore::new(4));
        let config = Arc::new(config);
        let mut tasks = tokio::task::JoinSet::new();
        tracing::info!(listen = %config.listen, max_connections = config.max_connections, "RATLS proxy server started");
        let result = async {
        loop {
            tokio::select! {
                signal = tokio::signal::ctrl_c() => { signal?; tracing::info!("shutdown requested"); break Ok(()); },
                Some(completed) = tasks.join_next(), if !tasks.is_empty() => { let _ = completed?; },
                accepted = listener.accept() => {
                    let (tcp, peer) = accepted?;
                    let connection_id = logging::next_connection_id();
                    let Ok(permit) = slots.clone().try_acquire_owned() else {
                        tracing::warn!(connection_id, %peer, "connection rejected: proxy limit reached");
                        if let Ok(rejection) = rejection_slots.clone().try_acquire_owned() {
                            let tls = tls.clone();
                            let duration = config.timeout();
                            tasks.spawn(async move {
                                let _rejection = rejection;
                                timeout(duration, async {
                                    let mut stream = tls.accept(tcp).await?;
                                    write_frame(&mut stream, ERROR, b"connections full").await?;
                                    // Drain the initial request before closing, so an in-flight
                                    // client write cannot hide the rejection behind BrokenPipe/RST.
                                    let _ = read_frame(&mut stream, ATTEST_REQUEST, CONTROL_LIMIT).await;
                                    stream.shutdown().await?;
                                    Ok::<_, anyhow::Error>(())
                                }).await.context("connection rejection deadline exceeded").and_then(|r| r)
                            });
                        }
                        continue;
                    };
                    tracing::debug!(connection_id, %peer, "proxy connection accepted");
                    let tls = tls.clone(); let upstream = upstream.clone(); let config = config.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        handle_proxy(tcp, tls, &config, &upstream, connection_id, peer).await
                    });
                }
            }
        }
    }.await;
        tasks.shutdown().await;
        tracing::info!("RATLS server stopped");
        result
    }
}

/// Convenience entry point that constructs and runs a server.
pub async fn serve(config: ServerConfig) -> Result<()> {
    Server::new(config).serve().await
}

#[tracing::instrument(name = "server_proxy", skip_all, fields(connection_id = connection_id, peer = %peer))]
async fn handle_proxy(
    tcp: TcpStream,
    tls: TlsAcceptor,
    config: &ServerConfig,
    upstream: &Upstream,
    connection_id: u64,
    peer: SocketAddr,
) -> Result<()> {
    let mut state = ServerState::Handshaking;
    let result = async {
        tcp.set_nodelay(true)?;
        let mut stream = timeout(config.timeout(), tls.accept(tcp))
            .await?
            .context(logging::Step("accept client TLS handshake failed"))?;
        tracing::info!("TLS handshake completed");
        let max_body_bytes = timeout(config.timeout(), async {
            let binding =
                stream
                    .get_ref()
                    .1
                    .export_keying_material([0u8; 32], EXPORTER_LABEL, Some(&[]))?;
            state.transition(ServerState::WaitingRequest)?;
            let request: AttestRequest = serde_json::from_slice(
                &read_frame(&mut stream, ATTEST_REQUEST, CONTROL_LIMIT).await?,
            )?;
            ensure!(
                !request.nonce.is_empty() && request.nonce.len() <= 16 * 1024,
                "invalid attestation request"
            );

            ensure!(
                request.max_body_bytes > 0 && request.max_body_bytes < u32::MAX as usize,
                "invalid client body limit"
            );
            state.transition(ServerState::CollectingEvidence)?;
            let gta = GtaServer::new(&config.agent_socket, config.timeout())?;
            let evidence_request = config
                .attester_type
                .evidence_request(&request.nonce, &binding_data(&binding));
            let evidence = gta.collect(&evidence_request).await?;
            tracing::info!(
                attester = config.attester_type.as_str(),
                "bound evidence collected"
            );
            write_json(&mut stream, ATTEST_RESPONSE, &AttestResponse { evidence }).await?;
            state.transition(ServerState::WaitingFinished)?;
            // This is protocol synchronization, not client authentication.
            read_frame(&mut stream, ATTEST_FINISHED, 0).await?;

            Ok::<_, anyhow::Error>(request.max_body_bytes)
        })
        .await
        .context("attestation deadline exceeded")??;
        state.transition(ServerState::ReceivingRequest)?;
        loop {
            // Idle sessions survive the per-operation timeout. Bound partial frames separately.
            let first = match timeout(Duration::from_secs(90), stream.read_u8()).await? {
                Ok(first) => first,
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                    state.transition(ServerState::Completed)?;
                    tracing::info!("proxy connection closed between requests");
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            let (kind, message) = timeout(config.timeout(), async {
                let prefix = [first];
                let mut input = prefix.as_slice().chain(&mut stream);
                read_frame_one_of(&mut input, &[(HTTP_REQUEST, CONTROL_LIMIT), (PING, 0)]).await
            })
            .await??;
            if kind == PING {
                timeout(config.timeout(), write_frame(&mut stream, PONG, &[])).await??;
                continue;
            }
            let head: RequestHead = serde_json::from_slice(&message)?;
            head.validate()?;
            let body = timeout(
                config.timeout(),
                read_frame(&mut stream, REQUEST_BODY, max_body_bytes),
            )
            .await??;
            state.transition(ServerState::Forwarding)?;
            let response = upstream
                .forward(HttpRequest { head, body }, max_body_bytes)
                .await;
            timeout(config.timeout(), async {
                write_frame(&mut stream, HTTP_RESPONSE, &encode_head(&response.head)?).await?;
                write_frame(&mut stream, RESPONSE_BODY, &response.body).await
            })
            .await??;
            state.transition(ServerState::ReceivingRequest)?;
        }
    }
    .await;
    if let Err(error) = &result {
        tracing::warn!(state = ?state, category = %logging::error_category(error), reason = %logging::error_summary(error), "proxy connection failed");
    }
    result.with_context(|| format!("server state: {state:?}"))
}
