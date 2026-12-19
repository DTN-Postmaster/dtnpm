#![cfg(all(feature = "node", feature = "cla-file", feature = "mod-rego-routing"))]

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use dtnpm::HamServer;
use dtnpm::config::cla::{ClaConfig, ClaType};
use dtnpm::config::{GrpcConfig, HamConfig, StorageConfig};
use dtnpm_core::mesh_blocks::apply_routing_extensions;
use hardy_bpv7::builder::Builder;
use hardy_bpv7::creation_timestamp::CreationTimestamp;
use hardy_bpv7::eid::Eid;
use serde_json::json;
use tempfile::tempdir;

fn file_cla_test_config(callsign: &str, clas: Vec<ClaConfig>) -> HamConfig {
    HamConfig {
        callsign: Some(callsign.to_string()),
        node_id: format!("dtn://{}/", callsign.to_ascii_lowercase()),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        clas,
        ..Default::default()
    }
}

fn build_bundle(src: &str, dst: &str, payload: &[u8], aprs_path: Option<&str>) -> Vec<u8> {
    let src_eid: Eid = src.parse().expect("valid src eid");
    let dst_eid: Eid = dst.parse().expect("valid dst eid");
    let builder = Builder::new(src_eid, dst_eid).with_payload(payload.to_vec().into());
    let builder =
        apply_routing_extensions(builder, Some(8), aprs_path, None).expect("apply extensions");
    let (_bundle, raw) = builder
        .build(CreationTimestamp::now())
        .expect("build bundle");
    raw.to_vec()
}

fn extract_payload_bytes(path: &Path) -> Vec<u8> {
    let raw = std::fs::read(path).expect("read forwarded bundle");
    let parsed = hardy_bpv7::parse::parse(raw.clone().into()).expect("valid BPv7 bundle");
    let p_block = parsed
        .bundle
        .blocks
        .get(&1)
        .expect("bundle has payload block");
    let r = p_block.payload_range();
    raw[r.start as usize..r.end as usize].to_vec()
}

fn list_regular_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

async fn wait_for_file_count(dir: &Path, expected: usize, timeout: Duration) -> Vec<PathBuf> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let files = list_regular_files(dir);
        if files.len() >= expected {
            return files;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {expected} file(s) in {} (found {})",
            dir.display(),
            files.len()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn test_multiple_file_clas_direct_and_outbox_routing() {
    let tmp = tempdir().expect("tempdir");
    let dir_a_out = tmp.path().join("usb/outbox");
    let dir_a_in = tmp.path().join("usb/inbox");
    let dir_b_out = tmp.path().join("ext/outbox");
    let dir_b_in = tmp.path().join("ext/inbox");

    let yaml = format!(
        r#"
callsign: "F4TEST"
node-id: "dtn://f4test/"
storage:
  in-memory: true
grpc:
  enabled: false
clas:
  - name: "usb-club"
    type: "file-cla"
    aliases: ["USB"]
    outbox: "{}"
    peers:
      "dtn://f4usb/": "{}"
  - name: "ext-bridge"
    type: "file"
    aliases: ["EXT"]
    outbox: "{}"
    peers:
      "dtn://f4ext/": "{}"
"#,
        dir_a_out.display(),
        dir_a_in.display(),
        dir_b_out.display(),
        dir_b_in.display(),
    );
    let cfg_path = tmp.path().join("config.yaml");
    std::fs::write(&cfg_path, yaml).expect("write config.yaml");

    let config = HamConfig::load(Some(&cfg_path)).expect("load config");
    assert_eq!(config.clas.len(), 2);
    assert_eq!(config.clas[0].effective_aliases(), vec!["FILE", "USB"]);
    assert_eq!(config.clas[1].effective_aliases(), vec!["EXT", "FILE"]);

    let server = HamServer::new(config).await.expect("server starts");
    server.bpa().start(false).await;

    // Give the directory watcher a moment to install before dropping the file.
    tokio::time::sleep(Duration::from_millis(150)).await;

    let raw = build_bundle(
        "dtn://f4src/app",
        "dtn://f4ext/chat",
        b"hello-ext-cla",
        None,
    );
    let drop_path = dir_a_out.join("bundle_to_ext.bpv7");
    std::fs::write(&drop_path, &raw).expect("drop bundle into usb outbox");

    let inbox_files = wait_for_file_count(&dir_b_in, 1, Duration::from_secs(8)).await;
    assert_eq!(inbox_files.len(), 1);
    assert!(
        list_regular_files(&dir_a_in).is_empty(),
        "usb inbox should remain empty"
    );

    // Outbox file should be deleted after dispatch.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while drop_path.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !drop_path.exists(),
        "outbox file should be deleted after dispatch"
    );

    let forwarded_bytes = std::fs::read(&inbox_files[0]).expect("read forwarded bundle");
    let parsed =
        hardy_bpv7::parse::parse(forwarded_bytes.clone().into()).expect("valid BPv7 bundle");
    assert_eq!(
        parsed.bundle.primary.destination.to_string(),
        "dtn://f4ext/chat"
    );
    let p_range = parsed
        .bundle
        .blocks
        .get(&1)
        .expect("bundle has payload block")
        .payload_range();
    assert_eq!(
        &forwarded_bytes[p_range.start as usize..p_range.end as usize],
        b"hello-ext-cla"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn test_multiple_file_clas_aprs_alias_routing() {
    let tmp = tempdir().expect("tempdir");
    let usb_in = tmp.path().join("usb_inbox");
    let ext_in = tmp.path().join("ext_inbox");
    let ingest_out = tmp.path().join("ingest_outbox");

    let config = file_cla_test_config(
        "F4APRS",
        vec![
            ClaConfig {
                name: "usb-club".to_string(),
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "file-cla".to_string(),
                    config: json!({
                        "peers": {
                            "dtn://f4usb/": usb_in
                        }
                    }),
                },
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: vec!["USB".to_string()],
                enabled: true,
                modem_process: None,
                cat_control: None,
            },
            ClaConfig {
                name: "ext-bridge".to_string(),
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "file".to_string(),
                    config: json!({
                        "peers": {
                            "dtn://f4ext/": ext_in
                        }
                    }),
                },
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: vec!["EXT".to_string()],
                enabled: true,
                modem_process: None,
                cat_control: None,
            },
            ClaConfig {
                name: "ingest-spool".to_string(),
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "file-cla".to_string(),
                    config: json!({
                        "outbox": ingest_out
                    }),
                },
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: Vec::new(),
                enabled: true,
                modem_process: None,
                cat_control: None,
            },
        ],
    );

    let server = HamServer::new(config).await.expect("server starts");
    server.bpa().start(false).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 1. USB1-1 -> only usb-club
    let b_usb = build_bundle(
        "dtn://f4src/app",
        "dtn://f4remote/chat",
        b"only-usb",
        Some("USB1-1"),
    );
    std::fs::write(ingest_out.join("01_usb.bpv7"), b_usb).expect("write usb bundle");
    wait_for_file_count(&usb_in, 1, Duration::from_secs(8)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        list_regular_files(&ext_in).len(),
        0,
        "USB1-1 must not leak to ext-bridge"
    );

    // 2. EXT1-1 -> only ext-bridge
    let b_ext = build_bundle(
        "dtn://f4src/app",
        "dtn://f4remote/chat",
        b"only-ext",
        Some("EXT1-1"),
    );
    std::fs::write(ingest_out.join("02_ext.bpv7"), b_ext).expect("write ext bundle");
    wait_for_file_count(&ext_in, 1, Duration::from_secs(8)).await;
    assert_eq!(
        list_regular_files(&usb_in).len(),
        1,
        "EXT1-1 must not leak to usb-club"
    );

    // 3. FILE1-1 -> automatic 'FILE' transport alias reaches BOTH file-cla instances
    let b_file = build_bundle(
        "dtn://f4src/app",
        "dtn://f4remote/chat",
        b"both-file",
        Some("FILE1-1"),
    );
    std::fs::write(ingest_out.join("03_file.bpv7"), b_file).expect("write file bundle");
    wait_for_file_count(&usb_in, 2, Duration::from_secs(8)).await;
    wait_for_file_count(&ext_in, 2, Duration::from_secs(8)).await;

    let mut usb_payloads: Vec<Vec<u8>> = list_regular_files(&usb_in)
        .iter()
        .map(|p| extract_payload_bytes(p))
        .collect();
    usb_payloads.sort();
    assert_eq!(
        usb_payloads,
        vec![b"both-file".to_vec(), b"only-usb".to_vec()],
        "usb_in should contain exactly only-usb and both-file"
    );

    let mut ext_payloads: Vec<Vec<u8>> = list_regular_files(&ext_in)
        .iter()
        .map(|p| extract_payload_bytes(p))
        .collect();
    ext_payloads.sort();
    assert_eq!(
        ext_payloads,
        vec![b"both-file".to_vec(), b"only-ext".to_vec()],
        "ext_in should contain exactly only-ext and both-file"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn test_file_cla_fails_startup_on_uncreatable_path() {
    let tmp = tempdir().expect("tempdir");
    let blocked = tmp.path().join("blocked");
    std::fs::write(&blocked, b"not a directory").expect("create blocking file");

    let config = file_cla_test_config(
        "F4FAIL",
        vec![ClaConfig {
            name: "broken-usb".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "outbox": blocked
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: vec!["USB".to_string()],
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );

    let err = match HamServer::new(config).await {
        Ok(_) => panic!("expected startup failure when file-cla outbox is a regular file"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("broken-usb"),
        "error should mention CLA name 'broken-usb', got: {msg}"
    );
}

#[tokio::test]
async fn test_file_cla_rejects_unknown_config_field() {
    let tmp = tempdir().expect("tempdir");
    let config = file_cla_test_config(
        "F4TYPO",
        vec![ClaConfig {
            name: "typo-usb".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "inbox": tmp.path().join("wrong_key")
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: vec!["USB".to_string()],
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );

    let err = match HamServer::new(config).await {
        Ok(_) => panic!("expected startup failure on unknown file-cla field 'inbox'"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("typo-usb") && msg.contains("inbox"),
        "error should mention CLA name and unknown field 'inbox', got: {msg}"
    );
}

#[tokio::test]
async fn test_file_cla_rejects_outbox_inbox_overlap_and_duplicate_outbox() {
    let tmp = tempdir().expect("tempdir");
    let shared = tmp.path().join("shared_dir");

    // 1. Same directory configured as both outbox and peer inbox (forwarding loop)
    let loop_cfg = file_cla_test_config(
        "F4LOOP",
        vec![ClaConfig {
            name: "loop-cla".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "outbox": shared,
                    "peers": {
                        "dtn://f4peer/": shared
                    }
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );
    let err = match HamServer::new(loop_cfg).await {
        Ok(_) => panic!("expected startup failure when outbox == inbox"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("loop"),
        "expected loop error, got: {err}"
    );

    // 2. Two file-cla instances watching the same outbox
    let dup_out = tmp.path().join("dup_outbox");
    let dup_cfg = file_cla_test_config(
        "F4DUP",
        vec![
            ClaConfig {
                name: "usb-1".to_string(),
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "file-cla".to_string(),
                    config: json!({ "outbox": dup_out }),
                },
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: Vec::new(),
                enabled: true,
                modem_process: None,
                cat_control: None,
            },
            ClaConfig {
                name: "usb-2".to_string(),
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "file".to_string(),
                    config: json!({ "outbox": dup_out }),
                },
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: Vec::new(),
                enabled: true,
                modem_process: None,
                cat_control: None,
            },
        ],
    );
    let err = match HamServer::new(dup_cfg).await {
        Ok(_) => panic!("expected startup failure on duplicate outbox"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("usb-2") && err.to_string().contains("already watched"),
        "expected duplicate outbox error, got: {err}"
    );
}

#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_crossover_stata_statb_bidirectional_dtnsend_dtnprint() {
    use std::io::Write;
    use std::net::TcpListener;
    use std::process::{Command, Stdio};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    use tokio::process::Command as AsyncCommand;

    let tmp = tempdir().expect("tempdir");
    let a_to_b = tmp.path().join("link/a_to_b");
    let b_to_a = tmp.path().join("link/b_to_a");

    let grpc_a = TcpListener::bind("127.0.0.1:0")
        .expect("bind grpc_a")
        .local_addr()
        .expect("local_addr a")
        .port();
    let grpc_b = TcpListener::bind("127.0.0.1:0")
        .expect("bind grpc_b")
        .local_addr()
        .expect("local_addr b")
        .port();

    let stata_yaml = format!(
        r#"callsign: "STATA"
node-id: "dtn://stata/"
storage:
  in-memory: true
grpc:
  enabled: true
  address: "127.0.0.1:{grpc_a}"
  auth:
    enabled: false
clas:
  - name: "file-link-statb"
    type: "file-cla"
    aliases: ["USB"]
    outbox: "{}"
    peers:
      "dtn://statb/": "{}"
"#,
        b_to_a.display(),
        a_to_b.display()
    );
    let statb_yaml = format!(
        r#"callsign: "STATB"
node-id: "dtn://statb/"
storage:
  in-memory: true
grpc:
  enabled: true
  address: "127.0.0.1:{grpc_b}"
  auth:
    enabled: false
clas:
  - name: "file-link-stata"
    type: "file-cla"
    aliases: ["USB"]
    outbox: "{}"
    peers:
      "dtn://stata/": "{}"
"#,
        a_to_b.display(),
        b_to_a.display()
    );

    let stata_cfg_path = tmp.path().join("stata-file-cla.yaml");
    let statb_cfg_path = tmp.path().join("statb-file-cla.yaml");
    std::fs::write(&stata_cfg_path, &stata_yaml).expect("write stata yaml");
    std::fs::write(&statb_cfg_path, &statb_yaml).expect("write statb yaml");

    let cfg_a = HamConfig::load(Some(&stata_cfg_path)).expect("load stata config");
    let cfg_b = HamConfig::load(Some(&statb_cfg_path)).expect("load statb config");

    let srv_a = HamServer::new(cfg_a).await.expect("srv_a");
    let h_a = common::RunningHamServer::spawn(srv_a);

    let srv_b = HamServer::new(cfg_b).await.expect("srv_b");
    let h_b = common::RunningHamServer::spawn(srv_b);

    // Wait for gRPC servers to bind, then give file watchers a brief settle.
    async fn wait_for_tcp_port(port: u16, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for TCP port {port}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    tokio::join!(
        wait_for_tcp_port(grpc_a, Duration::from_secs(5)),
        wait_for_tcp_port(grpc_b, Duration::from_secs(5)),
    );
    tokio::time::sleep(Duration::from_millis(150)).await;

    let mut print_b = AsyncCommand::new(env!("CARGO_BIN_EXE_dtnprint"))
        .env("HOME", tmp.path())
        .args(["-p", &grpc_b.to_string(), "-s", "incoming", "-v"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dtnprint on STATB");
    let stdout_b = print_b.stdout.take().expect("dtnprint B stdout");
    let mut stderr_b = print_b.stderr.take().expect("dtnprint B stderr");

    let mut print_a = AsyncCommand::new(env!("CARGO_BIN_EXE_dtnprint"))
        .env("HOME", tmp.path())
        .args(["-p", &grpc_a.to_string(), "-s", "incoming", "-v"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dtnprint on STATA");
    let stdout_a = print_a.stdout.take().expect("dtnprint A stdout");
    let mut stderr_a = print_a.stderr.take().expect("dtnprint A stderr");

    // Wait for both dtnprint services to register on their respective BPAs.
    tokio::time::sleep(Duration::from_millis(400)).await;

    let send_via_dtnsend =
        |grpc_port: u16, sender: &str, receiver: &str, extra: &[&str], payload: &str| {
            let mut args = vec![
                "-p".to_string(),
                grpc_port.to_string(),
                "-s".to_string(),
                sender.to_string(),
                "-r".to_string(),
                receiver.to_string(),
            ];
            for e in extra {
                args.push((*e).to_string());
            }
            let mut child = Command::new(env!("CARGO_BIN_EXE_dtnsend"))
                .env("HOME", tmp.path())
                .args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn dtnsend");
            child
                .stdin
                .take()
                .expect("dtnsend stdin")
                .write_all(payload.as_bytes())
                .expect("write dtnsend payload");
            let out = child.wait_with_output().expect("wait dtnsend");
            assert!(
                out.status.success(),
                "dtnsend failed for '{payload}': {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

    let msg_ab_direct = "Hello STATB from STATA via file-cla";
    let msg_ab_usb = "APRS USB1-1 STATA -> STATB";
    let msg_ba_direct = "Hello STATA from STATB via file-cla";
    let msg_ba_file = "APRS FILE1-1 STATB -> STATA";

    // STATA -> STATB (direct + APRS USB1-1)
    send_via_dtnsend(
        grpc_a,
        "dtn://stata/cli",
        "dtn://statb/incoming",
        &[],
        msg_ab_direct,
    );
    send_via_dtnsend(
        grpc_a,
        "dtn://stata/cli",
        "dtn://statb/incoming",
        &["--aprs-path", "USB1-1"],
        msg_ab_usb,
    );

    // STATB -> STATA (direct + APRS FILE1-1)
    send_via_dtnsend(
        grpc_b,
        "dtn://statb/cli",
        "dtn://stata/incoming",
        &[],
        msg_ba_direct,
    );
    send_via_dtnsend(
        grpc_b,
        "dtn://statb/cli",
        "dtn://stata/incoming",
        &["--aprs-path", "FILE1-1"],
        msg_ba_file,
    );

    let read_until = |pipe: tokio::process::ChildStdout, expected: Vec<&'static str>| async move {
        let mut reader = BufReader::new(pipe);
        let mut collected = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(12), async {
            let mut line = String::new();
            while !expected.iter().all(|needle| collected.contains(needle)) {
                line.clear();
                let n = reader.read_line(&mut line).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                collected.push_str(&line);
            }
        })
        .await;
        collected
    };

    let (out_b, out_a) = tokio::join!(
        read_until(stdout_b, vec![msg_ab_direct, msg_ab_usb]),
        read_until(stdout_a, vec![msg_ba_direct, msg_ba_file]),
    );

    let _ = print_b.kill().await;
    let _ = print_b.wait().await;
    let _ = print_a.kill().await;
    let _ = print_a.wait().await;

    let mut err_b = String::new();
    let _ = stderr_b.read_to_string(&mut err_b).await;
    let mut err_a = String::new();
    let _ = stderr_a.read_to_string(&mut err_a).await;

    assert!(
        out_b.contains(msg_ab_direct) && out_b.contains(msg_ab_usb),
        "STATB dtnprint missing STATA bundles: stdout={out_b:?}, stderr={err_b:?}"
    );
    assert!(
        out_a.contains(msg_ba_direct) && out_a.contains(msg_ba_file),
        "STATA dtnprint missing STATB bundles: stdout={out_a:?}, stderr={err_a:?}"
    );

    common::shutdown_all([h_a, h_b]).await;
}

#[tokio::test]
async fn test_file_cla_rejects_shared_peer_inbox_within_same_cla() {
    let tmp = tempdir().expect("tempdir");
    let shared_inbox = tmp.path().join("shared_inbox");

    let cfg = file_cla_test_config(
        "F4SHARE",
        vec![ClaConfig {
            name: "shared-usb".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "peers": {
                        "dtn://f4peer1/": shared_inbox,
                        "dtn://f4peer2/": shared_inbox
                    }
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );

    let err = match HamServer::new(cfg).await {
        Ok(_) => panic!("expected startup failure when two peers share an inbox directory"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("shared-usb") && msg.contains("distinct inbox"),
        "expected distinct inbox error mentioning 'shared-usb', got: {msg}"
    );
}

#[tokio::test]
async fn test_file_cla_enforces_max_bundle_size() {
    let tmp = tempdir().expect("tempdir");

    // 1. max-bundle-size = 0 must be rejected at startup
    let zero_cfg = file_cla_test_config(
        "F4ZERO",
        vec![ClaConfig {
            name: "zero-cap".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "max-bundle-size": 0,
                    "outbox": tmp.path().join("zero_out")
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );
    let err = match HamServer::new(zero_cfg).await {
        Ok(_) => panic!("expected startup failure for max-bundle-size = 0"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("zero-cap") && msg.contains("max-bundle-size"),
        "expected error mentioning CLA name and max-bundle-size, got: {msg}"
    );

    // 2. Oversized file (> 1KB) is skipped unread, while valid small bundle dispatches
    let outbox = tmp.path().join("cap_outbox");
    let inbox = tmp.path().join("cap_inbox");
    let cap_cfg = file_cla_test_config(
        "F4CAPNODE",
        vec![ClaConfig {
            name: "capped-usb".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "max-bundle-size": "1KB",
                    "outbox": outbox,
                    "peers": {
                        "dtn://f4cap/": inbox
                    }
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );

    let server = HamServer::new(cap_cfg).await.expect("server starts");
    server.bpa().start(false).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let over_cap_path = outbox.join("01_over_cap.bpv7");
    std::fs::write(&over_cap_path, vec![0xAAu8; 2048]).expect("write oversized file");

    let valid_bundle = build_bundle("dtn://f4src/app", "dtn://f4cap/chat", b"fits", None);
    assert!(valid_bundle.len() < 1024);
    std::fs::write(outbox.join("02_under_cap.bpv7"), valid_bundle).expect("write valid bundle");

    let inbox_files = wait_for_file_count(&inbox, 1, Duration::from_secs(8)).await;
    assert_eq!(inbox_files.len(), 1);
    assert_eq!(extract_payload_bytes(&inbox_files[0]), b"fits");
    assert!(
        over_cap_path.exists(),
        "oversized file must be skipped in place, not deleted"
    );
    assert!(
        !outbox.join("refused").join("01_over_cap.bpv7").exists(),
        "oversized file must not be moved to refused/"
    );

    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn test_file_cla_creates_spool_dirs_with_0700_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().expect("tempdir");
    let outbox = tmp.path().join("secure_spool/outbox");
    let inbox = tmp.path().join("secure_spool/inbox");

    let cfg = file_cla_test_config(
        "F4PERM",
        vec![ClaConfig {
            name: "perm-usb".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "outbox": outbox,
                    "peers": {
                        "dtn://f4peer/": inbox
                    }
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );

    let server = HamServer::new(cfg).await.expect("server starts");
    let out_mode = std::fs::metadata(&outbox)
        .expect("outbox metadata")
        .permissions()
        .mode()
        & 0o777;
    let in_mode = std::fs::metadata(&inbox)
        .expect("inbox metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(out_mode, 0o700, "outbox should be created with 0700");
    assert_eq!(in_mode, 0o700, "inbox should be created with 0700");
    server.shutdown().await;

    // Also verify failed overlap validation cleans up newly created directories.
    let overlap_dir = tmp.path().join("stray_overlap/dir");
    let bad_cfg = file_cla_test_config(
        "F4BAD",
        vec![ClaConfig {
            name: "stray-cla".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "outbox": overlap_dir,
                    "peers": {
                        "dtn://f4peer/": overlap_dir
                    }
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );
    assert!(HamServer::new(bad_cfg).await.is_err());
    assert!(
        !tmp.path().join("stray_overlap").exists(),
        "newly created spool directories should be cleaned up on validation failure"
    );
}

#[tokio::test]
async fn test_file_cla_rejects_dangerous_and_refused_paths() {
    let tmp = tempdir().expect("tempdir");

    // 1. Empty outbox path
    let empty_cfg = file_cla_test_config(
        "F4EMPTY",
        vec![ClaConfig {
            name: "empty-cla".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({ "outbox": "" }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );
    let err = match HamServer::new(empty_cfg).await {
        Ok(_) => panic!("expected empty outbox rejection"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("empty"), "got: {err}");

    // 2. '.' outbox path
    let dot_cfg = file_cla_test_config(
        "F4DOT",
        vec![ClaConfig {
            name: "dot-cla".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({ "outbox": "." }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );
    let err = match HamServer::new(dot_cfg).await {
        Ok(_) => panic!("expected '.' outbox rejection"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("'.'"), "got: {err}");

    // 3. outbox == station storage.data-dir
    let data_dir = tmp.path().join("station_data");
    let mut data_dir_cfg = file_cla_test_config(
        "F4DATA",
        vec![ClaConfig {
            name: "data-cla".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({ "outbox": data_dir }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );
    data_dir_cfg.storage.in_memory = false;
    data_dir_cfg.storage.data_dir = Some(data_dir);
    let err = match HamServer::new(data_dir_cfg).await {
        Ok(_) => panic!("expected data-dir outbox rejection"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("station storage"), "got: {err}");

    // 4. Second CLA watching <first_outbox>/refused
    let first_out = tmp.path().join("first_out");
    let refused_out = first_out.join("refused");
    let refused_cfg = file_cla_test_config(
        "F4REF",
        vec![
            ClaConfig {
                name: "first-cla".to_string(),
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "file-cla".to_string(),
                    config: json!({ "outbox": first_out }),
                },
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: Vec::new(),
                enabled: true,
                modem_process: None,
                cat_control: None,
            },
            ClaConfig {
                name: "refused-cla".to_string(),
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "file-cla".to_string(),
                    config: json!({ "outbox": refused_out }),
                },
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: Vec::new(),
                enabled: true,
                modem_process: None,
                cat_control: None,
            },
        ],
    );
    let err = match HamServer::new(refused_cfg).await {
        Ok(_) => panic!("expected refused/ quarantine overlap rejection"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("refused/"), "got: {err}");

    // 5. '~' ($HOME) and '/' (root) outbox paths
    for dangerous in ["~", "/"] {
        let cfg = file_cla_test_config(
            "F4DANG",
            vec![ClaConfig {
                name: "dangerous-cla".to_string(),
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "file-cla".to_string(),
                    config: json!({ "outbox": dangerous }),
                },
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: Vec::new(),
                enabled: true,
                modem_process: None,
                cat_control: None,
            }],
        );
        let err = match HamServer::new(cfg).await {
            Ok(_) => panic!("expected protected directory rejection for '{dangerous}'"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("refused/"),
            "expected protected dir error for '{dangerous}', got: {err}"
        );
    }
}

#[tokio::test]
async fn test_file_cla_toml_hamconfig_load_with_dtn_and_ipn_peers() {
    let tmp = tempdir().expect("tempdir");
    let outbox = tmp.path().join("toml_outbox");
    let dtn_inbox = tmp.path().join("toml_dtn_inbox");
    let ipn_inbox = tmp.path().join("toml_ipn_inbox");

    let toml_str = format!(
        r#"
callsign = "F4TOML"
node-id = "dtn://f4toml/"

[storage]
in-memory = true

[grpc]
enabled = false

[[clas]]
name = "file-toml"
type = "file-cla"
aliases = ["USB"]
max-bundle-size = "1MB"
outbox = "{}"

[clas.peers]
"dtn://f4usb/" = "{}"
"ipn:42.0" = "{}"
"#,
        outbox.display(),
        dtn_inbox.display(),
        ipn_inbox.display(),
    );

    let cfg_path = tmp.path().join("dtnpm.toml");
    std::fs::write(&cfg_path, toml_str).expect("write dtnpm.toml");

    let config = HamConfig::load(Some(&cfg_path)).expect("load TOML config");
    assert_eq!(config.clas.len(), 1);
    assert_eq!(config.clas[0].effective_aliases(), vec!["FILE", "USB"]);

    let server = HamServer::new(config).await.expect("server starts");
    server.bpa().start(false).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let raw = build_bundle("dtn://f4src/app", "ipn:42.1", b"hello-ipn-toml", None);
    std::fs::write(outbox.join("to_ipn.bpv7"), raw).expect("write outbox bundle");

    let inbox_files = wait_for_file_count(&ipn_inbox, 1, Duration::from_secs(8)).await;
    assert_eq!(inbox_files.len(), 1);
    assert_eq!(extract_payload_bytes(&inbox_files[0]), b"hello-ipn-toml");
    assert!(list_regular_files(&dtn_inbox).is_empty());

    server.shutdown().await;
}

#[tokio::test]
async fn test_file_cla_rejects_non_object_config_payload() {
    let cfg = file_cla_test_config(
        "F4NONOBJ",
        vec![ClaConfig {
            name: "bad-payload".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!(["not", "an", "object"]),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );

    let err = match HamServer::new(cfg).await {
        Ok(_) => panic!("expected startup failure on non-object file-cla config"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("bad-payload") && msg.contains("mapping/object"),
        "expected error mentioning CLA name and mapping/object, got: {msg}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_file_cla_rejects_permissive_dir_unless_opted_in() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().expect("tempdir");
    let outbox = tmp.path().join("perm_755_outbox");
    let inbox = tmp.path().join("perm_755_inbox");
    std::fs::create_dir_all(&outbox).expect("create outbox");
    std::fs::create_dir_all(&inbox).expect("create inbox");
    std::fs::set_permissions(&outbox, std::fs::Permissions::from_mode(0o755))
        .expect("chmod outbox");
    std::fs::set_permissions(&inbox, std::fs::Permissions::from_mode(0o755)).expect("chmod inbox");

    let strict_cfg = file_cla_test_config(
        "F4STRICT",
        vec![ClaConfig {
            name: "permissive-usb".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "outbox": outbox,
                    "peers": { "dtn://f4peer/": inbox }
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );
    let err = match HamServer::new(strict_cfg).await {
        Ok(_) => panic!("expected startup failure on 0755 spool dir without opt-in"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("0700") && msg.contains("allow-permissive-spool"),
        "expected chmod 0700 / opt-in error, got: {msg}"
    );

    let opted_in_cfg = file_cla_test_config(
        "F4OPTIN",
        vec![ClaConfig {
            name: "permissive-usb".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "outbox": outbox,
                    "peers": { "dtn://f4peer/": inbox },
                    "allow-permissive-spool": true
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );
    let server = HamServer::new(opted_in_cfg)
        .await
        .expect("server starts when allow-permissive-spool is true");
    server.shutdown().await;
}

#[cfg(feature = "cli")]
#[test]
fn test_dtnpm_check_config_dry_run() {
    use std::process::Command;

    let tmp = tempdir().expect("tempdir");
    let missing_out = tmp.path().join("check_only_spool/outbox");
    let missing_in = tmp.path().join("check_only_spool/inbox");
    let valid_toml = tmp.path().join("valid.toml");
    std::fs::write(
        &valid_toml,
        format!(
            r#"
node-id = "dtn://f4check/"

[[clas]]
name = "file-check"
type = "file-cla"
aliases = ["USB"]
outbox = "{}"

[clas.peers]
"dtn://f4usb/" = "{}"
"#,
            missing_out.display(),
            missing_in.display()
        ),
    )
    .expect("write valid.toml");

    let ok_out = Command::new(env!("CARGO_BIN_EXE_dtnpm"))
        .args(["-c", &valid_toml.display().to_string(), "check-config"])
        .output()
        .expect("run dtnpm check-config");
    assert!(
        ok_out.status.success(),
        "expected check-config success: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok_out.stdout);
    assert!(stdout.contains("Configuration OK"));
    assert!(stdout.contains("file-check"));
    assert!(
        !tmp.path().join("check_only_spool").exists(),
        "check-config must not create spool directories"
    );

    let bad_toml = tmp.path().join("bad.toml");
    let loop_dir = tmp.path().join("loop_dir");
    std::fs::write(
        &bad_toml,
        format!(
            r#"
node-id = "dtn://f4badcheck/"

[[clas]]
name = "bad-loop"
type = "file-cla"
outbox = "{}"

[clas.peers]
"dtn://f4peer/" = "{}"
"#,
            loop_dir.display(),
            loop_dir.display()
        ),
    )
    .expect("write bad.toml");

    let bad_out = Command::new(env!("CARGO_BIN_EXE_dtnpm"))
        .args(["-c", &bad_toml.display().to_string(), "check-config"])
        .output()
        .expect("run dtnpm check-config on bad.toml");
    assert!(!bad_out.status.success(), "expected check-config failure");
}

#[tokio::test]
async fn test_file_cla_startup_sweep_and_corrupt_bundle_disposal() {
    let tmp = tempdir().expect("tempdir");
    let outbox = tmp.path().join("sweep_outbox");
    let inbox = tmp.path().join("sweep_inbox");

    std::fs::create_dir_all(&outbox).expect("create outbox");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&outbox, std::fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 outbox");
    }

    // 1. Pre-populate outbox before HamServer starts to verify startup sweep.
    let pre_path = outbox.join("00_preexisting.bpv7");
    let pre_raw = build_bundle("dtn://f4src/app", "dtn://f4peer/chat", b"from-sweep", None);
    std::fs::write(&pre_path, pre_raw).expect("write pre-existing bundle");

    let cfg = file_cla_test_config(
        "F4SWEEP",
        vec![ClaConfig {
            name: "sweep-usb".to_string(),
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "file-cla".to_string(),
                config: json!({
                    "outbox": outbox,
                    "peers": {
                        "dtn://f4peer/": inbox
                    }
                }),
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
    );

    let server = HamServer::new(cfg).await.expect("server starts");
    server.bpa().start(false).await;

    let inbox_files = wait_for_file_count(&inbox, 1, Duration::from_secs(8)).await;
    assert_eq!(inbox_files.len(), 1);
    assert_eq!(extract_payload_bytes(&inbox_files[0]), b"from-sweep");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while pre_path.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !pre_path.exists(),
        "pre-existing outbox file should be deleted after startup sweep"
    );

    // 2. Drop corrupt non-CBOR bytes: hardy-bpa treats invalid complete bundles as
    //    Disposed/Accepted (removes from outbox without forwarding to inbox).
    let corrupt_path = outbox.join("bad_cbor.bpv7");
    std::fs::write(&corrupt_path, b"not-valid-cbor-bundle-bytes").expect("write corrupt file");

    let c_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while corrupt_path.exists() && tokio::time::Instant::now() < c_deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !corrupt_path.exists(),
        "corrupt bundle should be disposed from outbox"
    );
    assert_eq!(
        list_regular_files(&inbox).len(),
        1,
        "corrupt bundle must not be forwarded to inbox"
    );

    // 3. Verify the watcher and BPA remain healthy and forward a subsequent valid bundle.
    let follow_raw = build_bundle(
        "dtn://f4src/app",
        "dtn://f4peer/chat",
        b"after-corrupt",
        None,
    );
    std::fs::write(outbox.join("02_after_corrupt.bpv7"), follow_raw)
        .expect("write follow-up valid bundle");
    let inbox_files = wait_for_file_count(&inbox, 2, Duration::from_secs(8)).await;
    let mut payloads: Vec<Vec<u8>> = inbox_files
        .iter()
        .map(|p| extract_payload_bytes(p))
        .collect();
    payloads.sort();
    assert_eq!(
        payloads,
        vec![b"after-corrupt".to_vec(), b"from-sweep".to_vec()]
    );

    server.shutdown().await;
}
