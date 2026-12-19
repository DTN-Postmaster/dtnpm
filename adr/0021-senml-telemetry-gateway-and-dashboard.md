# ADR 21: RFC 8428 SenML Telemetry Ingestion, SQLite Normalization, Open MCT API & Interactive Dashboard

## Status
Accepted (Amended — P2-01 fail-closed `VerifyPolicy::Strict`; P2-07 modular `/api/senml/v1/*` mount, shared `internal_services/services.db` with `PRAGMA foreign_keys = ON`, and P3-01 post-commit cache staging)

> [!IMPORTANT]
> **Amended (P2-07 modular WebUI alignment)**: The SenML telemetry gateway, SQLite storage, REST/SSE API, and `<SenmlView />` dashboard are implemented as the modular `dtnpm-mod-senml` plugin (`SenmlModule` implementing `dtnpm_web_core::WebModule`), mounted under `/api/senml/v1/*` per [`dtnpm-web-core` ADR 0001](https://github.com/DTN-Postmaster/dtnpm-web-core/blob/main/adr/0001-axum-web-gateway-and-webmodule-plugin.md) and sharing the station's embedded SQLite database (`<data_dir>/internal_services/services.db`) rather than opening a separate `senml.db`.

## Context
Amateur radio and DTN networks (BPv7 - RFC 9171) frequently carry IoT and environmental sensor measurements (weather stations, solar battery monitors, APRS/telemetry beacons, balloon payloads). In delay- and disruption-tolerant environments:
1. **RFC 8428 SenML Standard:** Sensor payloads are formatted in Sensor Measurement Lists (SenML) encoded in either JSON (`application/senml+json`) or CBOR (`application/senml+cbor`).
2. **Delay-Tolerant Timestamp Resolution:** Relative timestamps ($t \le 2^{28}$) in SenML must be resolved against the DTN bundle's `creation_timestamp` rather than the local receipt time, ensuring accurate measurement timing regardless of store-and-forward transit delays.
3. **Parity with `dtn-android-messenger`:** The companion native mobile application provides a dedicated `SENML_LAST` screen displaying an ordered list of sensor cards with custom labels, units, latest formatted values, and manual ordering.
4. **Third-Party Telemetry Integration (NASA Open MCT):** Operators need a standardized historical query and live streaming interface (`/history` and `/stream`) compatible with Open MCT telemetry adapters.
5. **Configuration & Customization:** Operators must be able to declare dashboard metrics in the station configuration file (YAML or TOML), while retaining the ability to add, rename, reorder, or remove cards directly from the web interface with persistence.

## Decision

We introduce a complete, high-performance SenML telemetry subsystem in `dtnpm-mod-senml` (embedded in `dtnpm` via `SenmlModule` and also runnable standalone):

### 1. Ingestion Engine & Built-in `SenmlService`
- **Permanent Endpoint:** Registers `dtn://<node>/senml` on startup with Hardy BPA (`SenmlModule::register_bpa`).
- **Auto-Detection & Resource Bounds:** Inspects incoming bundle payloads to detect CBOR or JSON formatting seamlessly, enforcing `bver == 10`, finite float validation, a pre-stream bundle cap of `1 MiB + 64 KiB`, a `1 MiB` payload limit (`MAX_SENML_PAYLOAD_BYTES`), and a `4,096`-record cap (`MAX_SENML_RECORDS`) per [`dtnpm-mod-senml` ADR 0001](https://github.com/DTN-Postmaster/dtnpm-mod-senml/blob/main/adr/0001-rfc8428-senml-bounds-and-cbor-validation.md).
- **RFC 8428 Resolution Pipeline:**
  - `metric_name = (bn || "") + (n || "")`
  - `unit = u || bu || ""`
  - `timestamp_ms = round(((bt || 0) + (t || 0)) * 1000)`. If relative ($t \le 2^{28}$), anchored to the bundle `creation_timestamp`.
  - Values extracted into `value REAL` (numeric) or `str_value TEXT` (strings `vs`, booleans `vb`, or raw data `vd`), with `s`/`bs` sum support.
- **Cryptographic Security:** Integrates with `DirectionalKeyStore` to verify BPSec BIB HMAC signatures on incoming telemetry bundles. Per [ADR 20 §3](0020-bpsec-bib-authentication-and-keystore.md) (P2-01 reconciliation), `VerifyPolicy::Strict` enforces fail-closed `AuthStatus::Valid`-only ingestion (dropping `Invalid`, `MissingKey`, and `Unsigned` bundles), `VerifyPolicy::Warn` accepts unverified bundles with warnings, and `VerifyPolicy::Ignore` skips verification.
- **Idempotence:** Duplicate or out-of-order bundles are safely merged via SQLite `ON CONFLICT REPLACE` / `ON CONFLICT DO UPDATE` inside a single atomic transaction (`conn.transaction()` -> `tx.commit()`, per [`dtnpm-mod-senml` ADR 0002](https://github.com/DTN-Postmaster/dtnpm-mod-senml/blob/main/adr/0002-transactional-sqlite-ingest-and-yaml-serde.md)).

### 2. Shared SQLite Database (`<data_dir>/internal_services/services.db`)
- Originally drafted as a dedicated `senml.db`; in the modular architecture (`SenmlModule::get_or_init_manager`), `SenmlStorage::from_connection` shares `InternalStorage`'s embedded SQLite connection at `<data_dir>/internal_services/services.db` (with in-memory fallback when `storage.in_memory == true`), avoiding fragmented SQLite files across internal services. Standalone `SenmlStorage::new` applies the same schema and PRAGMAs.
- Connections are configured with `PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;` (enforced across `InternalStorage::init_tables` per `P1-02` and `SenmlStorage::new`), ensuring `FOREIGN KEY (metric_id) REFERENCES metric_dictionary (id)` is actively enforced.
- **`metric_dictionary` Table (`dtnpm-mod-senml/migrations/0001_senml_schema.sql`):**
  ```sql
  CREATE TABLE IF NOT EXISTS metric_dictionary (
      id INTEGER PRIMARY KEY AUTOINCREMENT,
      name TEXT NOT NULL UNIQUE,
      unit TEXT,
      custom_label TEXT,
      display_order INTEGER,
      is_visible INTEGER NOT NULL DEFAULT 0
  );
  ```
- **`telemetry_history` Table:**
  ```sql
  CREATE TABLE IF NOT EXISTS telemetry_history (
      metric_id INTEGER NOT NULL,
      timestamp INTEGER NOT NULL,
      value REAL,
      str_value TEXT,
      ingest_time INTEGER NOT NULL,
      PRIMARY KEY (metric_id, timestamp) ON CONFLICT REPLACE,
      FOREIGN KEY (metric_id) REFERENCES metric_dictionary (id)
  ) WITHOUT ROWID;

  CREATE INDEX IF NOT EXISTS idx_telemetry_history 
  ON telemetry_history (metric_id, timestamp ASC);
  ```
- **Post-Commit In-Memory Cache (`P3-01` — `dtnpm-mod-senml/src/storage.rs`):** Maintains a `HashMap<String, CachedMetric>` storing `(id, custom_label, unit)` in RAM (rather than only `metric_id`), eliminating per-record `SELECT` queries on cache hits during high-throughput bursts. Both `sync_initial_config` and `insert_records` stage cache updates locally and merge them into the shared cache **only after `tx.commit()?` succeeds**, preventing stale or phantom cache entries on transaction rollback.

### 3. REST & SSE Endpoints under `/api/senml/v1/*`
Originally drafted under `/api/v1/senml/*`; in the modular `WebModule` architecture (`SenmlModule::id() == "senml"`, `dtnpm-mod-senml/src/routes.rs`, mounted per [`dtnpm-web-core` ADR 0001](https://github.com/DTN-Postmaster/dtnpm-web-core/blob/main/adr/0001-axum-web-gateway-and-webmodule-plugin.md)):
- **`GET /api/senml/v1/metrics`:** Lists all known metrics with dictionary metadata.
- **`GET /api/senml/v1/metrics/latest`:** Returns the latest measurement point for metrics, with optional filtering (`?id=...`, `?ids=...`, `?dashboard_only=true`).
- **`GET /api/senml/v1/history`:** Open MCT compatible time-range extraction (`?id=...&start=...&end=...`) returning `{ "utc": ..., "value": ... }` sorted chronologically (`ASC`).
- **`GET /api/senml/v1/stream`:** Server-Sent Events stream emitting `event: telemetry` with `{"id": "...", "utc": ..., "value": ..., "unit": "...", "label": "..."}`.
- **Dashboard Management:**
  - `GET /api/senml/v1/dashboard/cards`: Returns all cards configured for the active dashboard.
  - `POST /api/senml/v1/dashboard/cards`: Adds a metric to the active dashboard.
  - `PUT /api/senml/v1/dashboard/cards/{id}`: Updates custom alias/label or display order.
  - `DELETE /api/senml/v1/dashboard/cards/{id}`: Removes a card from the dashboard (setting `is_visible = 0` without destroying historical telemetry data).
  - `DELETE /api/senml/v1/dashboard/cards`: Clears all cards from the dashboard.

### 4. Configuration & Dynamic Synchronization
- Declared in the station YAML/TOML configuration file under the `senml:` block:
  ```yaml
  senml:
    metrics:
      - name: "urn:dtn:node1:power/bus_voltage"
        label: "Bus Voltage"
      - name: "urn:dtn:node1:temp/ambient"
        label: "Ambient Temperature"
  ```
- Loaded on daemon startup to initialize visible dashboard cards and aliases.
- Auto-discovered metrics from received bundles are persisted in `telemetry_history` and `metric_dictionary` with `is_visible = 0`.
- Operators can add discovered metrics to the dashboard or edit labels/order from the web interface, with changes synchronized atomically back to the station YAML (`yaml_serde`) or TOML (`toml`) config file.

### 5. Frontend SenML Dashboard Tab (`dtnpm-mod-senml/ui/src/SenmlView.tsx`)
- Added to the main and mobile bottom navigation bars directly after `Files` (`Navbar.tsx`).
- Displays an ordered grid/list of cards matching `SENML_LAST`:
  - Custom label (or full metric name) with inline edit control.
  - Formatted measurement value with unit badge.
  - Relative time elapsed and absolute UTC timestamp tooltip.
  - Up/Down reordering arrows and remove button.
- Top action bar featuring "+ Add Card" (modal with discovered metric selection) and "Clear All".
- Reactive live value updates connected to the `/api/senml/v1/stream` SSE telemetry stream.

## Consequences

### Positive
- Full feature parity with `dtn-android-messenger`'s `SENML_LAST` screen.
- First-class support for NASA Open MCT telemetry dashboards without external proxies.
- Zero data loss for auto-discovered metrics while keeping the operator dashboard clean and intentional.
- Delay-tolerant timestamp accuracy anchored to bundle creation time.
- Unified SQLite administration via shared `internal_services/services.db` with WAL mode, `PRAGMA foreign_keys = ON` (`P1-02`), transactional writes, and rollback-safe post-commit `(id, custom_label, unit)` caching (`P3-01`).

### Negative
- Managing both CBOR and JSON deserialization in Rust requires `ciborium` alongside `serde_json` in `dtnpm-mod-senml`.
