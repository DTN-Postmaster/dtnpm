# Architectural Decision Records (ADRs)

This directory contains records of the major architectural and design decisions made for the `dtn-hdy-utils` project.

## Index

1. [ADR 1: Use of High-Level Application API for Bundle Receiver (`dtnprint`)](0001-use-application-api-for-dtnprint.md) *(Superseded by ADR 7)*
2. [ADR 2: Switch `dtnsend` to Low-Level Service API for Raw Bundle Construction](0002-switch-dtnsend-to-service-api-for-custom-source-eids.md) *(Superseded by ADR 3)*
3. [ADR 3: Register `dtnsend` as CLA to Bypass Source EID Spoofing Checks](0003-register-dtnsend-as-cla-to-bypass-source-eid-checks.md)
4. [ADR 4: Design and Strategy for `dtnquery` Utility](0004-design-dtnquery-utility.md) *(Amended by ADR 22)*
5. [ADR 5: Design and Strategy for `dtntrigger` Utility](0005-design-dtntrigger-utility.md) *(Superseded by ADR 7; Amended by ADR 22)*
6. [ADR 6: Design and Strategy for `dtnping` Utility](0006-design-dtnping-utility.md) *(Superseded by ADR 7)*
7. [ADR 7: BPSec Security Integration and Service API Migration](0007-bpsec-security-integration.md)
8. [ADR 8: Mercury Connected CLA and Shared Contact Coordinator](0008-mercury-connected-cla-and-contact-coordinator.md) *(Amended by ADR 26; Decision 1 framing superseded by `dtnpm-cla-mercury-arq` ADR 0003)*
9. [ADR 9: Axum Web Server and Preact UI for `dtn-hdy-ham`](0009-axum-web-server-and-preact-ui.md)
10. [ADR 10: Active DTN Services Tracking and Real-Time SSE Dashboard for `dtn-hdy-ham`](0010-active-services-tracking-and-sse.md)
11. [ADR 11: Bundle Storage Inspector & Multi-Format Viewer for `dtn-hdy-ham`](0011-bundle-storage-inspector-and-viewer.md)
12. [ADR 12: Dedicated Interactive Chat Service for `dtn-hdy-ham`](0012-dedicated-interactive-chat-service.md)
13. [ADR 13: Dedicated Internal Files Service, BUNDLE_LIST Viewer & Sticky Retention Policy](0013-internal-files-service-and-sticky-retention.md) *(Amended by ADR 16)*
14. [ADR 14: Dynamic Static Routing, Out-of-the-Box Gateway Peering & TCPCL Contact Coordinator](0014-dynamic-static-routing-and-tcpcl-peering-coordinator.md) *(Amended by ADR 26)*
15. [ADR 15: KISS Transport Leaky-Bucket Rate Limiter & Half-Duplex Checkpoint Pacing](0015-kiss-leaky-bucket-and-half-duplex-pacing.md) *(Amended by ADR 24)*
16. [ADR 16: Application Storage Quota, LRU Eviction Cascade & Visual Lifetime Expiration](0016-application-storage-quota-and-visual-expiration.md)
17. [ADR 17: Unified Static Release Packaging and Out-of-the-Box Distribution](0017-unified-static-release-packaging.md)
18. [ADR 18: Real-Time Event Push (SSE) & In-Browser System Log Console](0018-real-time-sse-and-system-log-console.md)
19. [ADR 19: Progressive Web App (PWA) & Field Mobile Ergonomics](0019-pwa-and-field-mobile-ergonomics.md)
20. [ADR 20: BPSec BIB Authentication, Directional Keystore & In-Browser Key Management](0020-bpsec-bib-authentication-and-keystore.md)
21. [ADR 21: RFC 8428 SenML Telemetry Ingestion, SQLite Normalization, Open MCT API & Interactive Dashboard](0021-senml-telemetry-gateway-and-dashboard.md)
22. [ADR 22: Security Hardening, IAM Enforcement & EU CRA Alignment](0022-security-hardening-and-cra-compliance.md)
23. [ADR 23: File-Based CLA Integration, Security Boundaries, and Sneakernet Spooling](0023-file-based-cla-security-and-sneakernet-spooling.md)
24. [ADR 24: CLA Runtime Supervisor, Live Operation Cockpit, and Generic KISS Hardware Abstraction](0024-cla-runtime-supervisor-live-cockpit-and-kiss-hardware-abstraction.md) *(Amended by ADR 26)*
25. [ADR 25: Atlas Composite Neighbor Directory, Mercury Monitor Integration, and `dtnatlas` CLI](0025-atlas-neighbor-directory-and-dtnatlas.md)
26. [ADR 26: CLA Lifecycle Invariants, Backoff, Cascading Controls, and Lossless Config Persistence](0026-cla-lifecycle-invariants-and-lossless-config-persistence.md)
