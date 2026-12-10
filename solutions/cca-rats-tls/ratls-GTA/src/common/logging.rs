//! Process logging setup and safe error classification. Payloads and arbitrary peer errors are never formatted.
use anyhow::{Context, Result};
use serde::Deserialize;
use std::{
    str::FromStr,
    sync::atomic::{AtomicU64, Ordering},
};
use tracing_subscriber::{
    filter::{LevelFilter, Targets},
    prelude::*,
};

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Off,
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}
impl FromStr for LogLevel {
    type Err = String;
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "off" => Ok(Self::Off),
            "error" => Ok(Self::Error),
            "warn" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            "trace" => Ok(Self::Trace),
            _ => Err("expected off, error, warn, info, debug or trace".into()),
        }
    }
}
impl LogLevel {
    fn filter(self) -> LevelFilter {
        match self {
            Self::Off => LevelFilter::OFF,
            Self::Error => LevelFilter::ERROR,
            Self::Warn => LevelFilter::WARN,
            Self::Info => LevelFilter::INFO,
            Self::Debug => LevelFilter::DEBUG,
            Self::Trace => LevelFilter::TRACE,
        }
    }
}

/// Call once at the binary boundary; library users may install their own subscriber.
pub fn init(level: LogLevel) -> Result<()> {
    tracing_subscriber::registry()
        // Keep dependency HTTP/TLS debug output out of confidential application logs.
        .with(Targets::new().with_target("ratls", level.filter()))
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(std::io::stderr),
        )
        .try_init()
        .context("could not initialize logging")
}

pub fn next_connection_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Fixed, safe reasons for rejecting a remote attestation response.
#[derive(Debug)]
pub enum AttestationFailure {
    TokenVerification,
    NonceMismatch,
    BindingMismatch,
    Rejected,
}
impl AttestationFailure {
    pub fn category(&self) -> &'static str {
        match self {
            Self::TokenVerification => "attestation_token_invalid",
            Self::NonceMismatch => "attestation_nonce_mismatch",
            Self::BindingMismatch => "attestation_binding_mismatch",
            Self::Rejected => "attestation_rejected",
        }
    }
}
impl std::fmt::Display for AttestationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TokenVerification => "GTA token verification failed",
            Self::NonceMismatch => "GTA result nonce mismatch",
            Self::BindingMismatch => "GTA result TLS binding mismatch",
            Self::Rejected => "GTA rejected attestation or policy",
        })
    }
}
impl std::error::Error for AttestationFailure {}

/// A trusted static label for the failing application step.
#[derive(Debug)]
pub struct Step(pub &'static str);
impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// A static operation label, with an optional endpoint that excludes credentials and queries.
#[derive(Debug)]
pub struct Operation {
    name: &'static str,
    endpoint: Option<String>,
}
impl Operation {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            endpoint: None,
        }
    }
    pub fn at(name: &'static str, endpoint: &str) -> Self {
        let endpoint = reqwest::Url::parse(endpoint).ok().map(|url| {
            // Only origin is recorded: paths, credentials and query strings may contain secrets.
            url.origin().ascii_serialization()
        });
        Self { name, endpoint }
    }
}
impl std::fmt::Display for Operation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

#[derive(Debug)]
pub struct HttpStatus(pub u16);
impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.0)
    }
}
impl std::error::Error for HttpStatus {}

fn tls_category(error: &rustls::Error) -> &'static str {
    use rustls::{AlertDescription as Alert, CertificateError as Cert, Error};
    match error {
        Error::InvalidCertificate(Cert::NotValidForName | Cert::NotValidForNameContext { .. }) => {
            "tls_hostname_mismatch"
        }
        Error::InvalidCertificate(Cert::UnknownIssuer) => "tls_unknown_ca",
        Error::InvalidCertificate(Cert::Expired | Cert::ExpiredContext { .. }) => {
            "tls_certificate_expired"
        }
        Error::InvalidCertificate(_) => "tls_certificate_invalid",
        Error::NoCertificatesPresented | Error::AlertReceived(Alert::CertificateRequired) => {
            "tls_client_certificate_required"
        }
        Error::AlertReceived(Alert::UnknownCA) => "tls_peer_rejected_ca",
        Error::AlertReceived(Alert::ProtocolVersion) => "tls_version_mismatch",
        Error::AlertReceived(
            Alert::BadCertificate | Alert::CertificateUnknown | Alert::CertificateExpired,
        ) => "tls_peer_rejected_certificate",
        _ => "tls",
    }
}

/// User-readable diagnosis from known error types only; never formats arbitrary error messages.
pub fn error_summary(error: &anyhow::Error) -> String {
    let category = error_category(error);
    let reason = match category.as_str() {
        "server_connections_full" => "RATLS server connection limit reached",
        "tls_hostname_mismatch" => {
            "certificate does not cover the requested hostname/IP; use a matching address or reissue the certificate with the required SAN"
        }
        "tls_unknown_ca" => "certificate issuer is not trusted; check the configured CA file",
        "tls_certificate_expired" => "certificate has expired; renew it and check the system clock",
        "tls_certificate_invalid" => {
            "certificate validation failed; check validity, key usage and certificate chain"
        }
        "tls_client_certificate_required" => {
            "peer requires a client certificate, which RATLS does not support; check the endpoint TLS configuration"
        }
        "tls_peer_rejected_ca" => {
            "peer rejected a certificate issuer; check the endpoint TLS configuration"
        }
        "tls_version_mismatch" => {
            "peer rejected the TLS version; this application requires TLS 1.3, check the target service TLS configuration"
        }
        "tls_peer_rejected_certificate" => {
            "peer rejected the certificate; check issuer, expiry and certificate usage"
        }
        "tls" => {
            "TLS negotiation failed; check certificate configuration and compatible TLS settings"
        }
        "io_ConnectionRefused" => {
            "connection refused; check that the target service is running and listening on this address and port"
        }
        "io_UnexpectedEof" => {
            "peer closed the connection before the expected response was complete"
        }
        "io_ConnectionReset" => "peer reset the connection before the operation completed",
        "io_NotFound" => {
            "file or Unix socket does not exist; check the configured path and whether the agent/server is running"
        }
        "io_PermissionDenied" => {
            "permission denied; check certificate, key and socket access permissions"
        }
        "io_AddrInUse" => "address is already in use; check for an existing server or socket",
        "timeout" | "gta_timeout" | "io_TimedOut" => {
            "operation timed out; check reachability, service load and timeout settings"
        }
        "gta_http_401" => "HTTP 401 Unauthorized; check GTA API-Key and authentication settings",
        "gta_http_403" => "HTTP 403 Forbidden; check GTA tenant and API-key permissions",
        "gta_http_404" => {
            "HTTP 404 Not Found; check GTA API route or selected policy/reference-value IDs"
        }
        "gta_http_429" => "HTTP 429 Too Many Requests; GTA rate limit reached",
        "gta_transport" => {
            "HTTP connection failed; check DNS, proxy settings and network reachability"
        }
        "invalid_json" => {
            "response is not valid JSON or does not match the expected response structure"
        }
        "attestation_rejected" => {
            "GTA rejected remote attestation or policy; business data was not sent"
        }
        "attestation_token_invalid" => "GTA token verification failed; business data was not sent",
        "attestation_nonce_mismatch" => {
            "GTA result nonce does not match this request; business data was not sent"
        }
        "attestation_binding_mismatch" => {
            "GTA result is not bound to this TLS connection; business data was not sent"
        }
        _ if category.starts_with("gta_http_") => {
            "HTTP request was rejected; check the status code and GTA server logs"
        }
        _ if category.starts_with("invalid_yaml") => {
            "configuration YAML is invalid; check the reported line and column"
        }
        _ if category.starts_with("io_") => {
            "I/O operation failed; check the error category and target service"
        }
        _ => {
            "protocol or configuration check failed; inspect the failing operation and service logs"
        }
    };
    let mut result = String::new();
    if let Some(step) = error.downcast_ref::<Step>() {
        result.push_str(step.0);
        result.push_str(": ");
    }
    // Anyhow context values do not appear as their original types in Error::source().
    // downcast_ref searches both contexts and causes; request context is the most specific.
    if let Some(operation) = error.downcast_ref::<Operation>() {
        result.push_str(operation.name);
        if let Some(endpoint) = &operation.endpoint {
            result.push_str(" [");
            result.push_str(endpoint);
            result.push(']');
        }
        result.push_str(": ");
    }
    result.push_str(reason);
    result
}

// io::Error::source() can skip an inner io::Error wrapper. Follow get_ref()
// explicitly so reqwest -> hyper -> io -> io -> rustls retains the TLS cause.
fn causes(error: &anyhow::Error) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
    std::iter::successors(
        Some(error.as_ref() as &(dyn std::error::Error + 'static)),
        |source| {
            if let Some(io) = source.downcast_ref::<std::io::Error>() {
                io.get_ref()
                    .map(|inner| inner as &(dyn std::error::Error + 'static))
            } else {
                source.source()
            }
        },
    )
    .take(32)
}

/// Do not log arbitrary Error strings: they can contain peer frames, tokens or URLs.
pub fn error_category(error: &anyhow::Error) -> String {
    if let Some(rejection) = error.downcast_ref::<super::protocol::PeerRejection>() {
        return match rejection {
            super::protocol::PeerRejection::ConnectionsFull => "server_connections_full",
        }
        .into();
    }
    if let Some(status) = error.downcast_ref::<HttpStatus>() {
        return format!("gta_http_{}", status.0);
    }
    if let Some(failure) = error.downcast_ref::<AttestationFailure>() {
        return failure.category().into();
    }
    // Inspect underlying causes before falling back to a generic HTTP transport error.
    for source in causes(error) {
        if let Some(tls) = source.downcast_ref::<rustls::Error>() {
            return tls_category(tls).into();
        }
        if let Some(io) = source.downcast_ref::<std::io::Error>()
            && let Some(tls) = io
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        {
            return tls_category(tls).into();
        }
    }
    for source in causes(error) {
        if source.is::<tokio::time::error::Elapsed>() {
            return "timeout".into();
        }
        if let Some(http) = source.downcast_ref::<reqwest::Error>() {
            if http.is_timeout() {
                return "gta_timeout".into();
            }
            if let Some(status) = http.status() {
                return format!("gta_http_{}", status.as_u16());
            }
        }
    }
    if let Some(io) = causes(error)
        .filter_map(|s| s.downcast_ref::<std::io::Error>())
        .last()
    {
        return format!("io_{:?}", io.kind());
    }
    for source in causes(error) {
        if source.is::<serde_json::Error>() {
            return "invalid_json".into();
        }
        if let Some(yaml) = source.downcast_ref::<serde_yaml::Error>() {
            return match yaml.location() {
                Some(at) => format!("invalid_yaml_line_{}_column_{}", at.line(), at.column()),
                None => "invalid_yaml".into(),
            };
        }
    }
    if causes(error).any(|source| source.is::<reqwest::Error>()) {
        return "gta_transport".into();
    }
    "protocol_or_configuration".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_diagnostics_include_operation_and_root_cause_without_secrets() {
        let error = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName),
        ))
        .context(Operation::at(
            "GET /challenge",
            "https://user:SECRET@example.com:8443/SECRET?key=SECRET",
        ))
        .context(Step("GTA challenge request failed"));
        assert_eq!(error_category(&error), "tls_hostname_mismatch");
        let report = error_summary(&error);
        assert!(report.contains("GET /challenge [https://example.com:8443]"));
        assert!(report.contains("GTA challenge request failed"));
        assert!(report.contains("SAN"));
        assert!(!report.contains("SECRET"));
        let unknown = anyhow::anyhow!("SECRET");
        assert!(!error_summary(&unknown).contains("SECRET"));
    }

    #[test]
    fn error_classification_does_not_echo_peer_or_yaml_secrets() {
        let peer = anyhow::anyhow!("peer rejected request: SECRET_TOKEN_CONTENT");
        assert_eq!(error_category(&peer), "protocol_or_configuration");
        let yaml = serde_yaml::from_str::<LogLevel>("SECRET_TOKEN_CONTENT").unwrap_err();
        let classification = error_category(&yaml.into());
        assert!(classification.starts_with("invalid_yaml"));
        assert!(!classification.contains("SECRET_TOKEN_CONTENT"));
        assert!(!error_summary(&peer).contains("SECRET_TOKEN_CONTENT"));
    }
}
