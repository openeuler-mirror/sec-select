use ratls::common::{config::AttesterType, protocol::*};
use ratls::core::client::validate_result;
use serde_json::json;
use tokio::io::{AsyncWriteExt, duplex};

#[tokio::test]
async fn framing_handles_fragmentation_and_rejects_wrong_type_or_length() {
    let (mut writer, mut reader) = duplex(16);
    let task = tokio::spawn(async move {
        for byte in [0, 0, 0, 4, REQUEST_BODY, 0, 255, 1] {
            writer.write_all(&[byte]).await.unwrap();
        }
    });
    assert_eq!(
        read_frame(&mut reader, REQUEST_BODY, 3)
            .await
            .unwrap()
            .as_slice(),
        [0, 255, 1]
    );
    task.await.unwrap();
    for bytes in [
        vec![0, 0, 0, 0],
        vec![0, 0, 0, 1, REQUEST_BODY],
        vec![255, 255, 255, 255, PING],
    ] {
        let mut input = &bytes[..];
        assert!(read_frame(&mut input, PING, 0).await.is_err());
    }
}
#[test]
fn signed_result_requires_binding_nonce_and_all_pass_states() {
    let data = binding_data(&[7; 32]);
    let valid = json!({"verification_pass":true,"token_body":{
        "nonce_type":"verifier","eat_nonce":"nonce", "attester_data":data,
        "status":"pass", "virt_cca":{"attestation_status":"pass"}}});
    validate_result(&valid, "nonce", &data, AttesterType::VirtCca).unwrap();
    for pointer in [
        "/verification_pass",
        "/token_body/nonce_type",
        "/token_body/eat_nonce",
        "/token_body/attester_data",
        "/token_body/status",
        "/token_body/virt_cca/attestation_status",
    ] {
        let mut bad = valid.clone();
        *bad.pointer_mut(pointer).unwrap() = json!("wrong");
        assert!(
            validate_result(&bad, "nonce", &data, AttesterType::VirtCca).is_err(),
            "{pointer}"
        );
    }
    assert!(
        validate_result(
            &valid,
            "nonce",
            &binding_data(&[8; 32]),
            AttesterType::VirtCca
        )
        .is_err()
    );
}
#[test]
fn shipped_yaml_configs_load_with_proxy_defaults() {
    use ratls::common::config::{self, ClientConfig, ServerConfig};
    use std::path::Path;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let server: ServerConfig = config::load(&root.join("config/server.yaml")).unwrap();
    server.validate().unwrap();
    assert_eq!(server.upstream_url, "http://127.0.0.1:8080");
    assert_eq!(server.max_connections, 256);
    assert_eq!(server.listen, "0.0.0.0:31443");
    let client: ClientConfig = config::load(&root.join("config/client.yaml")).unwrap();
    assert_eq!(client.server, "ratls.local:31443");
    assert_eq!(client.gta.user_id, "your-tenant-id");
    assert_eq!(client.gta.api_key, None);
}

#[test]
fn tls_identity_comes_from_connection_target() {
    use ratls::common::{config::ClientConfig, tls};
    let base = serde_json::json!({"server":"ratls.example.com:31443", "tls_ca":"ca.pem",
        "gta":{"url":"https://gta.example.com", "user_id":"test"}});
    for (target, expected) in [
        ("ratls.example.com:31443", "ratls.example.com"),
        ("127.0.0.1:31443", "127.0.0.1"),
        ("[::1]:31443", "::1"),
    ] {
        let mut config: ClientConfig = serde_json::from_value(base.clone()).unwrap();
        config.server = target.into();
        assert_eq!(
            tls::server_name(&config).unwrap(),
            rustls::pki_types::ServerName::try_from(expected.to_owned()).unwrap()
        );
    }
}

#[test]
fn tpm_requires_explicit_type_and_matching_signed_result() {
    let data = binding_data(&[9; 32]);
    let result = json!({"verification_pass":true,"token_body":{
        "nonce_type":"verifier", "eat_nonce":"nonce", "attester_data":data,
        "status":"pass", "tpm":{"attestation_status":"pass"}}});
    validate_result(&result, "nonce", &data, AttesterType::Tpm).unwrap();
    assert!(validate_result(&result, "nonce", &data, AttesterType::VirtCca).is_err());
}

#[test]
fn zero_body_limit_is_rejected() {
    use ratls::common::config::{self, ClientConfig};
    let mut client: ClientConfig = config::load(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/config/client.yaml"
    )))
    .unwrap();
    client.max_body_bytes = 0;
    assert!(client.validate().is_err());
}

#[test]
fn attestation_rejection_keeps_its_category_through_context() {
    use ratls::common::logging;
    let data = binding_data(&[7; 32]);
    let response = json!({"verification_pass":true, "token_body":{
        "nonce_type":"verifier", "eat_nonce":"nonce", "attester_data":data,
        "status":"no_pass", "tpm":{"attestation_status":"no_pass"}}});
    let error = validate_result(&response, "nonce", &data, AttesterType::Tpm)
        .unwrap_err()
        .context("remote attestation rejected");
    assert_eq!(logging::error_category(&error), "attestation_rejected");
}

#[test]
fn connection_lifetime_uses_seconds_and_requires_at_least_30() {
    use ratls::common::config::ClientConfig;
    let mut config: ClientConfig = serde_json::from_value(json!({
        "server":"localhost:31443", "tls_ca":"ca.pem",
        "gta":{"url":"https://localhost:8443", "user_id":"test"}
    }))
    .unwrap();
    assert_eq!(config.connection_ttl_secs, 86400);
    for seconds in [0, 29, u64::MAX] {
        config.connection_ttl_secs = seconds;
        assert!(config.validate().is_err());
    }
    config.connection_ttl_secs = 30;
    config.validate().unwrap();
}

#[test]
fn default_server_limits_and_client_capacity_are_independent() {
    use ratls::common::config::{ClientConfig, ServerConfig};
    let mut server: ServerConfig = serde_json::from_value(json!({
        "listen":"127.0.0.1:31443", "tls_cert":"cert.pem", "tls_key":"key.pem",
        "agent_socket":"agent.sock", "upstream_url":"http://127.0.0.1:8080"
    }))
    .unwrap();
    assert_eq!(server.max_connections, 256);
    server.validate().unwrap();
    server.upstream_timeout_secs = 0;
    assert!(server.validate().is_err());
    let client: ClientConfig = serde_json::from_value(json!({
        "server":"localhost:31443", "tls_ca":"ca.pem",
        "gta":{"url":"http://localhost:8080", "user_id":"test"},
        "https":{"listen":"127.0.0.1:8443", "tls_cert":"cert.pem", "tls_key":"key.pem"}
    }))
    .unwrap();
    assert_eq!(client.max_pending_requests, 16);
}

#[test]
fn removed_client_authentication_configuration_is_rejected() {
    use ratls::common::config::{ClientConfig, ServerConfig};
    let client = json!({"server":"localhost:31443", "tls_ca":"ca.pem",
        "gta":{"url":"https://localhost:8443", "user_id":"test"}});
    for field in ["tls_cert", "tls_key"] {
        let mut legacy = client.clone();
        legacy[field] = json!("legacy.pem");
        assert!(
            serde_json::from_value::<ClientConfig>(legacy).is_err(),
            "{field}"
        );
    }
    let legacy_server = json!({
        "listen":"127.0.0.1:31443", "tls_cert":"cert.pem", "tls_key":"key.pem",
        "agent_socket":"agent.sock", "upstream_url":"http://127.0.0.1:8080", "client_ca":"ca.pem"
    });
    assert!(serde_json::from_value::<ServerConfig>(legacy_server).is_err());
}

#[test]
fn proxy_configuration_and_targets_reject_ambiguous_destinations() {
    use ratls::common::http_proxy::{request_target, upstream_origin};
    for origin in [
        "ftp://example.com",
        "http://user:secret@example.com",
        "http://example.com/api",
        "http://example.com/?x=1",
        "http://example.com/#fragment",
    ] {
        assert!(upstream_origin(origin).is_err(), "{origin}");
    }
    for origin in [
        "http://localhost:8080",
        "https://example.com",
        "http://[::1]:8080/",
    ] {
        assert!(upstream_origin(origin).is_ok(), "{origin}");
    }
    for target in ["https://elsewhere/path", "host:443", "*", "/path#fragment"] {
        assert!(request_target(target).is_err(), "{target}");
    }
    for target in ["/a/../b?x=%2f&x=2", "//other-host/path"] {
        assert_eq!(request_target(target).unwrap().to_string(), target);
    }
}

#[test]
fn removed_queue_settings_are_rejected_instead_of_ignored() {
    use ratls::common::config::{ClientConfig, ServerConfig};
    let server = json!({"listen":"127.0.0.1:31443", "tls_cert":"cert.pem", "tls_key":"key.pem",
        "agent_socket":"agent.sock", "upstream_url":"http://localhost:8080"});
    for field in [
        "consumer_socket",
        "socket_mode",
        "socket_gid",
        "max_queue_messages",
        "max_queue_bytes",
        "max_message_bytes",
    ] {
        let mut old = server.clone();
        old[field] = json!(1);
        assert!(
            serde_json::from_value::<ServerConfig>(old).is_err(),
            "{field}"
        );
    }
    let mut client = json!({"server":"localhost:31443", "tls_ca":"ca.pem",
        "gta":{"url":"http://localhost:8080", "user_id":"test"},
        "https":{"listen":"127.0.0.1:8443", "tls_cert":"cert.pem", "tls_key":"key.pem", "max_queue_messages":16}});
    assert!(serde_json::from_value::<ClientConfig>(client.clone()).is_err());
    client["https"]
        .as_object_mut()
        .unwrap()
        .remove("max_queue_messages");
    client["max_pending_requests"] = json!(0);
    assert!(
        serde_json::from_value::<ClientConfig>(client)
            .unwrap()
            .validate()
            .is_err()
    );
}

#[test]
fn http_ingress_configuration_is_explicit_and_exclusive() {
    use ratls::common::config::ClientConfig;
    let mut value = json!({"server":"localhost:31443", "tls_ca":"ca.pem",
        "gta":{"url":"http://localhost:8080", "user_id":"test"},
        "http":{"listen":"127.0.0.1:10080"}});
    let config: ClientConfig = serde_json::from_value(value.clone()).unwrap();
    config.validate().unwrap();
    assert_eq!(config.max_pending_requests, 16);
    value["max_pending_requests"] = json!(0);
    assert!(
        serde_json::from_value::<ClientConfig>(value.clone())
            .unwrap()
            .validate()
            .is_err()
    );
    value["max_pending_requests"] = json!(16);
    value["https"] =
        json!({"listen":"127.0.0.1:10443", "tls_cert":"cert.pem", "tls_key":"key.pem"});
    assert!(
        serde_json::from_value::<ClientConfig>(value.clone())
            .unwrap()
            .validate()
            .is_err()
    );
    value.as_object_mut().unwrap().remove("https");
    value["http"]["tls_cert"] = json!("unused.pem");
    assert!(serde_json::from_value::<ClientConfig>(value).is_err());
}
