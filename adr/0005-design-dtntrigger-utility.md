# ADR 5: Design and Strategy for `dtntrigger` Utility

## Status
Superseded by [ADR 7: BPSec Security Integration and Service API Migration](0007-bpsec-security-integration.md) (Amended by [ADR 22](0022-security-hardening-and-cra-compliance.md) / P2-08)

> [!IMPORTANT]
> **Amended by [ADR 22](0022-security-hardening-and-cra-compliance.md) / P2-08**:
> - **Async Bounded Execution ([ADR 22](0022-security-hardening-and-cra-compliance.md))**: Incoming triggers run asynchronously (`tokio::spawn`) under an 8-permit `tokio::sync::Semaphore` concurrency bound (`try_acquire_owned`, dropping excess triggers with a warning instead of stalling BPA delivery) and a 60-second `tokio::time::timeout` with `kill_on_drop(true)`. Empty or NUL-containing `--command` strings are rejected.
> - **POSIX Execution (`#[cfg(not(windows))]`)**: Executes `/bin/sh -c '<command> "$1" "$2"' -- <source_eid> <payload_file_path>` via `tokio::process::Command`. Passing the untrusted remote `source` EID and temp file path strictly as positional parameters `"$1"` and `"$2"` after `--` prevents shell injection from bundle metadata while supporting operator-configured shell commands and pipelines.
> - **Native Windows Direct Execution (`#[cfg(windows)]`, `P2-08`)**: Splits `--command` by whitespace (`split_command_line`, preserving Windows backslashes/paths verbatim and rejecting empty/NUL input) and executes `tokio::process::Command::new(exe)` directly with the parsed static arguments followed by `<source_eid>` and `<payload_file_path>`. Avoiding `cmd /C` eliminates shell quoting and metacharacter injection risks while preserving identical `DTN_*` environment variables, concurrency limits, 60-second timeout, and `kill_on_drop(true)` cleanup.

## Context
We need to implement a bundle trigger utility named `dtntrigger` for the `dtn-hdy-utils` suite. This tool should mirror the behavior of the `dtn7-rs` `dtntrigger` utility:
- Subscribes to a specific DTN service endpoint.
- For every received bundle payload, it can either print it directly (with `--print` flag) or run a user-specified command (passing the bundle source EID and the path to a temporary file containing the payload bytes).
- Maintains compatibility with command-line flags and behavior of `dtn7`'s trigger tool while integrating with the `hardy` BPA's gRPC services.

## Decision
We will implement the `dtntrigger` utility with the following architectural choices:

1. **Hardy BPA Connection and Registration**:
   - Use the `RemoteBpa::register_application` gRPC interface (similar to `dtnprint`) to dynamically register an application handler for the requested service.
   - We will parse the `--endpoint` argument as a `Service::Ipn` if it's a valid integer, and `Service::Dtn` otherwise.

> **Note**: The registration approach was subsequently changed. `dtntrigger` was migrated to `RemoteBpa::register_service` (low-level `BpaService` trait) to receive raw CBOR bundles and support BPSec BIB signature verification before executing trigger commands. See [ADR 7](0007-bpsec-security-integration.md).

2. **CLI Flags Parity**:
   - Provide the exact flags supported by `dtn7`'s `dtntrigger`:
     - `-p`, `--port`: Local gRPC port of Hardy BPA (defaulting to `50051` for Hardy compatibility, overriding with `DTN_WEB_PORT` env var).
     - `-6`, `--ipv6`: Connect to localhost using IPv6 (`[::1]`).
     - `-v`, `--verbose`: Enable logging of connection state and bundle information.
     - `-e`, `--endpoint`: The local endpoint name or number to listen on.
     - `--print`: Directly print incoming payloads to standard output (formatted as `[<rfc3339_timestamp>] <source_eid> → <payload_text>`).
     - `-c`, `--command`: Trigger command to execute (defaults to `"echo"`), receiving `<source_eid>` and `<payload_file_path>` as positional parameters (plus `DTN_SOURCE`, `DTN_DESTINATION`, `DTN_PAYLOAD_FILE`, `DTN_RETURN_PATH`, `DTN_TREB_TRACE`, `DTN_APRS_PATH`, `DTN_SPRAY_QUOTA`, `DTN_GRPC_PORT`, and optional `DTN_HDY_SOCKET`/`DTN_HDY_TOKEN_FILE` environment variables).

3. **Temporary File Management**:
   - Add the `tempfile` crate as a dependency in `Cargo.toml`.
   - Write incoming bundle payload bytes to a `tempfile::NamedTempFile` immediately before running the command, which guarantees clean, secure creation and automatic cleanup once the process ends and the file handle is dropped.

4. **Command Execution** *(Amended by [ADR 22](0022-security-hardening-and-cra-compliance.md) / P2-08)*:
   - *(Originally drafted as blocking whitespace-split `std::process::Command`; hardened in [ADR 22](0022-security-hardening-and-cra-compliance.md) and extended with native Windows direct execution in P2-08.)*
   - Reject empty, whitespace-only, or NUL-containing `--command` strings at startup (when not `--print`) and in `execute_cmd`.
   - Spawn each trigger execution asynchronously (`tokio::spawn`) under an 8-permit `tokio::sync::Semaphore` (`try_acquire_owned`) and a 60-second `tokio::time::timeout` with `cmd.kill_on_drop(true)` so slow or bursty triggers cannot block bundle delivery or leak child processes.
   - **POSIX / non-Windows (`#[cfg(not(windows))]`)**: Run `/bin/sh -c '<command> "$1" "$2"' -- <source_eid> <payload_file_path>` via `tokio::process::Command`, keeping untrusted remote metadata isolated in positional arguments `"$1"` and `"$2"` after `--`.
   - **Windows (`#[cfg(windows)]`)**: Split `--command` by whitespace via `split_command_line` (preserving Windows backslashes/paths verbatim) and execute `tokio::process::Command::new(exe)` directly with the parsed static args followed by `<source_eid>` and `<payload_file_path>` (avoiding `cmd /C` quoting and injection hazards).
   - If the command fails (non-zero exit status) or if `--verbose` is enabled, write the command's stdout and stderr to the respective terminal streams.

## Consequences
- Parity: The CLI flags and usage of `dtntrigger` remain compatible with existing DTN7-based scripts and triggers on POSIX while also working natively on Windows without requiring `/bin/sh` or unsafe `cmd /C` shell invocation.
- Robustness & Security: `tempfile` prevents leftover temporary file clutter; bounded async concurrency (8 permits), 60-second timeouts, `kill_on_drop(true)`, safe `"$1"`/`"$2"` positional arguments on POSIX, and direct `Command::new` invocation on Windows prevent resource exhaustion and command injection from remote bundle metadata.
- Offline/Online behavior: Since it registers via gRPC, it relies on a running Hardy BPA daemon.
