//! `dtnpm`: DTN Postmaster modular assembler crate.
//!
//! Assembles `dtnpm-core`, optional convergence layers (`dtnpm-cla-*`),
//! optional `dtnpm-web-core`, and optional fullstack application modules (`dtnpm-mod-*`)
//! into cohesive deployment profiles (`desktop`, `amsat`, `node-headless`, `webui-remote`, `minimal`).

pub use dtnpm_core::{
    BpaClient, ExposeSecret, GrpcBpaClient, LocalBpaClient, MockBpa, NoopSenderCla, SecretBox,
    SecretString, ServiceTracker, basket, bounded, bundle_inspector, cla_manager, cli_security,
    config, coordinator, internal_storage, log_buffer, normalize_eid, pacing, resolve_grpc_port,
    routing, secure_fs, security,
};

pub use config::HamConfig;
pub use internal_storage::InternalStorage;
pub use log_buffer::{LogBuffer, LogBufferLayer, LogEntry};
pub use routing::RouteManager;

#[cfg(feature = "web-core")]
pub use dtnpm_web_core as web;

#[cfg(feature = "mod-chat")]
pub use dtnpm_mod_chat::{self as mod_chat, ChatManager, ChatModule, ChatService};

#[cfg(feature = "mod-files")]
pub use dtnpm_mod_files::{self as mod_files, FileBundleRecord, FilesModule, FilesService};

#[cfg(feature = "mod-rego-routing")]
pub use dtnpm_mod_rego_routing::{
    self as mod_rego_routing, RegoRoutingAgent, RegoRoutingConfig, RegoRoutingEngine,
    RegoRoutingModule,
};
#[cfg(feature = "mod-senml")]
pub use dtnpm_mod_senml::{
    self as mod_senml, SenmlManager, SenmlModule, SenmlService, SenmlStorage,
};

#[cfg(feature = "node")]
pub mod atlas_service;
#[cfg(feature = "node")]
pub mod cla_runtime;
#[cfg(feature = "node")]
pub mod echo;
#[cfg(feature = "cla-file")]
pub mod file_cla;
#[cfg(feature = "node")]
pub mod server;
#[cfg(feature = "node")]
pub use server::HamServer;

pub mod wizard;
pub use wizard::{run_interactive_wizard, run_wizard};

/// Default maximum size (in bytes) permitted when validating CLI key or keystore files.
pub const MAX_CLI_SECRET_FILE_BYTES: u64 = 64 * 1024;

/// Resolves an optional gRPC/WebUI bearer token from `--token-file` or an inline CLI/env value.
///
/// Delegates to [`dtnpm_core::secure_fs::resolve_cli_token`] with
/// [`dtnpm_core::secure_fs::DEFAULT_MAX_TOKEN_FILE_BYTES`], preferring `--token-file`,
/// rejecting symlinks, FIFOs, oversized, and empty files, warning on overly permissive Unix
/// modes (`mode & 0o077 != 0`), and returning a [`SecretString`] that redacts `Debug` output
/// and zeroizes memory on drop.
pub fn resolve_bearer_token(
    token: Option<SecretString>,
    token_file: Option<&std::path::Path>,
) -> anyhow::Result<Option<SecretString>> {
    dtnpm_core::secure_fs::resolve_cli_token(
        token,
        token_file,
        dtnpm_core::secure_fs::DEFAULT_MAX_TOKEN_FILE_BYTES,
    )
}

/// Validates a sensitive CLI file (keystore or signing/verification key) without following
/// symlinks or blocking on FIFOs, warns if Unix file permissions are overly permissive, and
/// enforces an upper bound on file size.
pub fn validate_secret_file(
    path: &std::path::Path,
    label: &str,
    max_bytes: u64,
) -> anyhow::Result<()> {
    let file = dtnpm_core::secure_fs::open_regular_nofollow(path)
        .map_err(|e| anyhow::anyhow!("Failed to open {label} '{}': {e}", path.display()))?;
    dtnpm_core::secure_fs::warn_if_permissive_mode(path, label);
    let meta = file.metadata().map_err(|e| {
        anyhow::anyhow!(
            "Failed to inspect metadata for {label} '{}': {e}",
            path.display()
        )
    })?;
    if meta.len() > max_bytes {
        anyhow::bail!(
            "{label} '{}' exceeds maximum allowed size of {max_bytes} bytes",
            path.display()
        );
    }
    Ok(())
}

fn is_missing_keystore_open_error(err: &anyhow::Error) -> bool {
    err.to_string().starts_with("Failed to open Keystore file")
        && err.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
        })
}

/// Loads a CLI BPSec [`KeyStore`](crate::cli_security::KeyStore) from `path_opt` or the default
/// `~/.config/dtn/keystore.toml` location, delegating atomically to
/// [`KeyStore::load_file`](crate::cli_security::KeyStore::load_file) (which uses
/// `open_regular_nofollow` to prevent TOCTOU races, reject symlinks/FIFOs, and enforce size bounds).
pub fn load_cli_keystore(
    path_opt: Option<&std::path::Path>,
) -> anyhow::Result<crate::cli_security::KeyStore> {
    if let Some(path) = path_opt {
        crate::cli_security::KeyStore::load_file(path)
    } else if let Some(default_path) = crate::cli_security::default_keystore_path() {
        match crate::cli_security::KeyStore::load_file(&default_path) {
            Ok(store) => Ok(store),
            Err(err) if is_missing_keystore_open_error(&err) => {
                Ok(crate::cli_security::KeyStore::empty())
            }
            Err(err) => Err(err),
        }
    } else {
        Ok(crate::cli_security::KeyStore::empty())
    }
}

/// Loads BPSec key material from an inline [`SecretString`] or a key file path,
/// delegating atomically to [`crate::cli_security::load_key`] (`open_regular_nofollow`).
pub fn load_cli_key(
    key: Option<&SecretString>,
    key_file: Option<&std::path::Path>,
    label: &str,
) -> anyhow::Result<crate::cli_security::KeyMaterial> {
    let file_str = if let Some(path) = key_file {
        let s = path.to_str().ok_or_else(|| {
            anyhow::anyhow!("{label} path '{}' is not valid UTF-8", path.display())
        })?;
        Some(s)
    } else {
        if key.is_some() {
            tracing::warn!(
                "{label} supplied inline on the command line; prefer a 0600 key file to avoid exposing key material in process listings"
            );
        }
        None
    };
    crate::cli_security::load_key(key.map(ExposeSecret::expose_secret), file_str)
}

/// Signs a bundle if inline or file-based BPSec key material is supplied.
pub fn maybe_sign_cli_bundle(
    bundle: hardy_bpv7::bundle::Bundle,
    binbundle: Vec<u8>,
    sign_key: Option<&SecretString>,
    sign_key_file: Option<&std::path::Path>,
    security_source: Option<&str>,
    verbose: bool,
) -> anyhow::Result<(hardy_bpv7::bundle::Bundle, Vec<u8>)> {
    if sign_key.is_some() || sign_key_file.is_some() {
        let key_mat = load_cli_key(sign_key, sign_key_file, "Signing key file")?;
        let sec_source = if let Some(sec_str) = security_source {
            Some(
                crate::normalize_eid(sec_str)
                    .parse::<hardy_bpv7::eid::Eid>()
                    .map_err(|e| anyhow::anyhow!("Invalid security source EID: {e}"))?,
            )
        } else {
            None
        };
        if verbose {
            eprintln!("Signing bundle with HMAC-SHA256...");
        }
        crate::cli_security::sign_bundle(&binbundle, &key_mat, sec_source)
    } else {
        Ok((bundle, binbundle))
    }
}

/// Outcome of applying a CLI [`VerifyPolicy`](crate::cli_security::VerifyPolicy) to an incoming bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliVerifyOutcome {
    /// Bundle is accepted for further processing (`Ignore`, `Warn` for `Unsigned`/missing-key, or verified `Valid`).
    Accept {
        /// `true` iff BPSec verification ran and succeeded (`VerifyResult::Valid`).
        signature_valid: bool,
    },
    /// Bundle must be dropped (cryptographically invalid signature under `Warn`/`Strict`, or unverified under `Strict`).
    Drop,
}

fn is_pure_missing_key(
    data: &[u8],
    keystore: &crate::cli_security::KeyStore,
    reason: &str,
) -> bool {
    if !reason.starts_with("Missing key") {
        return false;
    }
    let Ok(parsed) = hardy_bpv7::parse::parse(bytes::Bytes::copy_from_slice(data)) else {
        return false;
    };
    let mut has_payload_bib = false;
    for ops in parsed.bibs.values() {
        if ops.operations().contains_key(&1) {
            has_payload_bib = true;
            if !keystore.find_keys(ops.source()).is_empty() {
                return false;
            }
        }
    }
    has_payload_bib
}

fn evaluate_cli_verify(
    data: &[u8],
    source: &hardy_bpv7::eid::Eid,
    keystore: &crate::cli_security::KeyStore,
    policy: crate::cli_security::VerifyPolicy,
    verbose: bool,
) -> (CliVerifyOutcome, Option<String>) {
    use crate::cli_security::{VerifyPolicy, VerifyResult, verify_bundle};

    if policy == VerifyPolicy::Ignore {
        return (
            CliVerifyOutcome::Accept {
                signature_valid: false,
            },
            None,
        );
    }

    match (policy, verify_bundle(data, keystore)) {
        (_, VerifyResult::Valid) => (
            CliVerifyOutcome::Accept {
                signature_valid: true,
            },
            verbose.then(|| format!("Signature verified successfully for source {source}\n")),
        ),
        (VerifyPolicy::Strict, VerifyResult::Invalid(reason)) => (
            CliVerifyOutcome::Drop,
            Some(format!(
                "WARNING: Signature verification failed for {source}: {reason}\nBundle dropped due to strict verification policy.\n"
            )),
        ),
        (VerifyPolicy::Warn, VerifyResult::Invalid(reason)) => {
            if is_pure_missing_key(data, keystore, &reason) {
                (
                    CliVerifyOutcome::Accept {
                        signature_valid: false,
                    },
                    Some(format!(
                        "WARNING: Signature verification failed for {source}: {reason}\n"
                    )),
                )
            } else {
                (
                    CliVerifyOutcome::Drop,
                    Some(format!(
                        "WARNING: Signature verification failed for {source}: {reason}\nBundle dropped due to invalid signature.\n"
                    )),
                )
            }
        }
        (VerifyPolicy::Strict, VerifyResult::Unsigned) => (
            CliVerifyOutcome::Drop,
            Some(format!(
                "WARNING: Unsigned bundle received from {source}. Dropped due to strict verification policy.\n"
            )),
        ),
        (VerifyPolicy::Warn, VerifyResult::Unsigned) => (
            CliVerifyOutcome::Accept {
                signature_valid: false,
            },
            Some(format!("WARNING: Unsigned bundle received from {source}\n")),
        ),
        (VerifyPolicy::Ignore, _) => (
            CliVerifyOutcome::Accept {
                signature_valid: false,
            },
            None,
        ),
    }
}

/// Evaluates an incoming bundle against `policy` and `keystore`, writing any
/// verification warnings/diagnostics to `err_out` (typically `std::io::stderr()`).
///
/// Policy semantics (ADR 0007):
/// - [`VerifyPolicy::Ignore`](crate::cli_security::VerifyPolicy::Ignore): skips verification and emits no output.
/// - [`VerifyPolicy::Warn`](crate::cli_security::VerifyPolicy::Warn): unconditionally emits a `WARNING:` line
///   for `Unsigned` and missing-key bundles (accepting them), and fails closed by dropping bundles whose
///   signature is cryptographically invalid, malformed, or mismatched.
/// - [`VerifyPolicy::Strict`](crate::cli_security::VerifyPolicy::Strict): fails closed by dropping `Unsigned`
///   and `Invalid` bundles (emitting a `WARNING:` line), accepting only `VerifyResult::Valid`.
pub fn verify_cli_bundle_with_writer(
    data: &[u8],
    source: &hardy_bpv7::eid::Eid,
    keystore: &crate::cli_security::KeyStore,
    policy: crate::cli_security::VerifyPolicy,
    verbose: bool,
    err_out: &mut impl std::io::Write,
) -> CliVerifyOutcome {
    let (outcome, message) = evaluate_cli_verify(data, source, keystore, policy, verbose);
    if let Some(msg) = message {
        let _ = err_out.write_all(msg.as_bytes());
    }
    outcome
}

/// Convenience wrapper around [`verify_cli_bundle_with_writer`] writing to `stderr`.
pub fn verify_cli_bundle(
    data: &[u8],
    source: &hardy_bpv7::eid::Eid,
    keystore: &crate::cli_security::KeyStore,
    policy: crate::cli_security::VerifyPolicy,
    verbose: bool,
) -> CliVerifyOutcome {
    verify_cli_bundle_with_writer(
        data,
        source,
        keystore,
        policy,
        verbose,
        &mut std::io::stderr(),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        CliVerifyOutcome, ExposeSecret, MAX_CLI_SECRET_FILE_BYTES, SecretString, load_cli_key,
        load_cli_keystore, resolve_bearer_token, validate_secret_file,
        verify_cli_bundle_with_writer,
    };
    use crate::cli_security::{KeyStore, VerifyPolicy, load_key, sign_bundle};
    use hardy_bpv7::builder::Builder;
    use hardy_bpv7::creation_timestamp::CreationTimestamp;
    use hardy_bpv7::eid::Eid;
    use std::time::Duration;

    type TestBundleFixture = (Eid, Vec<u8>, Vec<u8>, KeyStore, KeyStore);

    fn build_test_bundles() -> anyhow::Result<TestBundleFixture> {
        let source: Eid = "dtn://node1/service".parse()?;
        let destination: Eid = "dtn://node2/service".parse()?;
        let (_, unsigned_raw) = Builder::new(source.clone(), destination)
            .with_payload(b"hello bpsec".to_vec().into())
            .with_lifetime(Duration::from_secs(3600))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("failed to build test bundle: {e}"))?;

        let secret = "test-bpsec-secret";
        let key_mat = load_key(Some(secret), None)?;
        let (_, signed_raw) = sign_bundle(&unsigned_raw, &key_mat, None)?;

        let mut matching_ks = KeyStore::empty();
        matching_ks.add_key("dtn://node1/*", secret.as_bytes());

        let mut wrong_ks = KeyStore::empty();
        wrong_ks.add_key("dtn://node1/*", b"wrong-secret");

        Ok((
            source,
            unsigned_raw.into_vec(),
            signed_raw,
            matching_ks,
            wrong_ks,
        ))
    }

    #[test]
    fn test_resolve_bearer_token_prefers_file_and_hardens_secret_io() {
        let dir = tempfile::tempdir().unwrap();
        let tok_path = dir.path().join("token");
        std::fs::write(&tok_path, "  secret-file-token\n").unwrap();

        let from_file = resolve_bearer_token(None, Some(&tok_path))
            .unwrap()
            .expect("file token");
        assert_eq!(from_file.expose_secret(), "secret-file-token");
        let dbg = format!("{from_file:?}");
        assert!(!dbg.contains("secret-file-token"));
        assert!(dbg.contains("REDACTED"));

        // --token-file takes precedence over inline --token per ADR 0007
        let file_wins =
            resolve_bearer_token(Some(SecretString::from("inline-tok")), Some(&tok_path))
                .unwrap()
                .expect("token from file");
        assert_eq!(file_wins.expose_secret(), "secret-file-token");

        // Inline token works when no --token-file is supplied
        let inline_only = resolve_bearer_token(Some(SecretString::from("  inline-tok \n")), None)
            .unwrap()
            .expect("inline token");
        assert_eq!(inline_only.expose_secret(), "inline-tok");

        // Empty/whitespace token file is rejected
        let empty_path = dir.path().join("empty");
        std::fs::write(&empty_path, "   \n").unwrap();
        assert!(resolve_bearer_token(None, Some(&empty_path)).is_err());

        // Oversized token file (> DEFAULT_MAX_TOKEN_FILE_BYTES) is rejected
        let oversized_path = dir.path().join("oversized");
        let oversized_len =
            usize::try_from(dtnpm_core::secure_fs::DEFAULT_MAX_TOKEN_FILE_BYTES + 1).unwrap();
        std::fs::write(&oversized_path, "x".repeat(oversized_len)).unwrap();
        assert!(resolve_bearer_token(None, Some(&oversized_path)).is_err());

        // Symlinked token file is rejected on Unix
        #[cfg(unix)]
        {
            let link_path = dir.path().join("token-link");
            std::os::unix::fs::symlink(&tok_path, &link_path).unwrap();
            assert!(resolve_bearer_token(None, Some(&link_path)).is_err());
        }
    }

    #[test]
    fn test_validate_secret_file_rejects_dir_oversized_and_symlink() {
        let dir = tempfile::tempdir().unwrap();
        assert!(validate_secret_file(dir.path(), "Key file", MAX_CLI_SECRET_FILE_BYTES).is_err());

        let valid = dir.path().join("valid.key");
        std::fs::write(&valid, b"deadbeef").unwrap();
        assert!(validate_secret_file(&valid, "Key file", 64).is_ok());

        let big = dir.path().join("big.key");
        std::fs::write(&big, vec![b'k'; 65]).unwrap();
        assert!(validate_secret_file(&big, "Key file", 64).is_err());

        #[cfg(unix)]
        {
            let link = dir.path().join("link.key");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            assert!(validate_secret_file(&link, "Key file", 64).is_err());
        }
    }

    #[test]
    fn test_load_cli_keystore_and_key_reject_symlinks_and_load_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("station.key");
        std::fs::write(&key_path, "test-secret-material").unwrap();

        let ks_path = dir.path().join("keystore.toml");
        std::fs::write(
            &ks_path,
            "[[keys]]\neid = \"dtn://alice/*\"\nkey_file = \"station.key\"\n",
        )
        .unwrap();

        let loaded_key = load_cli_key(None, Some(&key_path), "Signing key file").unwrap();
        assert_eq!(loaded_key.raw, b"test-secret-material");

        let loaded_ks = load_cli_keystore(Some(&ks_path)).unwrap();
        let alice: Eid = "dtn://alice/svc".parse().unwrap();
        assert!(!loaded_ks.find_keys(&alice).is_empty());

        // Oversized key file (> 64 KiB) is rejected atomically.
        let oversized_key = dir.path().join("oversized.key");
        std::fs::write(&oversized_key, vec![b'x'; 64 * 1024 + 1]).unwrap();
        assert!(load_cli_key(None, Some(&oversized_key), "Signing key file").is_err());

        #[cfg(unix)]
        {
            let key_link = dir.path().join("key-link.key");
            std::os::unix::fs::symlink(&key_path, &key_link).unwrap();
            assert!(load_cli_key(None, Some(&key_link), "Signing key file").is_err());

            let ks_link = dir.path().join("ks-link.toml");
            std::os::unix::fs::symlink(&ks_path, &ks_link).unwrap();
            assert!(load_cli_keystore(Some(&ks_link)).is_err());
        }
    }

    #[test]
    fn test_cli_verify_warn_unconditionally_warns_for_unsigned_invalid_and_missing_key()
    -> anyhow::Result<()> {
        let (source, unsigned, signed, matching_ks, wrong_ks) = build_test_bundles()?;
        let empty_ks = KeyStore::empty();

        // Unsigned under Warn with verbose = false MUST emit WARNING unconditionally.
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &unsigned,
            &source,
            &matching_ks,
            VerifyPolicy::Warn,
            false,
            &mut buf,
        );
        assert_eq!(
            outcome,
            CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        let msg = String::from_utf8(buf)?;
        assert_eq!(
            msg,
            format!("WARNING: Unsigned bundle received from {source}\n")
        );

        // Unsigned under Warn with verbose = true also emits the same WARNING.
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &unsigned,
            &source,
            &matching_ks,
            VerifyPolicy::Warn,
            true,
            &mut buf,
        );
        assert_eq!(
            outcome,
            CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        assert_eq!(
            String::from_utf8(buf)?,
            format!("WARNING: Unsigned bundle received from {source}\n")
        );

        // Invalid signature (wrong key) under Warn with verbose = false MUST drop fail-closed and warn.
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &signed,
            &source,
            &wrong_ks,
            VerifyPolicy::Warn,
            false,
            &mut buf,
        );
        assert_eq!(outcome, CliVerifyOutcome::Drop);
        let msg = String::from_utf8(buf)?;
        assert!(
            msg.starts_with(&format!(
                "WARNING: Signature verification failed for {source}: "
            )),
            "unexpected invalid warning: {msg}"
        );

        // Missing key (empty keystore) under Warn with verbose = false MUST warn unconditionally.
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &signed,
            &source,
            &empty_ks,
            VerifyPolicy::Warn,
            false,
            &mut buf,
        );
        assert_eq!(
            outcome,
            CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        let msg = String::from_utf8(buf)?;
        assert!(
            msg.contains("WARNING: Signature verification failed") && msg.contains("Missing key"),
            "unexpected missing-key warning: {msg}"
        );

        // Malformed CBOR under Warn with verbose = false MUST drop fail-closed and warn.
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            b"not-valid-cbor",
            &source,
            &matching_ks,
            VerifyPolicy::Warn,
            false,
            &mut buf,
        );
        assert_eq!(outcome, CliVerifyOutcome::Drop);
        let msg = String::from_utf8(buf)?;
        assert!(
            msg.starts_with(&format!(
                "WARNING: Signature verification failed for {source}: "
            )),
            "unexpected malformed warning: {msg}"
        );

        // Security source mismatch under Warn MUST drop fail-closed even if Bob's key is trusted.
        let bob_secret = "bob-secret-key";
        let bob_key_mat = load_key(Some(bob_secret), None)?;
        let bob_eid: Eid = "dtn://bob/svc".parse()?;
        let (_, spoofed_signed) = sign_bundle(&unsigned, &bob_key_mat, Some(bob_eid))?;
        let mut bob_ks = KeyStore::empty();
        bob_ks.add_key("dtn://bob/*", bob_secret.as_bytes());
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &spoofed_signed,
            &source,
            &bob_ks,
            VerifyPolicy::Warn,
            false,
            &mut buf,
        );
        assert_eq!(outcome, CliVerifyOutcome::Drop);
        let msg = String::from_utf8(buf)?;
        assert!(
            msg.contains("WARNING: Signature verification failed"),
            "unexpected mismatch warning: {msg}"
        );

        // Valid signature under Warn with verbose = false is silent; verbose = true logs success.
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &signed,
            &source,
            &matching_ks,
            VerifyPolicy::Warn,
            false,
            &mut buf,
        );
        assert_eq!(
            outcome,
            CliVerifyOutcome::Accept {
                signature_valid: true
            }
        );
        assert!(buf.is_empty());

        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &signed,
            &source,
            &matching_ks,
            VerifyPolicy::Warn,
            true,
            &mut buf,
        );
        assert_eq!(
            outcome,
            CliVerifyOutcome::Accept {
                signature_valid: true
            }
        );
        assert_eq!(
            String::from_utf8(buf)?,
            format!("Signature verified successfully for source {source}\n")
        );

        Ok(())
    }

    #[test]
    fn test_cli_verify_ignore_stays_silent() -> anyhow::Result<()> {
        let (source, unsigned, signed, matching_ks, wrong_ks) = build_test_bundles()?;
        let empty_ks = KeyStore::empty();

        for verbose in [false, true] {
            for (data, ks) in [
                (unsigned.as_slice(), &matching_ks),
                (signed.as_slice(), &wrong_ks),
                (signed.as_slice(), &empty_ks),
                (signed.as_slice(), &matching_ks),
                (b"not-valid-cbor".as_slice(), &empty_ks),
            ] {
                let mut buf = Vec::new();
                let outcome = verify_cli_bundle_with_writer(
                    data,
                    &source,
                    ks,
                    VerifyPolicy::Ignore,
                    verbose,
                    &mut buf,
                );
                assert_eq!(
                    outcome,
                    CliVerifyOutcome::Accept {
                        signature_valid: false
                    }
                );
                assert!(buf.is_empty(), "Ignore policy must remain silent");
            }
        }
        Ok(())
    }

    #[test]
    fn test_cli_verify_strict_fails_closed() -> anyhow::Result<()> {
        let (source, unsigned, signed, matching_ks, wrong_ks) = build_test_bundles()?;
        let empty_ks = KeyStore::empty();

        // Unsigned -> Drop
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &unsigned,
            &source,
            &matching_ks,
            VerifyPolicy::Strict,
            false,
            &mut buf,
        );
        assert_eq!(outcome, CliVerifyOutcome::Drop);
        let msg = String::from_utf8(buf)?;
        assert!(msg.contains(&format!("WARNING: Unsigned bundle received from {source}.")));
        assert!(msg.contains("strict verification policy"));

        // Invalid signature (wrong key) -> Drop
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &signed,
            &source,
            &wrong_ks,
            VerifyPolicy::Strict,
            false,
            &mut buf,
        );
        assert_eq!(outcome, CliVerifyOutcome::Drop);
        let msg = String::from_utf8(buf)?;
        assert!(msg.contains("WARNING: Signature verification failed"));
        assert!(msg.contains("strict verification policy"));

        // Missing key -> Drop
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &signed,
            &source,
            &empty_ks,
            VerifyPolicy::Strict,
            false,
            &mut buf,
        );
        assert_eq!(outcome, CliVerifyOutcome::Drop);
        let msg = String::from_utf8(buf)?;
        assert!(msg.contains("WARNING: Signature verification failed"));
        assert!(msg.contains("Missing key"));

        // Malformed CBOR -> Drop
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            b"not-valid-cbor",
            &source,
            &matching_ks,
            VerifyPolicy::Strict,
            false,
            &mut buf,
        );
        assert_eq!(outcome, CliVerifyOutcome::Drop);
        let msg = String::from_utf8(buf)?;
        assert!(msg.contains("WARNING: Signature verification failed"));
        assert!(msg.contains("strict verification policy"));

        // Valid signature -> Accept (silent when verbose = false, logs when verbose = true)
        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &signed,
            &source,
            &matching_ks,
            VerifyPolicy::Strict,
            false,
            &mut buf,
        );
        assert_eq!(
            outcome,
            CliVerifyOutcome::Accept {
                signature_valid: true
            }
        );
        assert!(buf.is_empty());

        let mut buf = Vec::new();
        let outcome = verify_cli_bundle_with_writer(
            &signed,
            &source,
            &matching_ks,
            VerifyPolicy::Strict,
            true,
            &mut buf,
        );
        assert_eq!(
            outcome,
            CliVerifyOutcome::Accept {
                signature_valid: true
            }
        );
        assert_eq!(
            String::from_utf8(buf)?,
            format!("Signature verified successfully for source {source}\n")
        );

        Ok(())
    }
}
