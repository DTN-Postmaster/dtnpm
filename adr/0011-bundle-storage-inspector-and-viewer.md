# 0011. Bundle Storage Inspector & Multi-Format Viewer for `dtn-hdy-ham`

Date: 2026-11-04

## Status

Accepted (Amended — P2-07 modular WebUI alignment: query-parameter bundle endpoints, bounded preview limits, `Station > Storage & Bundles` navigation, P1-17 dynamic `<audio>` MIME type, and P1-19 JSON `"vs"` + CBOR SenML detection)

> [!IMPORTANT]
> **Amended (P2-07 modular WebUI alignment)**: The Bundle Storage Inspector engine, API routes, and UI now reside in `dtnpm-core/src/bundle_inspector.rs`, `dtnpm-web-core/src/routes/bundles.rs`, and `dtnpm-web-core/ui/src/components/BundlesView.tsx` under the modular gateway architecture ([`dtnpm-web-core` ADR 0001](https://github.com/DTN-Postmaster/dtnpm-web-core/blob/main/adr/0001-axum-web-gateway-and-webmodule-plugin.md)). Bundle inspection/download/delete endpoints use `?id=...` query parameters because BPv7 bundle IDs contain `/` characters, inline previews are strictly bounded for memory safety, and the view is mounted under `Station > Storage & Bundles`.

## Context

Operators administering an amateur radio DTN BPv7 station via `dtn-hdy-ham` (`dtnpm`) require a unified view to inspect, monitor, download, and delete stored bundles.
The companion native application `dtn-android-messenger` provides a rich bundle viewer capable of rendering various payload formats (plain text, formatted Markdown, images, audio/vocal notes, SenML sensor telemetry, and raw hexadecimal dumps).
To achieve feature parity and provide a dedicated station management console:
1. The web interface must present a single unified table of all stored bundles (with search and status filters).
2. The operator must be able to inspect detailed BPv7 metadata (Primary block, source, destination, creation timestamp, lifetime, status, BPSec status, and routing extension blocks).
3. The operator must be able to preview payloads directly in the browser across all supported types with memory-bounded inline previews, or stream/download the full raw payload.
4. The operator must be able to delete a bundle from storage directly from the web interface with a confirmation safeguard.
5. Originally introduced as a top-level `[ Bundles ]` tab, the inspector is now consolidated under `Station > Storage & Bundles` (`ConfigView.tsx`) so top-level navigation focuses on operational views (`Station`, `Chat`, `Files`, `SenML`, `Send Bundle`).
6. Changes to bundles (injections, deliveries, deletions) must push real-time updates over the Server-Sent Events (SSE) `/api/v1/events` stream.

## Decision

1. **Storage Read Engine (`dtnpm-core/src/bundle_inspector.rs`)**:
   - Accesses stored metadata via the station's SQLite database (`bundles.db`) using non-blocking read queries with `PRAGMA foreign_keys = ON;`.
   - Reads serialized `StoredBundle` records, resolving canonical EIDs, timestamps, lifetime, status codes (`New`, `Waiting`, `ForwardPending`, `AduFragment`, `Dispatching`, `WaitingForService`, `Completed`/`Stored`), BPSec `auth_status`, and `storage_name` (path-traversal guarded via `safe_payload_path`).
   - Locates payload files in the configured payload directory (`LocalDiskStorage`), parsing up to **64 KiB** (`65_536` bytes) of raw bundle header prefix via `hardy_bpv7::parse::BundleParser` to slice the payload block (block #1) using `Block::payload_range` with O(1) memory (`get_bundle_payload_location`), and sampling up to **512 bytes** for streaming MIME inference.
   - **Bounded Inspection & Preview Limits (`dtnpm-core/src/bundle_inspector.rs`)**:
     - **64 KiB (`65_536` bytes)**: Upper bound on raw payload bytes read into memory by `get_bundle_payload` for detail inspection (and 64 KiB UTF-8 prefix scan in `infer_mime_type`).
     - **16 KiB (`MAX_PREVIEW_BYTES = 16 * 1024`)**: Upper bound on the inline UTF-8 `payload_preview` field returned in the `BundleDetail` JSON response (plain text, Markdown, JSON, and JSON SenML).
     - **4 KiB (`MAX_HEX_BYTES = 4 * 1024`)**: Upper bound on the binary `hex_dump` field returned in `BundleDetail` (`format_hex_dump`).
     - **256 KiB (`MAX_STRUCTURED_SNIFF_BYTES = 262_144`)**: Upper bound for structured JSON / CBOR SenML detection (`MAX_CBOR_SENML_RECORDS = 4_096`, `MAX_CBOR_SENML_MAP_ENTRIES = 64`, `MAX_CBOR_SKIP_DEPTH = 8`) and routing extension header extraction (`extract_bundle_routing_extensions`).
     - **16 MiB (`MAX_BIB_VERIFY_BUNDLE_BYTES = 16 * 1024 * 1024`, P3-02)**: Upper bound on raw bundle file reads during BPSec BIB verification in `list_bundles_from_db`.
     - Full, unbounded payloads are streamed directly from disk with HTTP `Range` support via `GET /api/v1/bundles/payload?id=...` (`serve_payload_file_slice_with_range`).

2. **Payload MIME & Format Inferrer (`infer_mime_type`)**:
   - Analyzes header magic bytes to detect:
     - Images: PNG (`89 50 4E 47 0D 0A 1A 0A`), JPEG (`FF D8 FF`), GIF (`GIF87a`/`GIF89a`), WebP (`RIFF....WEBP`), BMP (`BM`), AVIF (`ftypavif`/`ftypavis`), SVG (`<svg`).
     - Video: MP4 (`ftyp`), WebM / Matroska (`1A 45 DF A3`), Ogg Theora (`OggS` + `\x80theora`).
     - Audio: WAV (`RIFF....WAVE`), FLAC (`fLaC`), OGG / Opus (`OggS` + `OpusHead` -> `audio/ogg; codecs=opus`), MP3 (`ID3` or sync frame), M4A (`ftypM4A `).
     - Documents / Archives / Geospatial: PDF, SQLite, gzip, bzip2, xz, zstd, 7z, ZIP, TAR, GPX, KML, GeoJSON.
     - **SenML Telemetry (RFC 8428 — `P1-19`)**:
       - JSON SenML (`application/senml+json`): bounded JSON payloads ($\le 256\text{ KiB}$) carrying RFC 8428 indicator fields `"bn"`, `"n"`, `"v"`, `"vs"` (string value detection added in `P1-19`), or legacy top-level `"e"`.
       - CBOR SenML (`application/senml+cbor`): bounded RFC 8428 §6 CBOR array-of-maps validation via `hardy_cbor` (`is_cbor_senml`, supporting optional RFC 8949 self-described tag `55799`, added in `P1-19`) executed before falling back to `application/octet-stream`.
     - Text / Markdown: Valid UTF-8 prefix ($\le 64\text{ KiB}$) with Markdown indicators (`text/markdown`) or plain text (`text/plain`).
     - Binary fallback: `application/octet-stream` mapped to the bounded hexadecimal dump viewer.

3. **Backend API Endpoints (`dtnpm-web-core/src/routes/bundles.rs`, system routes under `/api/v1/*`)**:
   - Canonical BPv7 bundle IDs (`Bpv7Id::to_key()`, e.g., `dtn://station/service/...`) contain `/` characters that break path-segment routing (`/api/v1/bundles/{id}`) and reverse proxies. Therefore, per-bundle inspection, payload streaming, and deletion use query parameters:
     - `GET /api/v1/bundles`: Lists stored bundle summaries (key, source, destination, size, status, creation timestamp, lifetime, BPSec `auth_status`).
     - `GET /api/v1/bundles?id={id}`: Returns detailed bundle metadata (`BundleDetail`), detected payload MIME type, routing extensions, and bounded `payload_preview` (16 KiB) or `hex_dump` (4 KiB).
     - `GET /api/v1/bundles/payload?id={id}[&download=true]`: Streams or downloads the raw payload slice from disk with inferred `Content-Type`, `Content-Disposition`, and HTTP `Range` support (`serve_payload_file_slice_with_range`).
     - `DELETE /api/v1/bundles?id={id}`: Deletes the bundle from SQLite and removes its payload file, emitting a `bundles_update` event to all connected SSE clients.
     - `POST /api/v1/bundles` (and alias `POST /api/v1/bundles/inject`): Injects a new outbound bundle (JSON or `multipart/form-data`).

4. **Frontend Architecture (`dtnpm-web-core/ui/src/components/BundlesView.tsx`)**:
   - **Navigation Placement**: Mounted inside the `Station` administration console under **`Station > Storage & Bundles`** (`ConfigView.tsx`, sub-tab `id: 'bundles'`, label `'Storage & Bundles'`). Top-level tabs in `Navbar.tsx` are ordered as `Station`, `Chat`, `Files`, `SenML`, `Send Bundle` (filtered dynamically by `/api/capabilities`).
   - `BundlesView.tsx` component rendering a responsive search- and status-filterable table.
   - Detail modal displaying:
     - BPv7 metadata badges (Source, Destination, Size, TTL, Status, BPSec `SecurityBadge`) and Routing Extension Blocks (Hop Count Type 10, Spray Permit Type 194, Spray-and-Wait / APRS Path Type 200, TREB Type 201).
     - Markdown viewer for rich text notes.
     - HTML5 image viewer (`<img>`), video player (`<video controls>`), and audio player (`<audio controls>`): per **`P1-17`**, renders `<source src={detailPayloadUrl} type={detailAudioMimeType} />` dynamically from `bundleDetail.mime_type` alongside an untyped fallback `<source src={detailPayloadUrl} />` (never hardcoding `audio/ogg`).
     - Formatted SenML / JSON viewer (bounded to 16 KiB inline preview).
     - Byte-by-byte Hex dump viewer (offset, hex bytes, printable ASCII, bounded to 4 KiB).
     - Action buttons: "Download Raw Payload" (`GET /api/v1/bundles/payload?id=...&download=true`) and "Delete Bundle" (`DELETE /api/v1/bundles?id=...` with confirmation dialog).
   - Connected to SSE `/api/v1/events` listening for `bundles_update` to trigger seamless live re-fetches.
   - For in-memory volatile instances (`storage: in-memory: true`), `dtnpm` backs storage with an ephemeral SQLite directory so that bundles in memory remain fully inspectable through the web UI and disappear cleanly on exit.
   - `POST /api/v1/clas/connect` endpoint and `ClaManager` paired with an interactive Connect control in `Station > Links & Radio` to force immediate peer connections during testing.

## Consequences

- Full observability into local bundle store for amateur radio operators without needing separate CLI tools like `dtnquery`.
- Query-parameter addressing (`?id=...`) handles BPv7 bundle IDs containing `/` cleanly across Axum and reverse proxies without double-encoding issues.
- Bounded inspection and preview caps (64 KiB read / 16 KiB inline JSON preview / 4 KiB hex dump / 256 KiB structured sniff / 16 MiB BIB verify) prevent OOM and browser hangs on large media bundles while preserving full HTTP `Range` streaming and download via `/api/v1/bundles/payload?id=...`.
- Live updates ensure immediate visibility of incoming bundles over radio CLAs and outgoing bundles dispatched via the web form.
- Both persistent disk storage and in-memory nodes support real-time bundle inspection and multi-format previewing.
- Operators can force CLA peer connections on demand directly from the Station tab with immediate status feedback.
- Safe deletion mechanism allows operators to purge problematic or expired bundles manually.
- Clean decoupling between backend storage reads (`dtnpm-core`) and rich frontend multi-format renderers (`dtnpm-web-core`).
