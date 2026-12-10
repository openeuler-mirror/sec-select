use super::memory::SensitiveBytes;
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const ATTEST_REQUEST: u8 = 1;
pub const ATTEST_RESPONSE: u8 = 2;
pub const ATTEST_FINISHED: u8 = 3;
// Types 4–6 belonged to the removed message queue protocol.
pub const HTTP_REQUEST: u8 = 9;
pub const REQUEST_BODY: u8 = 10;
pub const HTTP_RESPONSE: u8 = 11;
pub const RESPONSE_BODY: u8 = 12;
pub const PING: u8 = 7;
pub const PONG: u8 = 8;
pub const ERROR: u8 = 255;
pub const CONTROL_LIMIT: usize = 64 * 1024;
pub const EVIDENCE_LIMIT: usize = 4 * 1024 * 1024;
pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-Channel-Binding";

/// Only fixed peer rejection codes are exposed to logs and HTTPS callers.
#[derive(Debug, Clone, Copy)]
pub enum PeerRejection {
    ConnectionsFull,
}
impl std::fmt::Display for PeerRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ConnectionsFull => "connections full",
        })
    }
}
impl std::error::Error for PeerRejection {}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttestRequest {
    pub nonce: String,
    /// Client-selected request and response body limit for this connection.
    pub max_body_bytes: usize,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttestResponse {
    pub evidence: serde_json::Value,
}

// Length includes the one-byte message type, not the four-byte prefix.
pub async fn write_frame<W: AsyncWrite + Unpin>(io: &mut W, kind: u8, body: &[u8]) -> Result<()> {
    let len = u32::try_from(
        body.len()
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("frame overflow"))?,
    )?;
    io.write_u32(len).await?;
    io.write_u8(kind).await?;
    io.write_all(body).await?;
    io.flush().await?;
    Ok(())
}
/// Checks type and length before allocating the payload.
pub async fn read_frame<R: AsyncRead + Unpin>(
    io: &mut R,
    expected: u8,
    limit: usize,
) -> Result<SensitiveBytes> {
    Ok(read_frame_one_of(io, &[(expected, limit)]).await?.1)
}

pub async fn read_frame_one_of<R: AsyncRead + Unpin>(
    io: &mut R,
    allowed: &[(u8, usize)],
) -> Result<(u8, SensitiveBytes)> {
    let len = io.read_u32().await? as usize;
    ensure!(len > 0, "empty frame");
    let kind = io.read_u8().await?;
    if kind == ERROR {
        ensure!(len - 1 <= CONTROL_LIMIT, "oversized error");
        let mut body = SensitiveBytes::new(vec![0; len - 1]);
        io.read_exact(&mut body).await?;
        if body.as_slice() == b"connections full" {
            return Err(PeerRejection::ConnectionsFull.into());
        }
        bail!("peer rejected request: {}", String::from_utf8_lossy(&body));
    }
    let limit = allowed
        .iter()
        .find(|(expected, _)| *expected == kind)
        .map(|(_, limit)| *limit)
        .ok_or_else(|| anyhow::anyhow!("unexpected message type {kind}"))?;
    ensure!(len - 1 <= limit, "frame exceeds size limit");
    let mut body = SensitiveBytes::new(vec![0; len - 1]);
    io.read_exact(&mut body).await?;
    Ok((kind, body))
}
pub async fn write_json<W: AsyncWrite + Unpin, T: Serialize>(
    io: &mut W,
    kind: u8,
    value: &T,
) -> Result<()> {
    let body = SensitiveBytes::new(serde_json::to_vec(value)?);
    write_frame(io, kind, &body).await
}
pub fn binding_data(exporter: &[u8; 32]) -> serde_json::Value {
    use base64::Engine;
    serde_json::json!({"tls_exporter":base64::engine::general_purpose::STANDARD.encode(exporter)})
}
