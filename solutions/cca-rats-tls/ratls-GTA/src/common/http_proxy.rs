//! Buffered HTTP envelopes and a fixed-origin upstream. No redirects or request retries.
use super::{memory::SensitiveBytes, protocol::CONTROL_LIMIT, tls};
use anyhow::{Context, Result, ensure};
use http_body_util::{BodyExt, Full};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, Uri,
    body::Bytes,
    header::{HeaderName, HeaderValue},
};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::timeout,
};

// An array retains repeated fields and byte-valued headers, including Set-Cookie.
pub type Headers = Vec<(String, Vec<u8>)>;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestHead {
    pub method: String,
    pub uri: String,
    pub headers: Headers,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: Headers,
}
pub struct HttpRequest {
    pub head: RequestHead,
    pub body: SensitiveBytes,
}
pub struct HttpResponse {
    pub head: ResponseHead,
    pub body: SensitiveBytes,
}

pub fn encode_head<T: Serialize>(head: &T) -> Result<SensitiveBytes> {
    let bytes = SensitiveBytes::new(serde_json::to_vec(head)?);
    ensure!(bytes.len() <= CONTROL_LIMIT, "HTTP metadata too large");
    Ok(bytes)
}
pub fn header_map(headers: &Headers) -> Result<HeaderMap> {
    let mut result = HeaderMap::new();
    for (name, value) in headers {
        result.append(
            HeaderName::from_bytes(name.as_bytes())?,
            HeaderValue::from_bytes(value)?,
        );
    }
    Ok(result)
}
pub fn header_list(headers: &HeaderMap) -> Headers {
    headers
        .iter()
        .map(|(n, v)| (n.to_string(), v.as_bytes().to_vec()))
        .collect()
}
/// Strip hop-by-hop fields, including every field named by Connection.
pub fn strip_hop_headers(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all("connection")
        .iter()
        .flat_map(|v| v.as_bytes().split(|b| *b == b','))
        .filter_map(|name| HeaderName::from_bytes(name.trim_ascii()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}
pub fn request_target(value: &str) -> Result<Uri> {
    ensure!(
        value.starts_with('/') && !value.contains('#'),
        "expected origin-form request URI"
    );
    let uri: Uri = value.parse()?;
    ensure!(
        uri.scheme().is_none() && uri.authority().is_none(),
        "expected origin-form request URI"
    );
    Ok(uri)
}
pub fn upstream_origin(value: &str) -> Result<Uri> {
    let url = reqwest::Url::parse(value).context("invalid upstream origin")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "upstream_url must be an HTTP or HTTPS origin without credentials, path or query"
    );
    Ok(url.as_str().parse()?)
}
impl RequestHead {
    pub fn validate(&self) -> Result<()> {
        let method = Method::from_bytes(self.method.as_bytes())?;
        ensure!(method != Method::CONNECT, "CONNECT tunnels are unsupported");
        request_target(&self.uri)?;
        let headers = header_map(&self.headers)?;
        ensure!(
            !headers.contains_key("upgrade"),
            "protocol upgrades are unsupported"
        );
        encode_head(self)?;
        Ok(())
    }
}
impl HttpResponse {
    pub fn error(status: StatusCode, reason: &'static str) -> Self {
        Self {
            head: ResponseHead {
                status: status.as_u16(),
                headers: vec![("content-type".into(), b"application/json".to_vec())],
            },
            body: SensitiveBytes::new(format!("{{\"status\":\"{reason}\"}}\n").into_bytes()),
        }
    }
    pub fn into_http(self, method: &Method) -> Result<Response<Full<Bytes>>> {
        let status = StatusCode::from_u16(self.head.status)?;
        ensure!(
            !status.is_informational(),
            "unexpected informational response"
        );
        let mut headers = header_map(&self.head.headers)?;
        strip_hop_headers(&mut headers);
        // HEAD and 304 may carry the length of a representation without carrying its body.
        let no_body = *method == Method::HEAD
            || status == StatusCode::NO_CONTENT
            || status == StatusCode::NOT_MODIFIED;
        if status == StatusCode::NO_CONTENT {
            headers.remove("content-length");
        } else if !no_body {
            headers.insert("content-length", HeaderValue::from(self.body.len()));
        }
        let body = if no_body {
            Bytes::new()
        } else {
            Bytes::from_owner(self.body)
        };
        let mut response = Response::new(Full::new(body));
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        Ok(response)
    }
}

pub struct Upstream {
    origin: Uri,
    tls: Option<Arc<rustls::ClientConfig>>,
    duration: Duration,
}
trait HttpIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> HttpIo for T {}
impl Upstream {
    pub fn new(url: &str, ca: Option<&Path>, duration: Duration) -> Result<Self> {
        let origin = upstream_origin(url)?;
        let tls = if origin.scheme_str() == Some("https") {
            tls::init_crypto();
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_native_certs::load_native_certs().certs {
                roots.add(cert)?;
            }
            if let Some(ca) = ca {
                for cert in
                    rustls_pemfile::certs(&mut std::io::BufReader::new(std::fs::File::open(ca)?))
                {
                    roots.add(cert?)?;
                }
            }
            Some(Arc::new(
                rustls::ClientConfig::builder()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            ))
        } else {
            None
        };
        Ok(Self {
            origin,
            tls,
            duration,
        })
    }
    pub async fn forward(&self, request: HttpRequest, max_body_bytes: usize) -> HttpResponse {
        match timeout(self.duration, self.exchange(request, max_body_bytes)).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                // Do not log URLs, headers, bodies, or error text from an upstream peer.
                tracing::warn!(category = %super::logging::error_category(&error), "upstream request failed; not retried");
                HttpResponse::error(StatusCode::BAD_GATEWAY, "upstream_failure")
            }
            Err(_) => HttpResponse::error(StatusCode::GATEWAY_TIMEOUT, "upstream_timeout"),
        }
    }
    async fn exchange(&self, request: HttpRequest, max_body_bytes: usize) -> Result<HttpResponse> {
        request.head.validate()?;
        ensure!(
            request.body.len() <= max_body_bytes,
            "request body too large"
        );
        let host = self.origin.host().context("missing upstream host")?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let port = self
            .origin
            .port_u16()
            .unwrap_or(if self.tls.is_some() { 443 } else { 80 });
        let tcp = TcpStream::connect((host, port)).await?;
        tcp.set_nodelay(true)?;
        let io: Box<dyn HttpIo> = if let Some(tls) = &self.tls {
            Box::new(
                tokio_rustls::TlsConnector::from(tls.clone())
                    .connect(
                        rustls::pki_types::ServerName::try_from(host.to_owned())?,
                        tcp,
                    )
                    .await?,
            )
        } else {
            Box::new(tcp)
        };
        let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
            .max_buf_size(CONTROL_LIMIT)
            .handshake(TokioIo::new(io))
            .await?;
        // Dropping this scope on timeout or cancellation also closes the upstream socket.
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(connection);
        let method = Method::from_bytes(request.head.method.as_bytes())?;
        let body_len = request.body.len();
        let mut outgoing = Request::builder()
            .method(method.clone())
            .uri(request_target(&request.head.uri)?)
            .body(Full::new(Bytes::from_owner(request.body)))?;
        let mut headers = header_map(&request.head.headers)?;
        strip_hop_headers(&mut headers);
        headers.remove("host");
        headers.remove("content-length");
        headers.remove("expect");
        headers.insert(
            "host",
            HeaderValue::from_str(self.origin.authority().unwrap().as_str())?,
        );
        headers.insert("content-length", HeaderValue::from(body_len));
        *outgoing.headers_mut() = headers;
        let response = sender.send_request(outgoing).await?;
        ensure!(
            !response.status().is_informational(),
            "upstream protocol upgrade unsupported"
        );
        let status = response.status();
        let mut headers = response.headers().clone();
        strip_hop_headers(&mut headers);
        let no_body = method == Method::HEAD
            || status == StatusCode::NO_CONTENT
            || status == StatusCode::NOT_MODIFIED;
        if !no_body {
            if let Some(len) = headers.get("content-length") {
                ensure!(
                    len.to_str()?.parse::<u64>()? <= max_body_bytes as u64,
                    "upstream response too large"
                );
            }
            headers.remove("content-length");
        }
        let head = ResponseHead {
            status: status.as_u16(),
            headers: header_list(&headers),
        };
        encode_head(&head)?;
        let mut body = SensitiveBytes::new(Vec::with_capacity(max_body_bytes));
        let mut incoming = response.into_body();
        while let Some(frame) = incoming.frame().await {
            if let Ok(chunk) = frame?.into_data() {
                ensure!(
                    chunk.len() <= max_body_bytes.saturating_sub(body.len()),
                    "upstream response too large"
                );
                body.extend_from_slice(&chunk);
            }
        }
        Ok(HttpResponse { head, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn response_body_keeps_the_sensitive_allocation_through_http_clones() {
        let body = SensitiveBytes::new(vec![0, 255, 128, 1]);
        let allocation = body.as_ptr();
        let response = HttpResponse {
            head: ResponseHead {
                status: 200,
                headers: vec![],
            },
            body,
        }
        .into_http(&Method::GET)
        .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            bytes.as_ptr(),
            allocation,
            "HTTP body must not copy plaintext into an ordinary allocation"
        );
        let retained = bytes.clone();
        drop(bytes);
        assert_eq!(retained.as_ptr(), allocation);
        assert_eq!(retained.as_ref(), [0, 255, 128, 1]);
        // Bytes::from_owner drops the Zeroizing owner when the last clone is released.
        drop(retained);
    }
}
