//! Server initialization and lifecycle management for `dtnpm`.

use std::net::{SocketAddr, ToSocketAddrs};
#[cfg(feature = "web-core")]
use std::num::NonZeroU32;
use std::sync::Arc;

use anyhow::Context;
use hardy_async::TaskPool;
use hardy_bpa::{
    bpa::Bpa,
    cla::{Cla, ClaInit},
    node_ids::NodeIds,
    storage::{BundleStorage, MetadataStorage},
};
use hardy_localdisk_storage::LocalDiskStorage;
use hardy_proto::server::GrpcServer;
use hardy_sqlite_storage::SqliteStorage;
use tracing::{info, warn};

#[cfg(feature = "cla-file")]
use crate::file_cla::{FileClaPathRegistry, init_file_cla};
use dtnpm_core::cla_manager::ClaManager;
use dtnpm_core::config::{HamConfig, cla::ClaType};
use dtnpm_core::coordinator::{ContactCoordinator, ContactTarget};
use dtnpm_core::internal_storage::InternalStorage;
#[cfg(feature = "web-core")]
use dtnpm_core::log_buffer::LogBuffer;
use dtnpm_core::routing::RouteManager;
use dtnpm_core::security::DirectionalKeyStore;
use dtnpm_core::service_tracker::ServiceTracker;

#[cfg(feature = "web-core")]
use dtnpm_core::{BpaClient, LocalBpaClient};
#[cfg(feature = "web-core")]
use dtnpm_web_core::{ModuleContext, WebBundleInjector, WebModule};

type TcpPeerEntry = (
    String,
    Arc<crate::cla_runtime::ManagedTcpclv4Cla>,
    Vec<SocketAddr>,
    Option<u32>,
);

/// The standalone BPA server instance.
pub struct HamServer {
    config: HamConfig,
    bpa: Arc<Bpa>,
    service_tracker: ServiceTracker,
    grpc_config: Option<hardy_proto::server::Config>,
    tcp_peers: Vec<TcpPeerEntry>,
    coordinators: Vec<(ContactCoordinator, tokio::sync::watch::Receiver<bool>)>,
    #[cfg(feature = "web-core")]
    web_injector: Option<WebBundleInjector>,
    #[cfg(feature = "web-core")]
    web_modules: Vec<Arc<dyn WebModule>>,
    cla_manager: ClaManager,
    internal_storage: InternalStorage,
    route_manager: Arc<RouteManager>,
    keystore: Arc<DirectionalKeyStore>,
    atlas_directory: Arc<dtnpm_core::atlas::AtlasDirectory>,
    #[cfg(feature = "mod-rego-routing")]
    ansrvr_service: Option<Arc<dtnpm_mod_rego_routing::AnsrvrService>>,
    #[cfg(feature = "mod-rego-routing")]
    ansrvr_service_name: String,
    _ephemeral_dir: Option<tempfile::TempDir>,
    tasks: TaskPool,
}

fn has_explicit_grpc_socket(grpc: &dtnpm_core::config::GrpcConfig) -> bool {
    grpc.auth
        .socket_path
        .as_deref()
        .is_some_and(|p| !p.as_os_str().is_empty())
}

fn build_grpc_server_config(
    grpc: &dtnpm_core::config::GrpcConfig,
) -> Option<hardy_proto::server::Config> {
    if grpc.enabled || has_explicit_grpc_socket(grpc) {
        Some(hardy_proto::server::Config {
            address: grpc.address,
            services: vec![
                "cla".into(),
                "service".into(),
                "application".into(),
                "routing".into(),
            ],
        })
    } else {
        None
    }
}

fn resolve_gateway_auth_config(
    grpc_cfg: &dtnpm_core::config::GrpcConfig,
    storage_in_memory: bool,
    data_dir: &std::path::Path,
) -> dtnpm_core::config::GrpcAuthConfig {
    resolve_gateway_auth_config_with(grpc_cfg, storage_in_memory, || {
        dtnpm_core::iam::grpc_guard::default_grpc_socket_path(Some(data_dir))
    })
}

fn resolve_gateway_auth_config_with<F>(
    grpc_cfg: &dtnpm_core::config::GrpcConfig,
    storage_in_memory: bool,
    resolve_default_socket: F,
) -> dtnpm_core::config::GrpcAuthConfig
where
    F: FnOnce() -> Option<std::path::PathBuf>,
{
    let mut gateway_auth_cfg = grpc_cfg.auth.clone();
    gateway_auth_cfg.enabled = grpc_cfg.enabled && grpc_cfg.auth.enabled;

    match gateway_auth_cfg.socket_path.as_deref() {
        Some(p) if p.as_os_str().is_empty() => {
            // Explicit opt-out from ADR 0006 automatic UDS binding (`socket-path = ""`).
            gateway_auth_cfg.socket_path = None;
        }
        None if gateway_auth_cfg.enabled
            && !storage_in_memory
            && grpc_cfg.address.port() == dtnpm_core::iam::grpc_guard::DEFAULT_GRPC_PORT =>
        {
            #[cfg(unix)]
            if let Some(default_path) = resolve_default_socket() {
                let has_socket_group = gateway_auth_cfg
                    .socket_group
                    .as_deref()
                    .is_some_and(|g| !g.trim().is_empty());
                if !has_socket_group
                    && default_path
                        != std::path::Path::new(
                            dtnpm_core::iam::grpc_guard::SYSTEM_GRPC_SOCKET_PATH,
                        )
                {
                    gateway_auth_cfg.socket_mode = "0600".to_string();
                }
                gateway_auth_cfg.socket_path = Some(default_path);
            } else {
                warn!(
                    max_bytes = dtnpm_core::iam::grpc_guard::MAX_UNIX_SOCKET_PATH_LEN,
                    "Skipping automatic default gRPC Unix Domain Socket binding because no safe socket path fits within sockaddr_un.sun_path; set [grpc.auth].socket-path explicitly if needed"
                );
            }
            #[cfg(not(unix))]
            {
                let _ = resolve_default_socket;
            }
        }
        _ => {}
    }

    gateway_auth_cfg
}

fn validate_grpc_exposure(grpc: &dtnpm_core::config::GrpcConfig) -> anyhow::Result<()> {
    if grpc.enabled
        && !grpc.auth.enabled
        && !grpc.address.ip().is_loopback()
        && !grpc.auth.allow_unauthenticated_non_loopback
    {
        anyhow::bail!(
            "Refusing to expose unauthenticated gRPC on non-loopback address {} ([grpc.auth].enabled = false). \
             Keep [grpc.auth].enabled = true, bind a loopback address (e.g. 127.0.0.1:50051 or [::1]:50051), \
             use a Unix Domain Socket ([grpc.auth].socket-path), or explicitly set \
             [grpc.auth].allow-unauthenticated-non-loopback = true to opt in.",
            grpc.address
        );
    }
    Ok(())
}

impl HamServer {
    /// Constructs a new `HamServer` from the provided configuration.
    pub async fn new(mut config: HamConfig) -> anyhow::Result<Self> {
        validate_grpc_exposure(&config.grpc)?;
        let tasks = TaskPool::new();
        let cla_manager = ClaManager::new();
        cla_manager
            .set_process_policy(config.process_policy.clone())
            .await;
        let mut ephemeral_dir = None;

        // 1. Storage setup
        let (metadata_storage, bundle_storage, internal_storage): (
            Arc<dyn MetadataStorage>,
            Arc<dyn BundleStorage>,
            InternalStorage,
        ) = if config.storage.in_memory {
            info!("Using ephemeral SQLite bundle and metadata storage for in-memory mode");
            let temp = tempfile::Builder::new()
                .prefix("dtn-ham-mem-")
                .tempdir()
                .context("Failed to create temporary directory for in-memory storage")?;
            let data_dir = temp.path().to_path_buf();
            let db_path = data_dir.join("bundles.db");
            let bundle_dir = data_dir.join("payloads");
            let _ = std::fs::create_dir_all(&data_dir);
            let _ = std::fs::create_dir_all(&bundle_dir);

            config.storage.data_dir = Some(data_dir.clone());
            config.storage.sqlite_path = Some(db_path);

            let meta_store = Arc::new(
                SqliteStorage::new(Some(data_dir), Some("bundles.db".to_string()), true)
                    .context("Failed to initialize SQLite metadata storage")?,
            );
            let bundle_store = Arc::new(LocalDiskStorage::new(Some(bundle_dir), Some(false), true));
            ephemeral_dir = Some(temp);
            let app_store =
                InternalStorage::new_in_memory_with_quota(config.application.quota.max_storage)?;
            (meta_store, bundle_store, app_store)
        } else {
            let data_dir = config.storage.effective_data_dir();
            let db_path = config.storage.effective_db_path();
            let bundle_dir = config.storage.effective_payload_dir();

            let _ = std::fs::create_dir_all(&data_dir);
            let _ = std::fs::create_dir_all(&bundle_dir);

            info!("Using SQLite metadata storage at {}", db_path.display());
            info!(
                "Using localdisk bundle payload storage at {}",
                bundle_dir.display()
            );

            let db_dir = Some(data_dir.clone());
            let db_name = db_path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string());

            let meta_store = Arc::new(open_or_migrate_metadata_storage(db_dir, db_name, &db_path)?);
            let bundle_store = Arc::new(LocalDiskStorage::new(Some(bundle_dir), Some(false), true));
            let app_store = InternalStorage::new_disk_with_quota(
                &data_dir,
                config.application.quota.max_storage,
            )?;
            (meta_store, bundle_store, app_store)
        };

        // 2. Parse Node IDs
        let mut endpoints = Vec::new();
        endpoints.push(config.node_id.parse().context("Invalid primary node-id")?);
        for ep in &config.admin_endpoints {
            endpoints.push(ep.parse().context("Invalid admin-endpoint")?);
        }
        let node_ids =
            NodeIds::try_from(endpoints.as_slice()).context("Invalid node-ids configuration")?;

        let mut builder = Bpa::builder()
            .node_ids(node_ids)
            .metadata_storage(metadata_storage)
            .bundle_storage(bundle_storage);

        let rfc9171 = config.rfc9171_validity.clone().unwrap_or_default();
        if let Some(enabled) = rfc9171.primary_block_integrity {
            builder = builder.primary_block_integrity(enabled);
        }
        if let Some(enabled) = rfc9171.bundle_age_required {
            builder = builder.bundle_age_required(enabled);
        }

        // 3. Register Dynamic Route Manager
        let route_manager = Arc::new(RouteManager::new(
            config.routes.clone(),
            config.config_path.clone(),
        ));
        builder = builder.routing_agent("ham_routes".to_string(), route_manager.clone());

        #[cfg(feature = "cla-aprs")]
        let aprs_routes_agent = {
            let agent = Arc::new(crate::cla_runtime::AprsExplicitRoutesAgent::new());
            builder = builder.routing_agent("aprs_explicit_routes".to_string(), agent.clone());
            agent
        };

        #[cfg(feature = "mod-rego-routing")]
        let rego_module = {
            let rego_yaml = config.rego_routing.as_ref();
            let mut rego_cfg = dtnpm_mod_rego_routing::RegoRoutingConfig {
                local_eid: config.node_id.clone(),
                node_eids: endpoints.iter().map(ToString::to_string).collect(),
                callsign: config.callsign.clone(),
                policy_dir: rego_yaml.and_then(|r| r.policy_dir.clone()),
                custom_ingress_rego: rego_yaml.and_then(|r| r.custom_ingress_rego.clone()),
                custom_egress_rego: rego_yaml.and_then(|r| r.custom_egress_rego.clone()),
                custom_routing_rego: rego_yaml.and_then(|r| r.custom_routing_rego.clone()),
                record_treb: rego_yaml.and_then(|r| r.record_treb).unwrap_or(false),
                ..Default::default()
            };
            if let Some(yaml) = rego_yaml {
                if !yaml.supported_aliases.is_empty() {
                    rego_cfg.supported_aliases = yaml.supported_aliases.clone();
                }
                if !yaml.trapped_aliases.is_empty() {
                    rego_cfg.trapped_aliases = yaml.trapped_aliases.clone();
                }
            }
            let module = Arc::new(
                dtnpm_mod_rego_routing::RegoRoutingModule::with_config(rego_cfg)
                    .context("Failed to initialize RegoRoutingModule")?,
            );
            module
                .attach_storage(internal_storage.connection())
                .context("Failed to attach SQLite storage to RegoRoutingModule")?;
            builder =
                builder.routing_agent("rego_routing".to_string(), module.routing_agent().clone());
            let engine_for_rib = module.engine().clone();
            builder = builder.rib(move |default_rib| {
                Arc::new(dtnpm_mod_rego_routing::RegoRib::new(
                    default_rib,
                    engine_for_rib,
                ))
            });
            module
        };

        // 4. Configure CLAs
        let mut tcp_peers = Vec::new();
        let mut coordinators = Vec::new();
        #[cfg(feature = "cla-file")]
        let file_cla_registry = Arc::new(tokio::sync::Mutex::new(FileClaPathRegistry::for_config(
            &config,
        )));
        for cla_config in config.clas.clone() {
            let cla_config_orig = cla_config.clone();
            let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
            let mut cla_coord_handles: Option<(
                tokio::sync::mpsc::Sender<dtnpm_core::coordinator::CoordinatorCommand>,
                tokio::sync::watch::Receiver<dtnpm_core::coordinator::CoordinatorWindowStatus>,
            )> = None;
            let mut cla_coord_cmds = Vec::new();
            let cla_aliases = cla_config.effective_aliases();
            #[cfg(feature = "cla-aprs")]
            let mut extra_cla_aliases: Vec<String> = Vec::new();
            let gate = if cla_config.enabled {
                dtnpm_core::cla_observer::ClaLifecycleGate::new()
            } else {
                dtnpm_core::cla_observer::ClaLifecycleGate::new_silenced()
            };
            let (cla, init, cla_type_name, runtime_handle): (
                Arc<dyn Cla>,
                ClaInit,
                &'static str,
                Arc<dyn dtnpm_core::cla_supervisor::ClaRuntimeHandle>,
            ) = match cla_config.cla_type {
                ClaType::TcpClv4(tcp_cfg) => {
                    let mut default_tcp_peers = Vec::new();
                    let mut resolved_peers = Vec::new();
                    if let Some(ref peers) = tcp_cfg.peers {
                        for peer_str in peers {
                            match peer_str.to_socket_addrs() {
                                Ok(addrs) => {
                                    for addr in addrs {
                                        resolved_peers.push(addr);
                                        default_tcp_peers.push(addr);

                                        if let Some(ref sched) = cla_config.schedule {
                                            if let Some((schedule, sched_retries)) =
                                                crate::cla_runtime::parse_schedule_config(sched)
                                            {
                                                let endpoint = Arc::new(
                                                    crate::cla_runtime::AuxProcessEndpointWrapper {
                                                        inner: Arc::new(
                                                            dtnpm_core::coordinator::endpoint::TcpclContactEndpoint::new(
                                                                cla_manager.clone(),
                                                                addr,
                                                            ),
                                                        ),
                                                        cla_manager: cla_manager.clone(),
                                                        cla_name: cla_config.name.clone(),
                                                    },
                                                );
                                                let target = ContactTarget {
                                                    callsign: addr.to_string(),
                                                    node_id: None,
                                                    schedule,
                                                    grace_period: std::time::Duration::from_secs(
                                                        30,
                                                    ),
                                                    backoff: dtnpm_core::backoff::BackoffConfig::with_bounds(
                                                        std::time::Duration::from_secs(2),
                                                        std::time::Duration::from_secs(60),
                                                        sched_retries.or(cla_config.max_retries),
                                                    ),
                                                };
                                                let coord =
                                                    ContactCoordinator::new(endpoint, vec![target]);
                                                let ctrl = coord.control_handle();
                                                cla_coord_cmds.push(ctrl.clone());
                                                cla_coord_handles =
                                                    Some((ctrl, coord.status_receiver()));
                                                coordinators.push((coord, cancel_rx.clone()));
                                            } else {
                                                warn!(
                                                    "Failed to parse contact schedule for TCPCL peer {}",
                                                    addr
                                                );
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!(
                                        "Failed to resolve TCPCL peer address '{}': {}",
                                        peer_str, e
                                    );
                                }
                            }
                        }
                    }

                    let managed = Arc::new(
                        crate::cla_runtime::ManagedTcpclv4Cla::new(
                            cla_config.name.clone(),
                            tcp_cfg,
                            cla_manager.clone(),
                            gate.clone(),
                            default_tcp_peers.clone(),
                            cla_config.enabled,
                        )
                        .await?,
                    );
                    let init = managed.cla_init();

                    if cla_config.enabled
                        && cla_config.schedule.is_none()
                        && !resolved_peers.is_empty()
                    {
                        tcp_peers.push((
                            cla_config.name.clone(),
                            managed.clone(),
                            resolved_peers,
                            cla_config.max_retries,
                        ));
                    }

                    let runtime_handle: Arc<dyn dtnpm_core::cla_supervisor::ClaRuntimeHandle> =
                        Arc::new(crate::cla_runtime::TcpclRuntimeHandle {
                            cla: managed.clone(),
                            cla_manager: cla_manager.clone(),
                            cla_name: cla_config.name.clone(),
                            default_peers: default_tcp_peers,
                        });
                    (managed, init, "tcpclv4", runtime_handle)
                }

                #[cfg(feature = "cla-mercury")]
                ClaType::MercuryArq(mercury_cfg) => {
                    info!(
                        "Initializing Mercury Connected ARQ CLA '{}' (mycall={:?}, ctl={}, data={})",
                        cla_config.name,
                        mercury_cfg.my_callsign,
                        mercury_cfg.control_addr,
                        mercury_cfg.data_addr
                    );

                    let m_cfg = dtnpm_cla_mercury_arq::Config {
                        my_callsign: mercury_cfg.my_callsign.unwrap_or_else(|| {
                            config
                                .callsign
                                .clone()
                                .unwrap_or_else(|| "N0CALL".to_string())
                        }),
                        require_callsign: false,
                        control_addr: mercury_cfg.control_addr,
                        data_addr: mercury_cfg.data_addr,
                        bandwidth: mercury_cfg.bandwidth,
                        connect_timeout: mercury_cfg.connect_timeout,
                        grace_period: mercury_cfg.grace_period,
                        disconnect_timeout: dtnpm_cla_mercury_arq::Config::default()
                            .disconnect_timeout,
                        idle_timeout: mercury_cfg.idle_timeout,
                        peers: mercury_cfg
                            .peers
                            .iter()
                            .map(|p| dtnpm_cla_mercury_arq::PeerEntry {
                                callsign: p.callsign.clone(),
                                node_id: p.effective_node_id().parse().ok(),
                            })
                            .collect(),
                        cscl: Default::default(),
                        monitor_beacons: mercury_cfg.monitor_beacons,
                        ..Default::default()
                    };

                    let cla = Arc::new(dtnpm_cla_mercury_arq::MercuryCla::new(m_cfg));
                    if !cla_config.enabled {
                        cla.set_initial_paused(true);
                    }
                    let init = cla.cla_init();

                    let mut targets = Vec::new();
                    for p in &mercury_cfg.peers {
                        let peer_node: Option<hardy_bpv7::eid::NodeId> =
                            match p.effective_node_id().parse() {
                                Ok(nid) => Some(nid),
                                Err(e) => {
                                    warn!(
                                        "Invalid peer node ID '{}' for peer '{}': {}",
                                        p.effective_node_id(),
                                        p.callsign,
                                        e
                                    );
                                    None
                                }
                            };

                        cla_manager
                            .register_contact_peer(
                                p.callsign.clone(),
                                peer_node.clone(),
                                cla.clone(),
                            )
                            .await;

                        if let Some(ref sched) = p.schedule {
                            let (schedule, sched_retries) =
                                crate::cla_runtime::parse_schedule_config(sched).ok_or_else(
                                    || {
                                        anyhow::anyhow!(
                                            "Invalid schedule/cron for peer {}",
                                            p.callsign
                                        )
                                    },
                                )?;
                            targets.push(ContactTarget {
                                callsign: p.callsign.clone(),
                                node_id: peer_node,
                                schedule,
                                grace_period: mercury_cfg
                                    .grace_period
                                    .unwrap_or(std::time::Duration::from_secs(30)),
                                backoff: dtnpm_core::backoff::BackoffConfig::with_bounds(
                                    std::time::Duration::from_secs(2),
                                    std::time::Duration::from_secs(60),
                                    p.max_retries.or(sched_retries).or(cla_config.max_retries),
                                ),
                            });
                        }
                    }

                    if !targets.is_empty() {
                        let endpoint = Arc::new(crate::cla_runtime::AuxProcessEndpointWrapper {
                            inner: cla.clone(),
                            cla_manager: cla_manager.clone(),
                            cla_name: cla_config.name.clone(),
                        });
                        let coord = ContactCoordinator::new(endpoint, targets);
                        let ctrl = coord.control_handle();
                        cla_coord_cmds.push(ctrl.clone());
                        cla_coord_handles = Some((ctrl, coord.status_receiver()));
                        coordinators.push((coord, cancel_rx.clone()));
                    }

                    let runtime_handle: Arc<dyn dtnpm_core::cla_supervisor::ClaRuntimeHandle> =
                        Arc::new(crate::cla_runtime::MercuryRuntimeHandle::new(
                            cla.clone(),
                            cla_manager.clone(),
                            cla_config.name.clone(),
                            mercury_cfg.peers.first().map(|p| p.callsign.clone()),
                            mercury_cfg
                                .grace_period
                                .unwrap_or(std::time::Duration::from_secs(30)),
                            cla_config.enabled,
                        ));
                    crate::cla_runtime::spawn_mercury_telemetry_bridge(
                        cla.clone(),
                        cla_manager.clone(),
                        cla_config.name.clone(),
                    );
                    (cla, init, "mercury-arq", runtime_handle)
                }

                #[cfg(not(feature = "cla-mercury"))]
                ClaType::MercuryArq(_) => {
                    warn!(
                        "Ignoring Mercury ARQ CLA '{}': built without 'cla-mercury' feature",
                        cla_config.name
                    );
                    continue;
                }

                #[allow(clippy::match_single_binding)]
                ClaType::Other { ref cla_type, .. } => {
                    let cla_type_norm = cla_type.trim().to_ascii_lowercase();
                    match cla_type_norm.as_str() {
                        #[cfg(feature = "cla-ltp")]
                        "ltp" => {
                            let mut ltp_cfg = cla_config
                                .cla_type
                                .parse_as::<dtnpm_cla_ltp_kiss::Config>("ltp")
                                .context("Failed to parse LTP CLA configuration")?
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "CLA '{}' type mismatch while parsing LTP configuration",
                                        cla_config.name
                                    )
                                })?;
                            crate::cla_runtime::apply_default_ltp_state_dir(
                                &mut ltp_cfg,
                                &config.storage.effective_data_dir(),
                            );
                            info!(
                                "Initializing LTP CLA '{}' (Engine ID {})",
                                cla_config.name, ltp_cfg.engine_id
                            );
                            let cla = Arc::new(dtnpm_cla_ltp_kiss::LtpCla::new(ltp_cfg));
                            if !cla_config.enabled {
                                cla.set_initial_paused(true);
                            }
                            let init = cla.cla_init();
                            let runtime_handle: Arc<
                                dyn dtnpm_core::cla_supervisor::ClaRuntimeHandle,
                            > = Arc::new(crate::cla_runtime::LtpRuntimeHandle::new(
                                cla.clone(),
                                cla_manager.clone(),
                                cla_config.name.clone(),
                            ));
                            let cla_dyn: Arc<dyn Cla> = cla;
                            (cla_dyn, init, "ltp", runtime_handle)
                        }
                        #[cfg(feature = "cla-hqfbp")]
                        "hqfbp" => {
                            let mut hqfbp_cfg = cla_config
                                .cla_type
                                .parse_as::<dtnpm_cla_hqfbp_kiss::Config>("hqfbp")
                                .context("Failed to parse HQFBP CLA configuration")?
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "CLA '{}' type mismatch while parsing HQFBP configuration",
                                        cla_config.name
                                    )
                                })?;
                            if hqfbp_cfg.callsign.is_none() {
                                hqfbp_cfg.callsign = config.callsign.clone();
                            }
                            let targets = crate::cla_runtime::build_hqfbp_targets(
                                &hqfbp_cfg,
                                cla_config.schedule.as_ref(),
                                cla_config.max_retries,
                            )
                            .with_context(|| {
                                format!(
                                    "Failed to build contact schedule for HQFBP CLA '{}'",
                                    cla_config.name
                                )
                            })?;
                            info!("Initializing HQFBP CLA '{}'", cla_config.name);
                            let cla = Arc::new(dtnpm_cla_hqfbp_kiss::HqfbpCla::new(hqfbp_cfg));
                            if !targets.is_empty() {
                                cla.set_contact_gated(true);
                            }
                            if !cla_config.enabled {
                                cla.set_initial_paused(true);
                            }
                            let init = cla.cla_init();
                            if !targets.is_empty() {
                                let endpoint =
                                    Arc::new(crate::cla_runtime::AuxProcessEndpointWrapper {
                                        inner: cla.clone(),
                                        cla_manager: cla_manager.clone(),
                                        cla_name: cla_config.name.clone(),
                                    });
                                let coord = ContactCoordinator::new(endpoint, targets);
                                let ctrl = coord.control_handle();
                                cla_coord_cmds.push(ctrl.clone());
                                cla_coord_handles = Some((ctrl, coord.status_receiver()));
                                coordinators.push((coord, cancel_rx.clone()));
                            }
                            let runtime_handle: Arc<
                                dyn dtnpm_core::cla_supervisor::ClaRuntimeHandle,
                            > = Arc::new(crate::cla_runtime::HqfbpRuntimeHandle::new(
                                cla.clone(),
                                cla_manager.clone(),
                                cla_config.name.clone(),
                            ));
                            let cla_dyn: Arc<dyn Cla> = cla;
                            (cla_dyn, init, "hqfbp", runtime_handle)
                        }
                        #[cfg(feature = "cla-bluetooth")]
                        "cscl-bluetooth" | "bluetooth" => {
                            let mut bt_cfg = cla_config
                                .cla_type
                                .parse_as::<dtnpm_cla_cscl_bluetooth::Config>(cla_type)
                                .context("Failed to parse Bluetooth CSCL CLA configuration")?
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "CLA '{}' type mismatch while parsing Bluetooth CSCL configuration",
                                        cla_config.name
                                    )
                                })?;
                            bt_cfg.validate().with_context(|| {
                                format!(
                                    "Invalid Bluetooth CSCL CLA '{}' configuration",
                                    cla_config.name
                                )
                            })?;
                            if bt_cfg.local_node_id.is_none() {
                                bt_cfg.local_node_id = Some(config.node_id.clone());
                            }
                            info!(
                                "Initializing Bluetooth CSCL CLA '{}' (peers={})",
                                cla_config.name,
                                bt_cfg.peers.len()
                            );
                            let cla =
                                Arc::new(dtnpm_cla_cscl_bluetooth::BluetoothCsclCla::new(bt_cfg));
                            if !cla_config.enabled {
                                cla.set_initial_paused(true);
                            }
                            let init = cla.cla_init();
                            let runtime_handle: Arc<
                                dyn dtnpm_core::cla_supervisor::ClaRuntimeHandle,
                            > = Arc::new(crate::cla_runtime::BluetoothCsclRuntimeHandle::new(
                                cla.clone(),
                            ));
                            let cla_dyn: Arc<dyn Cla> = cla;
                            (cla_dyn, init, "cscl-bluetooth", runtime_handle)
                        }
                        #[cfg(not(feature = "cla-bluetooth"))]
                        "cscl-bluetooth" | "bluetooth" => {
                            warn!(
                                "Ignoring Bluetooth CSCL CLA '{}': built without 'cla-bluetooth' feature",
                                cla_config.name
                            );
                            continue;
                        }
                        #[cfg(feature = "cla-aprs")]
                        "aprs-kiss" | "aprs" => {
                            let built = crate::cla_runtime::init_aprs_kiss_cla(
                                &cla_config,
                                cla_type,
                                config.callsign.as_deref(),
                                Some(&config.node_id),
                                &cla_manager,
                                &aprs_routes_agent,
                            )
                            .await?;
                            extra_cla_aliases = built.extra_aliases;
                            if let Some(coord) = built.coordinator {
                                let ctrl = coord.control_handle();
                                cla_coord_cmds.push(ctrl.clone());
                                cla_coord_handles = Some((ctrl, coord.status_receiver()));
                                coordinators.push((coord, cancel_rx.clone()));
                            }
                            (built.cla, built.init, "aprs-kiss", built.runtime_handle)
                        }
                        #[cfg(not(feature = "cla-aprs"))]
                        "aprs-kiss" | "aprs" => {
                            warn!(
                                "Ignoring APRS KISS CLA '{}': built without 'cla-aprs' feature",
                                cla_config.name
                            );
                            continue;
                        }
                        #[cfg(feature = "cla-file")]
                        "file-cla" | "file" => {
                            let prepared = {
                                let mut reg = file_cla_registry.lock().await;
                                init_file_cla(&cla_config, &mut reg)?
                            };
                            let managed = Arc::new(crate::cla_runtime::ManagedFileCla::new(
                                cla_config.name.clone(),
                                prepared.hardy_cfg,
                                prepared.prebuilt,
                                prepared.allow_permissive_spool,
                                gate.clone(),
                                cla_config.enabled,
                            ));
                            let runtime_handle: Arc<
                                dyn dtnpm_core::cla_supervisor::ClaRuntimeHandle,
                            > = Arc::new(crate::cla_runtime::FileClaRuntimeHandle::new(
                                cla_config.name.clone(),
                                managed.clone(),
                                cla_manager.clone(),
                                file_cla_registry.clone(),
                            ));
                            let cla_dyn: Arc<dyn Cla> = managed;
                            (cla_dyn, prepared.init, "file-cla", runtime_handle)
                        }
                        _ => {
                            warn!(
                                "Ignoring CLA '{}' with unsupported or disabled type '{}'",
                                cla_config.name, cla_type
                            );
                            continue;
                        }
                    }
                }
            };

            #[cfg(feature = "mod-rego-routing")]
            let inner_observer: Option<
                Arc<dyn dtnpm_core::cla_observer::PeerObserver>,
            > = Some(rego_module.engine().clone());
            #[cfg(not(feature = "mod-rego-routing"))]
            let inner_observer: Option<
                Arc<dyn dtnpm_core::cla_observer::PeerObserver>,
            > = None;
            #[cfg(feature = "cla-aprs")]
            let cla_aliases = if extra_cla_aliases.is_empty() {
                cla_aliases
            } else {
                crate::cla_runtime::merge_cla_aliases(&cla_aliases, &extra_cla_aliases)
            };

            let observer: Arc<dyn dtnpm_core::cla_observer::PeerObserver> = Arc::new(
                crate::cla_runtime::ClaProgressObserver::new(cla_manager.clone(), inner_observer),
            );
            let cla: Arc<dyn Cla> = dtnpm_core::cla_observer::ObservedCla::wrap_with_gate(
                cla_config.name.clone(),
                cla_type_name,
                cla_aliases,
                cla,
                observer,
                gate.clone(),
            );

            builder = builder.cla(cla_config.name.clone(), cla, None, init);
            let mut managed_entry =
                dtnpm_core::cla_manager::ManagedClaEntry::from_config(cla_config_orig.clone());
            managed_entry.runtime_handle = Some(runtime_handle.clone());
            managed_entry.coordinator_cmds = cla_coord_cmds.clone();
            managed_entry.lifecycle_gate = Some(gate);
            if let Some((coord_cmd, coord_status)) = cla_coord_handles {
                managed_entry.coordinator_cmd = Some(coord_cmd);
                managed_entry.coordinator_status = Some(coord_status);
            }
            managed_entry.cancel_tx = Some(cancel_tx);
            crate::cla_runtime::attach_cla_aux_tasks(
                &cla_config_orig,
                &mut managed_entry,
                &tasks,
                &cla_manager,
                cancel_rx,
            )
            .await;
            cla_manager.register_managed_cla(managed_entry).await;
            if !cla_config.enabled {
                for tx in &cla_coord_cmds {
                    let _ = tx
                        .send(dtnpm_core::coordinator::CoordinatorCommand::Disable)
                        .await;
                }
                let _ = runtime_handle.disable().await;
            }
        }

        cla_manager
            .set_queue_context(
                Some(config.storage.effective_db_path()),
                Some(route_manager.clone()),
            )
            .await;
        let cla_factory = Arc::new(crate::cla_runtime::HamClaEngineFactory::new(
            cla_manager.clone(),
            tasks.cancel_token().clone(),
            config.storage.effective_data_dir(),
            #[cfg(feature = "cla-file")]
            file_cla_registry,
            #[cfg(feature = "cla-aprs")]
            aprs_routes_agent,
            #[cfg(feature = "mod-rego-routing")]
            Some(rego_module.engine().clone()),
        ));
        cla_manager
            .configure_runtime(
                config.config_path.clone(),
                config.callsign.clone(),
                Some(cla_factory.clone()),
            )
            .await;

        #[cfg(feature = "web-core")]
        let web_injector = if config.web.is_some() {
            let injector = WebBundleInjector::new();
            builder = builder.cla(
                "web-sender",
                Arc::new(injector.clone()),
                None,
                ClaInit {
                    address_type: None,
                    lane_count: NonZeroU32::new(1),
                    max_bundle_size: None,
                },
            );
            Some(injector)
        } else {
            None
        };

        #[cfg(feature = "web-core")]
        let web_modules = {
            #[allow(unused_mut)]
            let mut modules: Vec<Arc<dyn WebModule>> = Vec::new();
            #[cfg(feature = "mod-chat")]
            modules.push(Arc::new(dtnpm_mod_chat::ChatModule::new()));
            #[cfg(feature = "mod-files")]
            modules.push(Arc::new(dtnpm_mod_files::FilesModule::new()));
            #[cfg(feature = "mod-senml")]
            modules.push(Arc::new(dtnpm_mod_senml::SenmlModule::with_config_path(
                config.config_path.clone(),
            )));
            #[cfg(feature = "mod-rego-routing")]
            {
                modules.push(rego_module.clone());
            }
            for module in &modules {
                for pack in module.filter_packs() {
                    builder = builder.add_filters(pack);
                }
            }
            modules
        };

        let bpa = Arc::new(builder.build().await.map_err(anyhow::Error::from_boxed)?);
        cla_factory.set_bpa(bpa.clone());

        let grpc_config = build_grpc_server_config(&config.grpc);

        let service_tracker = ServiceTracker::new(bpa.clone());
        service_tracker.set_outbound_chat_mirror(internal_storage.clone(), config.node_id.clone());

        // Keystore setup with 0600 file permissions
        let keystore = if config.storage.in_memory {
            Arc::new(DirectionalKeyStore::empty())
        } else {
            let data_dir = config.storage.effective_data_dir();
            let keystore_path = data_dir.join("keystore.toml");
            if std::fs::symlink_metadata(&keystore_path).is_ok() {
                dtnpm_core::secure_fs::open_regular_nofollow(&keystore_path).with_context(
                    || {
                        format!(
                            "Refusing to load non-regular or symlinked keystore '{}'",
                            keystore_path.display()
                        )
                    },
                )?;
                dtnpm_core::secure_fs::warn_if_permissive_mode(
                    &keystore_path,
                    "Station keystore file",
                );
            }
            Arc::new(DirectionalKeyStore::load_or_init(&keystore_path)?)
        };

        #[cfg(feature = "mod-rego-routing")]
        let (ansrvr_service, ansrvr_service_name) = {
            let ansrvr_yaml = config
                .rego_routing
                .as_ref()
                .map(|r| r.ansrvr.clone())
                .unwrap_or_default();
            let ansrvr_cfg = dtnpm_mod_rego_routing::AnsrvrConfig::from_yaml(&ansrvr_yaml);
            let svc_name = ansrvr_cfg.service_name.clone();
            let svc = if ansrvr_cfg.enabled {
                let store = dtnpm_mod_rego_routing::AnsrvrStore::new(internal_storage.connection());
                Some(Arc::new(dtnpm_mod_rego_routing::AnsrvrService::new(
                    ansrvr_cfg,
                    store,
                    rego_module.engine().clone(),
                    keystore.clone(),
                )))
            } else {
                None
            };
            (svc, svc_name)
        };

        // Atlas HeardStore & composite AtlasDirectory (passive collection always active)
        let atlas_cfg = dtnpm_core::atlas::AtlasConfig::from_yaml(&config.atlas);
        let heard_store = if config.storage.in_memory {
            Arc::new(dtnpm_core::heard_store::HeardStore::open_in_memory(
                atlas_cfg.max_heard_entries,
                atlas_cfg.heard_ttl_secs,
            )?)
        } else {
            let heard_db = config.storage.effective_data_dir().join("atlas_heard.db");
            Arc::new(dtnpm_core::heard_store::HeardStore::open(
                &heard_db,
                atlas_cfg.max_heard_entries,
                atlas_cfg.heard_ttl_secs,
            )?)
        };
        cla_manager.set_heard_store(heard_store.clone()).await;

        #[cfg(feature = "mod-rego-routing")]
        let routing_provider: Option<Arc<dyn dtnpm_core::atlas::AtlasRoutingProvider>> = {
            rego_module.engine().set_heard_store(heard_store);
            Some(Arc::new(dtnpm_mod_rego_routing::RegoAtlasProvider::new(
                rego_module.engine().clone(),
            )))
        };
        #[cfg(not(feature = "mod-rego-routing"))]
        let routing_provider: Option<Arc<dyn dtnpm_core::atlas::AtlasRoutingProvider>> = None;

        let atlas_directory = Arc::new(dtnpm_core::atlas::AtlasDirectory::new(
            config.node_id.clone(),
            config.callsign.clone(),
            atlas_cfg,
            cla_manager.clone(),
            Some(route_manager.clone()),
            routing_provider,
        ));

        Ok(Self {
            config,
            bpa,
            service_tracker,
            grpc_config,
            tcp_peers,
            coordinators,
            #[cfg(feature = "web-core")]
            web_injector,
            #[cfg(feature = "web-core")]
            web_modules,
            cla_manager,
            internal_storage,
            route_manager,
            keystore,
            atlas_directory,
            #[cfg(feature = "mod-rego-routing")]
            ansrvr_service,
            #[cfg(feature = "mod-rego-routing")]
            ansrvr_service_name,
            _ephemeral_dir: ephemeral_dir,
            tasks,
        })
    }

    /// Returns the list of compiled-in [`WebModule`] plugins enabled by Cargo features.
    #[cfg(feature = "web-core")]
    #[must_use]
    #[allow(clippy::vec_init_then_push, unused_mut)]
    pub fn web_modules(&self) -> Vec<Arc<dyn WebModule>> {
        self.web_modules.clone()
    }

    /// Builds a [`ModuleContext`] and the active [`WebModule`] list for web serving or tests.
    #[cfg(feature = "web-core")]
    pub fn build_web_context(&self) -> anyhow::Result<(ModuleContext, Vec<Arc<dyn WebModule>>)> {
        let injector = self.web_injector.clone().ok_or_else(|| {
            anyhow::anyhow!("Web injector not initialized despite web config being enabled")
        })?;
        let modules = self.web_modules();
        let bpa_client: Arc<dyn BpaClient> = Arc::new(LocalBpaClient::new(self.bpa.clone()));
        let ctx = ModuleContext::new(
            Arc::new(self.config.clone()),
            bpa_client,
            injector,
            self.service_tracker.clone(),
            self.internal_storage.clone(),
            self.cla_manager.clone(),
            self.route_manager.clone(),
            LogBuffer::global(),
            self.keystore.clone(),
        )
        .with_atlas_directory(self.atlas_directory.clone())
        .with_capabilities(&modules);
        Ok((ctx, modules))
    }

    /// Runs migrations, registers enabled [`WebModule`] services on the BPA,
    /// and constructs an Axum [`axum::Router`] for tests or standalone embedding.
    #[cfg(feature = "web-core")]
    pub async fn create_web_router(&self) -> anyhow::Result<axum::Router> {
        let (ctx, modules) = self.build_web_context()?;
        dtnpm_web_core::register_modules(&ctx, &modules).await?;
        Ok(dtnpm_web_core::create_router(ctx, modules))
    }

    /// Runs the BPA server to completion.
    pub async fn run(mut self) -> anyhow::Result<()> {
        info!("Starting DTN Postmaster (dtnpm) BPA server");
        self.bpa.start(true).await;
        self.cla_manager.enforce_disabled_runtime_handles().await;

        // Register permanent built-in Echo service (with automatic traceback return routing)
        let echo_service = Arc::new(crate::echo::DtnpmEchoService::new());
        let echo_service_id = hardy_bpv7::eid::Service::Dtn("echo".into());
        match self
            .service_tracker
            .register_service_with_type(echo_service_id, echo_service, "Built-in Echo")
            .await
        {
            Ok(eid) => info!("Registered permanent built-in Echo service at EID: {}", eid),
            Err(e) => warn!("Failed to register built-in Echo service: {}", e),
        }

        // Register built-in ANSRVR group subscription & announcement service
        #[cfg(feature = "mod-rego-routing")]
        if let Some(ref ansrvr_svc) = self.ansrvr_service {
            if let Err(e) = ansrvr_svc.sync_engine() {
                warn!("Failed to sync initial ANSRVR subscriptions: {}", e);
            }
            let ansrvr_id = hardy_bpv7::eid::Service::Dtn(self.ansrvr_service_name.clone().into());
            match self
                .service_tracker
                .register_service_with_type(ansrvr_id, ansrvr_svc.clone(), "Built-in ANSRVR")
                .await
            {
                Ok(eid) => info!("Registered built-in ANSRVR service at EID: {}", eid),
                Err(e) => warn!("Failed to register built-in ANSRVR service: {}", e),
            }
            let pruner_svc = ansrvr_svc.clone();
            let cancel = self.tasks.cancel_token().clone();
            hardy_async::spawn!(self.tasks, "ansrvr_expiry_pruner", async move {
                pruner_svc.run_expiry_pruner(cancel).await;
            });
        }

        // Register built-in Atlas directory service (dtn://<node>/atlas)
        if self.atlas_directory.config().enabled {
            let atlas_svc = Arc::new(crate::atlas_service::DtnpmAtlasService::new(
                self.atlas_directory.clone(),
                self.keystore.clone(),
            ));
            let atlas_id = hardy_bpv7::eid::Service::Dtn(
                self.atlas_directory.config().service_name.clone().into(),
            );
            match self
                .service_tracker
                .register_service_with_type(atlas_id, atlas_svc, "Built-in Atlas")
                .await
            {
                Ok(eid) => info!("Registered built-in Atlas service at EID: {}", eid),
                Err(e) => warn!("Failed to register built-in Atlas service: {}", e),
            }
        }

        // Per ADR 16, expired application bundles (chat & files) are intentionally retained in
        // SQLite with visual expiration indicators and only evicted synchronously via the 4-tier
        // LRU quota cascade (`InternalStorage::ensure_capacity`) on insertion.
        info!(
            "Application storage quota active: max {} bytes (visual lifetime expiration enabled)",
            self.internal_storage.max_storage_bytes()
        );

        let coordinators = std::mem::take(&mut self.coordinators);
        for (coordinator, cancel_rx) in coordinators {
            crate::cla_runtime::spawn_linked_coordinator(
                coordinator,
                self.tasks.cancel_token().clone(),
                cancel_rx,
            );
        }

        for (cla_name, managed_cla, addrs, max_retries) in &self.tcp_peers {
            let activation_cancel = managed_cla.reset_continuous_dial_token().await;
            for peer_addr in addrs {
                let peer_addr = *peer_addr;
                let managed_cla = managed_cla.clone();
                let cla_name = cla_name.clone();
                let cla_manager = self.cla_manager.clone();
                let cancel = self.tasks.cancel_token().clone();
                let activation_cancel = activation_cancel.clone();
                let max_retries = *max_retries;
                hardy_async::spawn!(self.tasks, "tcpcl_peer_connector", async move {
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        _ = activation_cancel.cancelled() => return,
                        _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
                    }
                    let mut backoff = dtnpm_core::backoff::ExponentialBackoff::new(
                        dtnpm_core::backoff::BackoffConfig::with_bounds(
                            std::time::Duration::from_secs(1),
                            std::time::Duration::from_secs(60),
                            max_retries,
                        ),
                    );

                    loop {
                        if activation_cancel.is_cancelled()
                            || cla_manager
                                .is_cla_or_peer_silenced(&cla_name, Some(&peer_addr.to_string()))
                                .await
                        {
                            backoff.reset();
                            break;
                        }
                        let Some(cla) = managed_cla.active_cla() else {
                            break;
                        };
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = activation_cancel.cancelled() => {
                                backoff.reset();
                                break;
                            }
                            res = cla_manager.connect_tcp_peer(&cla, peer_addr) => {
                                match res {
                                    Ok(true) => {
                                        backoff.reset();
                                        info!("Successfully connected to TCPCL peer {}", peer_addr);
                                        break;
                                    }
                                    Ok(false) => {
                                        backoff.reset();
                                        tracing::debug!(
                                            "TCPCL peer {} already has an active session; skipping startup dial",
                                            peer_addr
                                        );
                                        break;
                                    }
                                    Err(e) => {
                                        if activation_cancel.is_cancelled() {
                                            backoff.reset();
                                            break;
                                        }
                                        let Some(retry_delay) = backoff.next_delay() else {
                                            tracing::info!(
                                                "TCPCL startup dialing to {} reached max_retries ({}); stopping retries.",
                                                peer_addr,
                                                backoff.attempts()
                                            );
                                            break;
                                        };
                                        tracing::debug!(
                                            "TCPCL connect to {} failed ({}), retrying in {:?}...",
                                            peer_addr,
                                            e,
                                            retry_delay
                                        );
                                        tokio::select! {
                                            _ = cancel.cancelled() => break,
                                            _ = activation_cancel.cancelled() => {
                                                backoff.reset();
                                                break;
                                            }
                                            _ = tokio::time::sleep(retry_delay) => {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                });
            }
        }

        if let Some(ref grpc_config) = self.grpc_config {
            let auth_cfg = &self.config.grpc.auth;
            if self.config.grpc.enabled
                && !auth_cfg.enabled
                && !grpc_config.address.ip().is_loopback()
            {
                warn!(
                    address = %grpc_config.address,
                    "Exposing unauthenticated gRPC server on non-loopback address because [grpc.auth].allow-unauthenticated-non-loopback = true"
                );
            }
            let data_dir = self.config.storage.effective_data_dir();
            let gateway_auth_cfg = resolve_gateway_auth_config(
                &self.config.grpc,
                self.config.storage.in_memory,
                &data_dir,
            );
            if gateway_auth_cfg.enabled || gateway_auth_cfg.socket_path.is_some() {
                let use_ephemeral_internal = gateway_auth_cfg.enabled || !self.config.grpc.enabled;
                let internal_addr = if use_ephemeral_internal {
                    SocketAddr::from(([127, 0, 0, 1], 0))
                } else {
                    grpc_config.address
                };

                // Guard internal ephemeral loopback registrations behind GrpcRegistrationGate
                // so unprivileged local processes cannot bypass GrpcSecurityGateway.
                let registration_gate = if use_ephemeral_internal {
                    Some(Arc::new(
                        dtnpm_core::iam::grpc_guard::GrpcRegistrationGate::new(),
                    ))
                } else {
                    None
                };
                let grpc_target: Arc<dyn hardy_bpa::bpa::BpaRegistration> = match registration_gate
                {
                    Some(ref gate) => {
                        Arc::new(dtnpm_core::iam::grpc_guard::GuardedBpaRegistration::new(
                            Arc::new(self.service_tracker.clone()),
                            gate.clone(),
                        ))
                    }
                    None => Arc::new(self.service_tracker.clone()),
                };

                let internal_cfg = hardy_proto::server::Config {
                    address: internal_addr,
                    services: grpc_config.services.clone(),
                };
                let server = GrpcServer::new(&internal_cfg, grpc_target)
                    .map_err(|e| anyhow::anyhow!("Failed to create gRPC server: {e}"))?;
                let bound_addr = server.local_addr();
                let upstream_for_gateway = if bound_addr.ip().is_unspecified() {
                    SocketAddr::from(([127, 0, 0, 1], bound_addr.port()))
                } else {
                    bound_addr
                };
                let cancel = self.tasks.cancel_token().clone();
                hardy_async::spawn!(self.tasks, "grpc_server", async move {
                    if let Err(e) = server.serve(cancel).await {
                        tracing::error!("gRPC server failed: {e}");
                    }
                });

                for _ in 0..50 {
                    if tokio::net::TcpStream::connect(upstream_for_gateway)
                        .await
                        .is_ok()
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }

                let policy_engine = Arc::new(dtnpm_core::iam::PolicyEngine::load(
                    self.config.auth.policy_path.as_deref(),
                )?);
                let active_sock =
                    dtnpm_core::iam::grpc_guard::GrpcSecurityGateway::start_with_gate(
                        grpc_config.address,
                        upstream_for_gateway,
                        gateway_auth_cfg.clone(),
                        self.config.callsign.clone(),
                        policy_engine,
                        Some(self.internal_storage.clone()),
                        registration_gate,
                        self.tasks.cancel_token().clone(),
                    )
                    .await?;
                // GrpcSecurityGateway::start_with_gate already emits INFO startup lines
                // for the authenticated TCP gateway and Unix Domain Socket
                // (`... listening on <endpoint> -> <upstream>`). Only emit the direct
                // unauthenticated TCP listener line here when TCP auth is disabled
                // alongside an explicit UDS listener.
                if !gateway_auth_cfg.enabled && self.config.grpc.enabled {
                    info!(
                        "gRPC application service listening on {}",
                        grpc_config.address
                    );
                }
                if let Some(sock) = active_sock {
                    tracing::debug!(
                        socket = %sock.display(),
                        mode = %gateway_auth_cfg.socket_mode,
                        "Active gRPC Unix Domain Socket bound"
                    );
                }
            } else {
                let server = GrpcServer::new(grpc_config, Arc::new(self.service_tracker.clone()))
                    .map_err(|e| anyhow::anyhow!("Failed to create gRPC server: {e}"))?;
                let cancel = self.tasks.cancel_token().clone();
                hardy_async::spawn!(self.tasks, "grpc_server", async move {
                    if let Err(e) = server.serve(cancel).await {
                        tracing::error!("gRPC server failed: {e}");
                    }
                });
                info!(
                    "gRPC application service listening on {}",
                    grpc_config.address
                );
            }
        }

        #[cfg(feature = "web-core")]
        if let Some(ref web_config) = self.config.web {
            let (ctx, modules) = self.build_web_context()?;
            dtnpm_web_core::register_modules(&ctx, &modules).await?;
            let cancel = self.tasks.cancel_token().clone();
            let addr = web_config.address;
            let web_handle = dtnpm_web_core::start_web_server(ctx, modules, addr).await?;
            let abort_handle = web_handle.abort_handle();
            hardy_async::spawn!(self.tasks, "web_server", async move {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        abort_handle.abort();
                    }
                    _ = web_handle => {}
                }
            });
        }

        info!("DTN Postmaster (dtnpm) started successfully. Press Ctrl+C to terminate.");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Shutdown signal received");
            }
            _ = self.tasks.cancel_token().cancelled() => {}
        }

        self.shutdown().await;
        info!("DTN Postmaster (dtnpm) stopped.");
        Ok(())
    }

    /// Gracefully shuts down background tasks and the BPA engine.
    pub async fn shutdown(&self) {
        self.tasks.shutdown().await;
        self.bpa.shutdown().await;
    }

    /// Returns a cancellation token that triggers graceful server shutdown when cancelled.
    #[must_use]
    pub fn cancel_token(&self) -> hardy_async::CancellationToken {
        self.tasks.cancel_token().clone()
    }

    /// Accessor for the dynamic route manager.
    #[must_use]
    pub fn route_manager(&self) -> Arc<RouteManager> {
        self.route_manager.clone()
    }

    /// Accessor for the active configuration.
    #[must_use]
    pub fn config(&self) -> &HamConfig {
        &self.config
    }

    /// Accessor for the underlying `Bpa` instance.
    #[must_use]
    pub fn bpa(&self) -> Arc<Bpa> {
        self.bpa.clone()
    }

    /// Accessor for the web bundle injector if configured.
    #[cfg(feature = "web-core")]
    #[must_use]
    pub fn web_injector(&self) -> Option<WebBundleInjector> {
        self.web_injector.clone()
    }

    /// Accessor for the active service tracker.
    #[must_use]
    pub fn service_tracker(&self) -> ServiceTracker {
        self.service_tracker.clone()
    }

    /// Accessor for the CLA manager.
    #[must_use]
    pub fn cla_manager(&self) -> ClaManager {
        self.cla_manager.clone()
    }

    /// Accessor for the station internal storage.
    #[must_use]
    pub fn internal_storage(&self) -> InternalStorage {
        self.internal_storage.clone()
    }

    /// Accessor for the station directional keystore.
    #[must_use]
    pub fn keystore(&self) -> Arc<DirectionalKeyStore> {
        self.keystore.clone()
    }
}

type LegacyTombstone = (Vec<u8>, String, String);

fn append_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    std::path::PathBuf::from(os)
}

fn backup_file_restricted(src: &std::path::Path, dst: &std::path::Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut src_file = dtnpm_core::secure_fs::open_regular_nofollow(src)
            .with_context(|| format!("Failed to open {} for backup", src.display()))?;
        let mut dst_file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(dst)
            .with_context(|| format!("Failed to create restricted backup {}", dst.display()))?;
        std::io::copy(&mut src_file, &mut dst_file)
            .with_context(|| format!("Failed copying {} to {}", src.display(), dst.display()))?;
        dst_file
            .sync_all()
            .with_context(|| format!("Failed syncing backup {}", dst.display()))?;
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Failed setting 0600 permissions on {}", dst.display()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::copy(src, dst)
            .with_context(|| format!("Failed copying {} to {}", src.display(), dst.display()))?;
        Ok(())
    }
}

fn checkpoint_and_read_legacy_tombstones(db_path: &std::path::Path) -> Vec<LegacyTombstone> {
    let conn = match rusqlite::Connection::open(db_path) {
        Ok(c) => {
            if let Err(e) =
                c.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA wal_checkpoint(TRUNCATE);")
            {
                warn!(
                    "Could not checkpoint legacy SQLite WAL on {} before migration: {}",
                    db_path.display(),
                    e
                );
            }
            c
        }
        Err(rw_err) => match rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) {
            Ok(c) => {
                warn!(
                    "Opened legacy SQLite metadata store {} read-only ({rw_err}); skipping WAL checkpoint",
                    db_path.display()
                );
                c
            }
            Err(ro_err) => {
                warn!(
                    "Could not open legacy SQLite metadata store {} to read tombstones: {} (ro: {})",
                    db_path.display(),
                    rw_err,
                    ro_err
                );
                return Vec::new();
            }
        },
    };

    let mut stmt = match conn
        .prepare("SELECT bundle_id, expiry, received_at FROM bundles WHERE bundle IS NULL")
    {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "Could not query legacy tombstones from {}: {}",
                db_path.display(),
                e
            );
            return Vec::new();
        }
    };

    let rows = match stmt.query_map([], |row| {
        Ok((
            row.get::<_, Vec<u8>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    }) {
        Ok(r) => r,
        Err(e) => {
            warn!(
                "Failed reading legacy tombstones from {}: {}",
                db_path.display(),
                e
            );
            return Vec::new();
        }
    };

    let mut tombstones = Vec::new();
    let mut skipped = 0usize;
    for row in rows {
        match row {
            Ok(t) => tombstones.push(t),
            Err(_) => skipped += 1,
        }
    }
    if skipped > 0 {
        warn!(
            "Skipped {} unreadable tombstone row(s) while migrating {}",
            skipped,
            db_path.display()
        );
    }
    tombstones
}

fn reinsert_tombstones(
    db_path: &std::path::Path,
    tombstones: &[LegacyTombstone],
) -> anyhow::Result<()> {
    if tombstones.is_empty() {
        return Ok(());
    }
    let mut conn = rusqlite::Connection::open(db_path)
        .with_context(|| format!("Failed to open migrated DB {}", db_path.display()))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .context("Failed setting busy_timeout on migrated DB")?;
    let tx = conn
        .transaction()
        .context("Failed starting tombstone migration transaction")?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT OR IGNORE INTO bundles (bundle_id, expiry, received_at) VALUES (?1, ?2, ?3)",
            )
            .context("Failed preparing tombstone insert")?;
        for (bundle_id, expiry, received_at) in tombstones {
            stmt.execute((bundle_id, expiry, received_at))
                .context("Failed inserting migrated tombstone")?;
        }
    }
    tx.commit()
        .context("Failed committing migrated tombstones")?;
    Ok(())
}

/// Opens the SQLite metadata store, automatically migrating legacy schema
/// histories (where upstream `hardy-sqlite-storage` squashed or altered
/// historical migrations) while backing up the old DB, preserving tombstones,
/// and letting `Bpa::start(true)` re-ingest live bundles from payload storage.
fn open_or_migrate_metadata_storage(
    db_dir: Option<std::path::PathBuf>,
    db_name: Option<String>,
    db_path: &std::path::Path,
) -> anyhow::Result<SqliteStorage> {
    match SqliteStorage::new(db_dir.clone(), db_name.clone(), true) {
        Ok(store) => Ok(store),
        Err(hardy_sqlite_storage::Error::Migration(
            err @ (hardy_sqlite_storage::MigrationError::MissingHistoric(_)
            | hardy_sqlite_storage::MigrationError::ExtraHistoric(_)
            | hardy_sqlite_storage::MigrationError::AlteredHistoric(_)),
        )) => {
            warn!(
                "SQLite metadata store {} has incompatible legacy schema history ({err}); migrating metadata index in place (live bundles will be re-ingested from payload storage)",
                db_path.display()
            );

            let tombstones = checkpoint_and_read_legacy_tombstones(db_path);
            let backup_path = append_suffix(db_path, ".pre-migration.bak");
            backup_file_restricted(db_path, &backup_path)?;

            std::fs::remove_file(db_path).with_context(|| {
                format!(
                    "Failed to remove legacy metadata DB {} during migration",
                    db_path.display()
                )
            })?;
            for suffix in ["-wal", "-shm"] {
                let aux_path = append_suffix(db_path, suffix);
                if aux_path.exists() {
                    let _ = std::fs::remove_file(&aux_path);
                }
            }

            let store = match SqliteStorage::new(db_dir, db_name, true) {
                Ok(s) => s,
                Err(init_err) => {
                    if let Err(restore_err) = std::fs::copy(&backup_path, db_path) {
                        warn!(
                            "Failed to restore backup {} to {} after migration failure: {}",
                            backup_path.display(),
                            db_path.display(),
                            restore_err
                        );
                    }
                    return Err(init_err).context(
                        "Failed to initialize SQLite metadata storage after schema migration",
                    );
                }
            };

            reinsert_tombstones(db_path, &tombstones)?;
            info!(
                "Migrated SQLite metadata store {} cleanly ({} tombstone(s) preserved; backup at {})",
                db_path.display(),
                tombstones.len(),
                backup_path.display()
            );

            Ok(store)
        }
        Err(e) => Err(e).context("Failed to initialize SQLite metadata storage"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_legacy_db(db_path: &std::path::Path, schema_rows_sql: &str) {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute_batch(&format!(
            r#"
            PRAGMA journal_mode = WAL;
            CREATE TABLE schema_versions (
                seq_no INTEGER UNIQUE NOT NULL,
                file_name TEXT UNIQUE NOT NULL,
                hash BLOB NOT NULL,
                timestamp TEXT NOT NULL
            );
            {schema_rows_sql}
            CREATE TABLE bundles (
                id INTEGER PRIMARY KEY,
                bundle_id BLOB NOT NULL UNIQUE,
                expiry TEXT NOT NULL,
                received_at TEXT NOT NULL,
                status_code INTEGER,
                status_param1 INTEGER,
                status_param2 INTEGER,
                status_param3 TEXT,
                bundle BLOB,
                retain INTEGER NOT NULL DEFAULT 0
            ) STRICT;
            INSERT INTO bundles (bundle_id, expiry, received_at)
                VALUES (X'DEADBEEF', '2026-12-31T00:00:00Z', '2026-11-26T00:00:00Z');
            INSERT INTO bundles (bundle_id, expiry, received_at, status_code, bundle)
                VALUES (X'CAFEBABE', '2026-12-31T00:00:00Z', '2026-11-26T00:00:00Z', 1, X'0102');
            "#
        ))
        .unwrap();
    }

    #[test]
    fn test_open_or_migrate_metadata_storage_upgrades_legacy_schema_and_preserves_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bundles.db");

        create_legacy_db(
            &db_path,
            "INSERT INTO schema_versions (seq_no, file_name, hash, timestamp) VALUES \
                (1, 'schemas/01_setup.sql', X'00', '2026-11-26 00:00:00'), \
                (2, 'schemas/02_legacy.sql', X'01', '2026-11-26 00:00:00'), \
                (4, 'schemas/04_forward_retain.sql', X'02', '2026-11-26 00:00:00');",
        );

        let err = SqliteStorage::new(
            Some(dir.path().to_path_buf()),
            Some("bundles.db".to_string()),
            true,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            hardy_sqlite_storage::Error::Migration(
                hardy_sqlite_storage::MigrationError::MissingHistoric(_)
            )
        ));

        let store = open_or_migrate_metadata_storage(
            Some(dir.path().to_path_buf()),
            Some("bundles.db".to_string()),
            &db_path,
        )
        .expect("legacy DB should migrate cleanly");
        drop(store);

        let backup_path = dir.path().join("bundles.db.pre-migration.bak");
        assert!(backup_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&backup_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Verify WAL was checkpointed into the backup before copying.
        let bak_conn = rusqlite::Connection::open(&backup_path).unwrap();
        let bak_tombstones: Vec<Vec<u8>> = bak_conn
            .prepare("SELECT bundle_id FROM bundles WHERE bundle IS NULL")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(bak_tombstones, vec![vec![0xDE, 0xAD, 0xBE, 0xEF]]);
        drop(bak_conn);

        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let tombstones: Vec<Vec<u8>> = conn
            .prepare("SELECT bundle_id FROM bundles WHERE bundle IS NULL")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(tombstones, vec![vec![0xDE, 0xAD, 0xBE, 0xEF]]);
        drop(conn);

        SqliteStorage::new(
            Some(dir.path().to_path_buf()),
            Some("bundles.db".to_string()),
            true,
        )
        .expect("migrated DB should reopen cleanly");
    }

    #[test]
    fn test_open_or_migrate_metadata_storage_handles_altered_and_extra_historic() {
        for (label, sql) in [
            (
                "extra_historic",
                "INSERT INTO schema_versions (seq_no, file_name, hash, timestamp) VALUES \
                    (1, 'schemas/01_setup.sql', X'00', '2026-11-26 00:00:00'), \
                    (99, 'schemas/99_extra.sql', X'01', '2026-11-26 00:00:00');",
            ),
            (
                "altered_historic",
                "INSERT INTO schema_versions (seq_no, file_name, hash, timestamp) VALUES \
                    (1, 'schemas/01_setup.sql', X'DEADBEEF', '2026-11-26 00:00:00');",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("bundles.db");
            create_legacy_db(&db_path, sql);

            let store = open_or_migrate_metadata_storage(
                Some(dir.path().to_path_buf()),
                Some("bundles.db".to_string()),
                &db_path,
            )
            .unwrap_or_else(|e| panic!("{label} migration should succeed: {e}"));
            drop(store);

            SqliteStorage::new(
                Some(dir.path().to_path_buf()),
                Some("bundles.db".to_string()),
                true,
            )
            .unwrap_or_else(|e| panic!("{label} migrated DB should reopen: {e}"));
        }
    }

    #[test]
    fn test_resolve_gateway_auth_config_explicit_empty_socket_opts_out() {
        use std::path::PathBuf;

        let grpc_enabled_opt_out = dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: "127.0.0.1:50051".parse().unwrap(),
            auth: dtnpm_core::config::GrpcAuthConfig {
                enabled: true,
                socket_path: Some(PathBuf::from("")),
                ..Default::default()
            },
        };
        let resolved = resolve_gateway_auth_config_with(&grpc_enabled_opt_out, false, || {
            panic!("default UDS resolver must not be called when socket-path is \"\"")
        });
        assert!(resolved.enabled);
        assert_eq!(resolved.socket_path, None);
        assert_eq!(resolved.socket_mode, "0660");
        assert!(build_grpc_server_config(&grpc_enabled_opt_out).is_some());

        // When grpc.enabled = false and socket-path = "", gRPC must remain disabled completely.
        let grpc_disabled_opt_out = dtnpm_core::config::GrpcConfig {
            enabled: false,
            address: "127.0.0.1:50051".parse().unwrap(),
            auth: dtnpm_core::config::GrpcAuthConfig {
                enabled: true,
                socket_path: Some(PathBuf::from("")),
                ..Default::default()
            },
        };
        assert!(!has_explicit_grpc_socket(&grpc_disabled_opt_out));
        assert!(build_grpc_server_config(&grpc_disabled_opt_out).is_none());
        let resolved_disabled =
            resolve_gateway_auth_config_with(&grpc_disabled_opt_out, false, || {
                panic!("default UDS resolver must not be called when grpc.enabled is false")
            });
        assert!(!resolved_disabled.enabled);
        assert_eq!(resolved_disabled.socket_path, None);

        // When grpc.enabled = true, auth.enabled = false, and socket-path = "",
        // socket_path normalizes to None so no UDS gateway is started.
        let grpc_unauth_opt_out = dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: "127.0.0.1:50051".parse().unwrap(),
            auth: dtnpm_core::config::GrpcAuthConfig {
                enabled: false,
                socket_path: Some(PathBuf::from("")),
                ..Default::default()
            },
        };
        let resolved_unauth = resolve_gateway_auth_config_with(&grpc_unauth_opt_out, false, || {
            panic!("default UDS resolver must not be called when socket-path is \"\"")
        });
        assert!(!resolved_unauth.enabled);
        assert_eq!(resolved_unauth.socket_path, None);

        // Verify TOML and YAML deserialization of `socket-path = ""` triggers opt-out cleanly.
        let dir = tempfile::tempdir().unwrap();
        let toml_path = dir.path().join("opt_out.toml");
        std::fs::write(
            &toml_path,
            "node-id = \"dtn://optout/\"\n[grpc]\nenabled = true\naddress = \"127.0.0.1:50051\"\n[grpc.auth]\nsocket-path = \"\"\n",
        )
        .unwrap();
        let toml_cfg = HamConfig::load(Some(&toml_path)).unwrap();
        let resolved_toml = resolve_gateway_auth_config_with(&toml_cfg.grpc, false, || {
            panic!("TOML socket-path = \"\" must disable auto-UDS")
        });
        assert_eq!(resolved_toml.socket_path, None);

        let yaml_path = dir.path().join("opt_out.yaml");
        std::fs::write(
            &yaml_path,
            "node-id: \"dtn://optout/\"\ngrpc:\n  enabled: false\n  address: \"127.0.0.1:50051\"\n  auth:\n    socket-path: \"\"\n",
        )
        .unwrap();
        let yaml_cfg = HamConfig::load(Some(&yaml_path)).unwrap();
        assert!(build_grpc_server_config(&yaml_cfg.grpc).is_none());
    }

    #[test]
    fn test_resolve_gateway_auth_config_explicit_custom_socket_preserves_path_and_mode() {
        use std::path::PathBuf;

        let custom_path = PathBuf::from("/var/run/dtnpm-custom/api.sock");
        let grpc_cfg = dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: "127.0.0.1:50051".parse().unwrap(),
            auth: dtnpm_core::config::GrpcAuthConfig {
                enabled: true,
                socket_path: Some(custom_path.clone()),
                socket_group: None,
                socket_mode: "0640".to_string(),
                ..Default::default()
            },
        };

        let resolved = resolve_gateway_auth_config_with(&grpc_cfg, false, || {
            panic!("default UDS resolver must not be called for explicit socket-path")
        });
        assert!(resolved.enabled);
        assert_eq!(resolved.socket_path, Some(custom_path.clone()));
        assert_eq!(resolved.socket_mode, "0640");

        // UDS-only mode (grpc.enabled = false + non-empty socket_path) enables gRPC server config.
        let uds_only = dtnpm_core::config::GrpcConfig {
            enabled: false,
            address: "127.0.0.1:50051".parse().unwrap(),
            auth: dtnpm_core::config::GrpcAuthConfig {
                enabled: true,
                socket_path: Some(custom_path.clone()),
                socket_group: None,
                socket_mode: "0660".to_string(),
                ..Default::default()
            },
        };
        assert!(has_explicit_grpc_socket(&uds_only));
        assert!(build_grpc_server_config(&uds_only).is_some());
        let resolved_uds_only = resolve_gateway_auth_config_with(&uds_only, false, || {
            panic!("default UDS resolver must not be called for explicit socket-path")
        });
        assert!(!resolved_uds_only.enabled);
        assert_eq!(resolved_uds_only.socket_path, Some(custom_path));
        assert_eq!(resolved_uds_only.socket_mode, "0660");
    }

    #[cfg(unix)]
    #[test]
    fn test_resolve_gateway_auth_config_default_uds_and_permissions() {
        use std::path::PathBuf;

        let base_cfg = dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: "127.0.0.1:50051".parse().unwrap(),
            auth: dtnpm_core::config::GrpcAuthConfig {
                enabled: true,
                socket_path: None,
                socket_group: None,
                socket_mode: "0660".to_string(),
                ..Default::default()
            },
        };

        // 1. User-private auto-resolved socket without socket-group forces mode 0600.
        let user_sock = PathBuf::from("/run/user/1000/dtnpm/dtnpm.sock");
        let resolved_user =
            resolve_gateway_auth_config_with(&base_cfg, false, || Some(user_sock.clone()));
        assert!(resolved_user.enabled);
        assert_eq!(resolved_user.socket_path, Some(user_sock.clone()));
        assert_eq!(resolved_user.socket_mode, "0600");

        // 2. Auto-resolved socket with explicit socket-group preserves configured socket_mode (0660).
        let mut group_cfg = base_cfg.clone();
        group_cfg.auth.socket_group = Some("dtnpm".to_string());
        let resolved_group =
            resolve_gateway_auth_config_with(&group_cfg, false, || Some(user_sock.clone()));
        assert_eq!(resolved_group.socket_path, Some(user_sock.clone()));
        assert_eq!(resolved_group.socket_mode, "0660");

        // 2b. Blank socket-group ("") is treated as unset and still enforces mode 0600.
        let mut blank_group_cfg = base_cfg.clone();
        blank_group_cfg.auth.socket_group = Some("   ".to_string());
        let resolved_blank_group =
            resolve_gateway_auth_config_with(&blank_group_cfg, false, || Some(user_sock.clone()));
        assert_eq!(resolved_blank_group.socket_path, Some(user_sock));
        assert_eq!(resolved_blank_group.socket_mode, "0600");

        // 3. System socket path (/run/dtnpm/dtnpm.sock) preserves configured socket_mode (0660).
        let system_sock = PathBuf::from(dtnpm_core::iam::grpc_guard::SYSTEM_GRPC_SOCKET_PATH);
        let resolved_system =
            resolve_gateway_auth_config_with(&base_cfg, false, || Some(system_sock.clone()));
        assert_eq!(resolved_system.socket_path, Some(system_sock));
        assert_eq!(resolved_system.socket_mode, "0660");

        // 4. If no safe path fits within sun_path (None), UDS binding is skipped cleanly.
        let resolved_none = resolve_gateway_auth_config_with(&base_cfg, false, || None);
        assert!(resolved_none.enabled);
        assert_eq!(resolved_none.socket_path, None);

        // 5. Real wrapper resolves a valid default socket path ending with dtnpm.sock
        //    (using a fixed short data_dir so this check is independent of TMPDIR length).
        let resolved_real =
            resolve_gateway_auth_config(&base_cfg, false, std::path::Path::new("/tmp/dtnpm-test"));
        let bound = resolved_real
            .socket_path
            .expect("default UDS path must resolve for short data_dir");
        assert_eq!(
            bound.file_name().and_then(|n| n.to_str()),
            Some("dtnpm.sock")
        );
        let expected_mode = if bound
            == std::path::Path::new(dtnpm_core::iam::grpc_guard::SYSTEM_GRPC_SOCKET_PATH)
        {
            "0660"
        } else {
            "0600"
        };
        assert_eq!(resolved_real.socket_mode, expected_mode);
    }

    #[test]
    fn test_resolve_gateway_auth_config_skips_auto_uds_for_in_memory_non_default_port_or_unauth() {
        // 1. storage.in_memory = true -> no auto-UDS.
        let default_cfg = dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: "127.0.0.1:50051".parse().unwrap(),
            auth: dtnpm_core::config::GrpcAuthConfig {
                enabled: true,
                socket_path: None,
                ..Default::default()
            },
        };
        let resolved_mem = resolve_gateway_auth_config_with(&default_cfg, true, || {
            panic!("default UDS resolver must not be called in in-memory mode")
        });
        assert!(resolved_mem.enabled);
        assert_eq!(resolved_mem.socket_path, None);

        // 2. Non-default port (not 50051) -> no auto-UDS.
        let non_default_port_cfg = dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: "127.0.0.1:41234".parse().unwrap(),
            auth: dtnpm_core::config::GrpcAuthConfig {
                enabled: true,
                socket_path: None,
                ..Default::default()
            },
        };
        let resolved_port = resolve_gateway_auth_config_with(&non_default_port_cfg, false, || {
            panic!("default UDS resolver must not be called for non-50051 ports")
        });
        assert!(resolved_port.enabled);
        assert_eq!(resolved_port.socket_path, None);

        // 3. auth.enabled = false -> no auto-UDS.
        let unauth_cfg = dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: "127.0.0.1:50051".parse().unwrap(),
            auth: dtnpm_core::config::GrpcAuthConfig {
                enabled: false,
                socket_path: None,
                ..Default::default()
            },
        };
        let resolved_unauth = resolve_gateway_auth_config_with(&unauth_cfg, false, || {
            panic!("default UDS resolver must not be called when grpc.auth.enabled is false")
        });
        assert!(!resolved_unauth.enabled);
        assert_eq!(resolved_unauth.socket_path, None);

        // Verify TOML and YAML deserialization of `socket-path = ""` triggers opt-out cleanly.
        let dir = tempfile::tempdir().unwrap();
        let toml_path = dir.path().join("opt_out.toml");
        std::fs::write(
            &toml_path,
            "node-id = \"dtn://optout/\"\n[grpc]\nenabled = true\naddress = \"127.0.0.1:50051\"\n[grpc.auth]\nsocket-path = \"\"\n",
        )
        .unwrap();
        let toml_cfg = HamConfig::load(Some(&toml_path)).unwrap();
        let resolved_toml = resolve_gateway_auth_config_with(&toml_cfg.grpc, false, || {
            panic!("TOML socket-path = \"\" must disable auto-UDS")
        });
        assert_eq!(resolved_toml.socket_path, None);

        let yaml_path = dir.path().join("opt_out.yaml");
        std::fs::write(
            &yaml_path,
            "node-id: \"dtn://optout/\"\ngrpc:\n  enabled: false\n  address: \"127.0.0.1:50051\"\n  auth:\n    socket-path: \"\"\n",
        )
        .unwrap();
        let yaml_cfg = HamConfig::load(Some(&yaml_path)).unwrap();
        assert!(build_grpc_server_config(&yaml_cfg.grpc).is_none());
    }

    #[cfg(feature = "cla-bluetooth")]
    #[test]
    fn test_parse_cscl_bluetooth_cla_config_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let toml_path = dir.path().join("bt.toml");
        std::fs::write(
            &toml_path,
            r#"
node-id = "dtn://bt-test/"
[[clas]]
name = "bt0"
type = "cscl-bluetooth"
enabled = true
max-sessions = 8
[[clas.peers]]
mac = "04:29:2e:cf:df:b4"
node-id = "dtn://phone/"
enabled = true
"#,
        )
        .unwrap();
        let cfg = HamConfig::load(Some(&toml_path)).unwrap();
        assert_eq!(cfg.clas.len(), 1);
        let parsed = cfg.clas[0]
            .cla_type
            .parse_as::<dtnpm_cla_cscl_bluetooth::Config>("cscl-bluetooth")
            .unwrap()
            .expect("should parse cscl-bluetooth config");
        parsed.validate().expect("config should validate");
        assert_eq!(parsed.effective_max_sessions(), 8);
        assert_eq!(parsed.peers.len(), 1);
        assert_eq!(parsed.peers[0].mac, "04:29:2e:cf:df:b4");
    }

    #[cfg(feature = "cla-aprs")]
    #[test]
    fn test_parse_aprs_kiss_cla_config_and_explicit_destinations_from_toml() {
        let dir = tempfile::tempdir().unwrap();
        let toml_path = dir.path().join("aprs.toml");
        std::fs::write(
            &toml_path,
            r#"
node-id = "dtn://n0call-2/"
callsign = "N0CALL-10"
[[clas]]
name = "aprs0"
type = "aprs-kiss"
enabled = true
aliases = ["2M", "VHF"]
kiss-addr = "127.0.0.1:8001"
callsign = "N0CALL-10"
local-callsigns = ["N0CALL"]
local-target-eid = "dtn://n0call-2/chat"
tx-path = ["WIDE1-1", "WIDE2-1"]
explicit-destinations = ["F4ABC-7", "dtn://k2stat/**"]
"#,
        )
        .unwrap();
        let cfg = HamConfig::load(Some(&toml_path)).unwrap();
        assert_eq!(cfg.clas.len(), 1);
        let parsed = cfg.clas[0]
            .cla_type
            .parse_as::<dtnpm_cla_aprs_kiss::Config>("aprs-kiss")
            .unwrap()
            .expect("should parse aprs-kiss config");
        parsed.validate().expect("config should validate");
        assert_eq!(parsed.callsign, "N0CALL-10");
        assert_eq!(parsed.local_callsigns, vec!["N0CALL".to_string()]);
        assert_eq!(
            parsed.local_target_eid.as_deref(),
            Some("dtn://n0call-2/chat")
        );
        assert_eq!(parsed.tx_path, vec!["WIDE1-1", "WIDE2-1"]);

        let routes =
            crate::cla_runtime::parse_aprs_explicit_routes(&cfg.clas[0], &parsed.gateway_peer_eid)
                .expect("explicit routes should parse");
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0].0.to_string(), "dtn://f4abc-7/chat");
        assert_eq!(routes[1].0.to_string(), "dtn://k2stat/**");
    }
}
