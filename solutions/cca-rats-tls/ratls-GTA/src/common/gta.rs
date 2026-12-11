//! GTA service and local agent adapters for the client and server roles.
use crate::common::{
    config::{AttesterType, GtaConfig},
    logging::Operation,
    memory::SensitiveBytes,
    protocol::{CONTROL_LIMIT, EVIDENCE_LIMIT},
};
use anyhow::{Context, Result, ensure};
use reqwest::{
    Client, RequestBuilder, Response,
    header::{HeaderMap, HeaderValue},
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

async fn response_json(mut response: Response, limit: usize) -> Result<Value> {
    if !response.status().is_success() {
        return Err(crate::common::logging::HttpStatus(response.status().as_u16()).into());
    }
    if let Some(len) = response.content_length() {
        ensure!(len <= limit as u64, "GTA response too large");
    }
    let mut bytes = SensitiveBytes::new(Vec::with_capacity(limit));
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= limit.saturating_sub(bytes.len()),
            "GTA response too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn request_json(
    request: RequestBuilder,
    limit: usize,
    operation: Operation,
) -> Result<Value> {
    async { response_json(request.send().await?, limit).await }
        .await
        .context(operation)
}

pub struct GtaClient {
    http: Client,
    base: String,
}
impl GtaClient {
    pub fn new(config: &GtaConfig, timeout: Duration) -> Result<Self> {
        let url = reqwest::Url::parse(&config.url)?;
        ensure!(
            matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
            "GTA URL must use HTTP or HTTPS"
        );
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/",
            "GTA URL must be an HTTP or HTTPS origin"
        );
        let mut headers = HeaderMap::new();
        headers.insert("User-Id", HeaderValue::from_str(&config.user_id)?);
        if let Some(name) = &config.api_key {
            let key = zeroize::Zeroizing::new(
                std::env::var(name).context("GTA API-key environment variable is missing")?,
            );
            let mut value = HeaderValue::from_str(&key).context("invalid API key header")?;
            value.set_sensitive(true);
            headers.insert("API-Key", value);
        }
        let mut builder = Client::builder()
            .min_tls_version(reqwest::tls::Version::TLS_1_3)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .default_headers(headers);
        if let Some(ca) = &config.ca {
            for certificate in reqwest::Certificate::from_pem_bundle(&std::fs::read(ca)?)? {
                builder = builder.add_root_certificate(certificate);
            }
        }
        Ok(Self {
            http: builder.build()?,
            base: format!(
                "{}/global-trust-authority/service/v1",
                config.url.trim_end_matches('/')
            ),
        })
    }
    pub async fn nonce(&self) -> Result<String> {
        tracing::debug!("requesting GTA challenge");
        let result = request_json(
            self.http.get(format!("{}/challenge", self.base)),
            CONTROL_LIMIT,
            Operation::at("GET /challenge", &self.base),
        )
        .await?;
        let nonce = result["nonce"]
            .as_str()
            .context(crate::common::logging::Step(
                "GTA challenge response has no nonce",
            ))?;
        ensure!(
            !nonce.is_empty() && nonce.len() <= 16 * 1024,
            "invalid GTA nonce size"
        );
        tracing::debug!("GTA challenge received");
        Ok(nonce.to_owned())
    }
    /// Submit evidence and return the GTA response without interpreting its result.
    pub async fn attest(&self, evidence: &Value) -> Result<Value> {
        tracing::debug!("submitting evidence to GTA");
        request_json(
            self.http
                .post(format!("{}/attest", self.base))
                .json(evidence),
            EVIDENCE_LIMIT,
            Operation::at("POST /attest", &self.base),
        )
        .await
    }

    /// Request token verification and return the GTA response for the caller to judge.
    pub async fn verify(&self, token: &str) -> Result<Value> {
        tracing::debug!("verifying GTA result token");
        request_json(
            self.http
                .post(format!("{}/token/verify", self.base))
                .json(&json!({"token": token})),
            EVIDENCE_LIMIT,
            Operation::at("POST /token/verify", &self.base),
        )
        .await
    }
}

impl AttesterType {
    /// Build this evidence type's fixed request template with per-connection values.
    pub fn evidence_request(self, nonce: &str, data: &Value) -> Value {
        let attester = match self {
            Self::VirtCca => json!({"attester_type": "virt_cca", "log_types": ["ima_log"]}),
            Self::Tpm => json!({"attester_type": "tpm", "log_types": ["ima_log", "boot_log"]}),
        };
        json!({
            "nonce_type": "verifier",
            "nonce": nonce,
            "token_fmt": "eat",
            "attester_data": data,
            "attesters": [attester],
        })
    }
}

/// Evidence collector backed by the local GTA agent's Unix socket.
pub struct GtaServer {
    http: Client,
}

impl GtaServer {
    pub fn new(socket: &Path, timeout: Duration) -> Result<Self> {
        let http = Client::builder()
            .unix_socket(socket)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()?;
        Ok(Self { http })
    }

    /// Send an evidence request built from an AttesterType template.
    pub async fn collect(&self, request: &Value) -> Result<Value> {
        tracing::debug!("requesting evidence from local agent");
        request_json(
            self.http
                .post("http://localhost/global-trust-authority/agent/v1/evidences")
                .json(request),
            EVIDENCE_LIMIT,
            Operation::new("POST local GTA agent /evidences"),
        )
        .await
    }
}
