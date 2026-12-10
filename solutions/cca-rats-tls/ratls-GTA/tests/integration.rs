//! Real TLS and Unix sockets, with HTTP fixtures for GTA/agent. No hardware attestation is simulated as production trust.
use anyhow::{Context, Result};
use ratls::{
    common::{
        config::{ClientConfig, GtaConfig, ServerConfig},
        protocol::*,
        tls,
    },
    core::{client, server},
};
use serde_json::{Value, json};
use std::{
    io::BufReader,
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream, UnixListener},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

// Fixture setup reserves/rebinds a port; isolate lifetimes to avoid ephemeral-port races.
static FIXTURE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Fixture {
    _guard: tokio::sync::MutexGuard<'static, ()>,
    dir: tempfile::TempDir,
    client: ClientConfig,
    server: ServerConfig,
    calls: Arc<AtomicUsize>,
    tasks: Vec<JoinHandle<()>>,
    upstream_requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
fn openssl(dir: &Path, args: &[&str]) {
    let result = Command::new("openssl")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("integration tests need openssl");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
impl Fixture {
    async fn start(behavior: &'static str) -> Result<Self> {
        let guard = FIXTURE_LOCK.lock().await;
        tls::init_crypto();
        let dir = tempfile::tempdir()?;
        openssl(
            dir.path(),
            &[
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
                "-nodes",
                "-keyout",
                "ca.key",
                "-out",
                "ca.pem",
                "-days",
                "1",
                "-subj",
                "/CN=RATLS Test CA",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
            ],
        );
        openssl(
            dir.path(),
            &[
                "req",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
                "-nodes",
                "-keyout",
                "server.key",
                "-out",
                "server.csr",
                "-subj",
                "/CN=localhost",
            ],
        );
        std::fs::write(
            dir.path().join("ext"),
            "subjectAltName=DNS:localhost\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\n",
        )?;
        openssl(
            dir.path(),
            &[
                "x509",
                "-req",
                "-in",
                "server.csr",
                "-CA",
                "ca.pem",
                "-CAkey",
                "ca.key",
                "-CAcreateserial",
                "-out",
                "server.pem",
                "-days",
                "1",
                "-extfile",
                "ext",
            ],
        );
        let port = TcpListener::bind("127.0.0.1:0").await?;
        let listen = port.local_addr()?.to_string();
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await?;
        let upstream_url = format!("http://{}", upstream_listener.local_addr()?);
        let upstream_requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream_task = spawn_upstream(upstream_listener, upstream_requests.clone());
        let server = ServerConfig {
            log_level: Default::default(),
            listen,
            attester_type: Default::default(),
            tls_cert: dir.path().join("server.pem"),
            tls_key: dir.path().join("server.key"),
            agent_socket: dir.path().join("agent.sock"),
            upstream_url,
            upstream_ca: None,
            upstream_timeout_secs: 1,
            timeout_secs: 3,
            max_connections: 4,
        };
        let gta_listener = TcpListener::bind("127.0.0.1:0").await?;
        let gta_port = gta_listener.local_addr()?.port();
        let gta_config = server.clone();
        let gta_tls = if behavior == "gta-tls12" {
            tls12_server(&gta_config)?
        } else {
            tls::server_tls(&gta_config)?
        };
        let acceptor = TlsAcceptor::from(Arc::new(gta_tls));
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let gta_task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = gta_listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let count = count.clone();
                tokio::spawn(async move {
                    trait HttpIo: AsyncRead + AsyncWrite + Unpin + Send {}
                    impl<T: AsyncRead + AsyncWrite + Unpin + Send> HttpIo for T {}
                    let mut io: Box<dyn HttpIo> = if behavior == "plain-http" {
                        Box::new(tcp)
                    } else {
                        let Ok(tls) = acceptor.accept(tcp).await else {
                            return;
                        };
                        Box::new(tls)
                    };
                    let Ok((path, body)) = http_request(&mut io).await else {
                        return;
                    };
                    count.fetch_add(1, Ordering::SeqCst);
                    if path.ends_with("/challenge") && behavior.starts_with("gta-http-") {
                        let status = behavior.trim_start_matches("gta-http-");
                        let body = "SECRET-GTA-RESPONSE";
                        let response = format!(
                            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = io.write_all(response.as_bytes()).await;
                        return;
                    }
                    let result = if path.ends_with("/challenge") {
                        json!({"nonce":format!("nonce-{}", count.load(Ordering::SeqCst))})
                    } else if path.ends_with("/attest") {
                        let m = &body["measurements"][0];
                        if behavior == "selection" {
                            assert_eq!(m["evidences"][0]["policy_ids"], json!(["p1", "p2", "p3"]));
                            assert_eq!(m["evidences"][0]["ref_value_id"], "reference-1");
                        }
                        let claims = json!({"nonce_type":"verifier", "eat_nonce":m["nonce"], "attester_data":m["attester_data"],
                            "status":if behavior == "policy-fail" {"fail"} else {"pass"}, "virt_cca":{"attestation_status":"pass"}});
                        json!({"tokens":[{"node_id":m["node_id"], "token":claims.to_string()}]})
                    } else if path.ends_with("/token/verify") {
                        let mut claims: Value =
                            serde_json::from_str(body["token"].as_str().unwrap()).unwrap();
                        if behavior == "result-binding" {
                            claims["attester_data"]["tls_exporter"] = json!("wrong");
                        }
                        json!({"verification_pass":behavior != "invalid-token", "token_body":claims})
                    } else {
                        return;
                    };
                    let _ = http_response(&mut io, &result).await;
                });
            }
        });
        let agent = UnixListener::bind(&server.agent_socket)?;
        let agent_task = tokio::spawn(async move {
            loop {
                let Ok((mut io, _)) = agent.accept().await else {
                    break;
                };
                let Ok((path, body)) = http_request(&mut io).await else {
                    continue;
                };
                assert!(path.ends_with("/agent/v1/evidences"));
                assert_eq!(body["attesters"][0]["log_types"], json!(["ima_log"]));
                if behavior == "agent-unavailable" {
                    continue;
                }
                let mut evidence = json!({"agent_version":"test", "measurements":[{
                    "node_id":"test-node", "nonce":body["nonce"], "nonce_type":"verifier", "token_fmt":"eat", "attester_data":body["attester_data"],
                    "evidences":[{"attester_type":"virt_cca", "evidence":{"vcca_token":"fixture", "dev_cert":"fixture"}}]}]});
                if behavior == "evidence-binding" {
                    evidence["measurements"][0]["attester_data"]["tls_exporter"] = json!("wrong");
                }
                match behavior {
                    "malformed-root" => evidence = json!([]),
                    "malformed-measurement" => evidence["measurements"] = json!([42]),
                    "malformed-evidences" => {
                        evidence["measurements"][0]["evidences"] = json!("invalid")
                    }
                    _ => {}
                }
                let _ = http_response(&mut io, &evidence).await;
            }
        });
        let config = server.clone();
        let server_task = tokio::spawn(async move {
            // Reserve the upload port while other fixtures/HTTP listeners start.
            drop(port);
            if let Err(error) = server::Server::new(config).serve().await {
                panic!("server failed: {error:#}");
            }
        });
        wait_listener(&server.listen).await?;
        let client = ClientConfig {
            log_level: Default::default(),
            attester_type: Default::default(),
            server: format!("localhost:{}", server.listen.rsplit_once(':').unwrap().1),
            tls_ca: dir.path().join("ca.pem"),
            gta: GtaConfig {
                url: format!(
                    "{}://localhost:{gta_port}",
                    if behavior == "plain-http" {
                        "http"
                    } else {
                        "https"
                    }
                ),
                user_id: "test".into(),
                api_key: None,
                ca: Some(dir.path().join("ca.pem")),
            },
            max_pending_requests: 16,
            max_body_bytes: 1024,
            timeout_secs: 3,
            connection_ttl_secs: 86400,
            http: None,
            https: None,
        };
        Ok(Self {
            _guard: guard,
            dir,
            client,
            server,
            calls,
            tasks: vec![gta_task, agent_task, server_task, upstream_task],
            upstream_requests,
        })
    }
    async fn tls(&self) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
        self.tls_versions(&[&rustls::version::TLS13]).await
    }
    async fn tls_versions(
        &self,
        versions: &[&'static rustls::SupportedProtocolVersion],
    ) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let mut roots = rustls::RootCertStore::empty();
        for cert in rustls_pemfile::certs(&mut BufReader::new(std::fs::File::open(
            self.dir.path().join("ca.pem"),
        )?)) {
            roots.add(cert?)?;
        }
        let config = rustls::ClientConfig::builder_with_protocol_versions(versions)
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(TlsConnector::from(Arc::new(config))
            .connect(
                "localhost".try_into()?,
                TcpStream::connect(&self.server.listen).await?,
            )
            .await?)
    }
}
async fn http_request<S: AsyncRead + Unpin>(io: &mut S) -> Result<(String, Value)> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        anyhow::ensure!(head.len() < 65536, "header too long");
        head.push(io.read_u8().await?);
    }
    let head = String::from_utf8(head)?;
    let path = head
        .lines()
        .next()
        .context("no request line")?
        .split_whitespace()
        .nth(1)
        .context("no path")?
        .to_owned();
    let len: usize = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.trim().parse())
        .transpose()?
        .unwrap_or(0);
    anyhow::ensure!(len <= EVIDENCE_LIMIT, "body too big");
    let mut body = vec![0; len];
    io.read_exact(&mut body).await?;
    Ok((
        path,
        if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body)?
        },
    ))
}
async fn http_response<S: AsyncWrite + Unpin>(io: &mut S, value: &Value) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    io.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).as_bytes()).await?;
    io.write_all(&body).await?;
    io.shutdown().await?;
    Ok(())
}

fn tls12_server(config: &ServerConfig) -> Result<rustls::ServerConfig> {
    let certs = rustls_pemfile::certs(&mut BufReader::new(std::fs::File::open(&config.tls_cert)?))
        .collect::<std::io::Result<Vec<_>>>()?;
    let key =
        rustls_pemfile::private_key(&mut BufReader::new(std::fs::File::open(&config.tls_key)?))?
            .unwrap();
    Ok(
        rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS12])
            .with_no_client_auth()
            .with_single_cert(certs, key)?,
    )
}

#[tokio::test]
async fn premature_data_and_empty_nonce_are_rejected() -> Result<()> {
    let f = Fixture::start("pass").await?;
    for (kind, body) in [
        (HTTP_REQUEST, b"secret".to_vec()),
        (
            ATTEST_REQUEST,
            serde_json::to_vec(&AttestRequest {
                nonce: String::new(),
                max_body_bytes: 1024,
            })?,
        ),
    ] {
        let mut io = f.tls().await?;
        write_frame(&mut io, kind, &body).await?;
        assert!(
            read_frame(&mut io, HTTP_RESPONSE, CONTROL_LIMIT)
                .await
                .is_err()
        );
    }
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
    Ok(())
}
#[tokio::test]
async fn tls_identity_and_online_service_are_required() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    f.client.server = f.server.listen.clone(); // IP does not match the DNS-only certificate.
    assert!(
        client::Client::new(f.client.clone())
            .connect()
            .await
            .is_err()
    );
    f.client.server = format!("localhost:{}", f.server.listen.rsplit_once(':').unwrap().1);
    f.client.gta.url = "https://127.0.0.1:1".into();
    assert!(
        client::Client::new(f.client.clone())
            .connect()
            .await
            .is_err()
    );
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);
    Ok(())
}
#[tokio::test]
async fn caller_checks_binding_in_gta_result() -> Result<()> {
    use ratls::common::{config::AttesterType, gta::GtaClient};
    let f = Fixture::start("pass").await?;
    let gta = GtaClient::new(&f.client.gta, Duration::from_secs(3))?;
    let nonce = gta.nonce().await?;
    let expected = binding_data(&[1; 32]);
    assert_eq!(expected.as_object().unwrap().len(), 1);
    let evidence = json!({"measurements":[{"node_id":"node", "nonce":nonce,
        "nonce_type":"verifier", "token_fmt":"eat", "attester_data":binding_data(&[2; 32]),
        "evidences":[{"attester_type":"virt_cca", "evidence":{}}]}]});
    let result = gta.attest(&evidence).await?;
    let token = result["tokens"][0]["token"].as_str().unwrap();
    let checked = gta.verify(token).await?;
    assert!(client::validate_result(&checked, &nonce, &expected, AttesterType::VirtCca).is_err());
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn tls12_is_rejected_for_uploads_and_online_gta() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    assert!(f.tls_versions(&[&rustls::version::TLS12]).await.is_err());
    let io = f.tls().await?;
    assert_eq!(
        io.get_ref().1.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
    drop(io);

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let acceptor = TlsAcceptor::from(Arc::new(tls12_server(&f.server)?));
    f.client.server = format!("localhost:{}", listener.local_addr()?.port());
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        assert!(acceptor.accept(socket).await.is_err());
    });
    assert!(
        client::Client::new(f.client.clone())
            .connect()
            .await
            .is_err()
    );
    peer.await?;
    assert_eq!(f.calls.load(Ordering::SeqCst), 0);

    drop(f);
    let gta12 = Fixture::start("gta-tls12").await?;
    assert!(
        client::Client::new(gta12.client.clone())
            .connect()
            .await
            .is_err()
    );
    assert_eq!(gta12.calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn server_connection_limit_has_an_explicit_rejection() -> Result<()> {
    let f = Fixture::start("pass").await?;
    let mut connections = Vec::new();
    for _ in 0..f.server.max_connections {
        connections.push(client::Client::new(f.client.clone()).connect().await?);
    }
    let error = client::Client::new(f.client.clone())
        .connect()
        .await
        .err()
        .context("expected rejection")?;
    assert_eq!(
        ratls::common::logging::error_category(&error),
        "server_connections_full"
    );
    Ok(())
}

#[tokio::test]
async fn malformed_evidence_with_selection_returns_error_instead_of_panicking() -> Result<()> {
    use ratls::core::client::{AttestationOptions, Client};
    for (behavior, expected) in [
        ("malformed-root", "missing measurements in evidence"),
        ("malformed-measurement", "missing evidences in measurement"),
        ("malformed-evidences", "missing evidences in measurement"),
    ] {
        let f = Fixture::start(behavior).await?;
        for (policy, reference) in [(true, false), (false, true), (true, true)] {
            let client =
                Client::new(f.client.clone()).with_attestation_options(AttestationOptions {
                    policy_ids: if policy {
                        vec!["policy-1".into()]
                    } else {
                        vec![]
                    },
                    ref_value_id: reference.then(|| "reference-1".into()),
                });
            let error = client
                .connect()
                .await
                .err()
                .context("expected attestation error")?;
            assert!(
                format!("{error:#}").contains(expected),
                "{behavior}: {error:#}"
            );
        }
        // Each upload only requested a challenge; malformed evidence was never submitted.
        assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    }
    Ok(())
}

#[tokio::test]
async fn client_commands_reject_removed_mutual_tls_option() -> Result<()> {
    for command in ["client-serve"] {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_ratls"))
            .args([command, "--mtls"])
            .output()
            .await?;
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected argument '--mtls'"));
        let help = tokio::process::Command::new(env!("CARGO_BIN_EXE_ratls"))
            .args([command, "--help"])
            .output()
            .await?;
        assert!(help.status.success());
        assert!(!String::from_utf8_lossy(&help.stdout).contains("--mtls"));
    }
    Ok(())
}

#[derive(Clone)]
struct CapturedRequest {
    method: String,
    uri: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}
impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}
async fn read_upstream(io: &mut (impl AsyncRead + Unpin)) -> Result<CapturedRequest> {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        anyhow::ensure!(bytes.len() < CONTROL_LIMIT, "header too big");
        bytes.push(io.read_u8().await?);
    }
    let head = String::from_utf8(bytes)?;
    let mut lines = head.lines();
    let mut line = lines.next().unwrap().split_whitespace();
    let method = line.next().unwrap().to_owned();
    let uri = line.next().unwrap().to_owned();
    let headers: Vec<_> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.to_owned(), v.trim().to_owned()))
        .collect();
    let len = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.parse::<usize>())
        .transpose()?
        .unwrap_or(0);
    anyhow::ensure!(len <= 2048, "body too big");
    let mut body = vec![0; len];
    io.read_exact(&mut body).await?;
    Ok(CapturedRequest {
        method,
        uri,
        headers,
        body,
    })
}
fn spawn_upstream(
    listener: TcpListener,
    requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                accepted = listener.accept() => {
                    let Ok((mut io, _)) = accepted else { break; };
                    let requests = requests.clone();
                    tasks.spawn(async move {
                        let request = read_upstream(&mut io).await.unwrap();
                        requests.lock().unwrap().push(request.clone());
                        if request.uri == "/drop" { return; }
                        if request.uri == "/slow" { sleep(Duration::from_secs(2)).await; }
                        if request.uri == "/chunked-large" {
                            let _ = io.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n401\r\n").await;
                            let _ = io.write_all(&vec![b'x'; 1025]).await;
                            let _ = io.write_all(b"\r\n0\r\n\r\n").await;
                            return;
                        }
                        let (status, body) = match request.uri.as_str() {
                            "/missing" => (404, b"not found".to_vec()),
                            "/redirect" => (302, b"redirect".to_vec()),
                            "/large" => (200, vec![b'x'; 1025]),
                            "/no-content" => (204, vec![]),
                            "/not-modified" => (304, vec![]),
                            _ => (201, request.body.clone()),
                        };
                        let len = if request.method == "HEAD" || status == 304 { 1234 } else { body.len() };
                        let head = format!("HTTP/1.1 {status} Test\r\nContent-Length: {len}\r\nContent-Type: application/octet-stream\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\nConnection: close, X-Private\r\nX-Private: remove\r\nLocation: /must-not-follow\r\n\r\n");
                        let _ = io.write_all(head.as_bytes()).await;
                        if request.method != "HEAD" { let _ = io.write_all(&body).await; }
                        let _ = io.shutdown().await;
                    });
                }
            }
        }
    })
}
async fn wait_listener(address: &str) -> Result<()> {
    for _ in 0..100 {
        if TcpStream::connect(address).await.is_ok() {
            sleep(Duration::from_millis(10)).await;
            return Ok(());
        }
        sleep(Duration::from_millis(10)).await;
    }
    anyhow::bail!("listener did not start")
}
async fn start_ingress(f: &mut Fixture) -> Result<(reqwest::Client, String)> {
    start_ingress_options(f, Default::default()).await
}
async fn start_ingress_options(
    f: &mut Fixture,
    options: client::AttestationOptions,
) -> Result<(reqwest::Client, String)> {
    start_ingress_mode(f, options, false).await
}
async fn start_ingress_mode(
    f: &mut Fixture,
    options: client::AttestationOptions,
    plain: bool,
) -> Result<(reqwest::Client, String)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?.to_string();
    let port = listener.local_addr()?.port();
    let mut config = f.client.clone();
    config.connection_ttl_secs = 300;
    config.max_pending_requests = 2;
    config.https = Some(ratls::common::config::HttpsConfig {
        listen: address.clone(),
        tls_cert: f.server.tls_cert.clone(),
        tls_key: f.server.tls_key.clone(),
    });
    if plain {
        config.https = None;
        config.http = Some(ratls::common::config::HttpConfig {
            listen: address.clone(),
        });
    }
    drop(listener);
    f.tasks.push(tokio::spawn(async move {
        ratls::core::client_service::serve(config, options)
            .await
            .unwrap();
    }));
    wait_listener(&address).await?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .min_tls_version(reqwest::tls::Version::TLS_1_3)
        .redirect(reqwest::redirect::Policy::none())
        .add_root_certificate(reqwest::Certificate::from_pem(&std::fs::read(
            &f.client.tls_ca,
        )?)?)
        .timeout(Duration::from_secs(5))
        .build()?;
    let scheme = if plain { "http" } else { "https" };
    Ok((http, format!("{scheme}://localhost:{port}")))
}

#[tokio::test]
async fn https_proxy_preserves_methods_uri_headers_binary_and_reuses_attestation() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    let (http, url) = start_ingress(&mut f).await?;
    let binary = vec![0, 255, 128, 0, 1];
    for method in [
        reqwest::Method::POST,
        reqwest::Method::PUT,
        reqwest::Method::PATCH,
        reqwest::Method::DELETE,
        reqwest::Method::GET,
        reqwest::Method::OPTIONS,
    ] {
        let response = http
            .request(
                method.clone(),
                format!("{url}/custom/path?x=%2F&x=2&empty="),
            )
            .header("authorization", "Bearer test-secret")
            .header("content-type", "application/custom")
            .header("connection", "close, X-Remove")
            .header("x-remove", "private")
            .body(binary.clone())
            .send()
            .await?;
        assert_eq!(response.status(), 201);
        assert_eq!(response.headers().get_all("set-cookie").iter().count(), 2);
        assert!(response.headers().get("x-private").is_none());
        assert_eq!(response.bytes().await?.as_ref(), binary);
        let captured = f.upstream_requests.lock().unwrap().last().unwrap().clone();
        assert_eq!(captured.method, method.as_str());
        assert_eq!(captured.uri, "/custom/path?x=%2F&x=2&empty=");
        assert_eq!(captured.body, binary);
        assert_eq!(captured.header("authorization"), Some("Bearer test-secret"));
        assert_eq!(captured.header("content-type"), Some("application/custom"));
        assert_eq!(captured.header("x-remove"), None);
        assert_eq!(
            captured.header("host"),
            f.server.upstream_url.strip_prefix("http://")
        );
    }
    let empty = http.post(format!("{url}/empty")).send().await?;
    assert_eq!(empty.status(), 201);
    assert!(empty.bytes().await?.is_empty());
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn curl_preserves_raw_path_and_returns_upstream_response() -> Result<()> {
    let mut f = Fixture::start("plain-http").await?;
    f.client.gta.ca = None;
    let (_, url) = start_ingress(&mut f).await?;
    for path in ["/a/../b/%2f?x=1&x=2", "//other-host/path?a=%20"] {
        let output = tokio::process::Command::new("curl")
            .args([
                "--silent",
                "--show-error",
                "--noproxy",
                "*",
                "--path-as-is",
                "--cacert",
            ])
            .arg(&f.client.tls_ca)
            .args(["--data-binary", "ordinary request"])
            .arg(format!("{url}{path}"))
            .output()
            .await?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"ordinary request");
        assert_eq!(
            f.upstream_requests.lock().unwrap().last().unwrap().uri,
            path
        );
    }
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn upstream_errors_redirects_and_bodyless_responses_are_preserved() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    let (http, url) = start_ingress(&mut f).await?;
    for (path, status, body) in [
        ("/missing", 404, "not found"),
        ("/redirect", 302, "redirect"),
        ("/no-content", 204, ""),
        ("/not-modified", 304, ""),
    ] {
        let response = http.get(format!("{url}{path}")).send().await?;
        assert_eq!(response.status(), status);
        if status == 302 {
            assert_eq!(response.headers()["location"], "/must-not-follow");
        }
        assert_eq!(response.text().await?, body);
    }
    let response = http.head(format!("{url}/head")).send().await?;
    assert_eq!(response.status(), 201);
    assert_eq!(response.headers()["content-length"], "1234");
    assert!(response.bytes().await?.is_empty());
    assert_eq!(f.upstream_requests.lock().unwrap().len(), 5);
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn upstream_failures_are_bounded_and_never_retried() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    let (http, url) = start_ingress(&mut f).await?;
    for (path, status) in [
        ("/drop", 502),
        ("/slow", 504),
        ("/large", 502),
        ("/chunked-large", 502),
    ] {
        let response = http
            .post(format!("{url}{path}"))
            .body("once")
            .send()
            .await?;
        assert_eq!(response.status(), status, "{path}");
        assert_eq!(
            f.upstream_requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.uri == path)
                .count(),
            1
        );
    }
    assert_eq!(
        http.post(format!("{url}/ok"))
            .body("after errors")
            .send()
            .await?
            .text()
            .await?,
        "after errors"
    );
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    f.tasks[3].abort();
    let _ = (&mut f.tasks[3]).await;
    assert_eq!(
        http.get(format!("{url}/refused")).send().await?.status(),
        502
    );
    Ok(())
}

#[tokio::test]
async fn oversized_requests_and_upgrades_never_reach_upstream() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    let (http, url) = start_ingress(&mut f).await?;
    assert_eq!(
        http.post(&url).body(vec![1; 1025]).send().await?.status(),
        413
    );
    assert_eq!(
        http.get(&url)
            .header("upgrade", "websocket")
            .header("connection", "upgrade")
            .send()
            .await?
            .status(),
        501
    );
    assert!(f.upstream_requests.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn all_proof_failures_prevent_http_forwarding() -> Result<()> {
    for behavior in [
        "policy-fail",
        "invalid-token",
        "result-binding",
        "evidence-binding",
        "agent-unavailable",
    ] {
        let mut f = Fixture::start(behavior).await?;
        let (http, url) = start_ingress(&mut f).await?;
        assert_eq!(
            http.post(&url).body("secret").send().await?.status(),
            503,
            "{behavior}"
        );
        assert!(f.upstream_requests.lock().unwrap().is_empty(), "{behavior}");
    }
    Ok(())
}

#[tokio::test]
async fn policy_and_reference_selection_apply_before_proxying() -> Result<()> {
    let mut f = Fixture::start("selection").await?;
    let (http, url) = start_ingress_options(
        &mut f,
        client::AttestationOptions {
            policy_ids: vec!["p1".into(), "p2".into(), "p3".into()],
            ref_value_id: Some("reference-1".into()),
        },
    )
    .await?;
    assert_eq!(
        http.post(url).body("selected").send().await?.text().await?,
        "selected"
    );
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn heartbeat_and_expiry_keep_and_refresh_the_attested_connection() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    let (http, url) = start_ingress(&mut f).await?;
    assert_eq!(http.get(&url).send().await?.status(), 201);
    for _ in 0..4 {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
        sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(http.get(&url).send().await?.status(), 201);
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(301)).await;
    tokio::time::resume();
    assert_eq!(http.get(&url).send().await?.status(), 201);
    assert_eq!(f.calls.load(Ordering::SeqCst), 6);
    Ok(())
}

#[tokio::test]
async fn server_restart_reconnects_without_replaying_requests() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    let (http, url) = start_ingress(&mut f).await?;
    assert_eq!(http.post(&url).body("first").send().await?.status(), 201);
    f.tasks[2].abort();
    let _ = (&mut f.tasks[2]).await;
    assert_eq!(
        http.post(&url).body("uncertain").send().await?.status(),
        502
    );
    assert_eq!(http.post(&url).body("offline").send().await?.status(), 503);
    let config = f.server.clone();
    f.tasks.push(tokio::spawn(async move {
        server::serve(config).await.unwrap();
    }));
    wait_listener(&f.server.listen).await?;
    assert_eq!(
        http.post(&url)
            .body("recovered")
            .send()
            .await?
            .text()
            .await?,
        "recovered"
    );
    let captured = f.upstream_requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].body, b"first");
    assert_eq!(captured[1].body, b"recovered");
    Ok(())
}

#[tokio::test]
async fn https_upstream_validates_certificate_and_uses_the_original_uri() -> Result<()> {
    use ratls::common::{
        http_proxy::{HttpRequest, RequestHead, Upstream},
        memory::SensitiveBytes,
    };
    let f = Fixture::start("pass").await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let acceptor = TlsAcceptor::from(Arc::new(tls::server_tls(&f.server)?));
    let peer = tokio::spawn(async move {
        // Wrong identity is rejected before HTTP; the second connection is valid.
        let (tcp, _) = listener.accept().await.unwrap();
        assert!(acceptor.accept(tcp).await.is_err());
        let (tcp, _) = listener.accept().await.unwrap();
        let mut io = acceptor.accept(tcp).await.unwrap();
        let request = read_upstream(&mut io).await.unwrap();
        assert_eq!(request.uri, "/a/../b?x=%2f&x=2");
        io.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecure")
            .await
            .unwrap();
        io.shutdown().await.unwrap();
    });
    for (host, status) in [("127.0.0.1", 502), ("localhost", 200)] {
        let upstream = Upstream::new(
            &format!("https://{host}:{port}"),
            Some(&f.client.tls_ca),
            Duration::from_secs(2),
        )?;
        let response = upstream
            .forward(
                HttpRequest {
                    head: RequestHead {
                        method: "GET".into(),
                        uri: "/a/../b?x=%2f&x=2".into(),
                        headers: vec![],
                    },
                    body: SensitiveBytes::new(vec![]),
                },
                1024,
            )
            .await;
        assert_eq!(response.head.status, status);
        if status == 200 {
            assert_eq!(response.body.as_slice(), b"secure");
        }
    }
    timeout(Duration::from_secs(3), peer).await??;
    Ok(())
}

#[tokio::test]
async fn concurrent_requests_keep_responses_correlated() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    let (http, url) = start_ingress(&mut f).await?;
    // Warm the attested connection before simultaneous requests.
    assert_eq!(http.get(&url).send().await?.status(), 201);
    let send = |body: &'static str| {
        let request = http.post(&url).body(body);
        async move { request.send().await?.text().await }
    };
    let (first, second) = tokio::join!(send("first"), send("second"));
    assert_eq!(first?, "first");
    assert_eq!(second?, "second");
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn raw_chunked_body_and_repeated_headers_survive_proxying() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    let (_, url) = start_ingress(&mut f).await?;
    let parsed = reqwest::Url::parse(&url)?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut BufReader::new(std::fs::File::open(&f.client.tls_ca)?)) {
        roots.add(cert?)?;
    }
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut io = TlsConnector::from(Arc::new(tls))
        .connect(
            "localhost".try_into()?,
            TcpStream::connect(("127.0.0.1", parsed.port().unwrap())).await?,
        )
        .await?;
    io.write_all(b"POST /chunks?raw=%2f HTTP/1.1\r\nHost: arbitrary-host\r\nTransfer-Encoding: chunked\r\nX-Repeat: one\r\nX-Repeat: two\r\nConnection: close\r\n\r\n2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n").await?;
    let mut response = Vec::new();
    timeout(Duration::from_secs(3), io.read_to_end(&mut response)).await??;
    assert!(response.starts_with(b"HTTP/1.1 201"));
    assert!(response.ends_with(b"abcd"));
    let requests = f.upstream_requests.lock().unwrap();
    let request = requests.last().unwrap();
    assert_eq!(request.body, b"abcd");
    assert_eq!(
        request
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case("x-repeat"))
            .map(|(_, v)| v.as_str())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
    assert_eq!(request.header("transfer-encoding"), None);
    assert_eq!(request.header("content-length"), Some("4"));
    Ok(())
}

#[tokio::test]
async fn pending_capacity_rejects_excess_requests_before_forwarding() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    let (http, url) = start_ingress(&mut f).await?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut BufReader::new(std::fs::File::open(&f.client.tls_ca)?)) {
        roots.add(cert?)?;
    }
    let tls = TlsConnector::from(Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ));
    let port = reqwest::Url::parse(&url)?.port().unwrap();
    let mut held = Vec::new();
    for _ in 0..2 {
        let mut io = tls
            .connect(
                "localhost".try_into()?,
                TcpStream::connect(("127.0.0.1", port)).await?,
            )
            .await?;
        // Reserve ingress capacity without completing the body.
        io.write_all(b"POST /held HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n").await?;
        let mut interim = Vec::new();
        timeout(Duration::from_secs(2), async {
            while !interim.ends_with(b"\r\n\r\n") {
                interim.push(io.read_u8().await?);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert!(interim.starts_with(b"HTTP/1.1 100"));
        held.push(io);
    }
    assert_eq!(http.post(&url).body("excess").send().await?.status(), 503);
    assert!(f.upstream_requests.lock().unwrap().is_empty());
    drop(held);
    Ok(())
}

#[tokio::test]
async fn client_deadline_does_not_replay_a_slow_request() -> Result<()> {
    let mut f = Fixture::start("pass").await?;
    f.client.timeout_secs = 1;
    let (http, url) = start_ingress(&mut f).await?;
    assert_eq!(http.get(&url).send().await?.status(), 201);
    assert_eq!(
        http.post(format!("{url}/slow"))
            .body("one attempt")
            .send()
            .await?
            .status(),
        504
    );
    sleep(Duration::from_millis(100)).await;
    assert_eq!(http.get(&url).send().await?.status(), 201);
    assert_eq!(
        f.upstream_requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.uri == "/slow")
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn gta_errors_keep_actionable_diagnostics_without_response_contents() -> Result<()> {
    use ratls::common::logging;
    for (case, category, hint) in [
        ("gta-tls12", "tls_version_mismatch", "TLS 1.3"),
        ("hostname", "tls_hostname_mismatch", "SAN"),
        ("untrusted-ca", "tls_unknown_ca", "CA file"),
        ("refused", "io_ConnectionRefused", "listening"),
        ("gta-http-401", "gta_http_401", "API-Key"),
        ("gta-http-500", "gta_http_500", "status code"),
        ("gta-http-302", "gta_http_302", "status code"),
    ] {
        let mut f = Fixture::start(if case.starts_with("gta-") {
            case
        } else {
            "pass"
        })
        .await?;
        if case == "untrusted-ca" {
            f.client.gta.ca = None;
        }
        if case == "hostname" {
            f.client.gta.url = f.client.gta.url.replace("localhost", "127.0.0.1");
        }
        if case == "refused" {
            let reserve = TcpListener::bind("127.0.0.1:0").await?;
            f.client.gta.url = format!("https://localhost:{}", reserve.local_addr()?.port());
            drop(reserve);
        }
        let error = client::Client::new(f.client.clone())
            .connect()
            .await
            .err()
            .context("expected GTA failure")?;
        assert_eq!(logging::error_category(&error), category, "{case}");
        let summary = logging::error_summary(&error);
        assert!(
            summary.contains("GET /challenge [https://"),
            "{case}: {summary}"
        );
        assert!(summary.contains(hint), "{case}: {summary}");
        assert!(!summary.contains("SECRET"), "{case}: {summary}");
        assert!(f.upstream_requests.lock().unwrap().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn cli_proxy_accepts_policy_flags_and_keeps_secrets_out_of_logs() -> Result<()> {
    let f = Fixture::start("selection").await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?.to_string();
    let port = listener.local_addr()?.port();
    let config = f.dir.path().join("cli.yaml");
    std::fs::write(
        &config,
        serde_yaml::to_string(&json!({
            "log_level":"error", "server":f.client.server, "tls_ca":f.client.tls_ca,
            "gta":{"url":f.client.gta.url, "user_id":"test", "ca":f.client.gta.ca},
            "https":{"listen":address,"tls_cert":f.server.tls_cert,"tls_key":f.server.tls_key},
            "timeout_secs":3
        }))?,
    )?;
    drop(listener);
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_ratls"))
        .args(["client-serve", "--log-level", "debug", "--config"])
        .arg(&config)
        .args([
            "--policyids",
            "p1,p2",
            "--policyids",
            "p3",
            "--ref_value_id",
            "reference-1",
        ])
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    wait_listener(&address).await?;
    let output = tokio::process::Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--max-time",
            "5",
            "--noproxy",
            "*",
            "--cacert",
        ])
        .arg(&f.client.tls_ca)
        .args([
            "--data-binary",
            "SECRET-BODY",
            "-H",
            "Authorization: Bearer SECRET-KEY",
        ])
        .arg(format!(
            "https://localhost:{port}/SECRET-PATH?key=SECRET-QUERY"
        ))
        .output()
        .await?;
    assert!(output.status.success());
    assert_eq!(output.stdout, b"SECRET-BODY");
    child.start_kill()?;
    let stopped = child.wait_with_output().await?;
    assert!(stopped.stdout.is_empty());
    let logs = String::from_utf8(stopped.stderr)?;
    assert!(logs.contains("INFO") && logs.contains("DEBUG"));
    assert!(logs.contains("remote attestation verified"));
    assert!(!logs.contains("SECRET"), "{logs}");
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn each_client_controls_body_limits_on_the_same_server() -> Result<()> {
    use ratls::common::{
        http_proxy::{HttpRequest, RequestHead},
        memory::SensitiveBytes,
    };
    let f = Fixture::start("pass").await?;
    let mut larger = f.client.clone();
    larger.max_body_bytes = 2048;
    let mut small = client::Client::new(f.client.clone()).connect().await?;
    let mut large = client::Client::new(larger).connect().await?;
    let request = HttpRequest {
        head: RequestHead {
            method: "GET".into(),
            uri: "/large".into(),
            headers: vec![],
        },
        body: SensitiveBytes::new(vec![]),
    };
    assert_eq!(small.request(&request).await?.head.status, 502);
    let response = large.request(&request).await?;
    assert_eq!(response.head.status, 200);
    assert_eq!(response.body.len(), 1025);
    let request = HttpRequest {
        head: RequestHead {
            method: "POST".into(),
            uri: "/echo".into(),
            headers: vec![],
        },
        body: SensitiveBytes::new(vec![b'x'; 1500]),
    };
    assert!(small.request(&request).await.is_err());
    let response = large.request(&request).await?;
    assert_eq!(response.head.status, 201);
    assert_eq!(response.body.len(), 1500);
    assert_eq!(f.upstream_requests.lock().unwrap().len(), 3);
    Ok(())
}

#[tokio::test]
async fn server_rejects_invalid_client_body_limits_before_collecting_evidence() -> Result<()> {
    let f = Fixture::start("pass").await?;
    for limit in [0, u32::MAX as usize] {
        let mut io = f.tls().await?;
        write_json(
            &mut io,
            ATTEST_REQUEST,
            &AttestRequest {
                nonce: "test".into(),
                max_body_bytes: limit,
            },
        )
        .await?;
        assert!(
            read_frame(&mut io, ATTEST_RESPONSE, EVIDENCE_LIMIT)
                .await
                .is_err()
        );
    }
    Ok(())
}

#[tokio::test]
async fn http_ingress_preserves_requests_and_requires_attestation() -> Result<()> {
    for mode in ["pass", "policy-fail"] {
        let mut f = Fixture::start(mode).await?;
        let (http, url) = start_ingress_mode(&mut f, Default::default(), true).await?;
        let body = vec![0, 255, 128, 1];
        let response = http
            .patch(format!("{url}/v1/chat/completions?x=%2F&x=2"))
            .header("authorization", "Bearer test-key")
            .body(body.clone())
            .send()
            .await?;
        if mode == "pass" {
            assert_eq!(response.status(), 201);
            assert_eq!(response.bytes().await?.as_ref(), body);
            let requests = f.upstream_requests.lock().unwrap();
            let request = requests.last().unwrap();
            assert_eq!(request.method, "PATCH");
            assert_eq!(request.uri, "/v1/chat/completions?x=%2F&x=2");
            assert_eq!(request.header("authorization"), Some("Bearer test-key"));
        } else {
            assert_eq!(response.status(), 503);
            assert!(f.upstream_requests.lock().unwrap().is_empty());
        }
    }
    Ok(())
}
