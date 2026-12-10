//! Server configuration loading and startup.
use anyhow::Result;
use ratls::{
    common::{
        config::{self, ServerConfig},
        logging::{self, LogLevel},
    },
    core::server::Server,
};
use std::path::Path;

pub async fn run(path: &Path, log_level: Option<LogLevel>) -> Result<()> {
    let config: ServerConfig = config::load(path)?;
    logging::init(log_level.unwrap_or(config.log_level))?;
    Server::new(config).serve().await
}
