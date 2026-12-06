//! Built-in DTN Postmaster Atlas service (`dtn://<node>/atlas`).
//!
//! Responds to Text or CBOR queries (never JSON on the DTN wire) in the exact
//! same format as the request, enforcing per-source rate limiting, BPSec
//! verification/signing, fine-grained exclusions, and automatic APRS/TREB
//! reverse-path traceback replies.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use dtnpm_core::atlas::{AtlasDirectory, AtlasWireFormat, MAX_ATLAS_REQUEST_BYTES};
use dtnpm_core::heard_store::now_unix_ms;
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

/// Built-in DTN service serving [`AtlasDirectory`] over `dtn://<node>/atlas`.
pub struct DtnpmAtlasService {
    directory: Arc<AtlasDirectory>,
    keystore: Arc<DirectionalKeyStore>,
    service_eid: RwLock<Option<Eid>>,
    sink: tokio::sync::RwLock<Option<Arc<dyn ServiceSink>>>,
    rate_limit: Mutex<HashMap<String, i64>>,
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
            rate_limit: Mutex::new(HashMap::new()),
        }
    }

    fn check_and_record_rate_limit(&self, source_key: &str) -> bool {
        let min_secs = self.directory.config().rate_limit_secs;
        if min_secs == 0 {
            return true;
        }
        let now = now_unix_ms() / 1000;
        let Ok(mut guard) = self.rate_limit.lock() else {
            return true;
        };
        if let Some(&last) = guard.get(source_key)
            && now.saturating_sub(last) < i64::try_from(min_secs).unwrap_or(i64::MAX)
        {
            return false;
        }
        if guard.len() >= MAX_RATE_LIMIT_ENTRIES && !guard.contains_key(source_key) {
            // Evict oldest entry to keep map strictly bounded.
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, ts)| *ts)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        guard.insert(source_key.to_string(), now);
        true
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
        let max_req = MAX_ATLAS_REQUEST_BYTES as u64;
        if total_len > max_req {
            return Err(hardy_bpa::services::Error::PayloadTooLarge {
                size: total_len,
                max: max_req,
            });
        }

        let data = buffer_stream(stream, total_len).await?;
        let Ok(parsed) = parse(data) else {
            debug!("DtnpmAtlasService: failed to parse delivered bundle");
            return Ok(());
        };

        let auth_status = verify_parsed_bundle(&parsed, &self.keystore);
        if self.keystore.get_policy() == VerifyPolicy::Strict && auth_status != AuthStatus::Valid {
            warn!(
                auth_status = ?auth_status,
                "DtnpmAtlasService: dropping bundle due to strict BPSec policy without valid signature"
            );
            return Ok(());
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
        if !self.check_and_record_rate_limit(&source_key) {
            debug!("DtnpmAtlasService: rate-limited request from {source_key}");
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
                // Only send a short text error for text requests; drop malformed CBOR silently.
                if dtnpm_core::atlas::detect_wire_format(payload) == Ok(AtlasWireFormat::Cbor) {
                    debug!("DtnpmAtlasService: invalid CBOR request from {source_key}: {err_msg}");
                    return Ok(());
                }
                (AtlasWireFormat::Text, format!("ERR {err_msg}").into_bytes())
            }
        };

        let Some(sink) = self.sink.read().await.clone() else {
            return Ok(());
        };

        let mut builder = Builder::new(local_eid.clone(), source_eid.clone())
            .with_lifetime(bundle.primary.lifetime);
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
                    warn!("DtnpmAtlasService: BPSec signing failed ({e}); sending unsigned");
                    resp_bytes.into_vec()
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
