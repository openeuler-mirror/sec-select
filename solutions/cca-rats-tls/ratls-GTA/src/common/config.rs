use super::logging::LogLevel;
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub const DEFAULT_BODY_BYTES: usize = 16 * 1024 * 1024;
fn body_bytes() -> usize {
    DEFAULT_BODY_BYTES
}
fn pending_requests() -> usize {
    16
}
fn upstream_timeout_secs() -> u64 {
    25
}
fn timeout_secs() -> u64 {
    30
}
fn max_connections() -> usize {
    256
}
fn connection_ttl_secs() -> u64 {
    86400
}

#[derive(Clone, Copy, Default, Deserialize)]
pub enum AttesterType {
    #[default]
    #[serde(rename = "virt_cca")]
    VirtCca,
    #[serde(rename = "tpm")]
    Tpm,
}
impl AttesterType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VirtCca => "virt_cca",
            Self::Tpm => "tpm",
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default)]
    pub log_level: LogLevel,
    pub listen: String,
    #[serde(default)]
    pub attester_type: AttesterType,
    pub tls_cert: PathBuf,
    pub tls_key: PathBuf,
    pub agent_socket: PathBuf,
    /// Fixed HTTP(S) origin; the request path and query are appended without rewriting.
    pub upstream_url: String,
    pub upstream_ca: Option<PathBuf>,
    #[serde(default = "upstream_timeout_secs")]
    pub upstream_timeout_secs: u64,
    #[serde(default = "timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "max_connections")]
    pub max_connections: usize,
}
impl ServerConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_connections > 0
                && self.max_connections <= tokio::sync::Semaphore::MAX_PERMITS
                && self.timeout_secs > 0,
            "connection limit and timeout must be positive"
        );
        ensure!(
            self.upstream_timeout_secs > 0,
            "upstream timeout must be positive"
        );
        crate::common::http_proxy::upstream_origin(&self.upstream_url)?;
        Ok(())
    }
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    #[serde(default)]
    pub log_level: LogLevel,
    pub server: String,
    #[serde(default)]
    pub attester_type: AttesterType,
    pub tls_ca: PathBuf,
    pub gta: GtaConfig,
    #[serde(default = "body_bytes")]
    pub max_body_bytes: usize,
    #[serde(default = "timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "connection_ttl_secs")]
    pub connection_ttl_secs: u64,
    #[serde(default = "pending_requests")]
    pub max_pending_requests: usize,
    /// Plain HTTP proxy ingress settings; mutually exclusive with https.
    pub http: Option<HttpConfig>,
    /// HTTPS proxy ingress settings.
    pub https: Option<HttpsConfig>,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    pub listen: String,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpsConfig {
    pub listen: String,
    pub tls_cert: PathBuf,
    pub tls_key: PathBuf,
}
impl ClientConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.timeout_secs > 0, "timeout must be positive");
        ensure!(
            self.connection_ttl_secs >= 30,
            "connection_ttl_secs must be at least 30 seconds"
        );
        // Tokio timers must be able to represent the configured deadline.
        ensure!(
            std::time::Instant::now()
                .checked_add(Duration::from_secs(self.connection_ttl_secs))
                .is_some(),
            "connection lifetime is too large"
        );
        ensure!(
            self.max_body_bytes > 0 && self.max_body_bytes < u32::MAX as usize,
            "invalid body limit"
        );
        ensure!(
            self.http.is_none() || self.https.is_none(),
            "configure only one ingress: http or https"
        );
        ensure!(
            self.max_pending_requests > 0
                && self.max_pending_requests <= tokio::sync::Semaphore::MAX_PERMITS - 8,
            "invalid pending request capacity"
        );
        Ok(())
    }
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GtaConfig {
    /// HTTP(S) origin, without /global-trust-authority/service/v1.
    pub url: String,
    pub user_id: String,
    /// Environment variable name; never store the API key in this config.
    pub api_key: Option<String>,
    pub ca: Option<PathBuf>,
}
pub fn load<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_yaml::from_str(&std::fs::read_to_string(path)?)?)
}
