# ADR 7: BPSec Security Integration and Service API Migration

## Status
Accepted (Amended — P2-04 Hardy-only BPSec algorithm support & `hardy_bpv7::parse::parse` verification)

> [!IMPORTANT]
> **Amended (P2-04 Alignment)**:
> - **Supported BPSec Algorithms**: DTN Postmaster currently supports only the BPSec algorithms supported by upstream Hardy (`hardy-bpv7`) — specifically RFC 9172 / RFC 9173 symmetric **HMAC-SHA256 BIB** (`HMAC_SHA2` Context ID 1, `HS256`). Other BPSec algorithms — including asymmetric BIB (e.g., Ed25519) and BCB confidentiality (e.g., X25519 + AES-256-GCM) — are not yet supported.
> - **Verification Implementation**: CLI BPSec signing and verification moved into `dtnpm-core/src/cli_security.rs` (re-exported as `dtnpm::cli_security`, with shared CLI policy enforcement via `verify_cli_bundle_with_writer` / `verify_cli_bundle` in `dtnpm/src/lib.rs`). Rather than the earlier `CheckedBundle::parse` + `CapturingKeySource` sketch below, `dtnpm-core/src/cli_security.rs` parses raw bundles directly via `hardy_bpv7::parse::parse`, resolves keys from `parsed.bibs` via each BIB operation's `ops.source()`, verifies via `hardy_bpv7::checks::verify_all_bibs` and `hardy_bpv7::checks::begin_payload_verification`, and returns `VerifyResult::Invalid` on malformed or non-canonical CBOR.
> - **Cross-References**: See [`dtnpm-core` ADR 0003](https://github.com/DTN-Postmaster/dtnpm-core/blob/main/adr/0003-bpsec-ed25519-and-x25519-aes256gcm.md) for the shared `dtnpm-core` BPSec architecture and [ADR 20](0020-bpsec-bib-authentication-and-keystore.md) for the station/WebUI `DirectionalKeyStore` and fail-closed `VerifyPolicy::Strict` reconciliation.

## Context
The `dtn-hdy-utils` utilities initially used the high-level `Application` trait from `hardy-bpa` for receiving bundles. This API provides decoded payload ADUs (Application Data Units) — the raw bundle bytes are fully processed by the BPA before delivery. As a consequence, it was impossible to access and verify BPSec Block Integrity Block (BIB) signatures on received bundles at the application level.

To support authenticated DTN communication (required for ham radio and similar constrained environments), we needed:
1. Cryptographic authentication of incoming bundles using BPSec BIB (RFC 9172).
2. A configurable verification policy (`strict`, `warn`, `ignore`) so operators can choose the enforcement level.
3. Optional signing of outgoing bundles using a symmetric key.

Additionally, the original implementation had explored both HMAC-SHA256 and Ed25519 asymmetric signatures. RFC 9172/9173 does not yet standardize an asymmetric BPSec context, and the `hardy-bpv7` crate does not implement one. Ed25519 support was therefore removed to avoid non-standard behavior.

## Decision

### 1. Migrate all receiving utilities to the low-level `BpaService` trait

`dtnprint`, `dtntrigger`, and `dtnping` were migrated from `register_application` (Application trait) to `register_service` (low-level `BpaService` trait). This provides `on_receive` with the raw CBOR wire bundle bytes (`Bytes`) rather than just the decoded payload, enabling:
- Full BPSec BIB block detection and verification via `hardy_bpv7::parse::parse`, `verify_all_bibs`, and `begin_payload_verification` in `dtnpm-core/src/cli_security.rs` *(originally prototyped with `CheckedBundle::parse`)*.
- Access to the security source EID embedded in the BIB (`parsed.bibs` / `ops.source()`).
- Payload extraction directly from the parsed Payload block (block number 1).

### 2. Support HMAC-SHA256 only (RFC 9172 / RFC 9173 BIB-HMAC-SHA2)

DTN Postmaster currently supports only the BPSec algorithms supported by upstream Hardy (`hardy-bpv7`) — specifically RFC 9172 / RFC 9173 symmetric **HMAC-SHA256 BIB** (`HMAC_SHA2` security context, Context ID 1, `HS256` key algorithm) for signing and verification. Asymmetric BIB (e.g., Ed25519) and BCB confidentiality (e.g., X25519 + AES-256-GCM) are not yet supported and remain excluded pending upstream RFC standardization and `hardy-bpv7` implementation.

### 3. TOML-based keystore with EID pattern matching

Key material is stored in a TOML file at `~/.config/dtn/keystore.toml` (or a custom path via `--keystore`). Each entry maps an EID pattern (supporting `*` suffix wildcards) to key bytes. This allows flexible multi-node key management without per-bundle key lookup configuration.

```toml
[[keys]]
eid = "dtn://node1/*"
key = "my-secret-key"

[[keys]]
eid = "dtn://trusted-relay/*"
key_file = "/etc/dtn/relay.key"
```

### 4. BPSec security source EID resolution via `hardy_bpv7::parse::parse` *(Amended — P2-04)*

> **Amended (P2-04):** The original design prototyped a `CapturingKeySource` wrapper (`Arc<Mutex<Option<Eid>>>`) around `CheckedBundle::parse`. In the current `dtnpm-core/src/cli_security.rs` implementation, `verify_bundle` parses raw bytes directly with `hardy_bpv7::parse::parse`, iterates over `parsed.bibs.values()` to read each BIB block's security source EID directly via `ops.source()`, resolves candidate keys from `KeyStore`, and verifies via `hardy_bpv7::checks::verify_all_bibs` and `hardy_bpv7::checks::begin_payload_verification`. Non-canonical or malformed CBOR parse errors fail closed as `VerifyResult::Invalid` (never downgraded to `Unsigned`).

### 5. Three-mode verification policy

All receiving utilities expose a `--verify-policy` argument with three modes (evaluated centrally via `dtnpm::verify_cli_bundle_with_writer` / `verify_cli_bundle`):
- `strict`: Fail-closed `VerifyResult::Valid`-only enforcement; bundles that are unsigned, have an invalid signature, have an unknown security source key, or fail canonical CBOR parsing are rejected and dropped (emitting a `WARNING:` line to `stderr`).
- `warn` (default): Warnings are unconditionally emitted to `stderr` for unsigned, invalid, missing-key, or malformed bundles, while the bundle payload is still processed.
- `ignore`: No BPSec verification is performed.

### 6. Outgoing signing for `dtnsend` and `dtnping`

`dtnsend` and `dtnping` support optional BPSec BIB signing of outgoing bundles via `--sign-key` / `--sign-key-file` arguments. The bundle is built locally using `hardy_bpv7::builder::Builder`, then signed using `dtnpm_core::cli_security::sign_bundle` / `maybe_sign_bundle` *(formerly `dtn_hdy_utils::security::sign_bundle`)* before being dispatched. An optional `--security-source` EID can be specified to override the default (bundle source EID).

### 7. `SignAlg` enum retained as forward-compatibility placeholder

Although only `HmacSha256` is currently supported, the `SignAlg` enum in `dtnpm-core/src/cli_security.rs` *(formerly `security.rs`)* is retained in the keystore configuration to allow future extension when new BPSec contexts are standardized and supported by upstream `hardy-bpv7`, without requiring a breaking change to keystore file formats.

## Consequences
- **Security**: All DTN bundles passing through `dtnprint`, `dtntrigger`, `dtnping`, `dtnfiles`, `dtnforward`, and `dtnbib` can be cryptographically authenticated end-to-end using RFC 9172 / RFC 9173 HMAC-SHA256 BIB.
- **Compatibility**: The `warn` default policy ensures backwards compatibility with legacy unsigned deployments while emitting unconditional warnings on `stderr`.
- **Correctness**: Direct inspection of `parsed.bibs` and `ops.source()` in `dtnpm-core/src/cli_security.rs` (superseding the earlier `CapturingKeySource` sketch) accurately resolves the security source EID even when it differs from the bundle source EID, and fails closed on non-canonical or malformed CBOR.
- **Maintainability**: CLI security logic is centralized in `dtnpm-core/src/cli_security.rs` (re-exported via `dtnpm::cli_security`), complementing the station/WebUI `DirectionalKeyStore` in `dtnpm-core/src/security/keystore.rs` (see [`dtnpm-core` ADR 0003](https://github.com/DTN-Postmaster/dtnpm-core/blob/main/adr/0003-bpsec-ed25519-and-x25519-aes256gcm.md) and [ADR 20](0020-bpsec-bib-authentication-and-keystore.md)).
- **Scope limitation**: DTN Postmaster currently supports only the BPSec algorithms supported by upstream Hardy (`hardy-bpv7`, RFC 9172/9173 HMAC-SHA256 BIB). Asymmetric BIB (e.g., Ed25519) and BCB confidentiality (e.g., X25519 + AES-256-GCM) are not yet supported; providing authentication without bundle encryption is also consistent with ham radio regulatory constraints that forbid encryption.
