#![cfg(all(feature = "node", feature = "mod-rego-routing"))]

mod common;

use std::sync::Arc;
use std::time::Duration;

use dtnpm::config::{AtlasYamlConfig, HamConfig, StorageConfig};
use dtnpm::server::HamServer;
use dtnpm_core::atlas::{AtlasQueryKind, AtlasRequest, decode_cbor_response, encode_cbor_request};
use dtnpm_core::heard_store::{HeardObservation, HeardSource};
use dtnpm_core::mesh_blocks::{apply_routing_extensions, attach_empty_treb};
use hardy_async::async_trait;
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::services::{Application, ApplicationSink, StatusNotify};
use hardy_bpa::stream::{Receiver, Segment, buffer_stream};
use hardy_bpv7::builder::Builder;
use hardy_bpv7::bundle::Id;
use hardy_bpv7::eid::{Eid, Service as Bpv7Service};
use hardy_bpv7::status_report::ReasonCode;
use time::OffsetDateTime;
use tokio::sync::{OnceCell, mpsc};

struct TestClientApp {
    sink: OnceCell<Box<dyn ApplicationSink>>,
    rx: mpsc::Sender<Vec<u8>>,
}

#[async_trait]
impl Application for TestClientApp {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ApplicationSink>) {
        let _ = self.sink.set(sink);
    }
    async fn on_unregister(&self) {}
    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> hardy_bpa::services::Result<()> {
        let data = buffer_stream(stream, total_len).await?;
        let _ = self.rx.send(data.to_vec()).await;
        Ok(())
    }
    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }
}

#[tokio::test]
async fn test_atlas_service_text_cbor_exclusions_and_rate_limit() {
    let config = HamConfig {
        callsign: Some("F4TEST".to_string()),
        node_id: "dtn://f4test/".to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: dtnpm::config::GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        atlas: AtlasYamlConfig {
            enabled: true,
            grid: Some("JN18".to_string()),
            rate_limit_secs: 2,
            exclude_heard: vec!["HIDDEN1".to_string()],
            ..Default::default()
        },
        ..Default::default()
    };

    let server = HamServer::new(config).await.unwrap();
    let cla_mgr = server.cla_manager().clone();
    let bpa = server.bpa().clone();

    let mut obs_ok = HeardObservation::new("K6ORJ", "merc_hf", "mercury-arq", HeardSource::Beacon);
    obs_ok.snr_db = Some(-3.5);
    obs_ok.grid = Some("CM87".to_string());
    obs_ok.freq_hz = Some(7_102_500);
    cla_mgr.record_heard(obs_ok).await;

    let obs_hidden =
        HeardObservation::new("HIDDEN1", "merc_hf", "mercury-arq", HeardSource::Beacon);
    cla_mgr.record_heard(obs_hidden).await;

    let server_handle = common::RunningHamServer::spawn(server);
    tokio::time::sleep(Duration::from_millis(150)).await;

    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(8);
    let client = Arc::new(TestClientApp {
        sink: OnceCell::new(),
        rx: tx,
    });
    let client_eid = bpa
        .register_application(Bpv7Service::Dtn("atlas-test-client".into()), client.clone())
        .await
        .unwrap();
    let sink = client.sink.get().unwrap();
    let atlas_eid: Eid = "dtn://f4test/atlas".parse().unwrap();

    // 1. Text -> Text
    sink.send(
        atlas_eid.clone(),
        hardy_bpa::Bytes::from_static(b"HEARD 1h"),
        Duration::from_secs(30),
        None,
    )
    .await
    .unwrap();
    let reply1 = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let text1 = String::from_utf8(reply1).unwrap();
    assert!(text1.contains("ATLAS v1 dtn://f4test/ F4TEST"));
    assert!(text1.contains("K6ORJ"));
    assert!(!text1.contains("HIDDEN1"));

    // 2. Rate-limit blocks immediate second request from same source
    sink.send(
        atlas_eid.clone(),
        hardy_bpa::Bytes::from_static(b"SUMMARY"),
        Duration::from_secs(30),
        None,
    )
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(250), rx.recv())
            .await
            .is_err()
    );

    // 3. After rate-limit window, CBOR -> CBOR works
    tokio::time::sleep(Duration::from_secs(2)).await;
    let cbor_req = encode_cbor_request(&AtlasRequest {
        kind: AtlasQueryKind::All,
        max_age_sec: None,
        filter: None,
        limit: None,
    })
    .unwrap();
    sink.send(
        atlas_eid.clone(),
        hardy_bpa::Bytes::from(cbor_req),
        Duration::from_secs(30),
        None,
    )
    .await
    .unwrap();
    let reply2 = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let snap = decode_cbor_response(&reply2).unwrap();
    assert_eq!(snap.node_eid, "dtn://f4test/");
    assert_eq!(snap.grid.as_deref(), Some("JN18"));
    assert_eq!(snap.heard.len(), 1);
    assert_eq!(snap.heard[0].callsign, "K6ORJ");

    // 4. Malformed CBOR is dropped silently; malformed text receives ERR
    tokio::time::sleep(Duration::from_secs(2)).await;
    sink.send(
        atlas_eid.clone(),
        hardy_bpa::Bytes::from_static(&[0xa1, 0x01, 0x18, 0x63]), // invalid CBOR query kind 99
        Duration::from_secs(30),
        None,
    )
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(250), rx.recv())
            .await
            .is_err()
    );

    tokio::time::sleep(Duration::from_secs(2)).await;
    sink.send(
        atlas_eid.clone(),
        hardy_bpa::Bytes::from_static(b"BOGUSCMD"),
        Duration::from_secs(30),
        None,
    )
    .await
    .unwrap();
    let err_reply = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(String::from_utf8(err_reply).unwrap().starts_with("ERR "));

    // 5. Verify APRS/TREB round-trip delivery
    tokio::time::sleep(Duration::from_secs(2)).await;
    let builder = Builder::new(client_eid, atlas_eid).with_lifetime(Duration::from_secs(30));
    let builder = apply_routing_extensions(builder, None, Some("VHF2-2"), None).unwrap();
    let builder = attach_empty_treb(builder).unwrap();
    let (_treb_bundle, treb_bytes) = builder
        .with_payload(std::borrow::Cow::Borrowed(b"SUMMARY"))
        .build(hardy_bpv7::creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let sender_cla = Arc::new(dtnpm_core::NoopSenderCla::default());
    bpa.register_cla(
        "atlas-test-treb-sender".to_string(),
        sender_cla.clone(),
        None,
        Default::default(),
    )
    .await
    .unwrap();
    let cla_sink = sender_cla.sink.get().unwrap();
    let _ = cla_sink
        .dispatch(
            None,
            None,
            &mut hardy_bpa::Bytes::from(treb_bytes.into_vec()),
        )
        .await
        .unwrap();
    cla_sink.unregister().await;
    let treb_reply = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8(treb_reply)
            .unwrap()
            .contains("ATLAS v1 dtn://f4test/")
    );

    sink.unregister().await;
    server_handle.shutdown().await;
}

#[tokio::test]
async fn test_atlas_service_bpsec_strict_policy_and_signed_reply() {
    use dtnpm_core::security::{
        Direction, DirectionalKeyStore, KeyEntry, VerifyPolicy, sign_bundle_with_key,
    };

    let shared_secret = vec![0x42u8; 32];
    let server_ks = DirectionalKeyStore::empty();
    server_ks.set_policy(VerifyPolicy::Strict).unwrap();
    server_ks
        .add_key(
            Direction::Inbound,
            "dtn://f4strict/**".to_string(),
            shared_secret.clone(),
            Some("client-hmac".to_string()),
        )
        .unwrap();
    server_ks
        .add_key(
            Direction::Outbound,
            "dtn://f4strict/**".to_string(),
            shared_secret.clone(),
            Some("server-hmac".to_string()),
        )
        .unwrap();
    let server_ks = Arc::new(server_ks);

    let config = HamConfig {
        callsign: Some("F4STRICT".to_string()),
        node_id: "dtn://f4strict/".to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: dtnpm::config::GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        atlas: AtlasYamlConfig {
            enabled: true,
            rate_limit_secs: 0,
            ..Default::default()
        },
        ..Default::default()
    };

    let server = HamServer::new(config).await.unwrap();
    let bpa = server.bpa().clone();
    let cla_mgr = server.cla_manager().clone();
    let dir = Arc::new(dtnpm_core::atlas::AtlasDirectory::new(
        "dtn://f4strict/",
        Some("F4STRICT".to_string()),
        dtnpm_core::atlas::AtlasConfig {
            rate_limit_secs: 0,
            ..Default::default()
        },
        cla_mgr,
        None,
        None,
    ));
    let strict_svc = Arc::new(dtnpm::atlas_service::DtnpmAtlasService::new(dir, server_ks));
    let _atlas_eid = bpa
        .register_service(Bpv7Service::Dtn("atlas-strict".into()), strict_svc)
        .await
        .unwrap();

    let server_handle = common::RunningHamServer::spawn(server);
    tokio::time::sleep(Duration::from_millis(150)).await;

    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(4);
    let client = Arc::new(TestClientApp {
        sink: OnceCell::new(),
        rx: tx,
    });
    let client_eid = bpa
        .register_application(
            Bpv7Service::Dtn("atlas-strict-client".into()),
            client.clone(),
        )
        .await
        .unwrap();
    let target_eid: Eid = "dtn://f4strict/atlas-strict".parse().unwrap();

    // 1. Unsigned request under Strict policy must be dropped
    let sink = client.sink.get().unwrap();
    sink.send(
        target_eid.clone(),
        hardy_bpa::Bytes::from_static(b"SUMMARY"),
        Duration::from_secs(30),
        None,
    )
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(250), rx.recv())
            .await
            .is_err()
    );

    // 2. Signed request with matching key must succeed
    let builder = Builder::new(client_eid, target_eid).with_lifetime(Duration::from_secs(30));
    let (req_bundle, req_raw) = builder
        .with_payload(std::borrow::Cow::Borrowed(b"SUMMARY"))
        .build(hardy_bpv7::creation_timestamp::CreationTimestamp::now())
        .unwrap();
    let key_entry = KeyEntry {
        id: "client-hmac".to_string(),
        direction: Direction::Outbound,
        pattern: "dtn://f4strict/**".to_string(),
        label: None,
        secret: shared_secret,
        created_at: "2026-12-06T00:00:00Z".to_string(),
    };
    let signed_wire = sign_bundle_with_key(&req_bundle, &req_raw, &key_entry, None).unwrap();
    let sender_cla = Arc::new(dtnpm_core::NoopSenderCla::default());
    bpa.register_cla(
        "atlas-strict-sender".to_string(),
        sender_cla.clone(),
        None,
        Default::default(),
    )
    .await
    .unwrap();
    let cla_sink = sender_cla.sink.get().unwrap();
    let _ = cla_sink
        .dispatch(None, None, &mut hardy_bpa::Bytes::from(signed_wire))
        .await
        .unwrap();
    cla_sink.unregister().await;

    let reply = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8(reply)
            .unwrap()
            .contains("ATLAS v1 dtn://f4strict/")
    );

    sink.unregister().await;
    server_handle.shutdown().await;
}

#[cfg(feature = "web-core")]
#[tokio::test]
async fn test_web_api_atlas_query_on_dtn_only_station() {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    let config = HamConfig {
        callsign: Some("F4WEB".to_string()),
        node_id: "dtn://f4web/".to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: dtnpm::config::GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        web: Some(dtnpm::config::WebConfig {
            address: "127.0.0.1:0".parse().unwrap(),
            static_dir: std::path::PathBuf::from("../dtnpm-web-core/ui/dist"),
            ..Default::default()
        }),
        atlas: AtlasYamlConfig {
            enabled: true,
            grid: Some("JN18".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };

    let server = HamServer::new(config).await.unwrap();
    let mut obs = HeardObservation::new("STATB", "merc_hf", "mercury-arq", HeardSource::Beacon);
    obs.snr_db = Some(5.5);
    obs.grid = Some("JN18".to_string());
    server.cla_manager().record_heard(obs).await;

    server.bpa().start(true).await;
    let dir = Arc::new(dtnpm_core::atlas::AtlasDirectory::new(
        "dtn://f4web/",
        Some("F4WEB".to_string()),
        dtnpm_core::atlas::AtlasConfig {
            grid: Some("JN18".to_string()),
            ..Default::default()
        },
        server.cla_manager(),
        None,
        None,
    ));
    let atlas_svc = Arc::new(dtnpm::atlas_service::DtnpmAtlasService::new(
        dir,
        server.keystore(),
    ));
    server
        .bpa()
        .register_service(Bpv7Service::Dtn("atlas".into()), atlas_svc)
        .await
        .unwrap();

    let router = server.create_web_router().await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/atlas/query")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "target_eid": "dtn://f4web/atlas",
                "kind": "all",
                "timeout_sec": 5
            })
            .to_string(),
        ))
        .unwrap();

    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["node_eid"], "dtn://f4web/");
    assert_eq!(json["heard"].as_array().unwrap().len(), 1);
    assert_eq!(json["heard"][0]["callsign"], "STATB");

    server.shutdown().await;
}
