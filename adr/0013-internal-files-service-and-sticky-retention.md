# ADR 0013: Dedicated Internal Files Service, BUNDLE_LIST Viewer & Sticky Retention Policy

## Status
Accepted (Amended by [ADR 16](0016-application-storage-quota-and-visual-expiration.md) — 4-tier LRU storage quota & visual expiration replace Decision 3's background expiration engine; P2-07 modular `/api/files/v1/*` mount & P1-18 `<audio>` MIME / hex dump / Hop Count metadata alignment)

> [!IMPORTANT]
> **Amended by [ADR 16](0016-application-storage-quota-and-visual-expiration.md)**: Decision 3's background cyclic expiration engine (`spawn_expiration_reaper`) has been **replaced** by ADR 16's synchronous 4-tier LRU storage quota eviction cascade (`ensure_capacity`) and visual lifetime expiration indicators. Expired files and chat messages are no longer silently purged upon transit lifetime expiry; `sticky` items remain strictly protected from LRU eviction.
>
> Per [`dtnpm-web-core` ADR 0001](https://github.com/DTN-Postmaster/dtnpm-web-core/blob/main/adr/0001-axum-web-gateway-and-webmodule-plugin.md) (P2-07), this service is implemented as the modular `dtnpm-mod-files` plugin mounted under `/api/files/v1/*`, with chat sticky toggling mounted on `dtnpm-mod-chat` at `/api/chat/v1/messages/{id}/sticky`.

## Context

Following the implementation of the permanent Chat service ([ADR 12](0012-dedicated-interactive-chat-service.md)), the station requires an internal storage and inspection service for file bundles exchanged over amateur radio links.
In the companion Android application `dtn-android-messenger`, this pattern is represented by the `BUNDLE_LIST` viewer, which provides:
1. **Level 1 (Bundle List)**: Chronological inbox of received bundles for a service endpoint, displaying sender, date, payload size, read status, and retention flags.
2. **Level 2 (Bundle Detail View)**: Detailed metadata inspection (bundle ID, source, destination, creation timestamp, lifetime, hop count) paired with multi-format content rendering:
   - Markdown documents with full UTF-8, emojis, and embedded base64 Data-URI images (`data:image/...`).
   - Image files (`image/png`, `image/jpeg`, `image/gif`, `image/webp`).
   - Audio recordings (`audio/*`).
   - Bounded hexadecimal dumps for arbitrary binary payloads.
   - Quick action controls: Toggle Sticky, Download/Save, Reply, and Delete.

Additionally, store-and-forward nodes in amateur radio environments cannot accumulate delivered bundles indefinitely on disk or in RAM. Originally, lifetime expiry triggered automatic deletion unless marked **`sticky`**; [ADR 16](0016-application-storage-quota-and-visual-expiration.md) replaced that silent expiration purge with an application-level storage quota (4-tier LRU eviction cascade + visual expiration) while keeping **`sticky`** protection inviolable across internal services (`files` and `chat`).

## Decisions

1. **Permanent Files Service (`dtnpm-mod-files` — `FilesModule` / `FilesService`)**:
   - `FilesModule::register_bpa` registers a built-in permanent service on `hardy_bpv7::eid::Service::Dtn("files".into())` during server startup.
   - Incoming bundles delivered to `dtn://<station>/files` are verified under BPSec policy ([ADR 20](0020-bpsec-bib-authentication-and-keystore.md), [`dtnpm-mod-files` ADR 0002](https://github.com/DTN-Postmaster/dtnpm-mod-files/blob/main/adr/0002-bpsec-strict-policy-and-ui-markdown-hardening.md)), quota-checked via `ensure_capacity` ([ADR 16](0016-application-storage-quota-and-visual-expiration.md)), written under `<data_dir>/internal_services/files/` with path containment and symlink rejection (`resolve_safe_payload_path`, [`dtnpm-mod-files` ADR 0001](https://github.com/DTN-Postmaster/dtnpm-mod-files/blob/main/adr/0001-quota-enforced-streaming-and-safe-payload-storage.md)), and indexed in the shared SQLite database.

2. **Dedicated Internal Services Storage (`<data_dir>/internal_services/services.db`)**:
   - Placed in a dedicated sub-directory `<data_dir>/internal_services/services.db` with `PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;` (`P1-02`).
   - Table `files_bundles` (extended in later ADRs with `auth_status`, `delivery_status`, `delivery_reason`, and `delivery_updated_at`):
     ```sql
     CREATE TABLE IF NOT EXISTS files_bundles (
         id TEXT PRIMARY KEY,
         source_eid TEXT NOT NULL,
         destination_eid TEXT NOT NULL,
         creation_timestamp INTEGER NOT NULL,
         lifetime_secs INTEGER NOT NULL,
         expiry_timestamp INTEGER NOT NULL,
         size INTEGER NOT NULL,
         payload_path TEXT NOT NULL,
         mime_type TEXT NOT NULL,
         is_sticky INTEGER NOT NULL DEFAULT 0,
         is_read INTEGER NOT NULL DEFAULT 0,
         created_at TEXT NOT NULL
     );
     CREATE INDEX IF NOT EXISTS idx_files_expiry ON files_bundles(is_sticky, expiry_timestamp);
     ```
   - **Hop Count Sidecar Table (`P1-18` — `dtnpm-mod-files/migrations/0002_files_metadata.sql`, `src/metadata.rs`)**:
     ```sql
     CREATE TABLE IF NOT EXISTS files_bundle_metadata (
         bundle_id TEXT PRIMARY KEY REFERENCES files_bundles(id) ON DELETE CASCADE,
         hop_count INTEGER,
         hop_limit INTEGER
     );
     ```
     Extracts RFC 9171 Block Type 10 (Hop Count) metadata on delivery (`extract_hop_count` / `save_hop_count`) and cascades deletes cleanly via `PRAGMA foreign_keys = ON;` without altering `dtnpm-core`'s core schema.
   - Table `chat_messages`: enhanced with `is_sticky INTEGER NOT NULL DEFAULT 0` and `expiry_timestamp INTEGER NOT NULL DEFAULT 0`.

3. **~~CPU-Efficient Cyclic Expiration Engine~~ *(Replaced by [ADR 16](0016-application-storage-quota-and-visual-expiration.md))***:
   - *Historical decision*: Originally defined an asynchronous deadline-sleeping background task (`spawn_expiration_reaper`) that deleted non-sticky rows once `expiry_timestamp < now`.
   - *Current behavior ([ADR 16](0016-application-storage-quota-and-visual-expiration.md))*: Background expiration reaping is **deprecated and forbidden in production code** (enforced by `scripts/check-adr-invariants.py`). Space reclamation is performed synchronously at insertion time by ADR 16's 4-tier LRU storage quota cascade, expired items remain visible with visual expiration badges, and `is_sticky` items remain strictly protected.

4. **REST API Endpoints (`/api/files/v1/*` and `/api/chat/v1/messages/{id}/sticky`, per [`dtnpm-web-core` ADR 0001](https://github.com/DTN-Postmaster/dtnpm-web-core/blob/main/adr/0001-axum-web-gateway-and-webmodule-plugin.md))**:
   - Originally specified under `/api/v1/files/*`; in the modular `WebModule` architecture (`FilesModule::id() == "files"`, `dtnpm-mod-files/src/routes.rs`):
     - `GET /api/files/v1`: Lists received file bundles with metadata.
     - `GET /api/files/v1/unread`: Returns unread count (`unread`, `unread_count`).
     - `GET /api/files/v1/{id}`: Returns complete bundle metadata, optional `hop_count` (RFC 9171 Block Type 10 from `files_bundle_metadata`, **`P1-18`**), bounded UTF-8 text/JSON preview (`MAX_TEXT_PREVIEW_BYTES = 64 KiB`), or bounded binary hex dump (`MAX_HEX_DUMP_BYTES = 4 KiB` via `dtnpm_core::bundle_inspector::format_hex_dump` with `hex_dump_truncated`, **`P1-18`**) for non-inline-media binary payloads, and marks the bundle read.
     - `GET /api/files/v1/{id}/payload[?download=true]`: Streams or downloads raw binary payload with inferred `Content-Type`, `Content-Disposition`, and HTTP `Range` support (`serve_payload_file_with_range`).
     - `POST /api/files/v1/{id}/sticky`: Toggles the sticky retention flag.
     - `POST /api/files/v1/{id}/read`: Marks the bundle as read.
     - `DELETE /api/files/v1/{id}`: Deletes the bundle, cascades `files_bundle_metadata`, and removes its payload file.
   - Chat sticky retention endpoint (mounted on `dtnpm-mod-chat`, per [ADR 12](0012-dedicated-interactive-chat-service.md)):
     - `POST /api/chat/v1/messages/{id}/sticky`: Toggles sticky status for chat messages.

5. **Frontend Navigation & UI (`dtnpm-mod-files/ui/src/FilesView.tsx`)**:
   - Tab positioned 3rd in the modular top navbar (`Navbar.tsx`): `[ Station ] [ Chat ] [ Files (N) ] [ SenML ] [ Send Bundle ]`.
   - Unread counter badge displayed on `Files`.
   - Native browser History integration via Hash fragment (`#/files` for list, `#/files/:id` for detail), enabling back/forward browser navigation without page reloads.
   - XSS-hardened Markdown renderer ([`dtnpm-mod-files` ADR 0002](https://github.com/DTN-Postmaster/dtnpm-mod-files/blob/main/adr/0002-bpsec-strict-policy-and-ui-markdown-hardening.md)) supporting UTF-8, emojis, and inline Data-URI images (`data:image/png;base64,...`).
   - **Level 2 Detail Enhancements (`P1-18`)**:
     - Dynamic `<audio controls>` MIME type: binds `<source src={detailPayloadUrl} type={detailAudioMimeType} />` from `detailData.bundle.mime_type` alongside an untyped fallback `<source src={detailPayloadUrl} />` (instead of hardcoding `audio/ogg`).
     - Bounded 4 KiB binary hex dump viewer (`data-testid="binary-hex-dump"`) with truncation notice and copy/download controls.
     - Hop Count header display (`count / limit`, `data-testid="file-hop-count"`) when RFC 9171 Block Type 10 metadata is present.

## Consequences

- Full functional alignment with the `BUNDLE_LIST` viewer of `dtn-android-messenger`, including Hop Count inspection, dynamic audio MIME playback, and bounded binary hex dumps (`P1-18`).
- Storage is protected against disk exhaustion through [ADR 16](0016-application-storage-quota-and-visual-expiration.md)'s deterministic 4-tier LRU quota cascade rather than silent background deletion, while critical bundles remain strictly preserved via the `sticky` flag.
- Smooth browser navigation experience through the History API and hash fragments.
- Clean module isolation under `/api/files/v1/*` with zero schema modifications required in `dtnpm-core` for extension-block sidecar metadata.
