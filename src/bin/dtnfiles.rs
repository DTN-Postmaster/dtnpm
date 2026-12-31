use clap::Parser;
use dtnpm_core::cli_security::{KeyStore, VerifyPolicy};
use dtnpm_core::{ExposeSecret, SecretString, resolve_grpc_port};
use hardy_bpa::async_trait;
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::services::{Service as BpaService, ServiceSink};
use hardy_bpv7::eid::{Eid, Service};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::OnceCell;

/// A utility to receive BPv7 bundles from a Hardy BPA instance and save them as files in a directory.
#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "Saves incoming BPv7 bundles to a directory with auto-detected file extensions",
    long_about = None
)]
struct Args {
    /// Local gRPC port of Hardy BPA (default = 50051)
    #[arg(short, long)]
    port: Option<u16>,

    /// Use IPv6 for connecting to Hardy
    #[arg(short = '6', long)]
    ipv6: bool,

    /// Verbose output
    #[arg(short, long)]
    verbose: bool,

    /// Service number or name to listen on (default = "files")
    #[arg(short, long, default_value = "files")]
    service: String,

    /// Target directory to save incoming bundles
    #[arg(index = 1, required = true)]
    dir: PathBuf,

    /// Path to keystore configuration file (defaults to ~/.config/dtn/keystore.toml)
    #[arg(long = "keystore")]
    keystore: Option<PathBuf>,

    /// Inline verification key material (string or hex)
    #[arg(long = "verify-key")]
    verify_key: Option<SecretString>,

    /// Path to single verification key file
    #[arg(long = "verify-key-file")]
    verify_key_file: Option<PathBuf>,

    /// Verification policy for received bundles (strict, warn, or ignore) (default = "warn")
    #[arg(long = "verify-policy", default_value = "warn")]
    verify_policy: VerifyPolicy,

    /// Save bundle metadata as JSON alongside the payload (filename: <bundle-id>-metadata.json)
    #[arg(short = 'm', long = "metadata")]
    metadata: bool,

    /// Maximum accepted bundle payload size in MiB before buffering (default = 100, 0 = unlimited)
    #[arg(long = "max-size-mb", default_value_t = 100)]
    max_size_mb: u64,

    /// Optional Bearer authentication token for protected gRPC BPA endpoints
    #[arg(long, env = "DTN_HDY_TOKEN")]
    token: Option<SecretString>,

    /// Path to a file containing the Bearer authentication token (0600 recommended)
    #[arg(long = "token-file", value_name = "FILE", env = "DTN_HDY_TOKEN_FILE")]
    token_file: Option<PathBuf>,

    /// Optional Unix Domain Socket path for connecting to a protected local BPA
    #[arg(long, env = "DTN_HDY_SOCKET")]
    socket: Option<String>,
}

struct FilesService {
    sink: OnceCell<Box<dyn ServiceSink>>,
    verbose: bool,
    dir: PathBuf,
    keystore: KeyStore,
    policy: VerifyPolicy,
    metadata: bool,
    max_size_bytes: u64,
}

impl FilesService {
    fn verify_incoming(
        &self,
        data: &[u8],
        source: &Eid,
        err_out: &mut impl std::io::Write,
    ) -> dtnpm::CliVerifyOutcome {
        dtnpm::verify_cli_bundle_with_writer(
            data,
            source,
            &self.keystore,
            self.policy,
            self.verbose,
            err_out,
        )
    }
}

fn detect_extension(data: &[u8]) -> &'static str {
    // Check DTN Basket Response
    if hardy_cbor::decode::parse::<dtnpm_core::basket::BasketResponse>(data).is_ok() {
        return "basket.json";
    }

    let len = data.len();
    if len >= 4 {
        // Check PNG
        if data[0] == 0x89 && data[1] == 0x50 && data[2] == 0x4E && data[3] == 0x47 {
            return "png";
        }
        // Check JPEG
        if data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF {
            return "jpg";
        }
        // Check GIF
        if data[0] == 0x47 && data[1] == 0x49 && data[2] == 0x46 {
            return "gif";
        }
        // Check PDF
        if len >= 5 && &data[0..5] == b"%PDF-" {
            return "pdf";
        }
        // Check SQLite
        if len >= 16 && &data[0..16] == b"SQLite format 3\0" {
            return "sqlite";
        }
        // Check FLAC
        if &data[0..4] == b"fLaC" {
            return "flac";
        }
        // Check XZ
        if len >= 6 && &data[0..6] == b"\xFD7zXZ\x00" {
            return "xz";
        }
        // Check Zstandard
        if &data[0..4] == b"\x28\xB5\x2F\xFD" {
            return "zst";
        }
        // Check 7-Zip
        if len >= 6 && &data[0..6] == b"7z\xBC\xAF\x27\x1C" {
            return "7z";
        }
        // Check TAR (ustar)
        if len >= 262 && &data[257..262] == b"ustar" {
            return "tar";
        }
        // Check ZIP (PK\x03\x04 or PK\x05\x06)
        if data[0] == 0x50
            && data[1] == 0x4B
            && (data[2] == 0x03 || data[2] == 0x05 || data[2] == 0x07)
            && (data[3] == 0x04 || data[3] == 0x06 || data[3] == 0x08)
        {
            return "zip";
        }
        // Check WEBP (RIFFxxxxWEBP)
        if len >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
            return "webp";
        }
        // Check WAV (RIFFxxxxWAVE)
        if len >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE" {
            return "wav";
        }
        // Check BMP
        if data[0] == 0x42 && data[1] == 0x4D {
            return "bmp";
        }
        // Check OGG
        if data[0] == 0x4F && data[1] == 0x67 && data[2] == 0x67 && data[3] == 0x53 {
            return "ogg";
        }
        // Check MP3
        if (&data[0..3] == b"ID3") || (data[0] == 0xFF && (data[1] & 0xE0) == 0xE0) {
            return "mp3";
        }
        // Check Gzip/tar.gz (\x1f\x8b)
        if data[0] == 0x1F && data[1] == 0x8B {
            return "tar.gz";
        }
        // Check BZIP2
        if &data[0..3] == b"BZh" {
            return "bz2";
        }
        // Check WebM / Matroska
        if &data[0..4] == b"\x1A\x45\xDF\xA3" {
            let search_len = len.min(128);
            if data[..search_len].windows(8).any(|w| w == b"matroska") {
                return "mkv";
            }
            return "webm";
        }
        // Check M4A/MP4/AVIF (ftyp at offset 4)
        if len >= 12 && &data[4..8] == b"ftyp" {
            let brand = &data[8..12];
            if brand == b"M4A " || brand == b"m4a " || brand == b"M4B " || brand == b"f4a " {
                return "m4a";
            }
            if brand == b"avif" || brand == b"avis" {
                return "avif";
            }
            return "mp4";
        } else if len >= 8 && &data[4..8] == b"ftyp" {
            return "mp4";
        }
    } else if len >= 3 {
        // Check JPEG
        if data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF {
            return "jpg";
        }
        // Check GIF
        if data[0] == 0x47 && data[1] == 0x49 && data[2] == 0x46 {
            return "gif";
        }
        // Check MP3 ID3
        if &data[0..3] == b"ID3" {
            return "mp3";
        }
        // Check BMP
        if data[0] == 0x42 && data[1] == 0x4D {
            return "bmp";
        }
        // Check Gzip/tar.gz (\x1f\x8b)
        if data[0] == 0x1F && data[1] == 0x8B {
            return "tar.gz";
        }
        // Check MP3 frame sync
        if data[0] == 0xFF && (data[1] & 0xE0) == 0xE0 {
            return "mp3";
        }
    } else if len >= 2 {
        // Check BMP
        if data[0] == 0x42 && data[1] == 0x4D {
            return "bmp";
        }
        // Check Gzip/tar.gz (\x1f\x8b)
        if data[0] == 0x1F && data[1] == 0x8B {
            return "tar.gz";
        }
        // Check MP3 frame sync
        if data[0] == 0xFF && (data[1] & 0xE0) == 0xE0 {
            return "mp3";
        }
    }

    // Check if valid text / Markdown / SVG / Geo
    if let Ok(text) = std::str::from_utf8(data) {
        let trimmed = text.trim_start();
        if trimmed.starts_with("<svg")
            || ((trimmed.starts_with("<?xml") || trimmed.starts_with("<!DOCTYPE"))
                && trimmed.contains("<svg"))
        {
            return "svg";
        }
        if trimmed.starts_with("<gpx")
            || ((trimmed.starts_with("<?xml") || trimmed.starts_with("<!--"))
                && trimmed.contains("<gpx"))
        {
            return "gpx";
        }
        if trimmed.starts_with("<kml")
            || ((trimmed.starts_with("<?xml") || trimmed.starts_with("<!--"))
                && trimmed.contains("<kml"))
        {
            return "kml";
        }
        if (text.contains("\"FeatureCollection\"") || text.contains("\"Feature\""))
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(text)
            && let Some(t) = val.get("type").and_then(|t| t.as_str())
            && (t == "FeatureCollection" || t == "Feature" || t == "GeometryCollection")
        {
            return "geojson";
        }
        if text.starts_with('#') || text.contains("**") || text.contains("* ") {
            return "md";
        }
        return "txt";
    }

    "bin"
}

fn sanitize_bundle_id(bundle_id_str: &str) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(bundle_id_str.as_bytes());
    let hash_hex = hex::encode(&digest[..8]);

    let prefix: String = bundle_id_str
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(111)
        .collect();
    if prefix.is_empty() {
        format!("bundle_{hash_hex}")
    } else {
        format!("{prefix}_{hash_hex}")
    }
}

async fn write_file_secure(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(path).await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    Ok(())
}

#[async_trait]
impl BpaService for FilesService {
    async fn on_register(&self, source: &Eid, sink: Box<dyn ServiceSink>) {
        if self.verbose {
            eprintln!("Service registered successfully with EID: {}", source);
        }
        let _ = self.sink.set(sink);
    }

    async fn on_unregister(&self) {
        eprintln!("Error: Service unregistered (connection lost). Exiting.");
        std::process::exit(1);
    }

    async fn on_deliver(
        &self,
        _bundle_id: &hardy_bpv7::bundle::Id,
        _expiry: time::OffsetDateTime,
        total_len: u64,
        stream: &mut dyn hardy_bpa::stream::Receiver<hardy_bpa::stream::Segment>,
    ) -> hardy_bpa::services::Result<()> {
        if self.max_size_bytes > 0 && total_len > self.max_size_bytes {
            eprintln!(
                "WARNING: Dropped oversized bundle ({} bytes > {} byte limit).",
                total_len, self.max_size_bytes
            );
            return Ok(());
        }
        let data = hardy_bpa::stream::buffer_stream(stream, total_len).await?;
        let (source, bundle_id_str, payload, bundle_meta) = match hardy_bpv7::parse::parse(
            data.clone(),
        ) {
            Ok(parsed) => {
                let payload_bytes = parsed
                    .bundle
                    .blocks
                    .get(&1)
                    .and_then(|b| b.payload(&parsed.data))
                    .map(|bytes| bytes.to_vec())
                    .unwrap_or_else(|| data.to_vec());
                let bundle_id_str = parsed.bundle.primary.id.to_key();
                let source = parsed.bundle.primary.id.source.clone();

                let creation_time =
                    parsed
                        .bundle
                        .primary
                        .id
                        .timestamp
                        .as_datetime()
                        .and_then(|dt| {
                            dt.format(&time::format_description::well_known::Rfc3339)
                                .ok()
                        });

                let meta_val = serde_json::json!({
                    "bundle_id": bundle_id_str,
                    "source": parsed.bundle.primary.id.source.to_string(),
                    "destination": parsed.bundle.primary.destination.to_string(),
                    "report_to": parsed.bundle.primary.report_to.to_string(),
                    "creation_time": creation_time,
                    "sequence_number": parsed.bundle.primary.id.timestamp.sequence_number(),
                    "lifetime_seconds": parsed.bundle.primary.lifetime.as_secs(),
                    "is_fragment": parsed.bundle.primary.id.fragment_info.is_some(),
                    "fragment_offset": parsed.bundle.primary.id.fragment_info.as_ref().map(|f| f.offset),
                    "total_adu_length": parsed.bundle.primary.id.fragment_info.as_ref().map(|f| f.total_adu_length),
                });

                (source, bundle_id_str, payload_bytes, Some(meta_val))
            }
            Err(_) => {
                use sha2::{Digest, Sha256};
                let mut hasher = Sha256::new();
                hasher.update(&data);
                let hash = hex::encode(hasher.finalize());
                (Eid::Null, hash, data.to_vec(), None)
            }
        };

        if self.verify_incoming(&data, &source, &mut std::io::stderr())
            == dtnpm::CliVerifyOutcome::Drop
        {
            return Ok(());
        }

        let ext = detect_extension(&payload);
        let safe_bundle_id = sanitize_bundle_id(&bundle_id_str);
        let filename = format!("{}.{}", safe_bundle_id, ext);
        let dest_path = self.dir.join(filename);

        let to_write = if ext == "basket.json" {
            hardy_cbor::decode::parse::<dtnpm_core::basket::BasketResponse>(&payload)
                .map_err(|e| e.to_string())
                .and_then(|resp| serde_json::to_string_pretty(&resp).map_err(|e| e.to_string()))
                .map(|json_str| json_str.into_bytes())
                .unwrap_or_else(|_| payload.to_vec())
        } else {
            payload.to_vec()
        };

        if self.verbose {
            eprintln!("Saving payload from {} to {}", source, dest_path.display());
        }

        if let Err(e) = write_file_secure(&dest_path, &to_write).await {
            eprintln!(
                "ERROR: Failed to write bundle payload to {}: {}",
                dest_path.display(),
                e
            );
        } else {
            eprintln!("Saved bundle payload to {}", dest_path.display());

            if let (true, Some(meta_val)) = (self.metadata, bundle_meta) {
                let meta_filename = format!("{}-metadata.json", safe_bundle_id);
                let meta_path = self.dir.join(meta_filename);
                if let Ok(meta_str) = serde_json::to_string_pretty(&meta_val) {
                    if let Err(e) = write_file_secure(&meta_path, meta_str.as_bytes()).await {
                        eprintln!(
                            "ERROR: Failed to write bundle metadata to {}: {}",
                            meta_path.display(),
                            e
                        );
                    } else if self.verbose {
                        eprintln!("Saved bundle metadata to {}", meta_path.display());
                    }
                }
            }
        }
        Ok(())
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &hardy_bpv7::bundle::Id,
        _from: &Eid,
        _kind: hardy_bpa::services::StatusNotify,
        _reason: hardy_bpv7::status_report::ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
        // Ignored
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let localhost = if args.ipv6 { "[::1]" } else { "127.0.0.1" };
    let port_str = resolve_grpc_port(args.port);
    let grpc_addr = format!("http://{}:{}", localhost, port_str);

    if args.verbose {
        eprintln!("Connecting to Hardy BPA at {}", grpc_addr);
    }

    let mut keystore = dtnpm::load_cli_keystore(args.keystore.as_deref())?;

    if args.verify_key.is_some() || args.verify_key_file.is_some() {
        let key_mat = dtnpm::load_cli_key(
            args.verify_key.as_ref(),
            args.verify_key_file.as_deref(),
            "Verification key file",
        )?;
        keystore.add_key("*", &key_mat.raw);
    }

    let policy = args.verify_policy;

    // Create the target directory if it does not exist
    if !args.dir.exists() {
        if args.verbose {
            eprintln!("Creating target directory: {}", args.dir.display());
        }
        std::fs::create_dir_all(&args.dir)?;
    }

    let resolved_token = dtnpm::resolve_bearer_token(args.token, args.token_file.as_deref())?;
    let (remote_bpa, _grpc_guard) = dtnpm_core::create_remote_bpa(
        &grpc_addr,
        resolved_token.as_ref().map(ExposeSecret::expose_secret),
        args.socket.as_deref(),
    )?;
    let service = Arc::new(FilesService {
        sink: OnceCell::new(),
        verbose: args.verbose,
        dir: args.dir.clone(),
        keystore,
        policy,
        metadata: args.metadata,
        max_size_bytes: args.max_size_mb.saturating_mul(1024 * 1024),
    });

    let service_id = if let Ok(num) = args.service.parse::<u32>() {
        Service::Ipn(num)
    } else {
        Service::Dtn(args.service.clone().into())
    };

    let registered_eid = remote_bpa
        .register_service(service_id, service.clone())
        .await
        .map_err(|e| anyhow::anyhow!("Service registration failed: {e}"))?;

    eprintln!("Listening for files bundles on: {}", registered_eid);

    // Wait for Ctrl+C to exit
    tokio::signal::ctrl_c().await?;
    eprintln!("\nShutting down...");

    if let Some(sink) = service.sink.get() {
        sink.unregister().await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_extension() {
        assert_eq!(detect_extension(b"\x89PNG"), "png");
        assert_eq!(detect_extension(b"\xff\xd8\xff"), "jpg");
        assert_eq!(detect_extension(b"GIF89a"), "gif");
        assert_eq!(detect_extension(b"RIFF\0\0\0\0WEBP"), "webp");
        assert_eq!(detect_extension(b"BMxxxx"), "bmp");
        assert_eq!(detect_extension(b"OggS"), "ogg");
        assert_eq!(detect_extension(b"ID3xxx"), "mp3");
        assert_eq!(detect_extension(b"\xff\xe0\0"), "mp3");
        assert_eq!(detect_extension(b"\0\0\0\x20ftypM4A "), "m4a");
        assert_eq!(detect_extension(b"\0\0\0\x20ftypisom"), "mp4");
        assert_eq!(detect_extension(b"\x1a\x45\xdf\xa3webm"), "webm");
        assert_eq!(detect_extension(b"%PDF-1.7"), "pdf");
        assert_eq!(detect_extension(b"SQLite format 3\0\x01"), "sqlite");
        assert_eq!(detect_extension(b"fLaC\0\0"), "flac");
        assert_eq!(detect_extension(b"\xFD7zXZ\x00\0"), "xz");
        assert_eq!(detect_extension(b"\x28\xB5\x2F\xFD\0"), "zst");
        assert_eq!(detect_extension(b"7z\xBC\xAF\x27\x1C\0"), "7z");
        assert_eq!(detect_extension(b"BZh9"), "bz2");
        assert_eq!(detect_extension(b"PK\x03\x04xxxx"), "zip");
        assert_eq!(detect_extension(b"\x1f\x8bxxxx"), "tar.gz");

        // SVG detection
        assert_eq!(
            detect_extension(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"),
            "svg"
        );
        assert_eq!(
            detect_extension(b"<?xml version=\"1.0\"?>\n<svg></svg>"),
            "svg"
        );

        // Geospatial detection
        assert_eq!(detect_extension(b"<gpx version=\"1.1\"></gpx>"), "gpx");
        assert_eq!(detect_extension(b"<kml xmlns=\"...\"></kml>"), "kml");
        assert_eq!(
            detect_extension(br#"{"type": "FeatureCollection", "features": []}"#),
            "geojson"
        );

        // Text / Markdown detection
        assert_eq!(detect_extension(b"# Title\nHello"), "md");
        assert_eq!(detect_extension(b"Some **bold** text"), "md");
        assert_eq!(detect_extension(b"List:\n* item 1"), "md");
        assert_eq!(detect_extension(b"Just plain text."), "txt");

        // Fallback
        assert_eq!(detect_extension(b"\xff\x00\xff\x00"), "bin");
    }

    #[test]
    fn test_detect_basket_response() {
        use dtnpm_core::basket::{BasketResponse, ItemMetadata, ItemResponse};
        use hardy_cbor::encode::{self, ToCbor};

        let response = BasketResponse {
            experiment_tag: None,
            version: 1,
            req_id: "test_request".to_string(),
            items: vec![ItemResponse {
                item_idx: 0,
                coap_status: 69, // 2.05 Content
                metadata: Some(ItemMetadata {
                    hash: vec![1, 2, 3, 4],
                    size: Some(100),
                    mime_type: Some("image/png".to_string()),
                    uri: Some("dtn://node/file.png".to_string()),
                    last_modified: Some(12345678),
                }),
                diagnostic: None,
            }],
        };

        let mut encoder = encode::Encoder::new();
        response.to_cbor(&mut encoder);
        let cbor_bytes = encoder.build();

        assert_eq!(detect_extension(&cbor_bytes), "basket.json");

        // Verify JSON conversion logic
        let parsed: BasketResponse = hardy_cbor::decode::parse(&cbor_bytes).unwrap();
        let json_str = serde_json::to_string_pretty(&parsed).unwrap();
        assert!(json_str.contains("test_request"));
        assert!(json_str.contains("image/png"));
        assert!(json_str.contains("01020304")); // serialized hash should be hex
    }

    #[test]
    fn test_filename_sanitization() {
        let bundle_id_str = "goIBeBsvL2Y0anhxLTIvYmFza2V0X3Rlc3RfcmVwbHmCGwAAAMOF8fPOGgAEkcc";
        let safe_bundle_id = bundle_id_str.replace(['/', '\\'], "_");
        assert!(!safe_bundle_id.contains('/'));
        assert!(!safe_bundle_id.contains('\\'));
        assert_eq!(
            safe_bundle_id,
            "goIBeBsvL2Y0anhxLTIvYmFza2V0X3Rlc3RfcmVwbHmCGwAAAMOF8fPOGgAEkcc".replace('/', "_")
        );

        let traversal_bundle_id = "../../../../etc/passwd";
        let safe_traversal = traversal_bundle_id.replace(['/', '\\'], "_");
        assert_eq!(safe_traversal, ".._.._.._.._etc_passwd");
    }

    fn make_files_service(policy: VerifyPolicy, verbose: bool) -> FilesService {
        FilesService {
            sink: OnceCell::new(),
            verbose,
            dir: PathBuf::from("."),
            keystore: KeyStore::empty(),
            policy,
            metadata: false,
            max_size_bytes: 100 * 1024 * 1024,
        }
    }

    #[test]
    fn test_verify_policy_unsigned_behavior() -> anyhow::Result<()> {
        use hardy_bpv7::builder::Builder;
        use hardy_bpv7::creation_timestamp::CreationTimestamp;
        use std::time::Duration;

        let args = Args::try_parse_from(["dtnfiles", "out_dir"])?;
        assert_eq!(args.verify_policy, VerifyPolicy::Warn);

        let source: Eid = "dtn://node1/sender".parse()?;
        let dest: Eid = "dtn://node2/files".parse()?;
        let (_, unsigned) = Builder::new(source.clone(), dest)
            .with_payload(b"file-content".to_vec().into())
            .with_lifetime(Duration::from_secs(60))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("failed to build bundle: {e}"))?;

        // Warn emits WARNING unconditionally even when verbose = false.
        let mut buf = Vec::new();
        let warn_svc = make_files_service(VerifyPolicy::Warn, false);
        assert_eq!(
            warn_svc.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        assert_eq!(
            String::from_utf8(buf)?,
            format!("WARNING: Unsigned bundle received from {source}\n")
        );

        // Ignore stays silent.
        let mut buf = Vec::new();
        let ignore_svc = make_files_service(VerifyPolicy::Ignore, false);
        assert_eq!(
            ignore_svc.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        assert!(buf.is_empty());

        // Strict rejects unsigned bundles.
        let mut buf = Vec::new();
        let strict_svc = make_files_service(VerifyPolicy::Strict, false);
        assert_eq!(
            strict_svc.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Drop
        );
        assert!(String::from_utf8(buf)?.contains("WARNING: Unsigned bundle received from"));

        Ok(())
    }

    #[tokio::test]
    async fn test_on_deliver_long_eid_no_filename_collision() -> anyhow::Result<()> {
        use hardy_bpv7::builder::Builder;
        use hardy_bpv7::creation_timestamp::CreationTimestamp;
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let svc = FilesService {
            sink: OnceCell::new(),
            verbose: false,
            dir: dir.path().to_path_buf(),
            keystore: KeyStore::empty(),
            policy: VerifyPolicy::Ignore,
            metadata: false,
            max_size_bytes: 100 * 1024 * 1024,
        };

        let shared_node = "a".repeat(150);
        let src_a: Eid = format!("dtn://{shared_node}/alpha").parse()?;
        let src_b: Eid = format!("dtn://{shared_node}/bravo").parse()?;
        let dest: Eid = "dtn://node2/files".parse()?;

        let (bundle_a, raw_a) = Builder::new(src_a, dest.clone())
            .with_payload(b"payload-alpha".to_vec().into())
            .with_lifetime(Duration::from_secs(60))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("build a: {e}"))?;
        let (bundle_b, raw_b) = Builder::new(src_b, dest)
            .with_payload(b"payload-bravo".to_vec().into())
            .with_lifetime(Duration::from_secs(60))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("build b: {e}"))?;

        let mut stream_a = bytes::Bytes::from(raw_a.into_vec());
        svc.on_deliver(
            &bundle_a.primary.id,
            time::OffsetDateTime::now_utc(),
            stream_a.len() as u64,
            &mut stream_a,
        )
        .await?;

        let mut stream_b = bytes::Bytes::from(raw_b.into_vec());
        svc.on_deliver(
            &bundle_b.primary.id,
            time::OffsetDateTime::now_utc(),
            stream_b.len() as u64,
            &mut stream_b,
        )
        .await?;

        let mut contents: Vec<String> = Vec::new();
        for entry in std::fs::read_dir(dir.path())? {
            let entry = entry?;
            contents.push(std::fs::read_to_string(entry.path())?);
        }
        contents.sort();
        assert_eq!(
            contents,
            vec!["payload-alpha".to_string(), "payload-bravo".to_string()],
            "long EIDs sharing a >128-char prefix must not collide and overwrite each other"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_on_deliver_rejects_symlink_and_sets_0600_mode() -> anyhow::Result<()> {
        use hardy_bpv7::builder::Builder;
        use hardy_bpv7::creation_timestamp::CreationTimestamp;
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let out_dir = tempfile::tempdir()?;
        let victim_dir = tempfile::tempdir()?;
        let victim_file = victim_dir.path().join("victim.txt");
        std::fs::write(&victim_file, b"untouched")?;

        let svc = FilesService {
            sink: OnceCell::new(),
            verbose: false,
            dir: out_dir.path().to_path_buf(),
            keystore: KeyStore::empty(),
            policy: VerifyPolicy::Ignore,
            metadata: true,
            max_size_bytes: 100 * 1024 * 1024,
        };

        let src: Eid = "dtn://node1/sender".parse()?;
        let dest: Eid = "dtn://node2/files".parse()?;
        let (bundle, raw) = Builder::new(src.clone(), dest.clone())
            .with_payload(b"attacker-data".to_vec().into())
            .with_lifetime(Duration::from_secs(60))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("build: {e}"))?;

        let bundle_id_str = bundle.primary.id.to_key();
        let target_name = format!("{}.txt", sanitize_bundle_id(&bundle_id_str));
        let link_path = out_dir.path().join(&target_name);
        std::os::unix::fs::symlink(&victim_file, &link_path)?;

        let mut stream = bytes::Bytes::from(raw.into_vec());
        svc.on_deliver(
            &bundle.primary.id,
            time::OffsetDateTime::now_utc(),
            stream.len() as u64,
            &mut stream,
        )
        .await?;

        assert_eq!(
            std::fs::read(&victim_file)?,
            b"untouched",
            "dtnfiles must refuse to follow symlinks on write"
        );

        // A clean delivery creates regular payload + metadata files with 0600 permissions.
        let (bundle2, raw2) = Builder::new(src, dest)
            .with_payload(b"clean-data".to_vec().into())
            .with_lifetime(Duration::from_secs(60))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("build2: {e}"))?;
        let safe_id2 = sanitize_bundle_id(&bundle2.primary.id.to_key());
        let mut stream2 = bytes::Bytes::from(raw2.into_vec());
        svc.on_deliver(
            &bundle2.primary.id,
            time::OffsetDateTime::now_utc(),
            stream2.len() as u64,
            &mut stream2,
        )
        .await?;

        let payload_path = out_dir.path().join(format!("{safe_id2}.txt"));
        let meta_path = out_dir.path().join(format!("{safe_id2}-metadata.json"));
        let payload_mode = std::fs::symlink_metadata(&payload_path)?
            .permissions()
            .mode()
            & 0o777;
        let meta_mode = std::fs::symlink_metadata(&meta_path)?.permissions().mode() & 0o777;
        assert_eq!(payload_mode, 0o600, "payload file must have 0600 mode");
        assert_eq!(meta_mode, 0o600, "metadata file must have 0600 mode");
        Ok(())
    }
}
