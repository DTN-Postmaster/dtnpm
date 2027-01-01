//! Built-in DTN Postmaster Atlas service (`dtn://<node>/atlas`).
//!
//! Responds to Text or CBOR queries (never JSON on the DTN wire) in the exact
//! same format as the request, enforcing per-source rate limiting, BPSec
//! verification/signing, fine-grained exclusions, and automatic APRS/TREB
//! reverse-path traceback replies.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use dtnpm_core::atlas::{AtlasDirectory, AtlasWireFormat};
use dtnpm_core::bounded::BoundedVecDeque;
use dtnpm_core::mesh_blocks::{apply_reply_routing, derive_reply_routing};
use dtnpm_core::security::{
    AuthStatus, DirectionalKeyStore, VerifyPolicy, sign_bundle_with_key, verify_parsed_bundle,
};
use hardy_async::async_trait;
use hardy_bpa::Bytes;
use hardy_bpa::services::{Result as ServiceResult, Service, ServiceSink, StatusNotify};
use hardy_bpa::stream::{Receiver, Segment, buffer_stream};
use hardy_bpv7::builder::Builder;
use hardy_bpv7::bundle::Id;
use hardy_bpv7::creation_timestamp::CreationTimestamp;
use hardy_bpv7::eid::Eid;
use hardy_bpv7::parse::parse;
use hardy_bpv7::status_report::ReasonCode;
use time::OffsetDateTime;
use tracing::{debug, info, warn};

const MAX_RATE_LIMIT_ENTRIES: usize = 4096;
const MAX_ATLAS_BUNDLE_BYTES: u64 = 4096;
const GLOBAL_MAX_REPLIES_PER_MIN: usize = 30;
const GLOBAL_RATE_WINDOW: Duration = Duration::from_secs(60);

struct RateLimiterState {
    per_node: HashMap<String, Instant>,
    global_recent: BoundedVecDeque<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtlasVerifyDecision {
    Accept,
    AcceptWarn,
    DropInvalid,
    DropStrict,
}

fn evaluate_atlas_verify_policy(
    policy: VerifyPolicy,
    auth_status: AuthStatus,
) -> AtlasVerifyDecision {
    if policy == VerifyPolicy::Ignore {
        return AtlasVerifyDecision::Accept;
    }
    if auth_status == AuthStatus::Invalid {
        return AtlasVerifyDecision::DropInvalid;
    }
    if policy == VerifyPolicy::Strict && auth_status != AuthStatus::Valid {
        return AtlasVerifyDecision::DropStrict;
    }
    if policy == VerifyPolicy::Warn && auth_status != AuthStatus::Valid {
        return AtlasVerifyDecision::AcceptWarn;
    }
    AtlasVerifyDecision::Accept
}

fn extract_node_eid_key(eid: &Eid) -> String {
    match eid {
        Eid::Dtn { node_name, .. } => {
            format!("dtn://{}/", node_name.node_name.to_ascii_lowercase())
        }
        Eid::Ipn { fqnn, .. } => format!("ipn:{}.{}.0", fqnn.allocator_id, fqnn.node_number),
        other => other.to_string(),
    }
}

/// Built-in DTN service serving [`AtlasDirectory`] over `dtn://<node>/atlas`.
pub struct DtnpmAtlasService {
    directory: Arc<AtlasDirectory>,
    keystore: Arc<DirectionalKeyStore>,
    service_eid: RwLock<Option<Eid>>,
    sink: tokio::sync::RwLock<Option<Arc<dyn ServiceSink>>>,
    rate_limit: Mutex<RateLimiterState>,
}

impl DtnpmAtlasService {
    /// Creates a new [`DtnpmAtlasService`].
    #[must_use]
    pub fn new(directory: Arc<AtlasDirectory>, keystore: Arc<DirectionalKeyStore>) -> Self {
        Self {
            directory,
            keystore,
            service_eid: RwLock::new(None),
            sink: tokio::sync::RwLock::new(None),
            rate_limit: Mutex::new(RateLimiterState {
                per_node: HashMap::new(),
                global_recent: BoundedVecDeque::new(GLOBAL_MAX_REPLIES_PER_MIN),
            }),
        }
    }

    fn check_and_record_rate_limit(&self, node_key: &str) -> bool {
        let min_secs = self.directory.config().rate_limit_secs;
        let now = Instant::now();
        let mut guard = self.rate_limit.lock().unwrap_or_else(|e| e.into_inner());

        // Prune expired global window timestamps and enforce global amplification cap.
        while let Some(&front) = guard.global_recent.iter().next() {
            if now.saturating_duration_since(front) >= GLOBAL_RATE_WINDOW {
                guard.global_recent.pop_front();
            } else {
                break;
            }
        }
        if guard.global_recent.len() >= guard.global_recent.capacity() {
            return false;
        }

        if min_secs > 0 {
            let window = Duration::from_secs(min_secs);
            if let Some(&last) = guard.per_node.get(node_key)
                && now.saturating_duration_since(last) < window
            {
                return false;
            }
            if guard.per_node.len() >= MAX_RATE_LIMIT_ENTRIES
                && !guard.per_node.contains_key(node_key)
            {
                guard
                    .per_node
                    .retain(|_, ts| now.saturating_duration_since(*ts) < window);
                if guard.per_node.len() >= MAX_RATE_LIMIT_ENTRIES
                    && let Some(oldest) = guard
                        .per_node
                        .iter()
                        .min_by_key(|(_, ts)| *ts)
                        .map(|(k, _)| k.clone())
                {
                    guard.per_node.remove(&oldest);
                }
            }
            guard.per_node.insert(node_key.to_string(), now);
        }

        guard.global_recent.push_back_or_drop(now)
    }
}

#[async_trait]
impl Service for DtnpmAtlasService {
    async fn on_register(&self, source: &Eid, sink: Box<dyn ServiceSink>) {
        if let Ok(mut guard) = self.service_eid.write() {
            *guard = Some(source.clone());
        }
        *self.sink.write().await = Some(Arc::from(sink));
        info!("DtnpmAtlasService registered with BPA at {source}");
    }

    async fn on_unregister(&self) {
        *self.sink.write().await = None;
        info!("DtnpmAtlasService unregistered from BPA");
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

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> ServiceResult<()> {
        if total_len > MAX_ATLAS_BUNDLE_BYTES {
            return Err(hardy_bpa::services::Error::PayloadTooLarge {
                size: total_len,
                max: MAX_ATLAS_BUNDLE_BYTES,
            });
        }

        let data = buffer_stream(stream, total_len).await?;
        let Ok(parsed) = parse(data) else {
            debug!("DtnpmAtlasService: failed to parse delivered bundle");
            return Ok(());
        };

        let policy = self.keystore.get_policy();
        let auth_status = if policy == VerifyPolicy::Ignore {
            AuthStatus::Unsigned
        } else {
            verify_parsed_bundle(&parsed, &self.keystore)
        };
        match evaluate_atlas_verify_policy(policy, auth_status) {
            AtlasVerifyDecision::Accept => {}
            AtlasVerifyDecision::AcceptWarn => {
                warn!(
                    auth_status = ?auth_status,
                    "DtnpmAtlasService: accepting unverified request under VerifyPolicy::Warn"
                );
            }
            AtlasVerifyDecision::DropInvalid => {
                warn!("DtnpmAtlasService: dropping bundle with invalid BPSec signature");
                return Ok(());
            }
            AtlasVerifyDecision::DropStrict => {
                warn!(
                    auth_status = ?auth_status,
                    "DtnpmAtlasService: dropping bundle due to strict BPSec policy without valid signature"
                );
                return Ok(());
            }
        }

        let bundle = &parsed.bundle;
        let source_eid = &bundle.primary.id.source;
        if source_eid.is_null() || bundle.primary.flags.is_admin_record {
            debug!("DtnpmAtlasService: ignoring null source or admin record bundle");
            return Ok(());
        }

        let local_eid = self
            .service_eid
            .read()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| bundle.primary.destination.clone());
        if source_eid == &local_eid {
            return Ok(());
        }

        let source_key = source_eid.to_string();
        let node_key = extract_node_eid_key(source_eid);
        if !self.check_and_record_rate_limit(&node_key) {
            debug!("DtnpmAtlasService: rate-limited request from {node_key}");
            return Ok(());
        }

        let payload = bundle
            .blocks
            .get(&1)
            .and_then(|blk| blk.payload(&parsed.data))
            .unwrap_or(&[]);

        let (fmt, reply_payload) = match self.directory.handle_wire_request(payload).await {
            Ok((fmt, bytes)) => (fmt, bytes),
            Err(err_msg) => {
                // Only send a short text error for text requests; drop malformed CBOR/binary silently.
                if dtnpm_core::atlas::detect_wire_format(payload) != Ok(AtlasWireFormat::Text) {
                    debug!(
                        "DtnpmAtlasService: dropping invalid non-text request from {source_key}: {err_msg}"
                    );
                    return Ok(());
                }
                (AtlasWireFormat::Text, format!("ERR {err_msg}").into_bytes())
            }
        };

        let Some(sink) = self.sink.read().await.clone() else {
            return Ok(());
        };

        let clamped_lifetime = bundle
            .primary
            .lifetime
            .clamp(Duration::from_secs(60), Duration::from_secs(3600));
        let mut builder =
            Builder::new(local_eid.clone(), source_eid.clone()).with_lifetime(clamped_lifetime);
        let reply_routing = derive_reply_routing(bundle, &parsed.data, &local_eid);
        builder = match apply_reply_routing(builder, &reply_routing) {
            Ok(b) => b,
            Err(e) => {
                warn!("DtnpmAtlasService: failed to attach reply routing: {e}");
                return Ok(());
            }
        };

        let (resp_bundle, resp_bytes) = match builder
            .with_payload(reply_payload.into())
            .build(CreationTimestamp::now())
        {
            Ok(built) => built,
            Err(e) => {
                warn!("DtnpmAtlasService: failed to build reply bundle: {e}");
                return Ok(());
            }
        };

        let wire_bytes = if let Some(out_key) = self.keystore.find_outbound_key(&source_key) {
            match sign_bundle_with_key(&resp_bundle, &resp_bytes, &out_key, None) {
                Ok(signed) => signed,
                Err(e) => {
                    warn!("DtnpmAtlasService: BPSec signing failed ({e}); dropping reply");
                    return Ok(());
                }
            }
        } else {
            resp_bytes.into_vec()
        };

        debug!(
            format = ?fmt,
            destination = %source_key,
            bytes = wire_bytes.len(),
            "Sending /atlas reply"
        );
        if let Err(e) = sink.send(&mut Bytes::from(wire_bytes)).await {
            warn!("DtnpmAtlasService: failed to send reply to {source_key}: {e}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dtnpm_core::atlas::AtlasConfig;
    use dtnpm_core::cla_manager::ClaManager;

    fn make_service(rate_limit_secs: u64) -> DtnpmAtlasService {
        let cla_manager = ClaManager::new();
        let cfg = AtlasConfig {
            rate_limit_secs,
            ..Default::default()
        };
        let dir = Arc::new(AtlasDirectory::new(
            "dtn://stata/",
            Some("STATA".to_string()),
            cfg,
            cla_manager,
            None,
            None,
        ));
        DtnpmAtlasService::new(dir, Arc::new(DirectionalKeyStore::empty()))
    }

    #[test]
    fn test_node_level_eid_extraction_and_rate_limit() {
        let e1: Eid = "dtn://Attacker/svc1".parse().unwrap();
        let e2: Eid = "dtn://attacker/svc2".parse().unwrap();
        assert_eq!(extract_node_eid_key(&e1), "dtn://attacker/");
        assert_eq!(extract_node_eid_key(&e1), extract_node_eid_key(&e2));

        let ipn1: Eid = "ipn:42.1".parse().unwrap();
        let ipn2: Eid = "ipn:42.99".parse().unwrap();
        assert_eq!(extract_node_eid_key(&ipn1), extract_node_eid_key(&ipn2));

        let svc = make_service(60);
        assert!(svc.check_and_record_rate_limit(&extract_node_eid_key(&e1)));
        // Different service suffix on the same node is rate-limited!
        assert!(!svc.check_and_record_rate_limit(&extract_node_eid_key(&e2)));
    }

    #[test]
    fn test_global_rate_limit_caps_amplification() {
        let svc = make_service(0);
        for i in 0..GLOBAL_MAX_REPLIES_PER_MIN {
            assert!(
                svc.check_and_record_rate_limit(&format!("dtn://node-{i}/")),
                "reply {i} should succeed"
            );
        }
        assert!(!svc.check_and_record_rate_limit("dtn://node-overflow/"));
    }

    #[test]
    fn test_evaluate_atlas_verify_policy_modes() {
        // Ignore: silent accept regardless of auth_status (never logs a warning).
        for status in [
            AuthStatus::Valid,
            AuthStatus::Unsigned,
            AuthStatus::MissingKey,
            AuthStatus::Invalid,
        ] {
            assert_eq!(
                evaluate_atlas_verify_policy(VerifyPolicy::Ignore, status),
                AtlasVerifyDecision::Accept
            );
        }

        // Warn: accepts Valid silently, warns on Unsigned/MissingKey, drops Invalid fail-closed.
        assert_eq!(
            evaluate_atlas_verify_policy(VerifyPolicy::Warn, AuthStatus::Valid),
            AtlasVerifyDecision::Accept
        );
        assert_eq!(
            evaluate_atlas_verify_policy(VerifyPolicy::Warn, AuthStatus::Unsigned),
            AtlasVerifyDecision::AcceptWarn
        );
        assert_eq!(
            evaluate_atlas_verify_policy(VerifyPolicy::Warn, AuthStatus::MissingKey),
            AtlasVerifyDecision::AcceptWarn
        );
        assert_eq!(
            evaluate_atlas_verify_policy(VerifyPolicy::Warn, AuthStatus::Invalid),
            AtlasVerifyDecision::DropInvalid
        );

        // Strict: fail-closed Valid-only.
        assert_eq!(
            evaluate_atlas_verify_policy(VerifyPolicy::Strict, AuthStatus::Valid),
            AtlasVerifyDecision::Accept
        );
        assert_eq!(
            evaluate_atlas_verify_policy(VerifyPolicy::Strict, AuthStatus::Unsigned),
            AtlasVerifyDecision::DropStrict
        );
        assert_eq!(
            evaluate_atlas_verify_policy(VerifyPolicy::Strict, AuthStatus::MissingKey),
            AtlasVerifyDecision::DropStrict
        );
        assert_eq!(
            evaluate_atlas_verify_policy(VerifyPolicy::Strict, AuthStatus::Invalid),
            AtlasVerifyDecision::DropInvalid
        );
    }
}
