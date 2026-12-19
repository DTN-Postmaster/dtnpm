# 0012. Dedicated Interactive Chat Service for `dtn-hdy-ham`

Date: 2026-11-04

## Status

Accepted (Amended — P2-07 modular WebUI alignment: `/api/chat/v1/*` mount path, local BPA spool `"sent"` semantics, and P1-21 SSE-gated disconnect-only fallback polling)

> [!IMPORTANT]
> **Amended (P2-07 modular WebUI alignment)**: The Chat service, REST routes, and `<ChatView />` component are now modularized in `dtnpm-mod-chat` (`ChatModule` implementing `dtnpm_web_core::WebModule`) and mounted under `/api/chat/v1/*` per [`dtnpm-web-core` ADR 0001](https://github.com/DTN-Postmaster/dtnpm-web-core/blob/main/adr/0001-axum-web-gateway-and-webmodule-plugin.md). Outbound message status `"sent"` denotes *accepted into the local BPA spool* (not confirmed remote RF delivery), and `ChatView.tsx` enforces SSE-gated disconnect-only fallback polling (`P1-21`). Retention and expiration are governed by [ADR 16](0016-application-storage-quota-and-visual-expiration.md).

## Context

Amateur radio operators using Delay/Disruption-Tolerant Networking (DTN BPv7 - RFC 9171) require a direct, conversational communication medium tailored to tactical field messaging and asynchronous station-to-station exchanges.
The native mobile companion app `dtn-android-messenger` features a conversational **Chat service** operating over the standard endpoint `dtn://<callsign>/chat`.

To achieve feature parity in the `dtn-hdy-ham` (`dtnpm`) web console while strictly adhering to amateur radio constraints and RFC 9171 specifications:
1. The daemon must automatically register a permanent local service `dtn://<station>/chat` at startup so that incoming chat bundles destined for the station are received, stored, and processed.
2. Messages must be organized into conversation threads grouped by peer node EID (e.g., `dtn://f4jxq/`).
3. Conversation histories, message directions (`inbound` / `outbound`), timestamps, and read states must be durably persisted across daemon restarts.
4. Payload format must be plain UTF-8 text rendered as Markdown with emoji support for full interoperability with `dtn-android-messenger`.
5. Outgoing transmission status tracking must be realistic and reflect DTN store-and-forward behavior:
   - `queued`: Transient pre-injection state while constructing and dispatching the outbound bundle to the local BPA.
   - `sent`: **Accepted into the local BPA spool** (`state.injector.inject(...)` succeeded) and persisted awaiting link availability / CLA forwarding — it does **not** represent confirmed remote RF delivery to the peer station.
   - Avoid automatic return receipts by default to prevent unnecessary RF bandwidth consumption (operators may optionally request BPv7 delivery status reports per message via `status_reports: true`, tracked separately via `delivery_status`).
6. The web console must feature a dedicated dual-pane Chat interface placed in the second top-level navigation position (`Navbar.tsx`):
   `[ Station ] [ Chat ] [ Files ] [ SenML ] [ Send Bundle ]` (dynamically filtered by `/api/capabilities`).
7. Real-time updates must be pushed instantly to the client via Server-Sent Events (`/api/v1/events`) using a dedicated `chat_message` event type.

## Decision

1. **Local Chat Service Registration (`dtnpm-mod-chat` — `ChatModule` / `ChatService`)**:
   - `ChatModule::register_bpa` registers a built-in permanent service on `hardy_bpv7::eid::Service::Dtn("chat".into())` during server startup.
   - Incoming bundles delivered to `dtn://<node_id>/chat` are verified under BPSec policy ([ADR 20](0020-bpsec-bib-authentication-and-keystore.md), [`dtnpm-mod-chat` ADR 0001](https://github.com/DTN-Postmaster/dtnpm-mod-chat/blob/main/adr/0001-bpsec-strict-verification-and-lifetime-bounds.md)), extracted and parsed as UTF-8 Markdown text, stored in `services.db` under [ADR 16](0016-application-storage-quota-and-visual-expiration.md) quota enforcement, and broadcast via SSE.

2. **Dedicated Internal Services Storage Engine (`dtnpm-core/src/internal_storage.rs` / `services.db`)**:
   - Backed by an embedded SQLite database (`<data_dir>/internal_services/services.db`) with `PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;` (or an in-memory database in ephemeral mode).
   - Core schema (extended in later ADRs with `is_sticky`, `expiry_timestamp`, `auth_status`, `delivery_status`, `delivery_reason`, and `delivery_updated_at`):
     ```sql
     CREATE TABLE IF NOT EXISTS chat_conversations (
         peer TEXT PRIMARY KEY,
         created_at TEXT NOT NULL
     );
     CREATE TABLE IF NOT EXISTS chat_messages (
         id TEXT PRIMARY KEY,
         conversation_peer TEXT NOT NULL,
         sender_eid TEXT NOT NULL,
         recipient_eid TEXT NOT NULL,
         content TEXT NOT NULL,
         direction TEXT NOT NULL CHECK(direction IN ('inbound', 'outbound')),
         status TEXT NOT NULL CHECK(status IN ('queued', 'sent', 'received')),
         is_read INTEGER NOT NULL DEFAULT 0,
         timestamp INTEGER NOT NULL,
         created_at TEXT NOT NULL
     );
     CREATE INDEX IF NOT EXISTS idx_chat_peer ON chat_messages(conversation_peer, timestamp);
     ```
   - Persists conversations explicitly in `chat_conversations` so newly opened chats survive daemon restarts even before any message is sent.

3. **Target Normalization & Distinct Conversation Identity**:
   - Target normalization rules:
     - If the target starts with `dtn://`, check whether a service is present in the URI path. If no service is present (e.g. `dtn://f4jxq-9` or `dtn://f4jxq-9/`), append `/chat`. If a service is already present (e.g. `dtn://f4jxq-9/chat` or `dtn://f4jxq/stats`), do not modify anything.
     - If the target does not start with `dtn://`, prepend `dtn://` and append `/chat` (e.g. `f4jxq-9` -> `dtn://f4jxq-9/chat`).
   - Distinct conversation identity:
     - No "smart" stripping of SSID or service: the conversation peer key is the full EID including service.
     - `dtn://f4jxq-9/chat`, `dtn://f4jxq/stats`, and `dtn://f4jxq/chat` represent 3 distinct conversations.

4. **REST API Endpoints (`/api/chat/v1/*`, mounted per [`dtnpm-web-core` ADR 0001](https://github.com/DTN-Postmaster/dtnpm-web-core/blob/main/adr/0001-axum-web-gateway-and-webmodule-plugin.md))**:
   - Originally drafted under `/api/v1/chat/*`; in the modular `WebModule` architecture (`ChatModule::id() == "chat"`, `dtnpm-mod-chat/src/routes.rs`), all routes are nested under `/api/chat/v1`:
     - `GET /api/chat/v1/conversations`: Returns a summary list of all conversation partners, last message snippet, timestamp, and unread count.
     - `POST /api/chat/v1/conversations`: Explicitly creates/registers a persistent conversation thread in `chat_conversations`.
     - `GET /api/chat/v1/conversations/{peer}` and `GET /api/chat/v1/messages?peer={peer}`: Retrieves chronological message history for a given correspondent.
     - `POST /api/chat/v1/conversations/{peer}` and `POST /api/chat/v1/messages`: Builds the BPv7 bundle (with optional BPSec BIB signing and mesh routing extensions), dispatches it via `state.injector.inject(...)`, records the outgoing message in `chat_messages` with `status = "sent"` (*accepted into the local BPA spool*, not confirmed remote RF delivery), and notifies connected SSE clients.
     - `POST /api/chat/v1/conversations/{peer}/read` and `POST /api/chat/v1/read`: Marks all inbound messages from a correspondent as read.
     - `POST /api/chat/v1/messages/{id}/sticky`: Toggles sticky retention protection for a chat message (per [ADR 13](0013-internal-files-service-and-sticky-retention.md) / [ADR 16](0016-application-storage-quota-and-visual-expiration.md)).

5. **Real-time SSE Notification & Disconnect-Only Fallback Polling (`P1-21`)**:
   - On message reception, dispatch, or delivery status report update, emits `chat_message` on the system SSE event channel (`/api/v1/events`).
   - Browser client dynamically appends or updates message bubbles in active threads and increments unread indicators on inactive threads.
   - **SSE-Gated Fallback (`P1-21`, `dtnpm-mod-chat/ui/src/ChatView.tsx`)**: While SSE is connected (`sseStatus === 'connected'`, passed from `dtnpm-web-core/ui/src/App.tsx`), `ChatView.tsx` performs **no periodic HTTP polling**, using only live `chat_message` SSE events and a local zero-network `setTimeout` scheduled for the earliest visible message expiration ([ADR 16](0016-application-storage-quota-and-visual-expiration.md)). Periodic fallback polling is active **only while SSE is disconnected**, followed by a one-shot catch-up sync upon reconnect.

6. **Frontend User Interface (`dtnpm-mod-chat/ui/src/ChatView.tsx`)**:
   - Responsive dual-pane layout:
     - Left pane: Conversation list, last message preview, unread badge, and "+ New Chat" button.
     - Right pane: Active thread header with exact correspondent EID (`selectedPeer`), scrollable message bubble thread (XSS-hardened Markdown per [`dtnpm-mod-chat` ADR 0002](https://github.com/DTN-Postmaster/dtnpm-mod-chat/blob/main/adr/0002-xss-hardened-markdown-rendering.md), BPSec `SecurityBadge`, visual expiration indicator per [ADR 16](0016-application-storage-quota-and-visual-expiration.md)), and an instant message input box.
   - "+ New Chat" modal: Autocompletes known contacts/peers, shows real-time target normalization preview, and persists the conversation to `services.db` via `POST /api/chat/v1/conversations`.

## Consequences

- Full conversational feature parity with `dtn-android-messenger` for operators using the `dtnpm` web UI.
- Clear store-and-forward semantics: `"sent"` reflects acceptance into the local BPA spool without generating unsolicited RF delivery receipts.
- All conversations persist reliably across restarts in shared `services.db` without polluting the low-level raw bundle inspection table.
- Reactive real-time experience with zero periodic HTTP polling while SSE is connected, plus resilient disconnect-only fallback sync (`P1-21`).
