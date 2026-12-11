//! Shared TLS configuration; no application protocol handling.
use crate::common::{
    config::{ClientConfig, ServerConfig},
    logging::Step,
    memory::SensitiveBytes,
};
use anyhow::{Context, Result, ensure};
use rustls::{
    ClientConfig as TlsClientConfig, RootCertStore, ServerConfig as TlsServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use std::{io::BufReader, path::Path, sync::Arc};

pub fn init_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let certs = rustls_pemfile::certs(&mut BufReader::new(
        std::fs::File::open(path).context(Step("open TLS certificate/CA file failed"))?,
    ))
    .collect::<std::io::Result<Vec<_>>>()?;
    ensure!(!certs.is_empty(), "empty PEM certificate file");
    Ok(certs)
}
fn private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let pem =
        SensitiveBytes::new(std::fs::read(path).context(Step("read TLS private key failed"))?);
    rustls_pemfile::private_key(&mut pem.as_slice())?.context("no private key in PEM")
}
pub fn server_tls(config: &ServerConfig) -> Result<TlsServerConfig> {
    init_crypto();
    let builder = TlsServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13]);
    let mut tls = builder.with_no_client_auth().with_single_cert(
        certificates(&config.tls_cert)?,
        private_key(&config.tls_key)?,
    )?;
    tls.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    tls.send_tls13_tickets = 0;
    tls.max_early_data_size = 0;
    Ok(tls)
}
fn root_store(path: &Path) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in certificates(path)? {
        roots.add(cert)?;
    }
    Ok(roots)
}

pub fn https_tls(cert: &Path, key: &Path) -> Result<TlsServerConfig> {
    init_crypto();
    let mut config = TlsServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_no_client_auth()
        .with_single_cert(certificates(cert)?, private_key(key)?)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

pub(crate) fn client_tls(config: &ClientConfig) -> Result<TlsClientConfig> {
    init_crypto();
    let mut tls = TlsClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_root_certificates(root_store(&config.tls_ca)?)
        .with_no_client_auth();
    tls.resumption = rustls::client::Resumption::disabled();
    tls.enable_early_data = false;
    Ok(tls)
}

/// Use the connection target host for TLS identity verification and DNS SNI.
pub fn server_name(config: &ClientConfig) -> Result<rustls::pki_types::ServerName<'static>> {
    let (host, port) = config
        .server
        .rsplit_once(':')
        .context("server must contain host:port")?;
    port.parse::<u16>().context("invalid server port")?;
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    rustls::pki_types::ServerName::try_from(host.to_owned()).context("invalid TLS server identity")
}
