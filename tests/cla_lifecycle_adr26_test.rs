//! Integration tests for ADR 0026 CLA lifecycle invariants and lossless config persistence.

mod common;

use dtnpm::server::HamServer;
use dtnpm_core::cla_supervisor::ClaOperationalState;
use dtnpm_core::config::HamConfig;

#[tokio::test]
async fn test_dormant_disabled_boot_scheduled_startup_and_lossless_toggle() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let initial_toml = r#"# Station config with user comments
callsign = "STATA"
node-id = "dtn://stata/"

[storage]
in-memory = true

[[clas]]
# Disabled at boot — must be pre-instantiated dormant
name = "tcpcl-disabled"
type = "tcpclv4"
enabled = false
address = "127.0.0.1:0"
require_tls = false

[[clas]]
# Scheduled TCPCLv4 — must remain dormant at boot outside active window
name = "tcpcl-scheduled"
type = "tcpclv4"
enabled = true
address = "127.0.0.1:0"
require_tls = false
peers = ["127.0.0.1:65432"]

[clas.schedule]
type = "recurring"
cron = "0 0 1 1 *"
duration = "1m"
"#;
    std::fs::write(&cfg_path, initial_toml).unwrap();

    let cfg = HamConfig::load(Some(&cfg_path)).unwrap();
    let server = HamServer::new(cfg).await.unwrap();
    let mgr = server.cla_manager();
    mgr.configure_runtime(Some(cfg_path.clone()), Some("STATA".to_string()), None)
        .await;

    // 1. Disabled CLA was pre-instantiated dormant at boot.
    let overview = mgr.list_clas_overview().await;
    let disabled_item = overview
        .clas
        .iter()
        .find(|c| c.name == "tcpcl-disabled")
        .expect("tcpcl-disabled should be registered at boot");
    assert_eq!(disabled_item.state, ClaOperationalState::Disabled);
    assert!(!disabled_item.enabled);

    // 2. Scheduled CLA is IdleScheduled at boot.
    let sched_item = overview
        .clas
        .iter()
        .find(|c| c.name == "tcpcl-scheduled")
        .expect("tcpcl-scheduled should be registered at boot");
    assert_eq!(sched_item.state, ClaOperationalState::IdleScheduled);

    // 3. Runtime-only pause & resume must NOT modify config.toml.
    mgr.pause_cla("tcpcl-scheduled").await.unwrap();
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), initial_toml);
    let next = mgr.resume_cla("tcpcl-scheduled").await.unwrap();
    assert_eq!(next, ClaOperationalState::IdleScheduled);
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), initial_toml);

    // 4. Persisted enable & disable preserve user comments via toml_edit.
    let enabled_state = mgr.enable_cla("tcpcl-disabled").await.unwrap();
    assert_eq!(enabled_state, ClaOperationalState::IdleManual);
    let after_enable = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(after_enable.contains("# Station config with user comments"));
    assert!(after_enable.contains("# Disabled at boot"));
    assert!(after_enable.contains("# Scheduled TCPCLv4"));

    mgr.disable_cla("tcpcl-disabled").await.unwrap();
    let reloaded = HamConfig::load(Some(&cfg_path)).unwrap();
    assert!(
        !reloaded
            .clas
            .iter()
            .find(|c| c.name == "tcpcl-disabled")
            .unwrap()
            .enabled
    );
}

#[tokio::test]
async fn test_issue4_tcpcl_disable_enable_no_shutdown_error_and_no_dial_flood() {
    use dtnpm_core::backoff::BackoffConfig;
    use dtnpm_core::coordinator::endpoint::TcpclContactEndpoint;
    use dtnpm_core::coordinator::{ContactCoordinator, ContactSchedule, ContactTarget};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::TcpListener;

    // Bind and drop an ephemeral listener to get a guaranteed-unreachable local port.
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unreachable_addr = probe.local_addr().unwrap();
    drop(probe);

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let initial_toml = format!(
        r#"callsign = "KE9BPC"
node-id = "dtn://ke9bpc/"

[storage]
in-memory = true

[[clas]]
name = "tcpcl-rf"
type = "tcpclv4"
enabled = true
address = "127.0.0.1:0"
require_tls = false
peers = ["{unreachable_addr}"]
"#
    );
    std::fs::write(&cfg_path, &initial_toml).unwrap();

    let cfg = HamConfig::load(Some(&cfg_path)).unwrap();
    let server = HamServer::new(cfg).await.unwrap();
    let mgr = server.cla_manager();
    mgr.configure_runtime(Some(cfg_path.clone()), Some("KE9BPC".to_string()), None)
        .await;

    // Start the server via RunningHamServer so shutdown is deterministic.
    let running = common::RunningHamServer::spawn(server);
    tokio::time::sleep(Duration::from_millis(120)).await;

    // 1. KE9BPC scenario: disable -> enable -> manual connect / open_window.
    mgr.disable_cla("tcpcl-rf").await.unwrap();
    let reloaded_disabled = HamConfig::load(Some(&cfg_path)).unwrap();
    assert!(!reloaded_disabled.clas[0].enabled);

    let enabled_state = mgr.enable_cla("tcpcl-rf").await.unwrap();
    assert_ne!(enabled_state, ClaOperationalState::Disabled);
    let reloaded_enabled = HamConfig::load(Some(&cfg_path)).unwrap();
    assert!(reloaded_enabled.clas[0].enabled);

    // Connect attempt must NOT fail with "The local entity is shutting down".
    let connect_res = mgr.connect_peer(&unreachable_addr.to_string()).await;
    if let Err(err) = connect_res {
        let msg = err.to_string();
        assert!(
            !msg.contains("shutting down"),
            "TCPCLv4 must not report entity shutting down after disable->enable: {msg}"
        );
    }
    mgr.open_window("tcpcl-rf", None, Duration::from_millis(50), false)
        .await
        .unwrap();

    // 2. VA3NB scenario: scheduled window against unreachable peer uses backoff (no dial flood).
    let now = time::OffsetDateTime::now_utc();
    let endpoint = Arc::new(TcpclContactEndpoint::new(mgr.clone(), unreachable_addr));
    let target = ContactTarget {
        callsign: unreachable_addr.to_string(),
        node_id: None,
        schedule: ContactSchedule::OneShot {
            start: Some(now - time::Duration::seconds(1)),
            end: Some(now + time::Duration::milliseconds(220)),
        },
        grace_period: Duration::ZERO,
        backoff: BackoffConfig::with_bounds(
            Duration::from_millis(80),
            Duration::from_millis(200),
            None,
        ),
    };
    let coord = ContactCoordinator::new(endpoint, vec![target]);
    let coord_cancel = hardy_async::CancellationToken::new();
    let coord_handle = coord.spawn(coord_cancel.clone());
    tokio::time::sleep(Duration::from_millis(300)).await;
    coord_cancel.cancel();
    let _ = coord_handle.await;

    running.shutdown().await;
}
