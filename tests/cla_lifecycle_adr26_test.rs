//! Integration tests for ADR 0026 CLA lifecycle invariants and lossless config persistence.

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
