# ADR 25: Atlas Composite Neighbor Directory, Mercury Monitor Integration, and `dtnatlas` CLI

## Status
Accepted

## Context
Amateur radio DTN operators need a unified, HF-bandwidth-efficient way to inspect:
- Which stations have been heard recently across heterogeneous CLAs (Mercury `MONITOR ON` beacons/calls/CQ, active CSCL/LTP/HQFBP sessions, TCPCLv4 peers, and future RADIANT beacons).
- Which APRS/ANSRVR aliases, groups, scheduled contacts, and routes a local or remote node exposes.

At the same time, Hardy's RIB (`hardy-bpa`) and `hardy-tvr` remain the single source of truth for forwarding and contact plans; duplicating them in a separate routing table would cause drift.

## Decision
1. **Composite `AtlasDirectory` (`dtnpm-core::atlas`)**:
   - Composes read-only views from `HeardStore` (persistent SQLite with bounded LRU eviction and TTL pruning), `ClaManager` (aliases, schedules, `advertise` flag), `RouteManager`, and `AtlasRoutingProvider` (implemented by `RegoAtlasProvider` in `dtnpm-mod-rego-routing` to avoid crate cycles).
   - Enforces privacy exclusions (`advertise: false`, `exclude_heard`, `exclude_contacts`, `exclude_groups`) on all remote wire queries (`apply_exclusions = true`).
2. **Dual Wire Protocol (Text & Compact CBOR, Never JSON)**:
   - `DtnpmAtlasService` (`dtn://node/atlas`) replies in the exact same wire format as the request (`Text` or RFC 8949 integer-keyed `CBOR`), bounded by `max_reply_bytes` and `MAX_ATLAS_BUNDLE_BYTES`.
   - Enforces BPSec `DirectionalKeyStore` verification (fail-closed on `AuthStatus::Invalid` and outbound signing errors), node-level EID + global amplification rate limiting, and APRS/TREB reverse-path traceback replies.
3. **All-CLA Heard Wiring & Rego `input.heard`**:
   - `dtnpm-cla-mercury-arq` enables `MONITOR ON` (configurable via `monitor-beacons`, gracefully ignoring `WRONG` on Mercury `< 1.9.23`), validates untrusted RF fields, and publishes `MercuryHeardEvent`s.
   - `dtnpm-mod-rego-routing` exposes cached `input.heard` to `dtn.routing` (`routes`, `decide`) and `dtn.egress`.
4. **WebUI & CLI**:
   - `dtnpm-web-core` exposes `/api/v1/atlas`, `/api/v1/atlas/heard/{cla}/{callsign}`, and `/api/v1/atlas/query` (with RBAC/PBAC, concurrency semaphore, and RAII `UnregisterGuard`), plus `AtlasView` and an editable `<datalist>` Target Peer dropdown in `ClaLiveCockpit`.
   - `dtnatlas` CLI supports `--local` and remote CBOR/Text queries with `--token-file` and `--socket` support.

## Consequences
- Operators gain full visibility into RF neighbor activity and remote node capabilities without duplicating Hardy's RIB.
- All untrusted RF and DTN inputs are bounded, validated, and sanitized before persistence, Rego evaluation, or terminal/WebUI display.
