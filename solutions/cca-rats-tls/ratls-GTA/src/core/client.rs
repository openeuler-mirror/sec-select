//! Client TLS connection, online attestation verification and HTTP exchange.
use crate::common::{
    config::{AttesterType, ClientConfig},
    gta::GtaClient,
    http_proxy::{HttpRequest, HttpResponse, encode_head},
    logging,
    protocol::*,
    tls,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpStream, time::timeout};
use tokio_rustls::TlsConnector;

/// A reusable proxy client that owns its connection and attestation configuration.
pub struct Client {
    config: ClientConfig,
    attestation: AttestationOptions,
}

/// Caller-selected GTA policy and reference-value settings.
#[derive(Default)]
pub struct AttestationOptions {
    pub policy_ids: Vec<String>,
    pub ref_value_id: Option<String>,
}

impl Client {
    pub fn new(config: ClientConfig) -> Self {
        Self {
            config,
            attestation: AttestationOptions::default(),
        }
    }

    pub fn with_attestation_options(mut self, options: AttestationOptions) -> Self {
        self.attestation = options;
        self
    }

    /// Establish a fresh TLS connection and verify evidence bound to that connection.
    #[tracing::instrument(name = "client_connect", skip_all, fields(connection_id = logging::next_connection_id()))]
    pub async fn connect(&self) -> Result<AttestedConnection> {
        let config = &self.config;
        config.validate()?;
        tls::init_crypto();
        let duration = Duration::from_secs(config.timeout_secs);
        let gta = GtaClient::new(&config.gta, duration)
            .context(logging::Step("initialize GTA client failed"))?;
        let tls = tls::client_tls(config)?;
        timeout(duration, async {
            let tcp = TcpStream::connect(&config.server)
                .await
                .context(logging::Step("TCP connection failed"))?;
            tcp.set_nodelay(true)?;
            let mut stream = TlsConnector::from(Arc::new(tls))
                .connect(tls::server_name(config)?, tcp)
                .await
                .context(logging::Step("TLS handshake failed"))?;
            tracing::info!("TLS handshake completed");
            let binding =
                stream
                    .get_ref()
                    .1
                    .export_keying_material([0u8; 32], EXPORTER_LABEL, Some(&[]))?;
            let data = binding_data(&binding);
            tracing::debug!("requesting remote evidence");
            let nonce = gta
                .nonce()
                .await
                .context(logging::Step("GTA challenge request failed"))?;
            write_json(
                &mut stream,
                ATTEST_REQUEST,
                &AttestRequest {
                    nonce: nonce.clone(),
                    max_body_bytes: config.max_body_bytes,
                },
            )
            .await
            .context(logging::Step("attestation request failed"))?;
            let mut response: AttestResponse = serde_json::from_slice(
                &read_frame(&mut stream, ATTEST_RESPONSE, EVIDENCE_LIMIT)
                    .await
                    .context(logging::Step("evidence response failed"))?,
            )
            .context(logging::Step("invalid evidence response JSON"))?;

            if !self.attestation.policy_ids.is_empty() || self.attestation.ref_value_id.is_some() {
                let measurements = response
                    .evidence
                    .get_mut("measurements")
                    .and_then(Value::as_array_mut)
                    .context(logging::Step("missing measurements in evidence"))?;
                let mut applied = false;
                for measurement in measurements {
                    let evidences = measurement
                        .get_mut("evidences")
                        .and_then(Value::as_array_mut)
                        .context(logging::Step("missing evidences in measurement"))?;
                    for evidence in evidences {
                        if evidence["attester_type"] == config.attester_type.as_str() {
                            let fields = evidence
                                .as_object_mut()
                                .context(logging::Step("evidence entry must be an object"))?;
                            if !self.attestation.policy_ids.is_empty() {
                                fields.insert(
                                    "policy_ids".into(),
                                    serde_json::to_value(&self.attestation.policy_ids)?,
                                );
                            }
                            if let Some(id) = &self.attestation.ref_value_id {
                                fields.insert("ref_value_id".into(), Value::String(id.clone()));
                            }
                            applied = true;
                        }
                    }
                }
                ensure!(applied, "configured attester type is missing from evidence");
            }
            tracing::debug!("submitting remote evidence to GTA");
            let result = gta
                .attest(&response.evidence)
                .await
                .context(logging::Step("GTA attestation request failed"))?;
            let tokens = result["tokens"]
                .as_array()
                .context(logging::Step("GTA returned no tokens"))?;
            ensure!(
                tokens.len() == 1
                    && tokens[0]["node_id"] == response.evidence["measurements"][0]["node_id"],
                "unexpected GTA token selection"
            );
            let token = tokens[0]["token"]
                .as_str()
                .context(logging::Step("GTA token missing"))?;
            let checked = gta
                .verify(token)
                .await
                .context(logging::Step("GTA token verification request failed"))?;
            validate_result(&checked, &nonce, &data, config.attester_type)
                .context(logging::Step("remote attestation rejected"))?;
            tracing::info!(
                attester = config.attester_type.as_str(),
                "remote attestation verified"
            );
            write_frame(&mut stream, ATTEST_FINISHED, &[])
                .await
                .context(logging::Step("attestation completion notification failed"))?;

            Ok(AttestedConnection {
                stream,
                expires: tokio::time::Instant::now()
                    + Duration::from_secs(config.connection_ttl_secs),
                duration,
                max_body_bytes: config.max_body_bytes,
            })
        })
        .await
        .context(logging::Step("TLS/attestation deadline exceeded"))?
    }
}

/// One verified connection. Callers serialize requests and discard it after any I/O failure.
pub struct AttestedConnection {
    stream: tokio_rustls::client::TlsStream<TcpStream>,
    pub(crate) expires: tokio::time::Instant,
    duration: Duration,
    max_body_bytes: usize,
}
impl AttestedConnection {
    fn remaining(&self) -> Duration {
        self.duration.min(
            self.expires
                .saturating_duration_since(tokio::time::Instant::now()),
        )
    }
    pub async fn request(&mut self, request: &HttpRequest) -> Result<HttpResponse> {
        ensure!(
            tokio::time::Instant::now() < self.expires,
            "connection expired"
        );
        ensure!(
            request.body.len() <= self.max_body_bytes,
            "request body exceeds configured limit"
        );
        request.head.validate()?;
        let head = encode_head(&request.head)?;
        // TTL controls admission of new requests, not cancellation of an in-flight response.
        timeout(self.duration, async {
            write_frame(&mut self.stream, HTTP_REQUEST, &head).await?;
            write_frame(&mut self.stream, REQUEST_BODY, &request.body).await?;
            let head = serde_json::from_slice(
                &read_frame(&mut self.stream, HTTP_RESPONSE, CONTROL_LIMIT).await?,
            )?;
            let body = read_frame(&mut self.stream, RESPONSE_BODY, self.max_body_bytes).await?;
            tracing::info!(bytes = body.len(), "proxy response received");
            Ok(HttpResponse { head, body })
        })
        .await
        .context(logging::Step(
            "proxy response deadline exceeded; request outcome may be unknown",
        ))?
    }
    pub(crate) async fn ping(&mut self) -> Result<()> {
        timeout(self.remaining(), async {
            write_frame(&mut self.stream, PING, &[]).await?;
            read_frame(&mut self.stream, PONG, 0).await?;
            Ok(())
        })
        .await
        .context("heartbeat deadline exceeded")?
    }
}

/// Apply the client acceptance rules to a GTA verification response.
pub fn validate_result(
    result: &Value,
    nonce: &str,
    data: &Value,
    attester: AttesterType,
) -> Result<()> {
    use logging::AttestationFailure;
    if result["verification_pass"] != true {
        tracing::warn!("GTA token verification failed; forwarding stopped");
        return Err(AttestationFailure::TokenVerification.into());
    }
    let body = &result["token_body"];
    if body["nonce_type"] != "verifier" || body["eat_nonce"] != nonce {
        tracing::warn!("GTA result nonce does not match this request; forwarding stopped");
        return Err(AttestationFailure::NonceMismatch.into());
    }
    if body.get("attester_data") != Some(data) {
        tracing::warn!("GTA result is not bound to this TLS connection; forwarding stopped");
        return Err(AttestationFailure::BindingMismatch.into());
    }
    if body["status"] != "pass" || body[attester.as_str()]["attestation_status"] != "pass" {
        // Only log policy IDs in the documented UUID format, never arbitrary response text.
        let failed_policy_ids: Vec<&str> = body[attester.as_str()]["policy_info"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|policy| policy["policy_matched"] == false)
            .filter_map(|policy| policy["appraisal_policy_id"].as_str())
            .filter(|id| {
                id.len() == 36
                    && id.bytes().enumerate().all(|(i, c)| {
                        if [8, 13, 18, 23].contains(&i) {
                            c == b'-'
                        } else {
                            c.is_ascii_hexdigit()
                        }
                    })
            })
            .take(10)
            .collect();
        tracing::warn!(
            attester = attester.as_str(),
            token_verified = true,
            attestation_passed = false,
            ?failed_policy_ids,
            "GTA rejected remote attestation or policy; business data was not sent"
        );
        return Err(AttestationFailure::Rejected.into());
    }
    Ok(())
}
