//! HTTP/HTTPS proxy configuration and startup.
use anyhow::Result;
use ratls::{
    common::{
        config::{self, ClientConfig},
        logging::{self, LogLevel},
    },
    core::client::AttestationOptions,
};
use std::path::Path;

pub async fn serve(
    path: &Path,
    options: AttestationOptions,
    log_level: Option<LogLevel>,
) -> Result<()> {
    let config: ClientConfig = config::load(path)?;
    logging::init(log_level.unwrap_or(config.log_level))?;
    ratls::core::client_service::serve(config, options).await
}
