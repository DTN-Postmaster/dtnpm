# ADR 4: Design and Strategy for `dtnquery` Utility

## Status
Accepted (Amended by [ADR 22](0022-security-hardening-and-cra-compliance.md) / P2-08)

> [!IMPORTANT]
> **Amended by [ADR 22](0022-security-hardening-and-cra-compliance.md) / P2-08**:
> - **SHA-256 Digest**: `dtnquery bundles --digest` hashes sorted bundle ID keys using **SHA-256** (`sha2::Sha256`), replacing legacy SHA-1 ([ADR 22](0022-security-hardening-and-cra-compliance.md)).
> - **Hardy JSON `StoredBundle` Schema**: Offline SQLite (`bundles` table) and PostgreSQL (`bundles JOIN metadata`) queries deserialize Hardy's JSON-encoded `hardy_bpa::bundle::StoredBundle` and `hardy_bpv7::bundle::Id` records (`serde_json::from_slice` / `Bpv7Id::from_key`) with SQL `LIKE` pushdown for `--addr` and `--limit`, rather than parsing raw CBOR via `ParsedBundle::parse_with_keys`.
> - **JSON Array Output**: `bundles` and `bundles --verbose` emit pretty-printed JSON arrays (`serde_json::to_string_pretty`) of bundle IDs or `"source destination creation_time_milliseconds size"` strings, matching `store`.
> - **Removal of Missing `TICKETS-FOR-HARDY.md` Reference**: The originally proposed `TICKETS-FOR-HARDY.md` document was never created; its dead reference has been removed from `src/bin/dtnquery.rs`, where `eids` and `peers` now state factually that upstream Hardy BPA does not yet expose gRPC query RPCs for dynamic in-memory endpoint/peer tables.

## Context
We need to implement `dtnquery`, a command-line inspection utility for the Hardy BPA that mirrors the behavior and subcommands of the `dtn7-rs` `dtnquery` tool. 

The subcommands of `dtnquery` are:
1. `nodeid` - Displays the local node identifier.
2. `eids` - Lists registered endpoint IDs.
3. `peers` - Lists known network peers.
4. `bundles` - Lists bundles currently held by the node.
5. `store` - Lists bundle status in store.
6. `info` - General daemon information.

Unlike `dtn7-rs`, which exposes a REST API to query all runtime daemon state, the Hardy BPA only exposes dynamic bidirectional gRPC stream interfaces (for services, applications, CLAs, and routing agents). No query APIs currently exist for in-memory states like registered endpoints or peer discovery.

## Decision
We will implement `dtnquery` using a hybrid approach combining configuration parsing, offline database access, and gRPC placeholders:

1. **Configuration Resolution**: `dtnquery` will load the Hardy / `dtnpm` daemon config (resolving from `--config`, `HARDY_BPA_SERVER_CONFIG_FILE`, `DTNPM_CONFIG`, `HamConfig::find_config`, or `/etc/hardy/bpa`) using the `config` crate. It will support TOML, YAML, and JSON configuration formats, including both Hardy `node-ids`/`storage.metadata` and `dtnpm` `node-id`/`callsign`/`storage.data-dir`/`storage.sqlite-path`/`storage.in-memory`.
2. **Offline Commands**:
   - `nodeid`: Read directly from the parsed configuration file (`node-id`, `node-ids`, or derived from `callsign`).
   - `bundles` & `store`: Locate the storage metadata type (`storage.metadata.type` or `dtnpm` `storage` settings) from the configuration:
     - For `sqlite`: Resolve the SQLite file path (`db-dir` and `db-name`, or `dtnpm` `data-dir`/`sqlite-path`), open it via `rusqlite` (aligned with Hardy's `sqlite-storage` backend), and query the `bundles` table (`bundle_id`, `bundle`, `status_code`) with SQL `LIKE` pushdown for `--addr` and `--limit`.
     - For `postgres`: Parse the connection string (`database-url`) and connect via `sqlx` (aligned with Hardy's `postgres-storage` backend) to query `bundles JOIN metadata`.
     - *Note*: While both storage backends are supported, only the SQLite backend will be tested and verified locally due to environment constraints.
   - `bundles` formatting *(Amended by [ADR 22](0022-security-hardening-and-cra-compliance.md) / P2-08)*: Deserialize Hardy's JSON-encoded `hardy_bpv7::bundle::Id` and `hardy_bpa::bundle::StoredBundle` metadata from the database (`serde_json::from_slice`, converting via `stored.into_bundle(...)`), rather than the originally drafted raw CBOR `ParsedBundle::parse_with_keys`.
     - Default output prints a pretty-printed JSON array of bundle ID keys; `--verbose` prints a pretty-printed JSON array of `"source destination creation_time_milliseconds size"` strings.
     - Filter by `--addr` checks if either source or destination EID contains the filter pattern (accelerated by SQL `LIKE` pushdown).
     - `--digest` sorts the bundle ID keys and hashes them sequentially using **SHA-256** (`sha2::Sha256`, replacing legacy `Sha1` per [ADR 22](0022-security-hardening-and-cra-compliance.md)).
   - `store` formatting: We will map Hardy's `status_code` values (0 = New, 1 = Waiting, 2 = ForwardPending, 3 = AduFragment, 4 = Dispatching, 5 = WaitingForService) to readable status constraints, and print them as a JSON list of formatted strings `"id {constraints}"` to mirror `dtn7-rs`'s `bundles_status()` output.
   - `info`: Print a JSON object mirroring DTN7 `/status/info` containing stats (`incoming`, `dups`, `outgoing`, `delivered`, `broken`). The stats will be calculated from the database status counts:
     - `incoming` will count New (0), Waiting (1), and WaitingForService (5) bundles.
     - `outgoing` will count ForwardPending (2) and Dispatching (4) bundles.
     - `dups`, `delivered`, and `broken` will default to `0` (since Hardy does not track historical metrics in the database).
3. **Dynamic In-Memory Commands** (`eids` & `peers`):
   - These subcommands will be implemented in the CLI to preserve API compatibility.
   - However, since this data is kept purely in memory by the running BPA server and upstream Hardy BPA does not yet expose gRPC query RPCs for registered EIDs or active peers, these commands output a clear, factual notice stating that the information is not available.
4. **Proposed Hardy Enhancements** *(Amended — P2-08)*:
   - *(Originally proposed a `TICKETS-FOR-HARDY.md` tracker file; that file was never created, and its dead reference was removed from `src/bin/dtnquery.rs` in P2-08. Future upstream Hardy gRPC query RPCs will be tracked directly in upstream issues.)*

## Consequences
- `dtnquery` can run offline (independent of the daemon process) to inspect stored bundles, configuration, and store state using Hardy's JSON `StoredBundle` schema and JSON array output.
- Preserves the CLI contract of the `dtn7-rs` `dtnquery` utility while upgrading `--digest` to SHA-256 ([ADR 22](0022-security-hardening-and-cra-compliance.md)).
- `eids` and `peers` report missing upstream Hardy gRPC query RPCs factually without referencing nonexistent documentation files.
