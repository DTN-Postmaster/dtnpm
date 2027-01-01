//! Runtime CLA adapters (`ClaRuntimeHandle`) and dynamic hot-registration factory
//! (`HamClaEngineFactory`) bridging `dtnpm` concrete CLA engines with `dtnpm_core::ClaManager`.

use core::num::NonZeroU64;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Context;
use dtnpm_core::backoff::{BackoffConfig, ExponentialBackoff};
use dtnpm_core::cat_rigctld::{CatTelemetrySnapshot, RigctldClient};
use dtnpm_core::cla_manager::{ClaManager, ManagedClaEntry, PeerConnectionStatus};
use dtnpm_core::cla_observer::{ClaLifecycleGate, ObservedCla, PeerObserver};
use dtnpm_core::cla_supervisor::{
    ClaBuiltRuntime, ClaEngineFactory, ClaOperationalState, ClaRuntimeHandle, ConfigTrustSource,
    InFlightTransferDto, ModemProcessSupervisor, TncTelemetryDto, now_epoch_ms,
};
use dtnpm_core::config::cla::{
    ClaConfig, ClaType, ScheduleConfig, Tcpclv4HamConfig, cla_control_probe_addr,
};
use dtnpm_core::coordinator::{ContactCoordinator, ContactSchedule, ContactTarget};
#[cfg(any(feature = "cla-ltp", feature = "cla-hqfbp"))]
use dtnpm_core::kiss_hw::KissHardwareRequest;
use hardy_async::{CancellationToken, TaskPool, async_trait};
use hardy_bpa::bpa::{Bpa, BpaRegistration};
use hardy_bpa::cla::{
    Acceptance, Cla, ClaAddress, ClaAddressType, ClaInit, ForwardBundleResult, Result as ClaResult,
    Sink, TransferOutcome,
};
use hardy_bpa::stream::{Receiver, Segment};
use hardy_bpv7::bundle::Id;
use hardy_bpv7::eid::NodeId;
use tokio::sync::{OnceCell, watch};
use tracing::{info, warn};

/// Wraps a [`ContactExecutionEndpoint`] to ensure any configured external modem and `rigctld`
/// processes are running (skipping launch if already reachable) before opening a scheduled contact.
pub struct AuxProcessEndpointWrapper {
    pub inner: Arc<dyn dtnpm_core::coordinator::ContactExecutionEndpoint>,
    pub cla_manager: ClaManager,
    pub cla_name: String,
}

#[async_trait]
impl dtnpm_core::coordinator::ContactExecutionEndpoint for AuxProcessEndpointWrapper {
    async fn start_contact(&self, callsign: &str, node_id: Option<&NodeId>) -> Result<(), String> {
        if self
            .cla_manager
            .is_cla_or_peer_silenced(&self.cla_name, Some(callsign))
            .await
        {
            return Err(format!(
                "Peer '{callsign}' on CLA '{}' is disabled or paused",
                self.cla_name
            ));
        }
        self.cla_manager
            .ensure_aux_processes_running(&self.cla_name)
            .await;
        self.inner.start_contact(callsign, node_id).await
    }

    async fn end_contact(&self, callsign: &str) -> Result<(), String> {
        self.inner.end_contact(callsign).await
    }

    async fn is_active(&self) -> bool {
        self.inner.is_active().await
    }
}

enum RetryOutcome<T> {
    Done(T),
    Silenced,
    #[cfg_attr(not(feature = "cla-mercury"), allow(dead_code))]
    TimedOut(Option<String>),
}

async fn retry_until_deadline<T, F, Fut>(
    mgr: &ClaManager,
    cla_name: &str,
    peer_id: &str,
    duration: Duration,
    failure_prefix: &str,
    cancel: Option<&CancellationToken>,
    mut op: F,
) -> RetryOutcome<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let deadline = tokio::time::Instant::now() + duration;
    let mut backoff = ExponentialBackoff::new(BackoffConfig::default());
    let mut last_err = None;
    let mut attempt: u32 = 1;

    while tokio::time::Instant::now() < deadline {
        if cancel.is_some_and(CancellationToken::is_cancelled)
            || mgr.is_cla_or_peer_silenced(cla_name, Some(peer_id)).await
        {
            backoff.reset();
            mgr.update_peer_runtime_state(
                cla_name,
                peer_id,
                PeerConnectionStatus::Disconnected,
                Some(0),
                Some(None),
                Some(None),
            )
            .await;
            return RetryOutcome::Silenced;
        }
        mgr.update_peer_runtime_state(
            cla_name,
            peer_id,
            PeerConnectionStatus::Connecting,
            Some(attempt),
            Some(None),
            None,
        )
        .await;
        let op_res = if let Some(tok) = cancel {
            tokio::select! {
                _ = tok.cancelled() => {
                    backoff.reset();
                    mgr.update_peer_runtime_state(
                        cla_name,
                        peer_id,
                        PeerConnectionStatus::Disconnected,
                        Some(0),
                        Some(None),
                        Some(None),
                    )
                    .await;
                    return RetryOutcome::Silenced;
                }
                res = op() => res,
            }
        } else {
            op().await
        };
        match op_res {
            Ok(val) => {
                backoff.reset();
                mgr.update_peer_runtime_state(
                    cla_name,
                    peer_id,
                    PeerConnectionStatus::Connected,
                    Some(0),
                    Some(None),
                    Some(None),
                )
                .await;
                return RetryOutcome::Done(val);
            }
            Err(msg) => {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    backoff.reset();
                    mgr.update_peer_runtime_state(
                        cla_name,
                        peer_id,
                        PeerConnectionStatus::Disconnected,
                        Some(0),
                        Some(None),
                        Some(None),
                    )
                    .await;
                    return RetryOutcome::Silenced;
                }
                mgr.push_console(
                    cla_name,
                    "TNC",
                    format!("{failure_prefix} {peer_id} failed: {msg}"),
                )
                .await;
                last_err = Some(msg.clone());
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let Some(delay) = backoff.next_delay() else {
                    break;
                };
                let sleep_dur = delay.min(remaining);
                mgr.update_peer_runtime_state(
                    cla_name,
                    peer_id,
                    PeerConnectionStatus::Connecting,
                    Some(attempt),
                    Some(Some(sleep_dur.as_secs().max(1))),
                    Some(Some(msg)),
                )
                .await;
                attempt = attempt.saturating_add(1);
                if let Some(tok) = cancel {
                    tokio::select! {
                        _ = tok.cancelled() => {
                            backoff.reset();
                            mgr.update_peer_runtime_state(
                                cla_name,
                                peer_id,
                                PeerConnectionStatus::Disconnected,
                                Some(0),
                                Some(None),
                                Some(None),
                            )
                            .await;
                            return RetryOutcome::Silenced;
                        }
                        _ = tokio::time::sleep(sleep_dur) => {}
                    }
                } else {
                    tokio::time::sleep(sleep_dur).await;
                }
            }
        }
    }
    mgr.update_peer_runtime_state(
        cla_name,
        peer_id,
        PeerConnectionStatus::Disconnected,
        None,
        Some(None),
        Some(last_err.clone()),
    )
    .await;
    RetryOutcome::TimedOut(last_err)
}

/// BPA registration context captured once by long-lived managed CLA wrappers so
/// inner upstream engines (`hardy_tcpclv4::Tcpclv4`, `hardy_file_cla::Cla`) can be
/// cleanly stopped on pause/disable and restarted on resume/enable without
/// unregistering the outer CLA from Hardy BPA or `ClaManager`.
#[derive(Clone)]
struct RegisteredBpaContext {
    sink: Arc<dyn Sink>,
    node_ids: Vec<NodeId>,
    max_bundle_size: Option<NonZeroU64>,
}

/// Scoped child [`Sink`] handed to an active inner upstream CLA instance.
///
/// Prevents inner teardown from unregistering the long-lived parent BPA registration,
/// converts teardown/silence dispatches into `Err(Disconnected)` (preventing `file-cla`
/// from quarantining valid bundles into `refused/` during pause/disable), and tracks
/// advertised peer addresses so deactivation cleanly withdraws them from `ClaLifecycleGate`.
struct ChildClaSink {
    parent: Arc<dyn Sink>,
    gate: Arc<ClaLifecycleGate>,
    alive: AtomicBool,
    tracked_peers: tokio::sync::Mutex<Vec<ClaAddress>>,
}

impl ChildClaSink {
    fn new(parent: Arc<dyn Sink>, gate: Arc<ClaLifecycleGate>) -> Self {
        Self {
            parent,
            gate,
            alive: AtomicBool::new(true),
            tracked_peers: tokio::sync::Mutex::new(Vec::new()),
        }
    }

    fn is_live(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.gate.is_silenced()
    }

    fn mark_dead(&self) {
        self.alive.store(false, Ordering::Release);
    }

    async fn withdraw_tracked_peers(&self) {
        let peers = {
            let mut guard = self.tracked_peers.lock().await;
            std::mem::take(&mut *guard)
        };
        for addr in peers {
            let _ = self.parent.remove_peer(&addr).await;
        }
    }
}

struct ChildClaSinkHandle(Arc<ChildClaSink>);

#[async_trait]
impl Sink for ChildClaSinkHandle {
    async fn unregister(&self) {
        // Inner engine unregistration must never tear down the long-lived parent BPA registration.
    }

    async fn dispatch(
        &self,
        peer_node: Option<&NodeId>,
        peer_addr: Option<&ClaAddress>,
        stream: &mut dyn Receiver<Segment>,
    ) -> ClaResult<Acceptance> {
        if !self.0.is_live() {
            return Err(hardy_bpa::cla::Error::Disconnected);
        }
        let res = self.0.parent.dispatch(peer_node, peer_addr, stream).await;
        if matches!(res, Ok(Acceptance::Refused)) && !self.0.is_live() {
            return Err(hardy_bpa::cla::Error::Disconnected);
        }
        res
    }

    async fn add_peer(&self, cla_addr: ClaAddress, node_ids: &[NodeId]) -> ClaResult<bool> {
        if !self.0.is_live() {
            return Ok(false);
        }
        // Record before awaiting `parent.add_peer`: `ObservedClaSink` records `known_peers`
        // prior to forwarding to BPA, so tracking first ensures teardown always clears it.
        {
            let mut peers = self.0.tracked_peers.lock().await;
            if !peers.contains(&cla_addr) {
                peers.push(cla_addr.clone());
            }
        }
        self.0.parent.add_peer(cla_addr, node_ids).await
    }

    async fn remove_peer(&self, cla_addr: &ClaAddress) -> ClaResult<bool> {
        if !self.0.alive.load(Ordering::Acquire) {
            return Ok(false);
        }
        {
            let mut peers = self.0.tracked_peers.lock().await;
            peers.retain(|a| a != cla_addr);
        }
        self.0.parent.remove_peer(cla_addr).await
    }

    async fn transfer_outcome(&self, bundle_id: &Id, outcome: TransferOutcome) -> ClaResult<()> {
        self.0.parent.transfer_outcome(bundle_id, outcome).await
    }
}

struct ActiveInner<T> {
    cla: Arc<T>,
    child_sink: Arc<ChildClaSink>,
}

/// Default TCPCLv4 transfer MRU (1 GiB), matching `hardy_tcpclv4::builder::Tcpclv4Builder`.
const DEFAULT_TCPCLV4_TRANSFER_MRU_BYTES: u64 = 0x4000_0000;

fn build_tcpclv4_engine(
    cla_name: &str,
    tcp_cfg: &Tcpclv4HamConfig,
) -> anyhow::Result<Arc<hardy_tcpclv4::Tcpclv4>> {
    let mut b = hardy_tcpclv4::Tcpclv4::builder();
    if let Some(ref listeners) = tcp_cfg.listeners {
        for addr in listeners {
            b = b.listen(*addr);
        }
    } else if let Some(addr) = tcp_cfg.address {
        b = b.listen(addr);
    } else {
        b = b.listen_default();
    }

    if tcp_cfg.require_tls == Some(false) {
        info!("TCPCLv4 '{cla_name}': TLS disabled for amateur radio compliance");
    } else if tcp_cfg.require_tls == Some(true) {
        warn!("TCPCLv4 '{cla_name}': TLS enabled");
    }

    if let Some(mru) = tcp_cfg.segment_mru {
        b = b.segment_mru(mru);
    }
    if let Some(mru) = tcp_cfg.transfer_mru {
        b = b.transfer_mru(mru);
    }

    Ok(Arc::new(b.build().context("Failed to build TCPCLv4 CLA")?))
}

struct TcpclLifecycleState {
    registered: Option<RegisteredBpaContext>,
    desired_active: bool,
    permanently_unregistered: bool,
    pending_prebuilt: Option<Arc<hardy_tcpclv4::Tcpclv4>>,
    active: Option<ActiveInner<hardy_tcpclv4::Tcpclv4>>,
    activation_cancel: CancellationToken,
    continuous_dial_cancel: CancellationToken,
}

/// Long-lived lifecycle wrapper around `hardy_tcpclv4::Tcpclv4` keeping the BPA
/// registration, `ObservedCla`, and `ClaLifecycleGate` intact in-place across
/// dormant startup, pause/resume, and disable/enable transitions.
pub struct ManagedTcpclv4Cla {
    cla_name: String,
    tcp_cfg: Tcpclv4HamConfig,
    cla_manager: ClaManager,
    gate: Arc<ClaLifecycleGate>,
    default_peers: Vec<SocketAddr>,
    current: std::sync::RwLock<Option<Arc<hardy_tcpclv4::Tcpclv4>>>,
    lifecycle: tokio::sync::Mutex<TcpclLifecycleState>,
}

impl ManagedTcpclv4Cla {
    /// Creates a new lifecycle-managed TCPCLv4 CLA wrapper.
    ///
    /// When `initial_enabled` is `false`, zero listening sockets are bound and zero
    /// peers are registered in `cla_manager` until [`activate`](Self::activate) is called.
    pub async fn new(
        cla_name: String,
        tcp_cfg: Tcpclv4HamConfig,
        cla_manager: ClaManager,
        gate: Arc<ClaLifecycleGate>,
        default_peers: Vec<SocketAddr>,
        initial_enabled: bool,
    ) -> anyhow::Result<Self> {
        let activation_cancel = CancellationToken::new();
        let continuous_dial_cancel = activation_cancel.child_token();
        let pending_prebuilt = if initial_enabled {
            let cla = build_tcpclv4_engine(&cla_name, &tcp_cfg)?;
            for &addr in &default_peers {
                cla_manager.register_tcp_peer(cla.clone(), addr).await;
            }
            Some(cla)
        } else {
            activation_cancel.cancel();
            info!("TCPCLv4 '{cla_name}' initialized dormant (disabled; zero sockets bound)");
            None
        };

        Ok(Self {
            cla_name,
            tcp_cfg,
            cla_manager,
            gate,
            default_peers,
            current: std::sync::RwLock::new(None),
            lifecycle: tokio::sync::Mutex::new(TcpclLifecycleState {
                registered: None,
                desired_active: initial_enabled,
                permanently_unregistered: false,
                pending_prebuilt,
                active: None,
                activation_cancel,
                continuous_dial_cancel,
            }),
        })
    }

    /// Returns the BPA registration metadata without binding any listening socket.
    #[must_use]
    pub fn cla_init(&self) -> ClaInit {
        ClaInit {
            address_type: Some(ClaAddressType::Tcp),
            lane_count: None,
            max_bundle_size: self
                .tcp_cfg
                .transfer_mru
                .or_else(|| NonZeroU64::new(DEFAULT_TCPCLV4_TRANSFER_MRU_BYTES)),
        }
    }

    /// Returns the currently active underlying `Tcpclv4` instance, if running.
    #[must_use]
    pub fn active_cla(&self) -> Option<Arc<hardy_tcpclv4::Tcpclv4>> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns `true` when an underlying `Tcpclv4` engine is actively registered and running.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Returns the currently bound listening addresses, or empty when dormant/paused/disabled.
    #[must_use]
    pub fn listen_addresses(&self) -> Vec<SocketAddr> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|cla| cla.listen_addresses().to_vec())
            .unwrap_or_default()
    }

    /// Returns a cancellation token cancelled whenever this CLA is paused, disabled, or unregistered.
    pub async fn activation_cancel_token(&self) -> CancellationToken {
        self.lifecycle.lock().await.activation_cancel.clone()
    }

    /// Cancels any previously spawned continuous dial loops for this CLA and returns
    /// a fresh child token linked to the current `activation_cancel` generation so
    /// at most one continuous dial loop per peer can run at any time.
    pub async fn reset_continuous_dial_token(&self) -> CancellationToken {
        let mut guard = self.lifecycle.lock().await;
        guard.continuous_dial_cancel.cancel();
        let next = guard.activation_cancel.child_token();
        guard.continuous_dial_cancel = next.clone();
        next
    }

    async fn resolve_current_peers(&self) -> Vec<SocketAddr> {
        if let Some(cfg) = self.cla_manager.get_cla_config(&self.cla_name).await
            && let ClaType::TcpClv4(tcp_cfg) = cfg.cla_type
        {
            return resolve_tcp_peer_addrs(tcp_cfg.peers.as_deref().unwrap_or(&[])).await;
        }
        self.default_peers.clone()
    }

    async fn register_tcp_peers(&self, cla: &Arc<hardy_tcpclv4::Tcpclv4>) {
        let peers = self.resolve_current_peers().await;
        for addr in peers {
            self.cla_manager.register_tcp_peer(cla.clone(), addr).await;
        }
    }

    async fn register_inner_locked(
        &self,
        guard: &mut TcpclLifecycleState,
        ctx: &RegisteredBpaContext,
        cla: Arc<hardy_tcpclv4::Tcpclv4>,
    ) {
        if guard.activation_cancel.is_cancelled() {
            guard.activation_cancel = CancellationToken::new();
            guard.continuous_dial_cancel = guard.activation_cancel.child_token();
        }
        let child_sink = Arc::new(ChildClaSink::new(ctx.sink.clone(), self.gate.clone()));
        cla.on_register(
            Box::new(ChildClaSinkHandle(child_sink.clone())),
            &ctx.node_ids,
            ctx.max_bundle_size,
        )
        .await;
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = Some(cla.clone());
        self.register_tcp_peers(&cla).await;
        guard.active = Some(ActiveInner { cla, child_sink });
    }

    async fn teardown_locked(&self, guard: &mut TcpclLifecycleState, permanent: bool) -> bool {
        let was_active =
            guard.desired_active || guard.active.is_some() || guard.pending_prebuilt.is_some();
        if permanent {
            guard.permanently_unregistered = true;
        }
        guard.desired_active = false;
        guard.activation_cancel.cancel();
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = None;

        if let Some(prebuilt) = guard.pending_prebuilt.take() {
            self.cla_manager.unregister_tcp_cla(&prebuilt).await;
            drop(prebuilt);
        }

        if let Some(active) = guard.active.take() {
            active.child_sink.mark_dead();
            active.cla.on_unregister().await;
            active.child_sink.withdraw_tracked_peers().await;
            self.cla_manager.unregister_tcp_cla(&active.cla).await;
            info!(
                cla = %self.cla_name,
                "TCPCLv4 listener and active sessions stopped"
            );
        }
        was_active
    }

    /// Binds listeners and activates the underlying `Tcpclv4` instance in-place.
    ///
    /// Returns `Ok(true)` only when this call transitioned an inactive CLA into an
    /// active running engine; returns `Ok(false)` if it was already active or is still
    /// waiting for initial BPA `on_register`.
    pub async fn activate(&self) -> Result<bool, String> {
        let mut guard = self.lifecycle.lock().await;
        if guard.permanently_unregistered {
            return Err(format!(
                "TCPCLv4 CLA '{}' has been permanently unregistered",
                self.cla_name
            ));
        }
        if guard.active.is_some() {
            guard.desired_active = true;
            return Ok(false);
        }

        let cla = match guard.pending_prebuilt.take() {
            Some(c) => c,
            None => build_tcpclv4_engine(&self.cla_name, &self.tcp_cfg)
                .map_err(|e| format!("Failed to start TCPCLv4 CLA '{}': {e}", self.cla_name))?,
        };

        let activated_now = if let Some(ctx) = guard.registered.clone() {
            self.register_inner_locked(&mut guard, &ctx, cla).await;
            true
        } else {
            if guard.activation_cancel.is_cancelled() {
                guard.activation_cancel = CancellationToken::new();
                guard.continuous_dial_cancel = guard.activation_cancel.child_token();
            }
            self.register_tcp_peers(&cla).await;
            guard.pending_prebuilt = Some(cla);
            false
        };

        guard.desired_active = true;
        Ok(activated_now)
    }

    /// Tears down active TCPCLv4 sessions, stops all listener sockets, cancels in-flight
    /// dial tasks, and withdraws tracked peers while keeping the outer BPA registration intact.
    ///
    /// Returns `true` if an active or armed engine was torn down.
    pub async fn deactivate(&self) -> bool {
        let mut guard = self.lifecycle.lock().await;
        self.teardown_locked(&mut guard, false).await
    }

    /// Permanently tears down the inner engine, notifies peer observers, and unregisters
    /// the outer CLA from Hardy BPA.
    pub async fn shutdown_and_unregister(&self) {
        let parent_sink = {
            let mut guard = self.lifecycle.lock().await;
            self.teardown_locked(&mut guard, true).await;
            guard.registered.as_ref().map(|ctx| ctx.sink.clone())
        };

        if let Some(sink) = parent_sink {
            sink.unregister().await;
        }
    }
}

async fn resolve_tcp_peer_addrs(raw_peers: &[String]) -> Vec<SocketAddr> {
    let mut peers = Vec::new();
    for peer_str in raw_peers {
        if let Ok(addr) = peer_str.parse::<SocketAddr>() {
            if !peers.contains(&addr) {
                peers.push(addr);
            }
        } else if let Ok(addrs) = tokio::net::lookup_host(peer_str).await {
            for addr in addrs {
                if !peers.contains(&addr) {
                    peers.push(addr);
                }
            }
        }
    }
    peers
}

#[async_trait]
impl Cla for ManagedTcpclv4Cla {
    async fn on_register(
        &self,
        sink: Box<dyn Sink>,
        node_ids: &[NodeId],
        max_bundle_size: Option<NonZeroU64>,
    ) {
        let mut guard = self.lifecycle.lock().await;
        let ctx = RegisteredBpaContext {
            sink: Arc::from(sink),
            node_ids: node_ids.to_vec(),
            max_bundle_size,
        };
        guard.registered = Some(ctx.clone());

        if guard.permanently_unregistered || !guard.desired_active || guard.active.is_some() {
            return;
        }

        let cla = match guard.pending_prebuilt.take() {
            Some(c) => c,
            None => match build_tcpclv4_engine(&self.cla_name, &self.tcp_cfg) {
                Ok(c) => c,
                Err(e) => {
                    warn!(
                        cla = %self.cla_name,
                        "Failed to start TCPCLv4 CLA during BPA registration: {e}"
                    );
                    guard.desired_active = false;
                    guard.activation_cancel.cancel();
                    return;
                }
            },
        };

        self.register_inner_locked(&mut guard, &ctx, cla).await;
    }

    async fn on_unregister(&self) {
        let mut guard = self.lifecycle.lock().await;
        self.teardown_locked(&mut guard, true).await;
    }

    async fn forward(
        &self,
        lane: Option<u32>,
        cla_addr: &ClaAddress,
        bundle_id: &Id,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> ClaResult<ForwardBundleResult> {
        let Some(cla) = self.active_cla() else {
            return Ok(ForwardBundleResult::NoNeighbour);
        };
        cla.forward(lane, cla_addr, bundle_id, total_len, stream)
            .await
    }
}

/// Runtime handle for `Tcpclv4`.
pub struct TcpclRuntimeHandle {
    pub cla: Arc<ManagedTcpclv4Cla>,
    pub cla_manager: ClaManager,
    pub cla_name: String,
    pub default_peers: Vec<std::net::SocketAddr>,
}

impl TcpclRuntimeHandle {
    async fn spawn_continuous_dials(&self, max_retries: Option<u32>) {
        let peers = self.cla.resolve_current_peers().await;
        let dial_cancel = self.cla.reset_continuous_dial_token().await;
        for addr in peers {
            let managed = self.cla.clone();
            let mgr = self.cla_manager.clone();
            let cla_name = self.cla_name.clone();
            let cancel = dial_cancel.clone();
            tokio::spawn(async move {
                let mut backoff = ExponentialBackoff::new(BackoffConfig::with_bounds(
                    Duration::from_secs(2),
                    Duration::from_secs(60),
                    max_retries,
                ));
                loop {
                    if cancel.is_cancelled()
                        || mgr
                            .is_cla_or_peer_silenced(&cla_name, Some(&addr.to_string()))
                            .await
                    {
                        backoff.reset();
                        break;
                    }
                    let Some(cla) = managed.active_cla() else {
                        break;
                    };
                    let res = tokio::select! {
                        _ = cancel.cancelled() => {
                            backoff.reset();
                            break;
                        }
                        res = mgr.connect_tcp_peer(&cla, addr) => res,
                    };
                    match res {
                        Ok(true) => {
                            backoff.reset();
                            mgr.push_console(
                                &cla_name,
                                "TNC",
                                format!("TCPCLv4 connected to {addr}"),
                            )
                            .await;
                            break;
                        }
                        Ok(false) => {
                            backoff.reset();
                            break;
                        }
                        Err(e) => {
                            if cancel.is_cancelled() {
                                backoff.reset();
                                break;
                            }
                            mgr.push_console(
                                &cla_name,
                                "TNC",
                                format!("TCPCLv4 connect to {addr} failed: {e}"),
                            )
                            .await;
                            let Some(delay) = backoff.next_delay() else {
                                break;
                            };
                            tokio::select! {
                                _ = cancel.cancelled() => {
                                    backoff.reset();
                                    break;
                                }
                                _ = tokio::time::sleep(delay) => {}
                            }
                        }
                    }
                }
            });
        }
    }
}

#[async_trait]
impl ClaRuntimeHandle for TcpclRuntimeHandle {
    async fn open_window(
        &self,
        peer: Option<String>,
        duration: Duration,
        _until_drained: bool,
    ) -> Result<(), String> {
        let targets: Vec<std::net::SocketAddr> = match peer.as_deref().map(str::trim) {
            Some(p) if !p.is_empty() => match p.parse::<SocketAddr>() {
                Ok(addr) => vec![addr],
                Err(_) => tokio::net::lookup_host(p)
                    .await
                    .map(|iter| iter.collect())
                    .map_err(|e| format!("Invalid TCPCLv4 peer address '{p}': {e}"))?,
            },
            _ => {
                let resolved = self.cla.resolve_current_peers().await;
                if resolved.is_empty() {
                    self.default_peers.clone()
                } else {
                    resolved
                }
            }
        };
        if targets.is_empty() {
            return Err("No TCPCLv4 peer address specified or configured".to_string());
        }
        let window_dur = if duration.is_zero() {
            Duration::from_secs(60)
        } else {
            duration
        };
        let activation_cancel = self.cla.activation_cancel_token().await;
        let window_peer = if targets.len() == 1 {
            Some(targets[0].to_string())
        } else {
            None
        };
        let window_gen = self
            .cla_manager
            .set_opportunistic_window(&self.cla_name, window_peer, Some(window_dur), false)
            .await;
        let remaining_targets = Arc::new(AtomicUsize::new(targets.len()));
        for addr in targets {
            let managed = self.cla.clone();
            let mgr = self.cla_manager.clone();
            let cla_name = self.cla_name.clone();
            let cancel = activation_cancel.clone();
            let remaining = remaining_targets.clone();
            tokio::spawn(async move {
                let peer_str = addr.to_string();
                if let RetryOutcome::Done(connected) = retry_until_deadline(
                    &mgr,
                    &cla_name,
                    &peer_str,
                    window_dur,
                    "TCPCLv4 connect to",
                    Some(&cancel),
                    || {
                        let mgr = mgr.clone();
                        let managed = managed.clone();
                        async move {
                            let cla = managed
                                .active_cla()
                                .ok_or_else(|| "TCPCLv4 CLA is not active".to_string())?;
                            mgr.connect_tcp_peer_with_status(&cla, addr, false)
                                .await
                                .map_err(|e| e.to_string())
                        }
                    },
                )
                .await
                {
                    let msg = if connected {
                        format!("TCPCLv4 connected to {addr}")
                    } else {
                        format!("TCPCLv4 session to {addr} already active; skipping duplicate dial")
                    };
                    mgr.push_console(&cla_name, "TNC", msg).await;
                }
                if remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                    mgr.clear_opportunistic_window(&cla_name, window_gen).await;
                }
            });
        }
        Ok(())
    }

    async fn pause(&self) -> Result<(), String> {
        if self.cla.deactivate().await {
            self.cla_manager
                .push_console(
                    &self.cla_name,
                    "TNC",
                    "TCPCLv4 paused; listener and sessions closed".to_string(),
                )
                .await;
        }
        Ok(())
    }

    async fn disable(&self) -> Result<(), String> {
        if self.cla.deactivate().await {
            self.cla_manager
                .push_console(
                    &self.cla_name,
                    "TNC",
                    "TCPCLv4 disabled; listener and sessions closed".to_string(),
                )
                .await;
        }
        Ok(())
    }

    async fn resume(&self) -> Result<(), String> {
        let activated_now = self.cla.activate().await?;
        if activated_now
            && let Some(cfg) = self.cla_manager.get_cla_config(&self.cla_name).await
            && !cfg.is_scheduled_or_oneshot()
            && !self
                .cla_manager
                .is_cla_or_peer_silenced(&self.cla_name, None)
                .await
        {
            self.spawn_continuous_dials(cfg.max_retries).await;
        }
        Ok(())
    }

    async fn enable(&self) -> Result<(), String> {
        self.resume().await
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        TncTelemetryDto {
            online: self.cla.is_active(),
            sampled_at_ms: Some(now_epoch_ms()),
            protocol: "tcpclv4".to_string(),
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.cla.shutdown_and_unregister().await;
    }
}

#[cfg(feature = "cla-mercury")]
pub fn spawn_mercury_telemetry_bridge(
    cla: Arc<dtnpm_cla_mercury_arq::MercuryCla>,
    cla_manager: ClaManager,
    cla_name: String,
) {
    let mut events = cla.subscribe_events();
    let mut heard_rx = cla.subscribe_heard();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut last_in_flight: Option<dtnpm_core::cla_supervisor::InFlightTransferDto> = None;
        let mut last_connected_peer: Option<String> = None;
        let mut heard_closed = false;

        loop {
            tokio::select! {
                ev = events.recv() => {
                    match ev {
                        Ok(ev) => {
                            cla_manager.push_console(&cla_name, ev.tag, ev.message).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            cla_manager
                                .push_console(
                                    &cla_name,
                                    "CSCL",
                                    format!("(telemetry bridge lagged, skipped {skipped} events)"),
                                )
                                .await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                heard = heard_rx.recv(), if !heard_closed => {
                    match heard {
                        Ok(h) => {
                            let source = match h.kind {
                                dtnpm_cla_mercury_arq::MercuryHeardKind::Beacon => {
                                    dtnpm_core::heard_store::HeardSource::Beacon
                                }
                                dtnpm_cla_mercury_arq::MercuryHeardKind::Call
                                | dtnpm_cla_mercury_arq::MercuryHeardKind::Cq => {
                                    dtnpm_core::heard_store::HeardSource::PassiveRf
                                }
                            };
                            let mut obs = dtnpm_core::heard_store::HeardObservation::new(
                                h.callsign,
                                cla_name.clone(),
                                "mercury-arq",
                                source,
                            );
                            obs.freq_hz = h.freq_hz;
                            obs.grid = h.grid;
                            obs.bw_hz = h.bw_hz;
                            obs.snr_db = h.snr_db;
                            obs.mode = Some(h.mode);
                            cla_manager.record_heard(obs).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            heard_closed = true;
                        }
                    }
                }
                _ = tick.tick() => {
                    let s = cla.telemetry_snapshot().await;
                    let next = s.in_flight_bundle_id.as_ref().map(|bid| {
                        let phase = if s.in_flight_waiting_ack {
                            "Waiting ACK"
                        } else if s.ptt_tx {
                            "TX"
                        } else {
                            "ARQ"
                        };
                        let seq_str = s
                            .in_flight_seq
                            .map(|seq| format!("seq={seq} • "))
                            .unwrap_or_default();
                        dtnpm_core::cla_supervisor::InFlightTransferDto {
                            bundle_id: bid.clone(),
                            display_name: format!("{seq_str}{phase} • {bid}"),
                            sent_bytes: s.in_flight_sent_bytes,
                            total_bytes: s.in_flight_payload_bytes,
                            progress_pct: s.in_flight_progress_pct,
                        }
                    });
                    if next != last_in_flight {
                        last_in_flight = next.clone();
                        cla_manager.update_in_flight(&cla_name, next).await;
                    }
                    if s.connected_peer != last_connected_peer {
                        if let Some(ref prev) = last_connected_peer
                            && s.connected_peer.as_deref() != Some(prev.as_str())
                        {
                            cla_manager
                                .update_peer_runtime_state(
                                    &cla_name,
                                    prev,
                                    PeerConnectionStatus::Disconnected,
                                    Some(0),
                                    Some(None),
                                    None,
                                )
                                .await;
                        }
                        if let Some(ref peer) = s.connected_peer {
                            cla_manager
                                .update_peer_runtime_state(
                                    &cla_name,
                                    peer,
                                    PeerConnectionStatus::Connected,
                                    Some(0),
                                    Some(None),
                                    Some(None),
                                )
                                .await;
                            if !cla_manager
                                .is_cla_or_peer_silenced(&cla_name, Some(peer))
                                .await
                            {
                                cla_manager
                                    .set_cla_state(
                                        &cla_name,
                                        ClaOperationalState::Connected,
                                        Some(peer.clone()),
                                        None,
                                    )
                                    .await;
                            }
                        } else if !cla_manager.is_cla_or_peer_silenced(&cla_name, None).await
                            && let Some(detail) = cla_manager.get_cla_detail(&cla_name).await
                            && detail.summary.state == ClaOperationalState::Connected
                        {
                            let next_state = match cla_manager.get_cla_config(&cla_name).await {
                                Some(cfg) if cfg.is_scheduled_or_oneshot() => {
                                    ClaOperationalState::IdleScheduled
                                }
                                _ => ClaOperationalState::IdleManual,
                            };
                            cla_manager
                                .set_cla_state(&cla_name, next_state, None, None)
                                .await;
                        }
                        last_connected_peer = s.connected_peer;
                    }
                }
            }
        }
    });
}

#[cfg(feature = "cla-mercury")]
struct MercuryCancelState {
    activation_cancel: CancellationToken,
    window_cancel: CancellationToken,
}

/// Runtime handle for `MercuryCla`.
#[cfg(feature = "cla-mercury")]
pub struct MercuryRuntimeHandle {
    pub cla: Arc<dtnpm_cla_mercury_arq::MercuryCla>,
    pub cla_manager: ClaManager,
    pub cla_name: String,
    pub default_peer: Option<String>,
    pub grace_period: Duration,
    cancel_state: std::sync::Mutex<MercuryCancelState>,
}

#[cfg(feature = "cla-mercury")]
impl MercuryRuntimeHandle {
    /// Creates a new runtime handle for [`dtnpm_cla_mercury_arq::MercuryCla`].
    ///
    /// When `initial_enabled` is `false`, the per-CLA activation cancellation token
    /// starts cancelled until [`resume`](ClaRuntimeHandle::resume) /
    /// [`enable`](ClaRuntimeHandle::enable) is called.
    #[must_use]
    pub fn new(
        cla: Arc<dtnpm_cla_mercury_arq::MercuryCla>,
        cla_manager: ClaManager,
        cla_name: String,
        default_peer: Option<String>,
        grace_period: Duration,
        initial_enabled: bool,
    ) -> Self {
        let activation_cancel = CancellationToken::new();
        if !initial_enabled {
            activation_cancel.cancel();
        }
        let window_cancel = activation_cancel.child_token();
        Self {
            cla,
            cla_manager,
            cla_name,
            default_peer,
            grace_period,
            cancel_state: std::sync::Mutex::new(MercuryCancelState {
                activation_cancel,
                window_cancel,
            }),
        }
    }

    /// Returns a cancellation token cancelled whenever this CLA is paused, disabled,
    /// or unregistered, mirroring [`ManagedTcpclv4Cla::activation_cancel_token`].
    #[must_use]
    pub fn activation_cancel_token(&self) -> CancellationToken {
        self.cancel_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .activation_cancel
            .clone()
    }

    /// Cancels any previously active manual window task for this CLA and returns a
    /// fresh child token linked to the current `activation_cancel` generation.
    fn next_window_cancel_token(&self) -> CancellationToken {
        let mut guard = self.cancel_state.lock().unwrap_or_else(|e| e.into_inner());
        guard.window_cancel.cancel();
        let next = guard.activation_cancel.child_token();
        guard.window_cancel = next.clone();
        next
    }

    /// Cancels any in-flight manual window attempt without disabling future windows.
    fn cancel_active_window(&self) {
        let mut guard = self.cancel_state.lock().unwrap_or_else(|e| e.into_inner());
        guard.window_cancel.cancel();
        guard.window_cancel = guard.activation_cancel.child_token();
    }

    /// Cancels the per-CLA activation token (and all derived window child tokens).
    fn cancel_activation(&self) {
        let guard = self.cancel_state.lock().unwrap_or_else(|e| e.into_inner());
        guard.activation_cancel.cancel();
    }

    /// Resets the per-CLA activation token on `resume`/`enable` if it was cancelled.
    fn reset_activation_cancel(&self) {
        let mut guard = self.cancel_state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.activation_cancel.is_cancelled() {
            guard.activation_cancel = CancellationToken::new();
            guard.window_cancel = guard.activation_cancel.child_token();
        }
    }
}

#[cfg(feature = "cla-mercury")]
#[async_trait]
impl ClaRuntimeHandle for MercuryRuntimeHandle {
    async fn open_window(
        &self,
        peer: Option<String>,
        duration: Duration,
        until_drained: bool,
    ) -> Result<(), String> {
        let target = peer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.default_peer.clone())
            .ok_or_else(|| {
                "Target peer callsign is required to open a Mercury ARQ window".to_string()
            })?;

        let cancel = self.next_window_cancel_token();
        if cancel.is_cancelled() {
            return Err("Mercury ARQ CLA is paused or disabled".to_string());
        }

        let cla = self.cla.clone();
        let mgr = self.cla_manager.clone();
        let cla_name = self.cla_name.clone();
        let grace_period = self.grace_period;
        mgr.set_cla_state(
            &cla_name,
            ClaOperationalState::Connecting,
            Some(target.clone()),
            None,
        )
        .await;
        let window_gen = mgr
            .set_opportunistic_window(
                &cla_name,
                Some(target.clone()),
                Some(duration),
                until_drained,
            )
            .await;

        tokio::spawn(async move {
            let (connected, last_err) = match retry_until_deadline(
                &mgr,
                &cla_name,
                &target,
                duration,
                "Mercury ARQ connect to",
                Some(&cancel),
                || {
                    let cla = cla.clone();
                    let target = target.clone();
                    async move {
                        cla.connect_peer(&target, None)
                            .await
                            .map_err(|e| e.to_string())
                    }
                },
            )
            .await
            {
                RetryOutcome::Done(()) => (true, None),
                RetryOutcome::Silenced => return,
                RetryOutcome::TimedOut(err) => (false, err),
            };

            if connected {
                if cancel.is_cancelled()
                    || mgr.is_cla_or_peer_silenced(&cla_name, Some(&target)).await
                {
                    let _ = cla.disconnect().await;
                    return;
                }
                mgr.set_cla_state(
                    &cla_name,
                    ClaOperationalState::Connected,
                    Some(target.clone()),
                    None,
                )
                .await;
                mgr.push_console(
                    &cla_name,
                    "TNC",
                    format!("Mercury ARQ connected to {target}"),
                )
                .await;

                let started_at = tokio::time::Instant::now();
                let mut last_activity_at = started_at;
                let init_snap = cla.telemetry_snapshot().await;
                let mut prev_tx = init_snap.tx_frames;
                let mut prev_rx = init_snap.rx_frames;
                let mut prev_acks = init_snap.cscl_acks_rx;
                const DRAIN_QUIET_WINDOW: Duration = Duration::from_secs(15);

                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                    if cancel.is_cancelled()
                        || !cla.is_connected().await
                        || mgr.is_cla_or_peer_silenced(&cla_name, Some(&target)).await
                    {
                        break;
                    }
                    let now = tokio::time::Instant::now();
                    let snap = cla.telemetry_snapshot().await;
                    let busy = snap.has_pending_transfers
                        || snap.ptt_tx
                        || snap.buffer_bytes.unwrap_or(0) > 0;
                    if busy
                        || snap.tx_frames != prev_tx
                        || snap.rx_frames != prev_rx
                        || snap.cscl_acks_rx != prev_acks
                    {
                        prev_tx = snap.tx_frames;
                        prev_rx = snap.rx_frames;
                        prev_acks = snap.cscl_acks_rx;
                        last_activity_at = now;
                    }

                    if until_drained {
                        if started_at.elapsed() >= duration
                            || (started_at.elapsed() >= DRAIN_QUIET_WINDOW
                                && !busy
                                && last_activity_at.elapsed() >= DRAIN_QUIET_WINDOW)
                        {
                            break;
                        }
                    } else if started_at.elapsed() >= duration
                        && (!busy || started_at.elapsed() >= duration + grace_period)
                    {
                        break;
                    }
                }

                if !cancel.is_cancelled() {
                    if cla.is_connected().await {
                        let _ = cla.disconnect().await;
                    }
                    mgr.clear_opportunistic_window(&cla_name, window_gen).await;
                    mgr.update_peer_runtime_state(
                        &cla_name,
                        &target,
                        PeerConnectionStatus::Disconnected,
                        Some(0),
                        Some(None),
                        Some(None),
                    )
                    .await;
                    if !mgr.is_cla_or_peer_silenced(&cla_name, None).await {
                        mgr.set_cla_state(&cla_name, ClaOperationalState::IdleManual, None, None)
                            .await;
                    }
                }
            } else if !cancel.is_cancelled() {
                mgr.clear_opportunistic_window(&cla_name, window_gen).await;
                if !mgr.is_cla_or_peer_silenced(&cla_name, None).await {
                    mgr.set_cla_state(&cla_name, ClaOperationalState::IdleManual, None, last_err)
                        .await;
                }
            }
        });
        Ok(())
    }

    async fn abort(&self) -> Result<(), String> {
        self.cancel_active_window();
        self.cla.abort().await.map_err(|e| e.to_string())
    }

    async fn pause(&self) -> Result<(), String> {
        self.cancel_activation();
        self.cla.pause().await.map_err(|e| e.to_string())
    }

    async fn disable(&self) -> Result<(), String> {
        self.pause().await
    }

    async fn resume(&self) -> Result<(), String> {
        let res = self.cla.resume().await.map_err(|e| e.to_string());
        if res.is_ok() {
            self.reset_activation_cancel();
        }
        res
    }

    async fn enable(&self) -> Result<(), String> {
        self.resume().await
    }

    async fn send_raw_command(&self, cmd: &str) -> Result<(), String> {
        self.cla
            .send_raw_command(cmd)
            .await
            .map_err(|e| e.to_string())
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        let s = self.cla.telemetry_snapshot().await;
        TncTelemetryDto {
            online: s.tnc_connected,
            sampled_at_ms: Some(s.updated_at_ms),
            protocol: "mercury-arq".to_string(),
            snr_db: s.snr_db,
            bandwidth_hz: None,
            phy_rate_bps: s.phy_rate_bps,
            tx_frames: s.tx_frames,
            rx_frames: s.rx_frames,
            retries: s.retries,
            last_error: s.last_error,
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.cancel_activation();
        let endpoint: Arc<dyn dtnpm_core::coordinator::ContactExecutionEndpoint> = self.cla.clone();
        self.cla_manager
            .unregister_contact_endpoint(&endpoint)
            .await;
        self.cla.unregister().await;
    }
}

/// Shared helper for transport-backed CLAs (`LtpCla`, `HqfbpCla`, `ManagedFileCla`) to drive
/// `ClaManager` operational state, opportunistic window countdown, and peer status.
#[cfg(any(feature = "cla-ltp", feature = "cla-hqfbp", feature = "cla-file"))]
#[allow(clippy::too_many_arguments)]
async fn open_transport_cla_window<F, Fut>(
    cla_manager: &ClaManager,
    cla_name: &str,
    tag: &'static str,
    window_cancel: &std::sync::Mutex<Option<CancellationToken>>,
    peer: Option<String>,
    duration: Duration,
    until_drained: bool,
    initial_connected: bool,
    initial_error: Option<String>,
    default_err_msg: &'static str,
    poll_transport: F,
) -> Result<(), String>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = (bool, Option<String>)> + Send,
{
    if !initial_connected {
        let err = initial_error.unwrap_or_else(|| default_err_msg.to_string());
        if let Some(p) = peer.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            cla_manager
                .update_peer_runtime_state(
                    cla_name,
                    p,
                    PeerConnectionStatus::Disconnected,
                    Some(1),
                    Some(None),
                    Some(Some(err.clone())),
                )
                .await;
        }
        return Err(err);
    }

    let target: Option<String> = match peer.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => Some(p.to_string()),
        None => cla_manager
            .list_cla_peers(cla_name)
            .await
            .ok()
            .and_then(|peers| peers.into_iter().find(|p| p.enabled).map(|p| p.id)),
    };

    let cancel = CancellationToken::new();
    if let Ok(mut guard) = window_cancel.lock()
        && let Some(prev) = guard.replace(cancel.clone())
    {
        prev.cancel();
    }

    cla_manager
        .set_cla_state(
            cla_name,
            ClaOperationalState::Connected,
            target.clone(),
            None,
        )
        .await;
    let window_gen = cla_manager
        .set_opportunistic_window(cla_name, target.clone(), Some(duration), until_drained)
        .await;
    if let Some(ref p) = target {
        cla_manager
            .update_peer_runtime_state(
                cla_name,
                p,
                PeerConnectionStatus::Connected,
                Some(0),
                Some(None),
                Some(None),
            )
            .await;
    }
    cla_manager
        .push_console(
            cla_name,
            tag,
            format!(
                "{tag} contact window active (peer={}, duration={}s)",
                target.as_deref().unwrap_or("all"),
                duration.as_secs()
            ),
        )
        .await;

    let mgr = cla_manager.clone();
    let name = cla_name.to_string();
    tokio::spawn(async move {
        let started_at = tokio::time::Instant::now();
        let mut transport_err: Option<String> = None;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            if cancel.is_cancelled() || mgr.is_cla_or_peer_silenced(&name, target.as_deref()).await
            {
                break;
            }
            let (connected, last_error) = poll_transport().await;
            if !connected {
                transport_err =
                    Some(last_error.unwrap_or_else(|| format!("{tag} transport disconnected")));
                break;
            }
            if !until_drained && started_at.elapsed() >= duration {
                break;
            }
        }

        if !cancel.is_cancelled() {
            mgr.clear_opportunistic_window(&name, window_gen).await;
            if let Some(err) = transport_err {
                if let Some(ref p) = target {
                    mgr.update_peer_runtime_state(
                        &name,
                        p,
                        PeerConnectionStatus::Disconnected,
                        Some(0),
                        Some(None),
                        Some(Some(err.clone())),
                    )
                    .await;
                }
                if !mgr.is_cla_or_peer_silenced(&name, None).await {
                    mgr.set_cla_state(&name, ClaOperationalState::Error, None, Some(err))
                        .await;
                }
            } else {
                if let Some(ref p) = target {
                    mgr.update_peer_runtime_state(
                        &name,
                        p,
                        PeerConnectionStatus::Disconnected,
                        Some(0),
                        Some(None),
                        Some(None),
                    )
                    .await;
                }
                if !mgr.is_cla_or_peer_silenced(&name, None).await {
                    let next_state = match mgr.get_cla_config(&name).await {
                        Some(cfg) if cfg.is_scheduled_or_oneshot() => {
                            ClaOperationalState::IdleScheduled
                        }
                        _ => ClaOperationalState::IdleManual,
                    };
                    mgr.set_cla_state(&name, next_state, None, None).await;
                }
            }
        }
    });

    Ok(())
}

/// Runtime handle for `LtpCla`.
#[cfg(feature = "cla-ltp")]
pub struct LtpRuntimeHandle {
    cla: Arc<dtnpm_cla_ltp_kiss::LtpCla>,
    cla_manager: ClaManager,
    cla_name: String,
    window_cancel: std::sync::Mutex<Option<CancellationToken>>,
}

#[cfg(feature = "cla-ltp")]
impl LtpRuntimeHandle {
    #[must_use]
    pub fn new(
        cla: Arc<dtnpm_cla_ltp_kiss::LtpCla>,
        cla_manager: ClaManager,
        cla_name: String,
    ) -> Self {
        Self {
            cla,
            cla_manager,
            cla_name,
            window_cancel: std::sync::Mutex::new(None),
        }
    }

    fn cancel_active_window(&self) {
        if let Ok(mut guard) = self.window_cancel.lock()
            && let Some(tok) = guard.take()
        {
            tok.cancel();
        }
    }
}

#[cfg(feature = "cla-ltp")]
#[async_trait]
impl ClaRuntimeHandle for LtpRuntimeHandle {
    async fn open_window(
        &self,
        peer: Option<String>,
        duration: Duration,
        until_drained: bool,
    ) -> Result<(), String> {
        let s = self.cla.telemetry_snapshot().await;
        let cla = self.cla.clone();
        open_transport_cla_window(
            &self.cla_manager,
            &self.cla_name,
            "LTP",
            &self.window_cancel,
            peer,
            duration,
            until_drained,
            s.transport_connected,
            s.last_error,
            "LTP transport is not connected",
            move || {
                let cla = cla.clone();
                async move {
                    let snap = cla.telemetry_snapshot().await;
                    (snap.transport_connected, snap.last_error)
                }
            },
        )
        .await
    }

    async fn abort(&self) -> Result<(), String> {
        self.cancel_active_window();
        self.cla.abort_active_sessions().await
    }

    async fn pause(&self) -> Result<(), String> {
        self.cancel_active_window();
        self.cla.pause().await
    }

    async fn disable(&self) -> Result<(), String> {
        self.pause().await
    }

    async fn resume(&self) -> Result<(), String> {
        self.cla.resume().await
    }

    async fn apply_kiss_hardware(&self, req: KissHardwareRequest) -> Result<(), String> {
        self.cla.apply_kiss_hardware(req).await
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        let s = self.cla.telemetry_snapshot().await;
        TncTelemetryDto {
            online: s.transport_connected,
            sampled_at_ms: Some(s.updated_at_ms),
            protocol: "ltp".to_string(),
            tx_frames: s.tx_frames,
            rx_frames: s.rx_frames,
            retries: s.rtx_count as u32,
            ltp_turnaround: s.turnaround,
            kiss_hw: Some(s.kiss_hw),
            last_error: s.last_error,
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.cancel_active_window();
        self.cla.unregister().await;
    }
}

/// Runtime handle for `BluetoothCsclCla`.
#[cfg(feature = "cla-bluetooth")]
pub struct BluetoothCsclRuntimeHandle {
    cla: Arc<dtnpm_cla_cscl_bluetooth::BluetoothCsclCla>,
}

#[cfg(feature = "cla-bluetooth")]
impl BluetoothCsclRuntimeHandle {
    #[must_use]
    pub fn new(cla: Arc<dtnpm_cla_cscl_bluetooth::BluetoothCsclCla>) -> Self {
        Self { cla }
    }
}

#[cfg(feature = "cla-bluetooth")]
#[async_trait]
impl ClaRuntimeHandle for BluetoothCsclRuntimeHandle {
    async fn open_window(
        &self,
        peer: Option<String>,
        _duration: Duration,
        _until_drained: bool,
    ) -> Result<(), String> {
        if let Some(mac) = peer {
            self.cla
                .connect_peer(&mac, None)
                .await
                .map_err(|e| e.to_string())?;
        } else {
            let macs = self.cla.enabled_peer_macs();
            if !macs.is_empty() {
                let mut any_ok = false;
                let mut last_err: Option<String> = None;
                for mac in macs {
                    match self.cla.connect_peer(&mac, None).await {
                        Ok(()) => any_ok = true,
                        Err(e) => last_err = Some(e.to_string()),
                    }
                }
                if !any_ok && let Some(err) = last_err {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    async fn abort(&self) -> Result<(), String> {
        self.cla
            .abort_active_sessions()
            .await
            .map_err(|e| e.to_string())
    }

    async fn pause(&self) -> Result<(), String> {
        self.cla.pause().await.map_err(|e| e.to_string())
    }

    async fn disable(&self) -> Result<(), String> {
        self.cla.disable().await.map_err(|e| e.to_string())
    }

    async fn resume(&self) -> Result<(), String> {
        self.cla.resume().await.map_err(|e| e.to_string())
    }

    async fn enable(&self) -> Result<(), String> {
        self.cla.enable().await.map_err(|e| e.to_string())
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        let snap = self.cla.snapshot().await.unwrap_or_default();
        TncTelemetryDto {
            online: !snap.paused && !snap.disabled,
            sampled_at_ms: Some(now_epoch_ms()),
            protocol: "cscl-bluetooth".to_string(),
            tx_frames: snap.tx_frames,
            rx_frames: snap.rx_frames,
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        use hardy_bpa::cla::Cla;
        self.cla.on_unregister().await;
    }
}

/// Priority used for explicit APRS destination routes (matches specific static routes in `RouteManager`).
#[cfg(feature = "cla-aprs")]
const APRS_EXPLICIT_ROUTE_PRIORITY: u32 = 100;

/// Single Hardy RIB route entry derived from an `aprs-kiss` CLA's explicit destinations.
#[cfg(feature = "cla-aprs")]
pub(crate) type AprsExplicitRoute = (
    hardy_eid_patterns::EidPattern,
    hardy_bpa::routing::RouteAction,
    u32,
);

/// Merges two CLA alias lists into a sorted, deduplicated uppercase list.
#[cfg(feature = "cla-aprs")]
#[must_use]
pub(crate) fn merge_cla_aliases(base: &[String], extra: &[String]) -> Vec<String> {
    let mut set = std::collections::BTreeSet::new();
    for raw in base.iter().chain(extra.iter()) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            set.insert(trimmed.to_ascii_uppercase());
        }
    }
    set.into_iter().collect()
}

/// Parses optional `explicit-destinations` / `explicit_destinations` (or `routes`) configured
/// directly on an `aprs-kiss` CLA entry into Hardy RIB `(EidPattern, RouteAction::Via, priority)` tuples.
///
/// Bare amateur callsigns (e.g. `"N0COLL"`, `"F4ABC-7"`) are mapped to `dtn://<callsign>/chat`
/// so non-`/chat` traffic can still fall back to other CLAs, while explicit BPv7 patterns
/// (e.g. `"dtn://n0coll/**"`) are honored verbatim (and guarded by upstream Rego filtering).
#[cfg(feature = "cla-aprs")]
pub(crate) fn parse_aprs_explicit_routes(
    cla_config: &ClaConfig,
    gateway_peer_eid: &str,
) -> anyhow::Result<Vec<AprsExplicitRoute>> {
    let ClaType::Other { config, .. } = &cla_config.cla_type else {
        return Ok(Vec::new());
    };
    let Some(obj) = config.as_object() else {
        return Ok(Vec::new());
    };
    let raw_entries = obj
        .get("explicit-destinations")
        .or_else(|| obj.get("explicit_destinations"))
        .or_else(|| obj.get("routes"));
    let Some(arr) = raw_entries.and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    if arr.is_empty() {
        return Ok(Vec::new());
    }

    let gateway_norm = dtnpm_core::normalize_eid(gateway_peer_eid);
    let gateway_eid: hardy_bpv7::eid::Eid = gateway_norm.parse().with_context(|| {
        format!(
            "Invalid APRS gateway peer EID '{}' for CLA '{}'",
            gateway_peer_eid, cla_config.name
        )
    })?;

    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let raw = entry.as_str().ok_or_else(|| {
            anyhow::anyhow!(
                "APRS CLA '{}' explicit-destinations entries must be strings",
                cla_config.name
            )
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            anyhow::bail!(
                "APRS CLA '{}' explicit-destinations must not contain empty entries",
                cla_config.name
            );
        }
        let pattern_str = if trimmed.starts_with("dtn:") || trimmed.starts_with("ipn:") {
            match trimmed {
                "dtn://**" => "dtn:**".to_string(),
                "ipn://**" => "ipn:**".to_string(),
                other => other.to_string(),
            }
        } else {
            let node = dtnpm_cla_aprs_kiss::callsign_to_dtn_node(trimmed).with_context(|| {
                format!(
                    "Invalid APRS explicit destination callsign '{}' in CLA '{}'",
                    trimmed, cla_config.name
                )
            })?;
            format!("dtn://{node}/chat")
        };
        let pattern: hardy_eid_patterns::EidPattern = pattern_str.parse().with_context(|| {
            format!(
                "Invalid explicit destination EID pattern '{}' in APRS CLA '{}'",
                pattern_str, cla_config.name
            )
        })?;
        out.push((
            pattern,
            hardy_bpa::routing::RouteAction::Via(gateway_eid.clone()),
            APRS_EXPLICIT_ROUTE_PRIORITY,
        ));
    }
    Ok(out)
}

/// Lightweight in-memory Hardy [`hardy_bpa::routing::RoutingAgent`] installing explicit
/// destination routes declared on `aprs-kiss` CLAs without mutating persisted `[[routes]]`.
#[cfg(feature = "cla-aprs")]
#[derive(Default)]
pub struct AprsExplicitRoutesAgent {
    routes_by_cla: tokio::sync::RwLock<std::collections::HashMap<String, Vec<AprsExplicitRoute>>>,
    sink: tokio::sync::RwLock<Option<Arc<dyn hardy_bpa::routing::RoutingSink>>>,
}

#[cfg(feature = "cla-aprs")]
impl AprsExplicitRoutesAgent {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn set_cla_routes(&self, cla_name: &str, routes: Vec<AprsExplicitRoute>) {
        let old = {
            let mut guard = self.routes_by_cla.write().await;
            if routes.is_empty() {
                guard.remove(cla_name).unwrap_or_default()
            } else {
                guard
                    .insert(cla_name.to_string(), routes.clone())
                    .unwrap_or_default()
            }
        };
        let sink_opt = self.sink.read().await.clone();
        if let Some(sink) = sink_opt {
            for (pat, act, prio) in &old {
                let _ = sink.remove_route(pat, act, *prio).await;
            }
            for (pat, act, prio) in &routes {
                if let Err(e) = sink.add_route(pat.clone(), act.clone(), *prio).await {
                    warn!(
                        cla = %cla_name,
                        pattern = %pat,
                        "Failed to install explicit APRS destination route: {e}"
                    );
                }
            }
        }
    }

    pub async fn clear_cla_routes(&self, cla_name: &str) {
        self.set_cla_routes(cla_name, Vec::new()).await;
    }
}

#[cfg(feature = "cla-aprs")]
#[async_trait]
impl hardy_bpa::routing::RoutingAgent for AprsExplicitRoutesAgent {
    async fn on_register(
        &self,
        sink: Box<dyn hardy_bpa::routing::RoutingSink>,
        _node_ids: &[NodeId],
    ) {
        let sink_arc: Arc<dyn hardy_bpa::routing::RoutingSink> = Arc::from(sink);
        let initial: Vec<(String, Vec<AprsExplicitRoute>)> = {
            let guard = self.routes_by_cla.read().await;
            guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        for (cla_name, routes) in initial {
            for (pat, act, prio) in routes {
                if let Err(e) = sink_arc.add_route(pat.clone(), act, prio).await {
                    warn!(
                        cla = %cla_name,
                        pattern = %pat,
                        "Failed to install initial explicit APRS destination route: {e}"
                    );
                }
            }
        }
        *self.sink.write().await = Some(sink_arc);
    }

    async fn on_unregister(&self) {
        *self.sink.write().await = None;
    }
}

/// Runtime handle for `AprsKissCla` supporting active-gated explicit routes,
/// scheduled/one-shot dormancy, and bounded `open_window(duration)` activation.
#[cfg(feature = "cla-aprs")]
pub struct AprsKissRuntimeHandle {
    cla: Arc<dtnpm_cla_aprs_kiss::AprsKissCla>,
    cla_manager: Option<ClaManager>,
    explicit_routes: Option<(Arc<AprsExplicitRoutesAgent>, String)>,
    configured_routes: Vec<AprsExplicitRoute>,
    scheduled_or_oneshot: bool,
    window_cancel: Arc<tokio::sync::Mutex<Option<CancellationToken>>>,
    lifecycle_lock: Arc<tokio::sync::Mutex<()>>,
}

#[cfg(feature = "cla-aprs")]
impl AprsKissRuntimeHandle {
    #[must_use]
    pub fn new(cla: Arc<dtnpm_cla_aprs_kiss::AprsKissCla>) -> Self {
        Self {
            cla,
            cla_manager: None,
            explicit_routes: None,
            configured_routes: Vec::new(),
            scheduled_or_oneshot: false,
            window_cancel: Arc::new(tokio::sync::Mutex::new(None)),
            lifecycle_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    #[must_use]
    pub(crate) fn with_explicit_routes(
        cla: Arc<dtnpm_cla_aprs_kiss::AprsKissCla>,
        cla_manager: Option<ClaManager>,
        routes_agent: Arc<AprsExplicitRoutesAgent>,
        cla_name: String,
        configured_routes: Vec<AprsExplicitRoute>,
        scheduled_or_oneshot: bool,
    ) -> Self {
        Self {
            cla,
            cla_manager,
            explicit_routes: Some((routes_agent, cla_name)),
            configured_routes,
            scheduled_or_oneshot,
            window_cancel: Arc::new(tokio::sync::Mutex::new(None)),
            lifecycle_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    async fn cancel_active_window(&self) {
        if let Some(tok) = self.window_cancel.lock().await.take() {
            tok.cancel();
        }
    }

    async fn install_explicit_routes(&self) {
        if let Some((ref agent, ref cla_name)) = self.explicit_routes
            && !self.configured_routes.is_empty()
        {
            agent
                .set_cla_routes(cla_name, self.configured_routes.clone())
                .await;
        }
    }

    async fn withdraw_explicit_routes(&self) {
        if let Some((ref agent, ref cla_name)) = self.explicit_routes {
            agent.clear_cla_routes(cla_name).await;
        }
    }

    async fn start_scheduled_window(&self) -> Result<(), String> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_active_window().await;
        self.cla.enable().await.map_err(|e| e.to_string())?;
        self.cla.resume().await.map_err(|e| e.to_string())?;
        self.install_explicit_routes().await;
        Ok(())
    }

    async fn end_scheduled_window(&self) -> Result<(), String> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_active_window().await;
        self.withdraw_explicit_routes().await;
        self.cla.pause().await.map_err(|e| e.to_string())
    }

    pub async fn disconnect(&self) -> Result<(), String> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_active_window().await;
        self.withdraw_explicit_routes().await;
        self.cla.disconnect().await.map_err(|e| e.to_string())
    }

    pub async fn connect(&self) -> Result<(), String> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cla.connect().await.map_err(|e| e.to_string())?;
        if self
            .cla
            .snapshot()
            .await
            .is_some_and(|s| !s.disabled && !s.paused)
        {
            self.install_explicit_routes().await;
        }
        Ok(())
    }

    pub async fn close(&self) {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_active_window().await;
        self.withdraw_explicit_routes().await;
        self.cla.close().await;
    }

    pub async fn state(&self) -> dtnpm_cla_aprs_kiss::ClaLifecycleState {
        self.cla.state().await
    }

    pub async fn snapshot(&self) -> Option<dtnpm_cla_aprs_kiss::DriverSnapshot> {
        self.cla.snapshot().await
    }
}

#[cfg(feature = "cla-aprs")]
#[async_trait]
impl ClaRuntimeHandle for AprsKissRuntimeHandle {
    async fn open_window(
        &self,
        _peer: Option<String>,
        duration: Duration,
        _until_drained: bool,
    ) -> Result<(), String> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_active_window().await;
        self.cla.enable().await.map_err(|e| e.to_string())?;
        self.cla.resume().await.map_err(|e| e.to_string())?;
        self.install_explicit_routes().await;

        if !duration.is_zero() {
            let cancel = CancellationToken::new();
            *self.window_cancel.lock().await = Some(cancel.clone());
            let window_gen = match (&self.cla_manager, &self.explicit_routes) {
                (Some(mgr), Some((_, cla_name))) => Some(
                    mgr.set_opportunistic_window(cla_name, None, Some(duration), false)
                        .await,
                ),
                _ => None,
            };

            let cla = self.cla.clone();
            let explicit_routes = self.explicit_routes.clone();
            let window_cancel = self.window_cancel.clone();
            let lifecycle_lock = self.lifecycle_lock.clone();
            let cla_manager = self.cla_manager.clone();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(duration) => {}
                }
                let _guard = lifecycle_lock.lock().await;
                if cancel.is_cancelled() {
                    return;
                }
                *window_cancel.lock().await = None;
                if let Some((ref agent, ref cla_name)) = explicit_routes {
                    agent.clear_cla_routes(cla_name).await;
                }
                let _ = cla.pause().await;
                if let (Some(mgr), Some((_, cla_name)), Some(win_gen)) =
                    (cla_manager, explicit_routes, window_gen)
                {
                    mgr.clear_opportunistic_window(&cla_name, win_gen).await;
                }
            });
        }
        Ok(())
    }

    async fn abort(&self) -> Result<(), String> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_active_window().await;
        self.withdraw_explicit_routes().await;
        self.cla.abort().await.map_err(|e| e.to_string())
    }

    async fn pause(&self) -> Result<(), String> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_active_window().await;
        self.withdraw_explicit_routes().await;
        self.cla.pause().await.map_err(|e| e.to_string())
    }

    async fn disable(&self) -> Result<(), String> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_active_window().await;
        self.withdraw_explicit_routes().await;
        self.cla.disable().await.map_err(|e| e.to_string())
    }

    async fn resume(&self) -> Result<(), String> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_active_window().await;
        if self.scheduled_or_oneshot {
            // Scheduled/one-shot CLAs remain dormant until a scheduled or manual window opens.
            return Ok(());
        }
        self.cla.resume().await.map_err(|e| e.to_string())?;
        if self
            .cla
            .snapshot()
            .await
            .is_some_and(|s| !s.disabled && !s.paused)
        {
            self.install_explicit_routes().await;
        }
        Ok(())
    }

    async fn enable(&self) -> Result<(), String> {
        let _guard = self.lifecycle_lock.lock().await;
        self.cancel_active_window().await;
        if self.scheduled_or_oneshot {
            // Scheduled/one-shot CLAs stay dormant until ContactCoordinator or open_window fires.
            return Ok(());
        }
        self.cla.enable().await.map_err(|e| e.to_string())?;
        self.cla.resume().await.map_err(|e| e.to_string())?;
        if self
            .cla
            .snapshot()
            .await
            .is_some_and(|s| !s.disabled && !s.paused)
        {
            self.install_explicit_routes().await;
        }
        Ok(())
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        let snap = self.cla.snapshot().await.unwrap_or_default();
        TncTelemetryDto {
            online: snap.connected && !snap.paused && !snap.disabled,
            sampled_at_ms: Some(now_epoch_ms()),
            protocol: "aprs-kiss".to_string(),
            tx_frames: snap.tx_frames,
            rx_frames: snap.rx_frames,
            retries: snap.reconnect_attempts,
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.close().await;
    }
}

/// [`ContactExecutionEndpoint`] bridging `ContactCoordinator` scheduled/opportunistic
/// windows into [`AprsKissRuntimeHandle`].
#[cfg(feature = "cla-aprs")]
struct AprsContactEndpoint {
    handle: Arc<AprsKissRuntimeHandle>,
}

#[cfg(feature = "cla-aprs")]
#[async_trait]
impl dtnpm_core::coordinator::ContactExecutionEndpoint for AprsContactEndpoint {
    async fn start_contact(
        &self,
        _callsign: &str,
        _node_id: Option<&NodeId>,
    ) -> Result<(), String> {
        self.handle.start_scheduled_window().await
    }

    async fn end_contact(&self, _callsign: &str) -> Result<(), String> {
        self.handle.end_scheduled_window().await
    }

    async fn is_active(&self) -> bool {
        self.handle
            .cla
            .snapshot()
            .await
            .is_some_and(|s| s.connected && !s.paused && !s.disabled)
    }
}

/// Result of shared `aprs-kiss` CLA initialization for both startup and hot-registration.
#[cfg(feature = "cla-aprs")]
pub(crate) struct BuiltAprsKissCla {
    pub(crate) cla: Arc<dyn Cla>,
    pub(crate) init: ClaInit,
    pub(crate) extra_aliases: Vec<String>,
    pub(crate) runtime_handle: Arc<dyn ClaRuntimeHandle>,
    pub(crate) coordinator: Option<ContactCoordinator>,
}

/// Shared initialization for `aprs-kiss` / `aprs` CLAs used by both `HamServer::new`
/// and `HamClaEngineFactory::build_and_register`.
#[cfg(feature = "cla-aprs")]
pub(crate) async fn init_aprs_kiss_cla(
    cla_config: &ClaConfig,
    cla_type: &str,
    root_callsign: Option<&str>,
    local_node_id: Option<&str>,
    cla_manager: &ClaManager,
    aprs_routes_agent: &Arc<AprsExplicitRoutesAgent>,
) -> anyhow::Result<BuiltAprsKissCla> {
    let mut aprs_cfg = cla_config
        .cla_type
        .parse_as::<dtnpm_cla_aprs_kiss::Config>(cla_type)
        .context("Failed to parse APRS KISS CLA configuration")?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "CLA '{}' type mismatch while parsing APRS KISS configuration",
                cla_config.name
            )
        })?;
    if aprs_cfg.callsign.trim().is_empty()
        && let Some(cs) = root_callsign
    {
        aprs_cfg.callsign = cs.to_string();
    }
    if aprs_cfg.local_node_id.is_none()
        && let Some(nid) = local_node_id
    {
        aprs_cfg.local_node_id = Some(nid.to_string());
    }
    if aprs_cfg.max_retries.is_none() {
        aprs_cfg.max_retries = cla_config.max_retries;
    }

    let explicit_routes = parse_aprs_explicit_routes(cla_config, &aprs_cfg.gateway_peer_eid)?;
    let scheduled_or_oneshot = cla_config.is_scheduled_or_oneshot();
    let start_dormant = !cla_config.enabled || scheduled_or_oneshot;
    let callsign_for_target = aprs_cfg.callsign.clone();
    let gateway_node_for_target = aprs_cfg.gateway_peer_node_id().ok();

    info!(
        "Initializing APRS KISS CLA '{}' (callsign={}, kiss_addr={}, gateway={}, explicit_routes={}, dormant={})",
        cla_config.name,
        aprs_cfg.callsign,
        aprs_cfg.kiss_addr,
        aprs_cfg.gateway_peer_eid,
        explicit_routes.len(),
        start_dormant
    );

    let cla = Arc::new(
        dtnpm_cla_aprs_kiss::AprsKissCla::new(aprs_cfg).with_context(|| {
            format!("Invalid APRS KISS CLA '{}' configuration", cla_config.name)
        })?,
    );
    if start_dormant {
        cla.set_initial_paused(true);
        aprs_routes_agent.clear_cla_routes(&cla_config.name).await;
    } else {
        aprs_routes_agent
            .set_cla_routes(&cla_config.name, explicit_routes.clone())
            .await;
    }

    let extra_aliases = cla.aliases();
    let init = cla.cla_init();
    let typed_handle = Arc::new(AprsKissRuntimeHandle::with_explicit_routes(
        cla.clone(),
        Some(cla_manager.clone()),
        aprs_routes_agent.clone(),
        cla_config.name.clone(),
        explicit_routes,
        scheduled_or_oneshot,
    ));

    let coordinator = if let Some(ref sched) = cla_config.schedule
        && let Some((schedule, sched_retries)) = parse_schedule_config(sched)
    {
        let endpoint = Arc::new(AuxProcessEndpointWrapper {
            inner: Arc::new(AprsContactEndpoint {
                handle: typed_handle.clone(),
            }),
            cla_manager: cla_manager.clone(),
            cla_name: cla_config.name.clone(),
        });
        let target = ContactTarget {
            callsign: callsign_for_target,
            node_id: gateway_node_for_target,
            schedule,
            grace_period: Duration::ZERO,
            backoff: BackoffConfig::with_bounds(
                Duration::from_secs(2),
                Duration::from_secs(60),
                sched_retries.or(cla_config.max_retries),
            ),
        };
        Some(ContactCoordinator::new(endpoint, vec![target]))
    } else {
        None
    };

    let runtime_handle: Arc<dyn ClaRuntimeHandle> = typed_handle;
    let cla_dyn: Arc<dyn Cla> = cla;
    Ok(BuiltAprsKissCla {
        cla: cla_dyn,
        init,
        extra_aliases,
        runtime_handle,
        coordinator,
    })
}

/// Runtime handle for `HqfbpCla`.
#[cfg(feature = "cla-hqfbp")]
pub struct HqfbpRuntimeHandle {
    cla: Arc<dtnpm_cla_hqfbp_kiss::HqfbpCla>,
    cla_manager: ClaManager,
    cla_name: String,
    window_cancel: std::sync::Mutex<Option<CancellationToken>>,
}

#[cfg(feature = "cla-hqfbp")]
impl HqfbpRuntimeHandle {
    #[must_use]
    pub fn new(
        cla: Arc<dtnpm_cla_hqfbp_kiss::HqfbpCla>,
        cla_manager: ClaManager,
        cla_name: String,
    ) -> Self {
        Self {
            cla,
            cla_manager,
            cla_name,
            window_cancel: std::sync::Mutex::new(None),
        }
    }

    fn cancel_active_window(&self) {
        if let Ok(mut guard) = self.window_cancel.lock()
            && let Some(tok) = guard.take()
        {
            tok.cancel();
        }
    }
}

#[cfg(feature = "cla-hqfbp")]
#[async_trait]
impl ClaRuntimeHandle for HqfbpRuntimeHandle {
    async fn open_window(
        &self,
        peer: Option<String>,
        duration: Duration,
        until_drained: bool,
    ) -> Result<(), String> {
        let s = self.cla.telemetry_snapshot().await;
        let cla = self.cla.clone();
        open_transport_cla_window(
            &self.cla_manager,
            &self.cla_name,
            "HQFBP",
            &self.window_cancel,
            peer,
            duration,
            until_drained,
            s.transport_connected,
            s.last_error,
            "HQFBP transport is not connected",
            move || {
                let cla = cla.clone();
                async move {
                    let snap = cla.telemetry_snapshot().await;
                    (snap.transport_connected, snap.last_error)
                }
            },
        )
        .await
    }

    async fn abort(&self) -> Result<(), String> {
        self.cancel_active_window();
        self.cla.abort_burst().await
    }

    async fn pause(&self) -> Result<(), String> {
        self.cancel_active_window();
        self.cla.pause().await
    }

    async fn disable(&self) -> Result<(), String> {
        self.pause().await
    }

    async fn resume(&self) -> Result<(), String> {
        self.cla.resume().await
    }

    async fn apply_kiss_hardware(&self, req: KissHardwareRequest) -> Result<(), String> {
        self.cla.apply_kiss_hardware(req).await
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        let s = self.cla.telemetry_snapshot().await;
        TncTelemetryDto {
            online: s.transport_connected,
            sampled_at_ms: Some(s.updated_at_ms),
            protocol: "hqfbp".to_string(),
            tx_frames: s.tx_frames,
            rx_frames: s.rx_frames,
            hqfbp_burst: s.fec_burst,
            kiss_hw: Some(s.kiss_hw),
            last_error: s.last_error,
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.cancel_active_window();
        self.cla.unregister().await;
    }
}

#[cfg(feature = "cla-file")]
struct FileClaLifecycleState {
    registered: Option<RegisteredBpaContext>,
    desired_active: bool,
    permanently_unregistered: bool,
    pending_prebuilt: Option<Arc<hardy_file_cla::Cla>>,
    active: Option<ActiveInner<hardy_file_cla::Cla>>,
}

/// Long-lived lifecycle wrapper around `hardy_file_cla::Cla` ensuring dormant startup
/// starts zero filesystem watchers, and pause/disable tears down active watcher tasks
/// without unregistering the outer CLA from Hardy BPA or quarantining outbox bundles.
#[cfg(feature = "cla-file")]
pub(crate) struct ManagedFileCla {
    cla_name: String,
    hardy_cfg: hardy_file_cla::Config,
    allow_permissive_spool: bool,
    gate: Arc<ClaLifecycleGate>,
    current: std::sync::RwLock<Option<Arc<hardy_file_cla::Cla>>>,
    lifecycle: tokio::sync::Mutex<FileClaLifecycleState>,
}

#[cfg(feature = "cla-file")]
impl ManagedFileCla {
    pub(crate) fn new(
        cla_name: String,
        hardy_cfg: hardy_file_cla::Config,
        prebuilt: Option<Arc<hardy_file_cla::Cla>>,
        allow_permissive_spool: bool,
        gate: Arc<ClaLifecycleGate>,
        initial_enabled: bool,
    ) -> Self {
        Self {
            cla_name,
            hardy_cfg,
            allow_permissive_spool,
            gate,
            current: std::sync::RwLock::new(None),
            lifecycle: tokio::sync::Mutex::new(FileClaLifecycleState {
                registered: None,
                desired_active: initial_enabled,
                permanently_unregistered: false,
                pending_prebuilt: if initial_enabled { prebuilt } else { None },
                active: None,
            }),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    async fn register_inner_locked(
        &self,
        guard: &mut FileClaLifecycleState,
        ctx: &RegisteredBpaContext,
        cla: Arc<hardy_file_cla::Cla>,
    ) {
        let child_sink = Arc::new(ChildClaSink::new(ctx.sink.clone(), self.gate.clone()));
        cla.on_register(
            Box::new(ChildClaSinkHandle(child_sink.clone())),
            &ctx.node_ids,
            ctx.max_bundle_size,
        )
        .await;
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = Some(cla.clone());
        guard.active = Some(ActiveInner { cla, child_sink });
    }

    async fn teardown_locked(&self, guard: &mut FileClaLifecycleState, permanent: bool) -> bool {
        let was_active =
            guard.desired_active || guard.active.is_some() || guard.pending_prebuilt.is_some();
        if permanent {
            guard.permanently_unregistered = true;
        }
        guard.desired_active = false;
        let _ = guard.pending_prebuilt.take();
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = None;

        if let Some(active) = guard.active.take() {
            active.child_sink.mark_dead();
            active.cla.on_unregister().await;
            active.child_sink.withdraw_tracked_peers().await;
            info!(cla = %self.cla_name, "File CLA watcher stopped");
        }
        was_active
    }

    /// Starts the underlying `hardy_file_cla::Cla` watcher and peer registrations in-place,
    /// re-enforcing ADR 0023 `0700` spool creation and fail-closed permission checks.
    pub(crate) async fn activate(&self) -> Result<(), String> {
        let mut guard = self.lifecycle.lock().await;
        if guard.permanently_unregistered {
            return Err(format!(
                "File CLA '{}' has been permanently unregistered",
                self.cla_name
            ));
        }
        if guard.active.is_some() {
            guard.desired_active = true;
            return Ok(());
        }

        let cla = match guard.pending_prebuilt.take() {
            Some(c) => c,
            None => crate::file_cla::build_file_cla_engine(
                &self.cla_name,
                &self.hardy_cfg,
                self.allow_permissive_spool,
            )
            .map_err(|e| format!("Failed to start File CLA '{}': {e}", self.cla_name))?,
        };

        if let Some(ctx) = guard.registered.clone() {
            self.register_inner_locked(&mut guard, &ctx, cla).await;
            info!(cla = %self.cla_name, "File CLA watcher started");
        } else {
            guard.pending_prebuilt = Some(cla);
        }

        guard.desired_active = true;
        Ok(())
    }

    /// Stops the filesystem watcher and forwarder tasks and withdraws peer routes
    /// while keeping the outer BPA registration and path registry reservation intact.
    pub(crate) async fn deactivate(&self) -> bool {
        let mut guard = self.lifecycle.lock().await;
        self.teardown_locked(&mut guard, false).await
    }

    /// Permanently tears down the watcher, notifies peer observers, and unregisters
    /// the outer CLA from Hardy BPA.
    pub(crate) async fn shutdown_and_unregister(&self) {
        let parent_sink = {
            let mut guard = self.lifecycle.lock().await;
            self.teardown_locked(&mut guard, true).await;
            guard.registered.as_ref().map(|ctx| ctx.sink.clone())
        };

        if let Some(sink) = parent_sink {
            sink.unregister().await;
        }
    }
}

#[cfg(feature = "cla-file")]
#[async_trait]
impl Cla for ManagedFileCla {
    async fn on_register(
        &self,
        sink: Box<dyn Sink>,
        node_ids: &[NodeId],
        max_bundle_size: Option<NonZeroU64>,
    ) {
        let mut guard = self.lifecycle.lock().await;
        let ctx = RegisteredBpaContext {
            sink: Arc::from(sink),
            node_ids: node_ids.to_vec(),
            max_bundle_size,
        };
        guard.registered = Some(ctx.clone());

        if guard.permanently_unregistered || !guard.desired_active || guard.active.is_some() {
            return;
        }

        let cla = match guard.pending_prebuilt.take() {
            Some(c) => c,
            None => match crate::file_cla::build_file_cla_engine(
                &self.cla_name,
                &self.hardy_cfg,
                self.allow_permissive_spool,
            ) {
                Ok(c) => c,
                Err(e) => {
                    warn!(
                        cla = %self.cla_name,
                        "Failed to start File CLA during BPA registration: {e}"
                    );
                    guard.desired_active = false;
                    return;
                }
            },
        };

        self.register_inner_locked(&mut guard, &ctx, cla).await;
    }

    async fn on_unregister(&self) {
        let mut guard = self.lifecycle.lock().await;
        self.teardown_locked(&mut guard, true).await;
    }

    async fn forward(
        &self,
        lane: Option<u32>,
        cla_addr: &ClaAddress,
        bundle_id: &Id,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> ClaResult<ForwardBundleResult> {
        let cla_opt = self
            .current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(cla) = cla_opt else {
            return Ok(ForwardBundleResult::NoNeighbour);
        };
        cla.forward(lane, cla_addr, bundle_id, total_len, stream)
            .await
    }
}

/// Runtime handle for `file-cla` instances supporting dormant startup, watcher
/// pause/resume teardown, clean `unregister()`, and path registry release.
#[cfg(feature = "cla-file")]
pub(crate) struct FileClaRuntimeHandle {
    pub(crate) cla_name: String,
    pub(crate) cla: Arc<ManagedFileCla>,
    pub(crate) cla_manager: ClaManager,
    pub(crate) registry: Arc<tokio::sync::Mutex<crate::file_cla::FileClaPathRegistry>>,
    pub(crate) window_cancel: std::sync::Mutex<Option<CancellationToken>>,
}

#[cfg(feature = "cla-file")]
impl FileClaRuntimeHandle {
    pub(crate) fn new(
        cla_name: String,
        cla: Arc<ManagedFileCla>,
        cla_manager: ClaManager,
        registry: Arc<tokio::sync::Mutex<crate::file_cla::FileClaPathRegistry>>,
    ) -> Self {
        Self {
            cla_name,
            cla,
            cla_manager,
            registry,
            window_cancel: std::sync::Mutex::new(None),
        }
    }

    fn cancel_active_window(&self) {
        if let Ok(mut guard) = self.window_cancel.lock()
            && let Some(tok) = guard.take()
        {
            tok.cancel();
        }
    }
}

#[cfg(feature = "cla-file")]
#[async_trait]
impl ClaRuntimeHandle for FileClaRuntimeHandle {
    async fn open_window(
        &self,
        peer: Option<String>,
        duration: Duration,
        until_drained: bool,
    ) -> Result<(), String> {
        let cla = self.cla.clone();
        open_transport_cla_window(
            &self.cla_manager,
            &self.cla_name,
            "FILE",
            &self.window_cancel,
            peer,
            duration,
            until_drained,
            self.cla.is_active(),
            None,
            "File CLA spool is not active",
            move || {
                let cla = cla.clone();
                async move { (cla.is_active(), None) }
            },
        )
        .await
    }

    async fn pause(&self) -> Result<(), String> {
        self.cancel_active_window();
        self.cla.deactivate().await;
        Ok(())
    }

    async fn disable(&self) -> Result<(), String> {
        self.pause().await
    }

    async fn resume(&self) -> Result<(), String> {
        self.cla.activate().await
    }

    async fn enable(&self) -> Result<(), String> {
        self.resume().await
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        TncTelemetryDto {
            online: self.cla.is_active(),
            sampled_at_ms: Some(now_epoch_ms()),
            protocol: "file-cla".to_string(),
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.cancel_active_window();
        self.cla.shutdown_and_unregister().await;
        self.registry.lock().await.release(&self.cla_name);
    }
}

/// Generic runtime handle for custom `ClaType::Other` CLAs.
pub struct GenericClaRuntimeHandle {
    pub protocol: String,
    pub cla: Arc<dyn Cla>,
}

#[async_trait]
impl ClaRuntimeHandle for GenericClaRuntimeHandle {
    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        TncTelemetryDto {
            online: true,
            sampled_at_ms: Some(now_epoch_ms()),
            protocol: self.protocol.clone(),
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.cla.on_unregister().await;
    }
}

/// Observer forwarding in-flight bundle transfer progress to `ClaManager`
/// while delegating peer events to an optional downstream observer (e.g. Rego routing).
pub struct ClaProgressObserver {
    cla_manager: ClaManager,
    inner: Option<Arc<dyn PeerObserver>>,
}

impl ClaProgressObserver {
    #[must_use]
    pub fn new(cla_manager: ClaManager, inner: Option<Arc<dyn PeerObserver>>) -> Self {
        Self { cla_manager, inner }
    }
}

impl PeerObserver for ClaProgressObserver {
    fn on_cla_registered(&self, cla_name: &str, cla_type: &str, aliases: &[String]) {
        if let Some(ref inner) = self.inner {
            inner.on_cla_registered(cla_name, cla_type, aliases);
        }
    }

    fn on_peer_up(&self, cla_name: &str, cla_type: &str, addr: &ClaAddress, node_ids: &[NodeId]) {
        if let Some(ref inner) = self.inner {
            inner.on_peer_up(cla_name, cla_type, addr, node_ids);
        }
        let source = if cla_type.eq_ignore_ascii_case("tcpclv4") {
            dtnpm_core::heard_store::HeardSource::Connected
        } else {
            dtnpm_core::heard_store::HeardSource::Session
        };
        let callsign = node_ids
            .iter()
            .find_map(|n| match n {
                NodeId::Dtn(d) => Some(d.node_name.to_ascii_uppercase()),
                _ => None,
            })
            .or_else(|| match addr {
                ClaAddress::Private(bytes) => std::str::from_utf8(bytes)
                    .ok()
                    .map(|s| s.trim().to_ascii_uppercase())
                    .filter(|s| {
                        !s.is_empty()
                            && s.len() <= 16
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    }),
                _ => None,
            })
            .or_else(|| node_ids.first().map(ToString::to_string));
        if let Some(call) = callsign {
            let mut obs =
                dtnpm_core::heard_store::HeardObservation::new(call, cla_name, cla_type, source);
            obs.node_id = node_ids.first().map(ToString::to_string);
            // Peer session establishment via ClaObserver does not imply cryptographic authentication.
            obs.verified = false;
            let mgr = self.cla_manager.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    mgr.record_heard(obs).await;
                });
            }
        }
    }

    fn on_peer_down(&self, cla_name: &str, addr: &ClaAddress) {
        if let Some(ref inner) = self.inner {
            inner.on_peer_down(cla_name, addr);
        }
    }

    fn on_transfer_completed(&self, bundle_id: &Id) {
        if let Some(ref inner) = self.inner {
            inner.on_transfer_completed(bundle_id);
        }
    }

    fn on_transfer_progress(
        &self,
        cla_name: &str,
        bundle_id: &Id,
        sent_bytes: u64,
        total_len: u64,
    ) {
        if let Some(ref inner) = self.inner {
            inner.on_transfer_progress(cla_name, bundle_id, sent_bytes, total_len);
        }
        let progress_pct = sent_bytes
            .saturating_mul(100)
            .checked_div(total_len)
            .unwrap_or(100)
            .min(100) as u8;
        let bundle_id_str = bundle_id.to_string();
        self.cla_manager.update_in_flight_sync(
            cla_name,
            Some(InFlightTransferDto {
                bundle_id: bundle_id_str.clone(),
                display_name: bundle_id_str,
                sent_bytes,
                total_bytes: total_len,
                progress_pct,
            }),
        );
    }

    fn on_transfer_finished(&self, cla_name: &str, bundle_id: &Id) {
        if let Some(ref inner) = self.inner {
            inner.on_transfer_finished(cla_name, bundle_id);
        }
        self.cla_manager.update_in_flight_sync(cla_name, None);
    }
}

fn spawn_cat_poller(
    cla_name: String,
    addr: std::net::SocketAddr,
    poll_interval: Duration,
    global_cancel: CancellationToken,
    mut per_cla_cancel: watch::Receiver<bool>,
    cla_manager: ClaManager,
    cat_supervisor: Option<Arc<ModemProcessSupervisor>>,
) -> watch::Receiver<CatTelemetrySnapshot> {
    let (tx, rx) = watch::channel(CatTelemetrySnapshot {
        configured: true,
        ..Default::default()
    });
    tokio::spawn(async move {
        let base_interval = poll_interval.max(Duration::from_millis(250));
        let mut client = RigctldClient::new(addr);
        let mut last_online = None;
        let mut last_launch_err: Option<String> = None;
        let mut backoff = ExponentialBackoff::new(BackoffConfig::with_bounds(
            Duration::from_secs(2),
            Duration::from_secs(10),
            None,
        ));
        let mut next_delay = Duration::ZERO;
        loop {
            tokio::select! {
                _ = global_cancel.cancelled() => break,
                res = per_cla_cancel.changed() => {
                    if res.is_err() || *per_cla_cancel.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(next_delay) => {
                    let mut snap = client.poll(now_epoch_ms()).await;
                    if !snap.online
                        && let Some(ref sup) = cat_supervisor
                    {
                        match sup.ensure_running().await {
                            Ok(Some(_)) => {
                                last_launch_err = None;
                                // Give newly launched rigctld a moment to bind its TCP socket, then re-poll once.
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                snap = client.poll(now_epoch_ms()).await;
                            }
                            Ok(None) => {
                                last_launch_err = None;
                            }
                            Err(e) => {
                                if last_launch_err.as_deref() != Some(e.as_str()) {
                                    last_launch_err = Some(e.clone());
                                    cla_manager
                                        .push_console(
                                            &cla_name,
                                            "CAT",
                                            format!("rigctld auto-launch failed: {e}"),
                                        )
                                        .await;
                                }
                            }
                        }
                    }
                    if snap.online {
                        last_launch_err = None;
                        backoff.reset();
                        next_delay = base_interval;
                    } else {
                        next_delay = backoff.next_delay().unwrap_or(Duration::from_secs(10));
                    }
                    if last_online != Some(snap.online) {
                        last_online = Some(snap.online);
                        if let Some(rx_err) = snap.error.as_deref() {
                            cla_manager.push_console(&cla_name, "CAT", format!("rigctld {addr}: {rx_err}")).await;
                        } else if snap.online {
                            cla_manager.push_console(&cla_name, "CAT", format!("rigctld {addr} online")).await;
                        }
                    }
                    if tx.send(snap).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

struct AuxInitResult {
    modem_supervisor: Option<Arc<ModemProcessSupervisor>>,
    cat_supervisor: Option<Arc<ModemProcessSupervisor>>,
    cat_rx: Option<watch::Receiver<CatTelemetrySnapshot>>,
    initial_error: Option<String>,
}

async fn init_cla_aux_supervisors(
    cfg: &ClaConfig,
    console: Arc<dtnpm_core::cla_supervisor::ClaConsoleBuffer>,
    global_cancel: CancellationToken,
    cancel_rx: watch::Receiver<bool>,
    cla_manager: &ClaManager,
    register_local_trusted: bool,
) -> AuxInitResult {
    let policy = cla_manager.process_policy().await;
    let mut initial_error = None;

    let modem_supervisor = if let Some(ref modem_cfg) = cfg.modem_process
        && modem_cfg.enabled
    {
        let source = if register_local_trusted {
            cla_manager.register_local_trusted_process(modem_cfg).await;
            ConfigTrustSource::LocalFile
        } else if cla_manager.is_local_trusted_process(modem_cfg).await {
            ConfigTrustSource::LocalFile
        } else {
            ConfigTrustSource::WebApi
        };
        let start_aux_now = cfg.enabled && !cfg.is_scheduled_or_oneshot();
        let sup = Arc::new(ModemProcessSupervisor::with_options(
            cfg.name.clone(),
            modem_cfg.clone(),
            console.clone(),
            policy,
            source,
            cla_control_probe_addr(cfg),
            "MODEM",
        ));
        if start_aux_now && let Err(e) = sup.ensure_running().await {
            warn!(cla = %cfg.name, "Failed to start managed modem process: {e}");
            initial_error = Some(e);
        }
        Some(sup)
    } else {
        None
    };

    let (cat_supervisor, cat_rx) = if let Some(ref cat_cfg) = cfg.cat_control
        && cat_cfg.enabled
    {
        let cat_sup = if let Some(ref proc_cfg) = cat_cfg.process
            && proc_cfg.enabled
        {
            let source = if register_local_trusted {
                cla_manager.register_local_trusted_process(proc_cfg).await;
                ConfigTrustSource::LocalFile
            } else if cla_manager.is_local_trusted_process(proc_cfg).await {
                ConfigTrustSource::LocalFile
            } else {
                ConfigTrustSource::WebApi
            };
            let sup = cla_manager
                .acquire_cat_supervisor(
                    &cfg.name,
                    cat_cfg.rigctld_addr,
                    proc_cfg.clone(),
                    console.clone(),
                    source,
                )
                .await;
            if cfg.enabled
                && !cfg.is_scheduled_or_oneshot()
                && let Err(e) = sup.ensure_running().await
            {
                warn!(cla = %cfg.name, "Failed to start managed rigctld process: {e}");
                console
                    .push(&cfg.name, "CAT", format!("rigctld auto-launch failed: {e}"))
                    .await;
                if initial_error.is_none() {
                    initial_error = Some(e);
                }
            }
            Some(sup)
        } else {
            None
        };

        let rx = spawn_cat_poller(
            cfg.name.clone(),
            cat_cfg.rigctld_addr,
            cat_cfg.poll_interval,
            global_cancel,
            cancel_rx,
            cla_manager.clone(),
            cat_sup.clone(),
        );
        (cat_sup, Some(rx))
    } else {
        (None, None)
    };

    AuxInitResult {
        modem_supervisor,
        cat_supervisor,
        cat_rx,
        initial_error,
    }
}

/// Attaches managed modem process supervision and `rigctld` CAT polling tasks to a `ManagedClaEntry`.
pub async fn attach_cla_aux_tasks(
    cfg: &ClaConfig,
    entry: &mut ManagedClaEntry,
    tasks: &TaskPool,
    cla_manager: &ClaManager,
    cancel_rx: watch::Receiver<bool>,
) {
    let aux = init_cla_aux_supervisors(
        cfg,
        entry.console.clone(),
        tasks.cancel_token().clone(),
        cancel_rx,
        cla_manager,
        true,
    )
    .await;

    if let Some(err) = aux.initial_error {
        entry.state = ClaOperationalState::Error;
        entry.error_detail = Some(err);
    } else if !cfg.enabled {
        entry.state = ClaOperationalState::Disabled;
    } else if aux.modem_supervisor.is_some() {
        entry.state = if cfg.is_scheduled_or_oneshot() {
            ClaOperationalState::IdleScheduled
        } else {
            ClaOperationalState::IdleManual
        };
    }
    entry.modem_supervisor = aux.modem_supervisor;
    entry.cat_supervisor = aux.cat_supervisor;
    entry.cat_rx = aux.cat_rx;
}

/// Spawns a `ContactCoordinator` whose cancellation token is linked to both global
/// station shutdown and the per-CLA `watch::Receiver<bool>` cancellation signal.
pub(crate) fn spawn_linked_coordinator(
    coord: ContactCoordinator,
    global_cancel: CancellationToken,
    mut per_cla_cancel: watch::Receiver<bool>,
) {
    let coord_cancel = CancellationToken::new();
    let coord_cancel_child = coord_cancel.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = global_cancel.cancelled() => coord_cancel_child.cancel(),
            res = per_cla_cancel.changed() => {
                if res.is_err() || *per_cla_cancel.borrow() {
                    coord_cancel_child.cancel();
                }
            }
        }
    });
    coord.spawn(coord_cancel);
}

pub(crate) fn parse_schedule_config(
    sched: &ScheduleConfig,
) -> Option<(ContactSchedule, Option<u32>)> {
    match sched {
        ScheduleConfig::Recurring {
            cron,
            duration,
            max_retries,
        } => dtnpm_core::coordinator::cron::CronExpr::parse(cron)
            .ok()
            .map(|cron_expr| {
                (
                    ContactSchedule::Recurring {
                        cron: cron_expr,
                        duration: *duration,
                    },
                    *max_retries,
                )
            }),
        ScheduleConfig::OneShot {
            start,
            end,
            max_retries,
        } => {
            let start_dt = start.as_ref().and_then(|s| {
                time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
            });
            let end_dt = end.as_ref().and_then(|s| {
                time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
            });
            Some((
                ContactSchedule::OneShot {
                    start: start_dt,
                    end: end_dt,
                },
                *max_retries,
            ))
        }
    }
}

#[cfg(feature = "cla-mercury")]
fn build_mercury_targets(
    mercury_cfg: &dtnpm_core::config::cla::MercuryArqHamConfig,
    cla_max_retries: Option<u32>,
) -> Vec<ContactTarget> {
    let mut targets = Vec::new();
    for p in &mercury_cfg.peers {
        if let Some(ref sched) = p.schedule
            && let Some((schedule, sched_retries)) = parse_schedule_config(sched)
        {
            let peer_node = p.effective_node_id().parse().ok();
            let max_retries = p.max_retries.or(sched_retries).or(cla_max_retries);
            targets.push(ContactTarget {
                callsign: p.callsign.clone(),
                node_id: peer_node,
                schedule,
                grace_period: mercury_cfg.grace_period.unwrap_or(Duration::from_secs(30)),
                backoff: BackoffConfig::with_bounds(
                    Duration::from_secs(2),
                    Duration::from_secs(60),
                    max_retries,
                ),
            });
        }
    }
    targets
}

#[cfg(feature = "cla-hqfbp")]
pub(crate) fn build_hqfbp_targets(
    hqfbp_cfg: &dtnpm_cla_hqfbp_kiss::Config,
    schedule_cfg: Option<&ScheduleConfig>,
    cla_max_retries: Option<u32>,
) -> anyhow::Result<Vec<ContactTarget>> {
    let Some(sched) = schedule_cfg else {
        return Ok(Vec::new());
    };
    let (schedule, sched_retries) = parse_schedule_config(sched).ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid schedule/cron expression for HQFBP CLA (expected 5-field cron or one-shot)"
        )
    })?;

    let (callsign, node_id) = match hqfbp_cfg.peers.as_slice() {
        [single] => {
            let resolved_node = single.node_id.clone().or_else(|| {
                let normalized = single.callsign.trim().to_ascii_lowercase();
                if normalized.is_empty()
                    || dtnpm_cla_hqfbp_kiss::is_broadcast_callsign(&single.callsign)
                {
                    None
                } else {
                    format!("dtn://{normalized}/").parse().ok()
                }
            });
            (single.callsign.clone(), resolved_node)
        }
        _ => (dtnpm_cla_hqfbp_kiss::BROADCAST_CALLSIGN.to_string(), None),
    };

    Ok(vec![ContactTarget {
        callsign,
        node_id,
        schedule,
        grace_period: hqfbp_cfg.grace_period.unwrap_or(Duration::from_secs(30)),
        backoff: BackoffConfig::with_bounds(
            Duration::from_secs(2),
            Duration::from_secs(60),
            sched_retries.or(cla_max_retries),
        ),
    }])
}

/// Default subdirectory under the station `data_dir` for persistent LTP session state.
#[cfg(feature = "cla-ltp")]
pub(crate) fn apply_default_ltp_state_dir(
    ltp_cfg: &mut dtnpm_cla_ltp_kiss::Config,
    data_dir: &std::path::Path,
) {
    if ltp_cfg.session_state_dir.is_none() {
        ltp_cfg.session_state_dir = Some(data_dir.join("ltp-state"));
    }
}

/// Dynamic CLA engine factory used by `ClaManager` for hot-creating/updating CLAs via WebUI/API.
pub struct HamClaEngineFactory {
    bpa: Arc<OnceCell<Arc<Bpa>>>,
    cla_manager: ClaManager,
    global_cancel: CancellationToken,
    data_dir: std::path::PathBuf,
    #[cfg(feature = "cla-file")]
    file_cla_registry: Arc<tokio::sync::Mutex<crate::file_cla::FileClaPathRegistry>>,
    #[cfg(feature = "cla-aprs")]
    aprs_routes_agent: Arc<AprsExplicitRoutesAgent>,
    #[cfg(feature = "mod-rego-routing")]
    rego_engine: Option<Arc<dtnpm_mod_rego_routing::RegoRoutingEngine>>,
}

impl HamClaEngineFactory {
    #[must_use]
    pub(crate) fn new(
        cla_manager: ClaManager,
        global_cancel: CancellationToken,
        data_dir: std::path::PathBuf,
        #[cfg(feature = "cla-file")] file_cla_registry: Arc<
            tokio::sync::Mutex<crate::file_cla::FileClaPathRegistry>,
        >,
        #[cfg(feature = "cla-aprs")] aprs_routes_agent: Arc<AprsExplicitRoutesAgent>,
        #[cfg(feature = "mod-rego-routing")] rego_engine: Option<
            Arc<dtnpm_mod_rego_routing::RegoRoutingEngine>,
        >,
    ) -> Self {
        Self {
            bpa: Arc::new(OnceCell::new()),
            cla_manager,
            global_cancel,
            data_dir,
            #[cfg(feature = "cla-file")]
            file_cla_registry,
            #[cfg(feature = "cla-aprs")]
            aprs_routes_agent,
            #[cfg(feature = "mod-rego-routing")]
            rego_engine,
        }
    }

    /// Sets the `Arc<Bpa>` once `BpaBuilder::build()` completes.
    pub fn set_bpa(&self, bpa: Arc<Bpa>) {
        let _ = self.bpa.set(bpa);
    }
}

#[async_trait]
impl ClaEngineFactory for HamClaEngineFactory {
    async fn build_and_register(
        &self,
        cfg: &ClaConfig,
        root_callsign: Option<&str>,
    ) -> anyhow::Result<ClaBuiltRuntime> {
        let _ = root_callsign;
        let bpa = self
            .bpa
            .get()
            .ok_or_else(|| anyhow::anyhow!("BPA not initialized yet"))?
            .clone();

        let cla_aliases = cfg.effective_aliases();
        #[cfg(feature = "cla-aprs")]
        let mut extra_cla_aliases: Vec<String> = Vec::new();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut coordinator_cmd = None;
        let mut coordinator_cmds = Vec::new();
        let mut coordinator_status = None;
        let mut pending_coordinators: Vec<ContactCoordinator> = Vec::new();
        let mut pending_tcp_connects: Option<(Arc<ManagedTcpclv4Cla>, Vec<std::net::SocketAddr>)> =
            None;
        let gate = if cfg.enabled {
            ClaLifecycleGate::new()
        } else {
            ClaLifecycleGate::new_silenced()
        };

        let (cla, init, cla_type_name, handle): (
            Arc<dyn Cla>,
            ClaInit,
            &'static str,
            Arc<dyn ClaRuntimeHandle>,
        ) = match &cfg.cla_type {
            ClaType::TcpClv4(tcp_cfg) => {
                let mut default_peers = Vec::new();
                if let Some(ref peers) = tcp_cfg.peers {
                    for peer_str in peers {
                        if let Ok(addrs) = peer_str.to_socket_addrs() {
                            for addr in addrs {
                                default_peers.push(addr);
                                if let Some(ref sched) = cfg.schedule
                                    && let Some((schedule, sched_retries)) =
                                        parse_schedule_config(sched)
                                {
                                    let endpoint = Arc::new(AuxProcessEndpointWrapper {
                                        inner: Arc::new(
                                            dtnpm_core::coordinator::endpoint::TcpclContactEndpoint::new(
                                                self.cla_manager.clone(),
                                                addr,
                                            ),
                                        ),
                                        cla_manager: self.cla_manager.clone(),
                                        cla_name: cfg.name.clone(),
                                    });
                                    let target = ContactTarget {
                                        callsign: addr.to_string(),
                                        node_id: None,
                                        schedule,
                                        grace_period: Duration::from_secs(30),
                                        backoff: BackoffConfig::with_bounds(
                                            Duration::from_secs(2),
                                            Duration::from_secs(60),
                                            sched_retries.or(cfg.max_retries),
                                        ),
                                    };
                                    let coord = ContactCoordinator::new(endpoint, vec![target]);
                                    let ctrl = coord.control_handle();
                                    coordinator_cmd = Some(ctrl.clone());
                                    coordinator_cmds.push(ctrl);
                                    coordinator_status = Some(coord.status_receiver());
                                    pending_coordinators.push(coord);
                                }
                            }
                        }
                    }
                }
                let managed = Arc::new(
                    ManagedTcpclv4Cla::new(
                        cfg.name.clone(),
                        tcp_cfg.clone(),
                        self.cla_manager.clone(),
                        gate.clone(),
                        default_peers.clone(),
                        cfg.enabled,
                    )
                    .await?,
                );
                let init = managed.cla_init();
                if cfg.enabled && cfg.schedule.is_none() && !default_peers.is_empty() {
                    pending_tcp_connects = Some((managed.clone(), default_peers.clone()));
                }
                let handle: Arc<dyn ClaRuntimeHandle> = Arc::new(TcpclRuntimeHandle {
                    cla: managed.clone(),
                    cla_manager: self.cla_manager.clone(),
                    cla_name: cfg.name.clone(),
                    default_peers,
                });
                (managed, init, "tcpclv4", handle)
            }
            #[cfg(feature = "cla-mercury")]
            ClaType::MercuryArq(mercury_cfg) => {
                let m_cfg = dtnpm_cla_mercury_arq::Config {
                    my_callsign: mercury_cfg
                        .my_callsign
                        .clone()
                        .unwrap_or_else(|| root_callsign.unwrap_or("N0CALL").to_string()),
                    require_callsign: false,
                    control_addr: mercury_cfg.control_addr,
                    data_addr: mercury_cfg.data_addr,
                    bandwidth: mercury_cfg.bandwidth,
                    connect_timeout: mercury_cfg.connect_timeout,
                    grace_period: mercury_cfg.grace_period,
                    disconnect_timeout: dtnpm_cla_mercury_arq::Config::default().disconnect_timeout,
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
                if !cfg.enabled {
                    cla.set_initial_paused(true);
                }
                let init = cla.cla_init();
                for p in &mercury_cfg.peers {
                    let peer_node = p.effective_node_id().parse().ok();
                    self.cla_manager
                        .register_contact_peer(p.callsign.clone(), peer_node, cla.clone())
                        .await;
                }
                let targets = build_mercury_targets(mercury_cfg, cfg.max_retries);
                if !targets.is_empty() {
                    let endpoint = Arc::new(AuxProcessEndpointWrapper {
                        inner: cla.clone(),
                        cla_manager: self.cla_manager.clone(),
                        cla_name: cfg.name.clone(),
                    });
                    let coord = ContactCoordinator::new(endpoint, targets);
                    let ctrl = coord.control_handle();
                    coordinator_cmd = Some(ctrl.clone());
                    coordinator_cmds.push(ctrl);
                    coordinator_status = Some(coord.status_receiver());
                    pending_coordinators.push(coord);
                }
                let handle: Arc<dyn ClaRuntimeHandle> = Arc::new(MercuryRuntimeHandle::new(
                    cla.clone(),
                    self.cla_manager.clone(),
                    cfg.name.clone(),
                    mercury_cfg.peers.first().map(|p| p.callsign.clone()),
                    mercury_cfg.grace_period.unwrap_or(Duration::from_secs(30)),
                    cfg.enabled,
                ));
                spawn_mercury_telemetry_bridge(
                    cla.clone(),
                    self.cla_manager.clone(),
                    cfg.name.clone(),
                );
                (cla, init, "mercury-arq", handle)
            }
            #[cfg(not(feature = "cla-mercury"))]
            ClaType::MercuryArq(_) => {
                anyhow::bail!("Mercury ARQ CLA support is not enabled in this build profile");
            }
            ClaType::Other { cla_type, .. } => {
                let norm = cla_type.trim().to_ascii_lowercase();
                match norm.as_str() {
                    #[cfg(feature = "cla-ltp")]
                    "ltp" => {
                        let mut ltp_cfg = cfg
                            .cla_type
                            .parse_as::<dtnpm_cla_ltp_kiss::Config>("ltp")
                            .context("Failed to parse LTP CLA configuration")?
                            .ok_or_else(|| anyhow::anyhow!("CLA '{}' type mismatch", cfg.name))?;
                        apply_default_ltp_state_dir(&mut ltp_cfg, &self.data_dir);
                        let cla = Arc::new(dtnpm_cla_ltp_kiss::LtpCla::new(ltp_cfg));
                        if !cfg.enabled {
                            cla.set_initial_paused(true);
                        }
                        let init = cla.cla_init();
                        let handle: Arc<dyn ClaRuntimeHandle> = Arc::new(LtpRuntimeHandle::new(
                            cla.clone(),
                            self.cla_manager.clone(),
                            cfg.name.clone(),
                        ));
                        (cla, init, "ltp", handle)
                    }
                    #[cfg(feature = "cla-hqfbp")]
                    "hqfbp" => {
                        let mut hqfbp_cfg = cfg
                            .cla_type
                            .parse_as::<dtnpm_cla_hqfbp_kiss::Config>("hqfbp")
                            .context("Failed to parse HQFBP CLA configuration")?
                            .ok_or_else(|| anyhow::anyhow!("CLA '{}' type mismatch", cfg.name))?;
                        if hqfbp_cfg.callsign.is_none() {
                            hqfbp_cfg.callsign = root_callsign.map(str::to_string);
                        }
                        let targets =
                            build_hqfbp_targets(&hqfbp_cfg, cfg.schedule.as_ref(), cfg.max_retries)
                                .with_context(|| {
                                    format!(
                                        "Failed to build contact schedule for HQFBP CLA '{}'",
                                        cfg.name
                                    )
                                })?;
                        let cla = Arc::new(dtnpm_cla_hqfbp_kiss::HqfbpCla::new(hqfbp_cfg));
                        if !targets.is_empty() {
                            cla.set_contact_gated(true);
                        }
                        if !cfg.enabled {
                            cla.set_initial_paused(true);
                        }
                        let init = cla.cla_init();
                        if !targets.is_empty() {
                            let endpoint = Arc::new(AuxProcessEndpointWrapper {
                                inner: cla.clone(),
                                cla_manager: self.cla_manager.clone(),
                                cla_name: cfg.name.clone(),
                            });
                            let coord = ContactCoordinator::new(endpoint, targets);
                            let ctrl = coord.control_handle();
                            coordinator_cmd = Some(ctrl.clone());
                            coordinator_cmds.push(ctrl);
                            coordinator_status = Some(coord.status_receiver());
                            pending_coordinators.push(coord);
                        }
                        let handle: Arc<dyn ClaRuntimeHandle> = Arc::new(HqfbpRuntimeHandle::new(
                            cla.clone(),
                            self.cla_manager.clone(),
                            cfg.name.clone(),
                        ));
                        (cla, init, "hqfbp", handle)
                    }
                    #[cfg(feature = "cla-bluetooth")]
                    "cscl-bluetooth" | "bluetooth" => {
                        let bt_cfg = cfg
                            .cla_type
                            .parse_as::<dtnpm_cla_cscl_bluetooth::Config>(cla_type)
                            .context("Failed to parse Bluetooth CSCL CLA configuration")?
                            .ok_or_else(|| anyhow::anyhow!("CLA '{}' type mismatch", cfg.name))?;
                        bt_cfg
                            .validate()
                            .context("Invalid Bluetooth CSCL CLA configuration")?;
                        let cla = Arc::new(dtnpm_cla_cscl_bluetooth::BluetoothCsclCla::new(bt_cfg));
                        if !cfg.enabled {
                            cla.set_initial_paused(true);
                        }
                        let init = cla.cla_init();
                        let handle: Arc<dyn ClaRuntimeHandle> =
                            Arc::new(BluetoothCsclRuntimeHandle::new(cla.clone()));
                        (cla, init, "cscl-bluetooth", handle)
                    }
                    #[cfg(feature = "cla-aprs")]
                    "aprs-kiss" | "aprs" => {
                        let built = init_aprs_kiss_cla(
                            cfg,
                            cla_type,
                            root_callsign,
                            None,
                            &self.cla_manager,
                            &self.aprs_routes_agent,
                        )
                        .await?;
                        extra_cla_aliases = built.extra_aliases;
                        if let Some(coord) = built.coordinator {
                            let ctrl = coord.control_handle();
                            coordinator_cmd = Some(ctrl.clone());
                            coordinator_cmds.push(ctrl);
                            coordinator_status = Some(coord.status_receiver());
                            pending_coordinators.push(coord);
                        }
                        (built.cla, built.init, "aprs-kiss", built.runtime_handle)
                    }
                    #[cfg(feature = "cla-file")]
                    "file-cla" | "file" => {
                        let prepared = {
                            let mut reg = self.file_cla_registry.lock().await;
                            crate::file_cla::init_file_cla(cfg, &mut reg)?
                        };
                        let managed = Arc::new(ManagedFileCla::new(
                            cfg.name.clone(),
                            prepared.hardy_cfg,
                            prepared.prebuilt,
                            prepared.allow_permissive_spool,
                            gate.clone(),
                            cfg.enabled,
                        ));
                        let handle: Arc<dyn ClaRuntimeHandle> =
                            Arc::new(FileClaRuntimeHandle::new(
                                cfg.name.clone(),
                                managed.clone(),
                                self.cla_manager.clone(),
                                self.file_cla_registry.clone(),
                            ));
                        let cla_dyn: Arc<dyn Cla> = managed;
                        (cla_dyn, prepared.init, "file-cla", handle)
                    }
                    other => {
                        anyhow::bail!("Hot-registration of CLA type '{other}' is not supported");
                    }
                }
            }
        };

        #[cfg(feature = "mod-rego-routing")]
        let inner_observer: Option<Arc<dyn PeerObserver>> =
            self.rego_engine.clone().map(|e| e as Arc<dyn PeerObserver>);
        #[cfg(not(feature = "mod-rego-routing"))]
        let inner_observer: Option<Arc<dyn PeerObserver>> = None;

        #[cfg(feature = "cla-aprs")]
        let cla_aliases = if extra_cla_aliases.is_empty() {
            cla_aliases
        } else {
            merge_cla_aliases(&cla_aliases, &extra_cla_aliases)
        };

        let observer: Arc<dyn PeerObserver> = Arc::new(ClaProgressObserver::new(
            self.cla_manager.clone(),
            inner_observer,
        ));
        let reg_cla = ObservedCla::wrap_with_gate(
            cfg.name.clone(),
            cla_type_name,
            cla_aliases,
            cla,
            observer,
            gate.clone(),
        );

        if let Err(e) = bpa
            .register_cla(cfg.name.clone(), reg_cla.clone(), None, init)
            .await
        {
            handle.shutdown_and_unregister().await;
            anyhow::bail!("Failed to register CLA '{}' on BPA: {e}", cfg.name);
        }

        if !cfg.enabled {
            for tx in &coordinator_cmds {
                let _ = tx
                    .send(dtnpm_core::coordinator::CoordinatorCommand::Disable)
                    .await;
            }
            let _ = handle.disable().await;
        }

        for coord in pending_coordinators {
            spawn_linked_coordinator(coord, self.global_cancel.clone(), cancel_rx.clone());
        }

        if let Some((managed_cla, peer_addrs)) = pending_tcp_connects {
            let dial_cancel = managed_cla.reset_continuous_dial_token().await;
            for peer_addr in peer_addrs {
                let managed_cla = managed_cla.clone();
                let mgr = self.cla_manager.clone();
                let cla_name_owned = cfg.name.clone();
                let global_cancel = self.global_cancel.clone();
                let activation_cancel = dial_cancel.clone();
                let mut per_cla_rx = cancel_rx.clone();
                let max_retries = cfg.max_retries;
                tokio::spawn(async move {
                    let mut backoff = ExponentialBackoff::new(BackoffConfig::with_bounds(
                        Duration::from_secs(1),
                        Duration::from_secs(60),
                        max_retries,
                    ));
                    loop {
                        if activation_cancel.is_cancelled()
                            || mgr
                                .is_cla_or_peer_silenced(
                                    &cla_name_owned,
                                    Some(&peer_addr.to_string()),
                                )
                                .await
                        {
                            backoff.reset();
                            break;
                        }
                        let Some(tcp_cla) = managed_cla.active_cla() else {
                            break;
                        };
                        tokio::select! {
                            _ = global_cancel.cancelled() => break,
                            _ = activation_cancel.cancelled() => {
                                backoff.reset();
                                break;
                            }
                            res = per_cla_rx.changed() => {
                                let _ = res;
                                break;
                            }
                            res = mgr.connect_tcp_peer(&tcp_cla, peer_addr) => {
                                match res {
                                    Ok(_) => {
                                        backoff.reset();
                                        break;
                                    }
                                    Err(e) => {
                                        if activation_cancel.is_cancelled() {
                                            backoff.reset();
                                            break;
                                        }
                                        warn!("Hot-registered TCPCLv4 connect to {peer_addr} failed: {e}");
                                        let Some(delay) = backoff.next_delay() else {
                                            break;
                                        };
                                        tokio::select! {
                                            _ = global_cancel.cancelled() => break,
                                            _ = activation_cancel.cancelled() => {
                                                backoff.reset();
                                                break;
                                            }
                                            _ = tokio::time::sleep(delay) => {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                });
            }
        }

        let console = self
            .cla_manager
            .console_buffer(&cfg.name)
            .await
            .unwrap_or_else(|| Arc::new(dtnpm_core::cla_supervisor::ClaConsoleBuffer::new()));

        let aux = init_cla_aux_supervisors(
            cfg,
            console,
            self.global_cancel.clone(),
            cancel_rx,
            &self.cla_manager,
            false,
        )
        .await;

        info!("Hot-registered CLA '{}' with Hardy BPA", cfg.name);
        Ok(ClaBuiltRuntime {
            cla: reg_cla,
            init,
            runtime_handle: handle,
            coordinator_cmd,
            coordinator_cmds,
            coordinator_status,
            modem_supervisor: aux.modem_supervisor,
            cat_supervisor: aux.cat_supervisor,
            cat_rx: aux.cat_rx,
            cancel_tx: Some(cancel_tx),
            lifecycle_gate: Some(gate),
            initial_error: aux.initial_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "cla-hqfbp")]
    #[test]
    fn test_build_hqfbp_targets_schedule_modes_and_cron_validation() {
        let mut cfg = dtnpm_cla_hqfbp_kiss::Config::default();

        // No schedule -> continuous mode (zero targets).
        let none_targets = build_hqfbp_targets(&cfg, None, None).unwrap();
        assert!(none_targets.is_empty());

        // Valid 5-field recurring cron with zero peers -> broadcast CQ target.
        let valid_sched = ScheduleConfig::Recurring {
            cron: "*/15 * * * *".to_string(),
            duration: Duration::from_secs(180),
            max_retries: Some(3),
        };
        let cq_targets = build_hqfbp_targets(&cfg, Some(&valid_sched), Some(5)).unwrap();
        assert_eq!(cq_targets.len(), 1);
        assert_eq!(
            cq_targets[0].callsign,
            dtnpm_cla_hqfbp_kiss::BROADCAST_CALLSIGN
        );
        assert!(cq_targets[0].node_id.is_none());
        assert_eq!(cq_targets[0].grace_period, Duration::from_secs(30));
        assert_eq!(cq_targets[0].backoff.max_retries, Some(3));

        // 6-field sub-minute cron must be rejected cleanly.
        let invalid_sched = ScheduleConfig::Recurring {
            cron: "0 */15 * * * *".to_string(),
            duration: Duration::from_secs(180),
            max_retries: None,
        };
        assert!(build_hqfbp_targets(&cfg, Some(&invalid_sched), None).is_err());

        // Single configured peer without explicit node_id -> defaults to dtn://<callsign>/ and uses grace_period.
        cfg.grace_period = Some(Duration::from_secs(10));
        cfg.peers.push(dtnpm_cla_hqfbp_kiss::PeerConfig {
            callsign: "STATB".to_string(),
            node_id: None,
            address: None,
            encodings: None,
        });
        let single_targets = build_hqfbp_targets(&cfg, Some(&valid_sched), Some(5)).unwrap();
        assert_eq!(single_targets.len(), 1);
        assert_eq!(single_targets[0].callsign, "STATB");
        assert_eq!(
            single_targets[0].node_id.as_ref().map(ToString::to_string),
            Some("dtn://statb/".to_string())
        );
        assert_eq!(single_targets[0].grace_period, Duration::from_secs(10));

        // Multiple configured peers -> broadcast CQ target with CLA-level max_retries fallback.
        cfg.peers.push(dtnpm_cla_hqfbp_kiss::PeerConfig {
            callsign: "STATC".to_string(),
            node_id: Some("dtn://statc/".parse().unwrap()),
            address: None,
            encodings: None,
        });
        let oneshot = ScheduleConfig::OneShot {
            start: Some("2026-01-01T00:00:00Z".to_string()),
            end: Some("2026-01-01T00:05:00Z".to_string()),
            max_retries: None,
        };
        let multi_targets = build_hqfbp_targets(&cfg, Some(&oneshot), Some(4)).unwrap();
        assert_eq!(multi_targets.len(), 1);
        assert_eq!(
            multi_targets[0].callsign,
            dtnpm_cla_hqfbp_kiss::BROADCAST_CALLSIGN
        );
        assert_eq!(multi_targets[0].backoff.max_retries, Some(4));
        assert!(matches!(
            multi_targets[0].schedule,
            ContactSchedule::OneShot {
                start: Some(_),
                end: Some(_)
            }
        ));
    }

    #[cfg(feature = "cla-mercury")]
    struct NoopTestSink;

    #[cfg(feature = "cla-mercury")]
    #[async_trait]
    impl Sink for NoopTestSink {
        async fn unregister(&self) {}

        async fn dispatch(
            &self,
            _peer_node: Option<&NodeId>,
            _peer_addr: Option<&ClaAddress>,
            _stream: &mut dyn Receiver<Segment>,
        ) -> ClaResult<Acceptance> {
            Ok(Acceptance::Accepted)
        }

        async fn add_peer(&self, _cla_addr: ClaAddress, _node_ids: &[NodeId]) -> ClaResult<bool> {
            Ok(true)
        }

        async fn remove_peer(&self, _cla_addr: &ClaAddress) -> ClaResult<bool> {
            Ok(true)
        }

        async fn transfer_outcome(
            &self,
            _bundle_id: &Id,
            _outcome: TransferOutcome,
        ) -> ClaResult<()> {
            Ok(())
        }
    }

    #[cfg(feature = "cla-mercury")]
    #[tokio::test]
    async fn test_mercury_open_window_retry_aborts_immediately_on_abort_pause_disable() {
        // Grab two unused localhost ephemeral ports so the Mercury driver fails fast offline
        // and `retry_until_deadline` enters its >= 1.5s exponential backoff sleep.
        let ctl_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let control_addr = ctl_listener.local_addr().unwrap();
        let data_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let data_addr = data_listener.local_addr().unwrap();
        drop(ctl_listener);
        drop(data_listener);

        let cla_name = "mercury-cancel-test";
        let cla_cfg = ClaConfig {
            name: cla_name.to_string(),
            enabled: true,
            aliases: vec![],
            advertise: true,
            schedule: None,
            max_retries: None,
            modem_process: None,
            cat_control: None,
            policy: None,
            cla_type: ClaType::MercuryArq(dtnpm_core::config::cla::MercuryArqHamConfig {
                my_callsign: Some("STATA".to_string()),
                control_addr,
                data_addr,
                bandwidth: 2300,
                connect_timeout: Some(Duration::from_secs(2)),
                grace_period: Some(Duration::from_secs(5)),
                idle_timeout: None,
                monitor_beacons: false,
                peers: vec![],
            }),
        };

        let cla_manager = ClaManager::new();
        cla_manager
            .register_managed_cla(ManagedClaEntry::from_config(cla_cfg))
            .await;
        let mut console_rx = cla_manager.subscribe_console(cla_name).await.unwrap();

        let mercury_cla = Arc::new(dtnpm_cla_mercury_arq::MercuryCla::new(
            dtnpm_cla_mercury_arq::Config {
                my_callsign: "STATA".to_string(),
                control_addr,
                data_addr,
                connect_timeout: Some(Duration::from_secs(2)),
                monitor_beacons: false,
                ..Default::default()
            },
        ));
        let local_node: NodeId = "dtn://stata/".parse().unwrap();
        mercury_cla
            .on_register(Box::new(NoopTestSink), &[local_node], None)
            .await;

        let handle = MercuryRuntimeHandle::new(
            mercury_cla.clone(),
            cla_manager.clone(),
            cla_name.to_string(),
            Some("STATB".to_string()),
            Duration::from_secs(5),
            true,
        );

        async fn wait_first_failure_and_sleep(
            rx: &mut tokio::sync::broadcast::Receiver<dtnpm_core::cla_supervisor::ClaConsoleEntry>,
        ) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for first Mercury retry failure log"
                );
                let entry = tokio::time::timeout(remaining, rx.recv())
                    .await
                    .expect("console recv timed out")
                    .expect("console channel closed");
                if entry.line.contains("Mercury ARQ connect to STATB failed") {
                    break;
                }
            }
            // Let retry_until_deadline advance into its >= 1.5s backoff sleep.
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        async fn wait_task_exit(cla: &Arc<dtnpm_cla_mercury_arq::MercuryCla>, baseline: usize) {
            let start = tokio::time::Instant::now();
            while Arc::strong_count(cla) > baseline {
                assert!(
                    start.elapsed() < Duration::from_millis(500),
                    "sleeping Mercury open_window retry did not abort immediately (elapsed={:?})",
                    start.elapsed()
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        let baseline = Arc::strong_count(&mercury_cla);

        // 1. abort() cancels the sleeping retry immediately without disabling future windows.
        handle
            .open_window(Some("STATB".to_string()), Duration::from_secs(30), false)
            .await
            .unwrap();
        wait_first_failure_and_sleep(&mut console_rx).await;
        assert!(Arc::strong_count(&mercury_cla) > baseline);
        handle.abort().await.unwrap();
        wait_task_exit(&mercury_cla, baseline).await;

        // 2. pause() cancels the sleeping retry immediately and blocks subsequent open_window until resume().
        handle
            .open_window(Some("STATB".to_string()), Duration::from_secs(30), false)
            .await
            .unwrap();
        wait_first_failure_and_sleep(&mut console_rx).await;
        assert!(Arc::strong_count(&mercury_cla) > baseline);
        handle.pause().await.unwrap();
        wait_task_exit(&mercury_cla, baseline).await;
        assert!(handle.activation_cancel_token().is_cancelled());
        assert!(
            handle
                .open_window(Some("STATB".to_string()), Duration::from_secs(30), false)
                .await
                .is_err()
        );

        // 3. resume() resets the activation token; disable() cancels the next sleeping retry immediately.
        handle.resume().await.unwrap();
        assert!(!handle.activation_cancel_token().is_cancelled());
        handle
            .open_window(Some("STATB".to_string()), Duration::from_secs(30), false)
            .await
            .unwrap();
        wait_first_failure_and_sleep(&mut console_rx).await;
        assert!(Arc::strong_count(&mercury_cla) > baseline);
        handle.disable().await.unwrap();
        wait_task_exit(&mercury_cla, baseline).await;
        assert!(handle.activation_cancel_token().is_cancelled());
        assert!(
            handle
                .open_window(Some("STATB".to_string()), Duration::from_secs(30), false)
                .await
                .is_err()
        );

        // 4. enable() restores the activation token cleanly.
        handle.enable().await.unwrap();
        assert!(!handle.activation_cancel_token().is_cancelled());

        handle.shutdown_and_unregister().await;
    }
}
