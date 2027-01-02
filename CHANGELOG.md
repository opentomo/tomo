# Changelog

All notable changes to **Tomo (`dicom-lance`)** are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.31.0] - 2027-01-01

### Added
- **PS3.18 Study-Scoped STOW-RS & Referenced/Failed SOP Sequences (`#83`)**:
  - Added `POST /dicomweb/studies/{study}` (`large_body_routes` 512 MiB limit, `Role::Annotate`, OpenAPI 3.1 docs) with strictly opt-in de-identification preserved.
  - Added `parse_stow_instances_with_deid` sharing `group_parsed_instances` in `src/dicom_ingest.rs` to isolate `0xC000` parse failures and `0x0110` study-UID mismatches while still returning `400` for all-malformed uploads.
  - Returned PS3.18 `application/dicom+json` payloads containing `00081199` (`ReferencedSOPSequence`), `00081198` (`FailedSOPSequence`), and status codes `200`/`202`/`409`/`400`.
- **FHIR R4 `DocumentReference` for Encapsulated PDF & KOS Manifests (`#80`)**:
  - Added `GET /fhir/DocumentReference` (filters: `patient`, `type`, `category`, `related`, `date`, `identifier`, `_count`, `_offset`) and `GET /fhir/DocumentReference/{id}`, and registered `DocumentReference` in `CapabilityStatement` (`src/fhir.rs`, `src/api/fhir_ups.rs`, `src/metrics.rs`, `src/openapi.rs`).
  - Added `build_pdf_document_reference` and `build_kos_document_reference`, and excluded `RTSTRUCT`, `DOC`, and `KO` from `DiagnosticReport` (`is_fhir_diagnostic_report_series`).

### Fixed
- **Spool Preservation for `RTSTRUCT` & Workstation Accessibility (`#81`)**:
  - Added `RTSTRUCT` (`1.2.840.10008.5.1.4.1.1.481.3`) to `is_non_pixel_result_sop_class` in `src/spool.rs`.
  - Added `aria-label="Zoom out"` / `"Zoom in"` on `WsiViewerPanel.tsx` and `aria-hidden="true"` on the ROI color swatch in `RtStructDrawer.tsx`.

### Testing & Changed
- **Playwright E2E & WCAG 2.2 AA Coverage (`#81`)**: Added a 14th E2E + Axe WCAG 2.2 AA (`target-size` enabled) + Zero Browser Storage test covering RTSTRUCT overlays, `KeyObjectsDrawer`, `DocumentsDrawer` / inline PDF viewer, and lazy-loaded `WsiViewerPanel`.
- **Integration Test Modularization (`#82`)**: Split `tests/integration_test.rs` (16,837 lines) into cohesive single-binary domain submodules under `tests/integration/` (`common.rs`, `cli.rs`, `clinical_fhir.rs`, `cohort_sql_jobs.rs`, `dicomweb.rs`, `dimse.rs`, `gateway_grpc.rs`, `search_storage.rs`, `security_deid.rs`) preserving all tests verbatim.

## [0.30.0] - 2027-01-01

### Added
- **DICOM Key Object Selection (`KOS`, `1.2.840.10008.5.1.4.1.1.88.59`, `#78`)**:
  - Added `src/kos.rs` implementing PS3.3 TID 2010 / CID 7010 Key Object Selection parsing (`parse_kos_from_dicom_object`), Part-10 creation (`build_kos_part10`), and lossless Part-10 re-encoding (`rebuild_kos_part10`) with 16 standard CID 7010 title codes (including `113000 Of Interest`, `113004 For Teaching`, `113030 Manifest`, and `113031 Signed Manifest` for IHE XDS-I.b interoperability).
  - Added `GET` (`read`) / `POST` (`annotate`) `/api/studies/{study}/key-objects` (with strictly optional de-identification), `GET /api/studies/{study}/key-objects/{series}/{sop}/dicom`, `tomo_kos_created_total`, `kos.created` SSE/webhook events, OpenAPI 3.1 docs, `DEFAULT_C_GET_STORAGE_SOP_CLASSES` registration, and updated the DICOM Conformance Statement (30 Storage SOP Classes).
  - Added accessible `KeyObjectsDrawer` (`web/src/cornerstone/drawers/KeyObjectsDrawer.tsx`) for inspecting key objects, jumping to referenced frames/series, downloading `.dcm` manifests, and flagging active frames, plus a `KO` series card in `NonImagingSeriesView.tsx`.
- **HTTP ETag & `If-None-Match` (`304 Not Modified`) Caching (`#76`)**:
  - Added `src/api/etag.rs` (length-prefixed SHA-256 strong ETag, RFC 9110 §13.1.2 weak-comparison `If-None-Match` matcher, `304 Not Modified` builder), O(1) cached `DicomLanceStore::current_dataset_versions()`, `tomo_http_not_modified_total`, and CORS `If-None-Match` / `ETag` header support.
  - Enabled conditional `304` short-circuiting across WADO-RS metadata (`private, no-cache`, `Vary: Origin, Host`), WADO-RS frames (before Blob V2 reads when no `Range` header), WADO-RS/WADO-URI rendered images, WSI tiles (before Blob V2 reads & JPEG/PNG encoding), and series thumbnails, with automatic Lance dataset version invalidation and PHI-safe `private, max-age=300` headers.

### Performance
- **Web Workstation Bundle Code-Splitting (`#77`)**:
  - Lazy-loaded `DicomWorkspace` (`web/src/App.tsx`) and `WsiViewerPanel` (`web/src/cornerstone/NonImagingSeriesView.tsx`) via `React.lazy` + `<Suspense>`, guarded `purgeCornerstoneMemory()`, and moved unmount cleanup into `DicomWorkspace`.
  - Added Rollup `manualChunks` in `web/vite.config.ts` (`vendor-react`, `vendor-preload`, `vendor-cornerstone-tools`, `vendor-cornerstone-core`, `vendor-vtk`), reducing initial JS payload by 81.8% (`2,293.39 kB` → `416.92 kB` raw; `642.31 kB` → `115.21 kB` gzip) with zero Cornerstone3D/VTK.js `modulepreload` entries in `dist/index.html`.

### Changed
- **Backend Modularization (`#69`, `#70`, `#71`, `#72`)**: Split monolithic `src/api.rs`, `src/dimse.rs`, `src/cli.rs`, and `src/store.rs` into cohesive domain submodule trees (`src/api/`, `src/dimse/`, `src/cli/`, `src/store/`) with 100% preserved public re-exports.
- **Web Workstation Modularization (`#73`, `#74`, `#75`)**: Extracted all 18 modal dialogs from `web/src/App.tsx` (−77.3% lines) into `web/src/components/` and extracted 9 drawers, `GspsOverlayLayer`, `NonImagingSeriesView`, `SliceScrubberBar`, and `workspaceUtils` from `web/src/cornerstone/DicomWorkspace.tsx`.

## [0.29.0] - 2026-12-31

### Added
- **DICOM RT Structure Sets (`RTSTRUCT`, `1.2.840.10008.5.1.4.1.1.481.3`, `#65`)**:
  - Added full PS3.3 RTSTRUCT ingestion (`extract_rtstruct_referenced_series_uids`, `parse_rtstruct_from_dicom_object`), Part-10 creation (`build_rtstruct_part10`), and 3D-to-2D patient-to-pixel projection (`src/rtstruct.rs`).
  - Added `GET` (`read`) / `POST` (`annotate`) `/api/studies/{study}/series/{series}/rtstructs`, OpenAPI 3.1 docs, `tomo_rtstructs_created_total`, zero-PHI `rtstruct_created` audit events, and `rtstruct.created` webhook/SSE events.
  - Added interactive Web Workstation SVG contour overlays (`<polygon>`, `<polyline>`, `<circle>`) with per-ROI visibility checkboxes, color swatches, `RTROIInterpretedType` badges, fill opacity slider, and slice jump controls (`web/src/cornerstone/DicomWorkspace.tsx`).
- **DICOM Encapsulated PDF (`DOC`, `1.2.840.10008.5.1.4.1.1.104.1`, `#66`)**:
  - Added `src/encapsulated_pdf.rs` with `%PDF-` magic validation, `EncapsulatedDocumentLength (0042,0015)` / even-length padding extraction, safe filename sanitization, and Part-10 generation.
  - Stored raw PDF bytes in Lance Blob V2 (`rows: 0, columns: 0`) skipping thumbnail/volumetric/image-embedding pipelines, losslessly restored `(0042,0011)` on Part-10 reconstruction (`src/part10.rs`), and added `1.2.840.10008.5.1.4.1.1.104.1` to `DEFAULT_C_GET_STORAGE_SOP_CLASSES`.
  - Added `GET /api/studies/{study}/documents`, `POST /api/studies/{study}/series/{series}/documents/pdf` (512 MiB limit), `GET /api/studies/{study}/series/{series}/instances/{sop}/pdf`, `tomo_documents_created_total`, `document.created` SSE/webhook events, and a Zero-Browser-Storage inline PDF viewer + upload drawer.
- **DICOM Whole-Slide Imaging Pyramid Tiles (`SM`, `1.2.840.10008.5.1.4.1.1.77.1.6`, `#67`)**:
  - Added `src/wsi.rs` parsing multi-resolution WSI pyramid descriptors (`VOLUME` vs `THUMBNAIL`/`OVERVIEW`/`LABEL`, `downsample`, `pixel_spacing_mm`), resolving both `TILED_SPARSE` (`PlanePositionSlideSequence (0048,021A)`) and `TILED_FULL` tiles, plus a synthetic multi-level H&E Part-10 builder.
  - Added `GET /api/studies/{study}/series/{series}/wsi/pyramid` and O(1) single-tile Lance Blob V2 rendering via `GET /api/studies/{study}/series/{series}/wsi/tiles/{level}/{col}/{row}` (`204 No Content` on missing sparse tiles, `tomo_wsi_tiles_served_total`), excluding `SM` from 3D CT/MR `is_volumetric` classification.
  - Added interactive pan/zoom `WsiViewerPanel` Deep-Zoom tile viewer with level switcher (`L0`..`LN`), drag-to-pan, wheel/button zoom, and revocable `ObjectURL` tile caching (`web/src/cornerstone/WsiViewerPanel.tsx`).

## [0.28.0] - 2026-12-31

### Added
- **Native Object-Store Upload & Remote Read Fallback for `--staging-uri` (`#60`)**:
  - Reuses `lance::io::ObjectStore` for native object-store upload and remote read fallback across `s3://`, `s3a://`, `gs://`, `az://`, `abfs://`, `abfss://`, `file://`, and `memory://` staging URIs while keeping `storage://` prefix-rewrite-only.
  - Added `tomo_spool_staging_uploads_total{outcome="success"|"error"}` and `tomo_spool_staging_uploaded_bytes_total` Prometheus metrics, Helm/deployment documentation, and live MinIO integration coverage (`src/spool.rs`, `src/metrics.rs`, `src/cli.rs`, `src/grpc.rs`, `tests/s3_integration.rs`).
- **DICOM Storage Commitment Push Model (`#61`)**:
  - Implemented `1.2.840.10008.1.20.1` `N-ACTION` / `N-EVENT-REPORT` SCP and SCU helpers (`send_storage_commitment` / `send_storage_commitment_to_destination`) supporting both reverse-association (PS3.4 J.3.3.1.1) and same-association (PS3.4 J.3.3.1.2) callbacks.
  - Backed commitments by durable `DicomLanceStore::find_committed_sops` and `StudySpooler::find_durable_sops` verification with zero-PHI audit/metrics and `storage.committed` webhooks (`src/dimse.rs`, `src/store.rs`, `src/spool.rs`).
- **IHE RAD SWF.b Clinical DIMSE Services — MWL SCP & MPPS SCP/SCU (`#62`)**:
  - Added Modality Worklist `C-FIND` SCP (`1.2.840.10008.5.1.4.31`) and Modality Performed Procedure Step `N-CREATE` / `N-SET` SCP & SCU (`1.2.840.10008.3.1.2.3.3`) synchronized with the shared `UpsWorklist` (`SCHEDULED` → `IN PROGRESS` → `COMPLETED`/`CANCELED`).
  - Added durable `mpps_records.json` persistence, duplicate (`0x0111`) and finalized (`0x0110`) guards, read-only `GET /api/gateway/mpps`, and zero-PHI `mpps.created` / `mpps.updated` webhooks (`src/dimse.rs`, `src/ups.rs`, `src/api.rs`, `src/cli.rs`, `src/metrics.rs`, `src/openapi.rs`).
- **Expanded PS3.15 Table E.1-1 De-Identification, CID 7050 & Strictly Opt-In Pixel PHI Redaction (`#63`)**:
  - Expanded PS3.15 Table E.1-1 direct-PHI, Action `Z` (`ContentCreatorName`), and UID-remap coverage while preserving mandatory Type 1/2 IOD attributes, and emitted CID 7050 `DeidentificationMethodCodeSequence (0012,0064)`.
  - Added optional repeating Curve (`50xx,xxxx`) and Overlay (`60xx,xxxx`) scrubbing (`scrub_overlays_and_curves`) and strictly opt-in uncompressed 8/16-bit grayscale/RGB pixel redaction (`--deid-mask-rect`, `--deid-mask-burned-in-pct` / `DEID_MASK_BURNED_IN_PCT`, policy JSON, and `POST /api/deid/preview` flags).
  - Kept all de-identification (`enabled = false`) and pixel masking (`mask_pixel_rects = []`, `auto_mask_burned_in_banner_pct = None`) disabled by default (`src/deid.rs`, `src/api.rs`, `src/cli.rs`).

## [0.27.0] - 2026-12-30

### Added
- **gRPC Gateway Production Hardening & Web Console (`#56`)**:
  - Added async OIDC/JWKS + RBAC + tenant-claim authentication parity on gRPC (`src/grpc.rs`) alongside TLS/mTLS (`--gateway-grpc-tls-cert`, `--gateway-grpc-tls-key`, `--gateway-grpc-tls-client-ca` / `GATEWAY_GRPC_TLS_*`) with ALPN `h2`.
  - Added standard `grpc.health.v1.Health` service (`proto/grpc/health/v1/health.proto`) and resumable `WatchAssembledStudies` streaming with `since_assembled_at_micros` replay buffer (`src/spool.rs`, `src/grpc.rs`).
  - Added outbound SSRF protection (`--block-private-outbound` / `BLOCK_PRIVATE_OUTBOUND`, `src/webhooks.rs`), scoped HTTP body limits (`8 MiB` JSON/control-plane default vs `512 MiB` binary ingest), and an unauthenticated `GET /readyz` readiness probe (`src/api.rs`, `src/openapi.rs`).
  - Updated `Dockerfile`, Helm chart (`deploy/helm/tomo/`), CI, and docs with gRPC/TLS/readiness/security wiring.
  - Added Gateway Web Console panels for Calling-AE allowlist management, per-peer egress policies, outbound writeback queue monitoring + dead-letter retry, and MWL `C-FIND` queries (`web/`).
- **Operational Resilience (`#57`)**:
  - Persisted runtime webhook targets atomically (`0o600` on Unix) to `<data_dir>/webhooks.json` with `tomo doctor` validation (`src/webhooks.rs`, `src/cli.rs`).
  - Added `O(1)`-memory streaming audit hash-chain verification and optional `--audit-max-bytes` / `AUDIT_MAX_BYTES` log rotation linked via `audit_log_rotated` genesis checkpoints (`src/audit.rs`, `src/cli.rs`, Helm).
  - Added zero-downtime TLS/mTLS certificate hot-reload (`ReloadableTlsAcceptor`) for both DIMSE SCP (`src/dimse.rs`) and gRPC (`src/grpc.rs`).
- **Horizontal Read-Replica Scaling & Restart-Safe Outbound Auth (`#58`)**:
  - Added Lance dataset handle cache TTL refresh (`--dataset-cache-ttl-ms` / `DATASET_CACHE_TTL_MS`, `src/store.rs`).
  - Added `--read-only` / `READ_ONLY` replica mode blocking HTTP (`403 Forbidden`) and gRPC (`FailedPrecondition`) writes, surfacing `read_only` on `/api/stats`, and enabling multi-replica `RollingUpdate` deployments in Helm (`readOnlyReplica`).
  - Added restart-safe env-based STOW-RS bearer token fallback (`STOW_BEARER_TOKEN_<NORMALIZED_AE>` then `STOW_DEFAULT_BEARER_TOKEN`) on queued retries without persisting secrets to disk (`src/outbound_queue.rs`).

### Fixed
- **Outbound Queue Metrics Race (`#58`)**: Updated Prometheus delivery and queue-depth metrics inside the queue lock before async payload directory cleanup so concurrent `/metrics` scrapes immediately reflect `delivered` state (`src/outbound_queue.rs`).

## [0.26.1] - 2026-12-23

### Added
- **DICOM PS3.2, IHE & Protobuf Conformance Suite (`#45`)**:
  - Added the DICOM PS3.2 Conformance Statement (`docs/DICOM_CONFORMANCE_STATEMENT.md`).
  - Added a 6-pillar CI conformance suite (`scripts/conformance.sh`, `tests/conformance_test.rs`, `proto/buf.yaml`) covering `buf lint`, DCMTK DIMSE across 4 transfer syntaxes, `wlmscpfs` Modality Worklist (IHE RAD SWF.b), BCP 195 TLS/mTLS, `dciodvfy` + `dcsrdump` IOD validation, and live Orthanc (`26.12.0`) cross-PACS interoperability.

### Fixed
- **DIMSE UTF-8 Character Set (`#45`)**: Preserved `SpecificCharacterSet = ISO_IR 192` on DIMSE `C-FIND` responses (`src/dimse.rs`).
- **DICOM PS3.3 IOD Compliance (`#45`)**:
  - Re-packed `BINARY` SEG frames to 1-bit (`BitsAllocated=1`, `BitsStored=1`, `HighBit=0`) during Part-10 reconstruction (`src/part10.rs`).
  - Added missing mandatory PS3.3 attributes across CT/MR/SEG/SR/TID 1500 SR/GSPS/SC (`src/phantom.rs`, `src/sr.rs`, `src/gsps.rs`, `src/sc.rs`, `src/api.rs`), including `PatientPosition`, `AcquisitionNumber`, `ReferencedPerformedProcedureStepSequence`, `LossyImageCompression`, `DimensionOrganizationSequence`, `DimensionIndexSequence`, `FrameContentSequence`, `DisplayedAreaSelectionSequence`, `GraphicLayerSequence`, `PatientOrientation`, `SourceImageSequence`, and `ReferencedInstanceSequence`, and gated `ReferencedFrameNumber (0008,1160)` to multi-frame SOP classes.
- **DICOM PS3.15 De-identification Compliance (`#45`)**: Replaced 5 Type 2 tags (`PatientBirthDate`, `PatientSex`, `StudyTime`, `ReferringPhysicianName`, `StudyID`) with zero-length values per Table E.1-1 Action `Z` instead of removing them, and switched to `update_meta` so Group `0002` length recalculates cleanly (`src/deid.rs`).

## [0.26.0] - 2026-12-22

### Added
- **gRPC Protobuf Gateway Control Plane (`#41`)**:
  - Added `proto/opentomo/gateway/v1/gateway.proto` and `src/grpc.rs` implementing the 15-RPC `opentomo.gateway.v1.GatewayService` via `tonic` and `prost` (`build.rs` compiles protos with `tonic-build` / `protoc`).
  - Added RPCs for status, peer management (`UpsertPeer`, `DeletePeer`, `TestPeer`, `ReplaceCallingAes`), peer policies (`GetPeerPolicy`, `UpsertPeerPolicy`, `DeletePeerPolicy`), outbound routing (`EnqueueOutbound`, `GetOutboundStatus`, `RetryOutboundJob`), prefetch (`TriggerPrefetch`), MWL query (`QueryMwl`), and spool flush (`FlushSpool`).
  - Added `--gateway-grpc-port <PORT>` CLI flag and `GATEWAY_GRPC_PORT` environment variable to serve the gRPC listener alongside HTTP and DIMSE (`serve_with_gateway_services_and_grpc`).
  - Added server-streaming `WatchAssembledStudies` RPC emitting real-time `AssembledStudyEvent` notifications as studies finish spooling.

## [0.25.0] - 2026-12-22

### Changed (Breaking)
- **Complete Internal Rename (`dicom-lance` → `tomo`, `#38`)**:
  - Renamed Rust crate and binaries to `tomo` and `tomo-bench` (removed duplicate `src/bin/tomo.rs` and legacy Docker symlink).
  - Renamed Prometheus metrics prefix (`dicom_lance_*` → `tomo_*`), default DIMSE AE title (`DICOMLANCE` → `TOMO`), WADO/STOW boundaries & export/ZIP filenames (`tomo-*`), default de-identification salt, OTLP tracer/service name, OpenAPI explorer title, FHIR software name, NIfTI description, and OIDC role prefix (`tomo:` only).
  - Moved Kubernetes manifest (`deploy/k8s/dicom-lance.yaml` → `deploy/k8s/tomo.yaml`) and Helm chart (`deploy/helm/dicom-lance/` → `deploy/helm/tomo/`).
  - Renamed web package (`dicom-lance-viewer` → `tomo-viewer`) and Python embedding package (`dicom-lance-embed` / `dicom_lance_embed` → `tomo-embed` / `tomo_embed`, `DICOM_LANCE_BIN` → `TOMO_BIN`).

### Added
- **Refreshed Workstation Preview & Grouped Dependabot (`#38`)**:
  - Re-captured `docs/preview.png` (`1600×900`) showing the new Tomo header icon mark, Gateway/Run AI/Save SC actions, acquisition metadata, Chest CT SEG overlay, and HU Histogram.
  - Grouped weekly Dependabot updates for `cargo`, `npm` (`/web`), and `github-actions` in `.github/dependabot.yml`.

### Dependencies
- Upgraded GitHub Actions workflow pins (`#39`), `/web` dev dependencies (`#40`, `jsdom 31.3.0` `#21`, `vitest 5.1.2` `#16`), `opentelemetry-otlp 0.33.1` (`#19`), `sha2 0.11.1` (`#27`), and `tower-http 0.7.1` (`#29`).

## [0.24.1] - 2026-12-22

### Fixed
- **Gateway Review Hardening (`#37`)**:
  - Bounded `StudySpooler`'s in-memory `hash_to_study_uid` cache by `max_history_entries` (evicting alongside `assembled_history` and capping manifest-resolved inserts) while preserving `manifest.json` fallback lookup.
  - Added `OutboundQueue::find_idempotent()` fast-path in `POST /api/gateway/outbound`, post-write TOCTOU orphan cleanup in `enqueue()`, and an `in_flight` guard in `process_due_once()` to prevent duplicate concurrent deliveries.
  - Aligned `GET /api/gateway/peers/{ae}/policy` RBAC to `Role::Read` to match the OpenAPI spec while keeping policy mutations and peer management routes at `Role::Admin`.
  - Made `PeerEgressPolicyRegistry::upsert()` and `remove()` atomic (persist-before-swap) and synchronized `PhotometricInterpretation` (plus `PlanarConfiguration = 0` for multi-sample interleaved frames) during egress pixel-data transcoding.
  - Fell back to `--spool-dir` when `store.local_root_dir()` is unavailable so `gateway_peers.json`, `calling_aes.json`, and `peer_policies.json` persist across restarts in object-storage staging deployments.

## [0.24.0] - 2026-12-22

### Added
- **Gateway Staging URI Prefix, Zero-PHI Series Webhook Summary & Hash Lookup (`#6`)**:
  - Added `--staging-uri` / `STAGING_URI` to emit object-storage `manifest_claim_uri` values, zero-PHI series summaries on `study.assembled` webhooks, and `study_uid_sha256` lookup with staging-mode fallback on `/route` and `/prefetch`.
- **Hot-Reloadable Calling-AE Allowlist, Multi-Called-AE & Durable Outbound Queue (`#7`)**:
  - Added atomic `<data_dir>/calling_aes.json` `CallingAeRegistry` management, comma-separated Called-AE titles, and a durable WAL-backed outbound writeback queue with exponential backoff and dead-letter recovery.
- **MWL `C-FIND` SCU & Per-Peer Egress Policies (`#8`)**:
  - Added `src/mwl.rs` (`MODALITY_WORKLIST_FIND_UID` `1.2.840.10008.5.1.4.31`) `C-FIND` SCU helpers and durable per-peer outbound tag coercion and transfer-syntax transcoding policies.
- **Tomo Branding, GitHub Pages Site & Community Health Polish (`#5`, `#9`)**:
  - Added the Tomo icon suite, web favicon, GitHub Pages site, Apache-2.0 license fixes, and community health files (removing stale public `dicom-lance` references).

## [0.23.0] - 2026-12-20

### Added
- **Offline DICOM Header Inspector (`tomo dump`) & Offline Lance v2.2 Batch Ingestor (`tomo ingest`) (`src/cli.rs`, `tests/integration_test.rs`, `.github/workflows/ci.yml`, `README.md`, `docs/DEPLOYMENT.md`)**:
  - Added pure-Rust recursive Part-10 tag/VR/value inspection (with PHI redaction, `--json`, and private-tag/pixel-data omission) and direct offline Lance v2.2 batch ingestion (`--deid-profile`, `--salt`, `--tags`, `--dry-run`, `--json`) without a running server.
- **Offline Lakehouse & NIfTI-1 Exporter (`tomo export`) (`src/cli.rs`, `tests/integration_test.rs`, `.github/workflows/ci.yml`, `README.md`, `docs/DEPLOYMENT.md`)**:
  - Added direct offline cohort export to Apache Parquet, Arrow IPC, CSV, and NDJSON plus 3D NIfTI-1 (`.nii` / `.nii.gz`) volumetric series export directly from local or object-store Lance v2.2 datasets.

### Fixed
- **Workstation SSE Status-Banner Race Condition (`web/src/statusMessage.ts`, `web/src/App.tsx`, `web/src/__tests__/statusMessage.test.ts`)**:
  - Preserved explicit user action status banners (e.g. bulk tagging, AI inference, Secondary Capture, prior prefetch, deletion) across debounced background SSE catalog refreshes while still updating generic catalog counts.

## [0.22.0] - 2026-12-20

### Added
- **Offline HIPAA / DICOM PS3.15 De-Identification CLI (`tomo deid`) (`src/cli.rs`, `tests/integration_test.rs`, `.github/workflows/ci.yml`, `README.md`, `docs/DEPLOYMENT.md`)**:
  - Added pure-Rust offline de-identification supporting all 4 PS3.15 profiles (`basic`, `retain_longitudinal_dates`, `retain_safe_private`, `research_custom`), custom JSON `--policy`, fail-closed salt guard (`DEID_SALT` / `--salt` / `--allow-default-salt`), disjoint output-path protection, PHI-free `<output>/<study_uid>/<series_uid>/<sop_uid>.dcm` layout, and `--dry-run --json`.
- **Pure-Rust DICOM `C-FIND` Query CLI (`tomo find`) (`src/cli.rs`, `tests/integration_test.rs`, `.github/workflows/ci.yml`, `README.md`, `docs/DEPLOYMENT.md`)**:
  - Added standalone `findscu` replacement supporting `PATIENT` (Patient Root) and `STUDY` / `SERIES` / `IMAGE` (Study Root) queries over plain TCP, `tls://`, and mTLS with `--limit`, `--redact-phi`, and `--json`.
- **Pure-Rust DICOM `C-GET` Retrieve CLI (`tomo get`) & TLS/Multi-TS `C-GET` SCU (`src/dimse.rs`, `src/cli.rs`, `tests/integration_test.rs`, `.github/workflows/ci.yml`, `README.md`, `docs/DEPLOYMENT.md`)**:
  - Added `send_c_get_to_destination`, `DEFAULT_C_GET_STORAGE_SOP_CLASSES` (28 clinical & AI SOP classes), `DEFAULT_C_GET_TRANSFER_SYNTAXES` (10 uncompressed & compressed syntaxes), and `tomo get` (`STUDY`, `SERIES`, `IMAGE` auto-inference, required `--study-uid`, PHI-free UID output tree, TCP/TLS/mTLS, `--json`).

## [0.21.0] - 2026-12-19

### Added
- **Durable Runtime Gateway Peer Registry CRUD & Workstation UI (`src/peers.rs`, `src/api.rs`, `src/cli.rs`, `src/openapi.rs`, `web/src/api/client.ts`, `web/src/App.tsx`, `web/src/styles.css`, `tests/integration_test.rs`, `web/e2e/viewer.spec.ts`)**:
  - Added `POST /api/gateway/peers` and `DELETE /api/gateway/peers/{ae}` (`Admin` role) with atomic `<data_dir>/gateway_peers.json` persistence (static CLI/env peers remain immutable), `"gateway.peers_updated"` SSE broadcast event, credential redaction, and Workstation **Add Peer** / **Remove** controls in the **Gateway** modal.
- **Enterprise Helm Chart Parity (`deploy/helm/dicom-lance/values.yaml`, `deploy/helm/dicom-lance/templates/deployment.yaml`, `deploy/helm/dicom-lance/templates/secret.yaml`, `docs/DEPLOYMENT.md`)**:
  - Added Helm chart configuration parity for `rbac.disableStaticTokens`, `oidc.tenantClaim`, `oidc.expectedTenant`, `audit.stdoutJson`, `otlp.endpoint`, `storage.{warehouseUri,tenantSlug,registerLanceNamespace}`, and `embedder.{url,model,apiKey}`.
- **Pure-Rust Operational & DICOM Transfer CLI (`tomo doctor`, `tomo echo`, `tomo send`) (`src/cli.rs`, `tests/integration_test.rs`, `.github/workflows/ci.yml`, `README.md`, `docs/DEPLOYMENT.md`)**:
  - Added `tomo doctor` for strictly read-only offline inspection of Lance v2.2 datasets, SHA-256 audit hash-chain integrity, WAL spooler state, and persisted runtime JSON stores (`--json`).
  - Added `tomo echo` standalone DICOM `C-ECHO` verification probe supporting plain TCP, `tls://host:port[?sni=...]`, and mTLS.
  - Added `tomo send` batched recursive DICOM Part-10 push utility supporting both DIMSE `C-STORE` (TCP/TLS/mTLS) and DICOMweb `STOW-RS` (`stow://`, `stows://`, `http://`, `https://`) with zero PHI output and secret/URL redaction.

## [0.20.0] - 2026-12-19

### Added
- **Acquisition Metadata Search Facets, Header Inspector & Cohort Analytics (`src/store.rs`, `src/api.rs`, `src/phantom.rs`, `src/openapi.rs`, `web/src/api/client.ts`, `web/src/cornerstone/DicomWorkspace.tsx`, `web/src/cornerstone/cohortCharts.ts`, `web/src/App.tsx`, `web/src/styles.css`, `tests/integration_test.rs`, `web/e2e/viewer.spec.ts`)**:
  - Exposed `manufacturer`, `institution`, `protocol`, `kernel`, `slice_thickness_max_mm`, and `ctdi_vol_max` query/JSON facets on `/api/search` (`GET`/`POST`), surfaced all 12 promoted `v0.18` acquisition fields on `SeriesSummary` and phantom seeds, added the Workstation **Acquisition** metadata grid in the Header inspector, and added **Manufacturer & Protocol** + **Acquisition QC** breakdowns to the **Cohort Analytics** modal.
- **Live Zero-PHI Gateway & Spool Observability (`src/spool.rs`, `src/metrics.rs`, `src/api.rs`, `src/cli.rs`, `src/openapi.rs`, `web/src/api/client.ts`, `web/src/App.tsx`, `web/src/styles.css`, `tests/integration_test.rs`, `web/e2e/viewer.spec.ts`)**:
  - Added `GET /api/gateway/status` (`Read` role) reporting DIMSE/TLS/mTLS listener posture, allowed calling AEs, durable WAL spooler inflight bytes/utilization/studies and recent assemblies (SHA-256 hashes only, zero PHI), credential-redacted DIMSE/STOW-RS peers, and live gateway Prometheus counters, surfaced in the Workstation **Gateway** native `<dialog>` modal with live SSE auto-refresh on `study.assembled` and `prefetch.completed`.
- **Gateway Control Plane: Live Peer `C-ECHO`/STOW-RS Probes & Admin Spool Flush (`src/dimse.rs`, `src/spool.rs`, `src/auth.rs`, `src/metrics.rs`, `src/api.rs`, `src/openapi.rs`, `web/src/api/client.ts`, `web/src/App.tsx`, `web/src/styles.css`, `tests/integration_test.rs`, `tests/pbt_hegel.rs`, `web/e2e/viewer.spec.ts`)**:
  - Added `POST /api/gateway/peers/{ae}/test` (`Admin` role) for live 5s-bounded DIMSE `C-ECHO` (TCP/TLS/mTLS) and STOW-RS `OPTIONS` connectivity probes (`dicom_lance_gateway_peer_tests_total`), `POST /api/gateway/spool/flush` (`Admin` role) to force-assemble all or a single inflight study by 64-hex `study_uid_hash` (`dicom_lance_spool_manual_flushes_total`), and interactive **Test**, `Pass/Fail · Xms` badges, **Flush All**, and per-study **Flush** controls in the Workstation **Gateway** modal.

## [0.19.0] - 2026-12-18

### Added
- **Prior-Study DIMSE Prefetch Engine (`src/prefetch.rs`, `src/dimse.rs`, `src/api.rs`, `src/cli.rs`, `src/auth.rs`, `src/metrics.rs`, `src/openapi.rs`, `src/webhooks.rs`, `deploy/helm/dicom-lance/`, `docs/DEPLOYMENT.md`, `web/`)**:
  - Added automated and on-demand DIMSE `C-FIND`/`C-MOVE` prior-study retrieval (`--prefetch-auto`, `--prefetch-source-ae`, `--prefetch-move-dest-ae`, `--prefetch-max-priors`, `--prefetch-lookback-days`, `--prefetch-no-match-modality`, `--prefetch-no-match-body-part`), `POST /api/studies/{study}/prefetch` (`Annotate` role with `dry_run` preview), `"prefetch.completed"` webhook/SSE event, `study_prefetched` audit event, `dicom_lance_prefetch_runs_total` / `dicom_lance_prefetch_priors_moved_total` Prometheus metrics, Helm `prefetch.*` configuration, and the Workstation **Fetch Priors** modal.
- **1-Click Longitudinal Compare Prior 2-Up Workflow (`web/src/cornerstone/priorPairing.ts`, `web/src/cornerstone/DicomWorkspace.tsx`, `web/src/App.tsx`, `web/src/__tests__/priorPairing.test.ts`, `web/e2e/viewer.spec.ts`)**:
  - Added deterministic prior-series pairing (`selectBestPriorSeries`), a 1-click **Compare Prior** longitudinal 2-Up button, and comprehensive unit + Playwright E2E coverage.
- **Workstation Secondary Capture (`SC`) Export Modal & Gateway/Prefetch Telemetry Pills (`web/src/api/client.ts`, `web/src/App.tsx`, `web/src/__tests__/client.test.ts`, `web/e2e/viewer.spec.ts`)**:
  - Added the topbar **Save SC** button and native `<dialog>` export modal supporting optional burned-in bounding boxes (`POST /api/studies/{study}/series/{series}/secondary-capture`), `DIMSE TLS` and `Prefetch` topbar telemetry pills, and live `sc.created` SSE/webhook refresh.
- **Bounded DIMSE Spool Memory & Inflight Backpressure (`src/spool.rs`, `src/cli.rs`, `deploy/helm/dicom-lance/`, `tests/integration_test.rs`)**:
  - Added bounded assembled study history (`--spool-max-history-entries` / `SPOOL_MAX_HISTORY_ENTRIES`) and atomic inflight byte caps (`--spool-max-inflight-bytes` / `SPOOL_MAX_INFLIGHT_BYTES`, Helm `dimse.spool.*`).

### Changed
- **Accelerated & Hardened Multi-Arch Release Pipeline (`.github/workflows/release.yml`)**:
  - Cross-compiled `x86_64-apple-darwin` CLI binaries on Apple Silicon (`macos-latest`) with `MACOSX_DEPLOYMENT_TARGET=11.0`, `SDKROOT`, `lipo -archs` exact-arch verification, `otool -L` checks rejecting `/opt/homebrew` and `/usr/local` dylibs, Homebrew auto-update disabled, and hardened release artifact retention & completeness checks.

## [0.18.0] - 2026-12-14

### Added
- **Acquisition Metadata Promotion, Nested Functional Groups & v0.17→v0.18 Lance Schema Evolution (`src/dicom_ingest.rs`, `src/schema.rs`, `src/qido.rs`, `src/store.rs`)**:
  - Promoted `12` scalar acquisition columns (`study_time`, `institution_name`, `station_name`, `device_serial_number`, `manufacturer`, `manufacturer_model_name`, `scanner_software_version`, `protocol_name`, `convolution_kernel`, `reconstruction_method`, `slice_thickness_mm`, `ctdi_vol`) plus `referenced_series_uids` (`(0008,1115)`) onto `dicom_series.lance`, with nested `(5200,9229)` Shared Functional Groups extraction and automatic v0.17→v0.18 schema evolution on write.
- **DIMSE Calling-AE Allowlist, Streaming PDV Ingest Modes & Durable WAL Study Spooler (`src/dimse.rs`, `src/spool.rs`, `src/cli.rs`, `src/metrics.rs`, `src/webhooks.rs`)**:
  - Added repeatable `--dimse-allowed-calling-ae` (`DIMSE_ALLOWED_CALLING_AES`), `--ingest-mode` (`lance`, `header_only`, `staging`, `both`), durable WAL study assembly (`--spool-dir`, `--spool-grace-ms`, `--spool-idle-ms`, `--spool-max-wait-ms`), `"study.assembled"` webhook/SSE event, and `dicom_lance_study_complete_duration_seconds_*` / `dicom_lance_spool_studies_active` Prometheus metrics.
- **DICOM Secondary Capture (`SC`) Encoder & Outbound STOW-RS Routing (`src/sc.rs`, `src/stow_client.rs`, `src/api.rs`, `src/render.rs`, `src/metrics.rs`, `src/openapi.rs`, `src/webhooks.rs`)**:
  - Added `POST /api/studies/{study}/series/{series}/secondary-capture` (`Annotate` role, `"sc.created"` event, `dicom_lance_sc_created_total`) and outbound STOW-RS routing destinations via `--stow-dest` / `STOW_DESTINATIONS` (`stow://`, `stows://`, `http://`, `https://`, `dicom_lance_stow_pushes_total`).
- **Warehouse Storage Env Parity, `cloud-all` Feature & Opt-In `DirectoryNamespace` (`Cargo.toml`, `src/store.rs`, `src/cli.rs`)**:
  - Added `--warehouse-uri` (`LANCE_WAREHOUSE_URI` with `storage://` URI translation), `--tenant-slug` (`TENANT_SLUG`), `cloud-all` Cargo feature (`cloud-s3` + `cloud-gcs` + `cloud-azure`), and opt-in `--register-lance-namespace` (`lance-namespace` / `lance-namespace-impls` `DirectoryNamespace` registration).
- **OIDC Tenant Claims, Startup Security Guards, Zero-PHI Stdout Audit & Optional OTLP Tracing (`src/auth.rs`, `src/audit.rs`, `src/cli.rs`, `src/deid.rs`, `Cargo.toml`)**:
  - Added `--oidc-tenant-claim` (`OIDC_TENANT_CLAIM`), fail-closed `--expected-tenant` (`EXPECTED_TENANT`), `--disable-static-tokens` (`DISABLE_STATIC_TOKENS`) + non-loopback default de-ID salt startup guards, `--audit-stdout-json` zero-PHI structured JSON stdout audit emission, and optional `--features otlp` + `--otlp-endpoint` (`OTEL_EXPORTER_OTLP_ENDPOINT`).
- **Pluggable Web API Client & Cornerstone Header Hooks (`web/src/api/client.ts`, `web/src/cornerstone/init.ts`, `web/src/cornerstone/DicomWorkspace.tsx`)**:
  - Added `configureApiClient` (`resetApiClientConfig`, `getApiBaseUrl`, `getCornerstoneWithCredentials`, `resolveApiUrl`, `resolveApiOrigin`) supporting custom `fetch`, `baseUrl`, and dynamic Cornerstone image-loader header hooks.

## [0.17.0] - 2026-12-12

### Added
- **Interactive AI Inference Runner (`src/inference.rs`, `src/api.rs`, `src/cli.rs`, `src/auth.rs`, `src/metrics.rs`, `src/webhooks.rs`, `src/openapi.rs`, `deploy/helm/dicom-lance/`, `web/`)**:
  - Added built-in CPU lesion/tissue segmentation models alongside optional remote HTTP NIfTI inference workers (`--inference-url` / `INFERENCE_URL`, `--inference-token` / `INFERENCE_TOKEN`, and Helm `inference.*` values).
  - Exposed `GET /api/inference/models` (`Read` role) and `POST /api/studies/{study}/series/{series}/inference` (`Annotate` role), automatically generating paired `DICOM SEG` + `TID 1500` `Comprehensive SR` series, optionally completing linked UPS-RS workitems, recording `dicom_lance_inference_runs_total`, emitting `"inference.completed"` SSE/webhook events, and adding the Workstation **Run AI** modal.
- **DICOM GSPS (`PR`), HL7 FHIR R4 `Task` <-> UPS-RS Sync & WADO-RS JPEG Baseline (`src/gsps.rs`, `src/fhir.rs`, `src/codecs.rs`, `src/dicom_ingest.rs`, `src/store.rs`, `src/api.rs`, `web/`)**:
  - Added Grayscale Softcopy Presentation State (`PR`) parsing/building (`src/gsps.rs`), persisting `GspsSummary` JSON on `dicom_series.sr_text` (keeping `dicom_frames.lance` strictly pixel-frames-only), `GET/POST /api/studies/{study}/series/{series}/presentation-states`, `dicom_lance_gsps_created_total`, `"gsps.created"` SSE/webhook events, and Workstation **GSPS** drawer + overlay annotations.
  - Added bidirectional HL7 FHIR R4 `Task` <-> DICOMweb UPS-RS worklist sync (`GET/POST /fhir/Task`, `GET/PUT /fhir/Task/{id}`, updated `/fhir/metadata` `CapabilityStatement`, and `DiagnosticReport` guards excluding `PR`/`SEG`).
  - Added WADO-RS JPEG Baseline (`1.2.840.10008.1.2.4.50` / `image/jpeg`) frame transcoding (`src/codecs.rs`, `src/store.rs`, `src/api.rs`).
- **Apache Arrow IPC Cohort Export, Durable Saved SQL Queries & Cohort Analytics Modal (`src/export.rs`, `src/sql.rs`, `src/api.rs`, `web/src/cornerstone/cohortCharts.ts`, `web/src/App.tsx`)**:
  - Added zero-copy Apache Arrow IPC file export (`?format=arrow` / `?format=ipc` and `Accept: application/vnd.apache.arrow.file`) on `/api/export/series` and `/api/export/frames`.
  - Added `SavedSqlStore` persisted at `<data_dir>/saved_sql_queries.json`, `GET/POST /api/sql/saved`, and `DELETE /api/sql/saved/{id}`, wired into the Workstation **SQL Explorer** modal.
  - Added interactive SVG **Cohort Analytics** modal (`web/src/cornerstone/cohortCharts.ts`, native `<dialog closedby="any">`, clickable modality filter pivots, semantic modality breakdown table, and 1-click Arrow/Parquet quick exports).

### Changed
- **Refreshed Workstation Screenshot & Re-Run Release Benchmarks (`docs/preview.png`, `BENCHMARKS.md`, `README.md`)**:
  - Re-captured `1600×900` `docs/preview.png` against the live seeded release `tomo` workstation displaying the Chest CT RUL Nodule `DICOM SEG` overlay, HU Histogram drawer, Cine controls, `GSPS`, `Analytics`, `Worklist`, and `Run AI`.
  - Re-ran all three release benchmarks (`128x128` 10,240 frames, `512x512` 4,096 frames, and `pylance` vs SQLite+raw `2,048 × 512x512`) sequentially on Apple M2 (`8` cores, `24 GiB` RAM) and updated `BENCHMARKS.md` and `README.md`.

## [0.16.0] - 2026-12-07

### Added
- **Bidirectional NIfTI-1 (`.nii.gz`) AI Segmentation Interop (`src/nifti.rs`, `src/store.rs`, `src/api.rs`, `web/`)**:
  - Added 3D CT/MR volume reconstruction & gzipped NIfTI-1 export (`GET /api/studies/{study}/series/{series}/nifti`, `application/gzip`) with LPS→RAS `sform` affine matrices and consistent `Int16`/`Float32` rescale normalization, plus label-map NIfTI-1 mask import back into `DICOM SEG` (`POST /api/studies/{study}/series/{series}/segmentations/nifti`, emitting `"seg.imported"` webhook/SSE events).
  - Added **Export .nii.gz** and **Import NIfTI Mask** modal controls per volumetric series in the workstation sidebar.
- **Read-Only HL7 FHIR R4 Imaging Bridge (`src/fhir.rs`, `src/api.rs`, `src/metrics.rs`, `src/openapi.rs`)**:
  - Added `GET /fhir/metadata` (`CapabilityStatement`), `GET /fhir/ImagingStudy` + `GET /fhir/ImagingStudy/{id}`, and `GET /fhir/DiagnosticReport` + `GET /fhir/DiagnosticReport/{id}` (`Role::Read`, `application/fhir+json`) supporting search filters and linking directly to DICOMweb WADO-RS endpoints.
- **DICOMweb UPS-RS AI & Clinical Worklist (`src/ups.rs`, `src/api.rs`, `src/cli.rs`, `deploy/helm/dicom-lance/`, `web/`)**:
  - Added `UpsWorklistStore` with atomic persistence (`--ups-worklist-path` / `UPS_WORKLIST_PATH`), strict state transitions (`SCHEDULED` → `IN PROGRESS` → `COMPLETED` / `CANCELED`) enforcing `transaction_uid`, optional auto-enqueue on ingest (`--ups-auto-enqueue`, `--ups-auto-label`), `/dicomweb/workitems*` + `/api/workitems*` endpoints, `"workitem.created"`/`"workitem.updated"` events, and Workstation **Worklist** modal.
- **Apache Parquet Cohort Export & Live SSE Stream (`src/export.rs`, `src/events.rs`, `src/api.rs`, `src/metrics.rs`, `web/`)**:
  - Added `?format=parquet` Snappy-compressed Apache Parquet export (`application/vnd.apache.parquet`) on `/api/export/series` and `/api/export/frames`.
  - Added `EventHub` broadcast hub and authenticated `GET /api/events` SSE endpoint (`dicom_lance_sse_clients_active`, `dicom_lance_sse_events_sent_total`), paired with the topbar `Live` / `Offline` indicator and automatic debounced catalog refresh in the UI.
- **Clinical Cine Loop, HU Histogram, Admin De-ID Preview & Audit Filter/CSV (`web/src/`)**:
  - Added Cine playback (`web/src/cornerstone/cine.ts`, Play/Pause `P`, `4–24` fps, `Loop` / `Boomerang` modes) and accessible SVG HU/Intensity Histogram drawer (`web/src/cornerstone/histogram.ts`, `I` shortcut, active W/L band, `Min`/`Max`/`Mean ± SD`/`P5–P95`).
  - Added Admin **De-ID Preview** dry-run modal (`previewDeidPolicy` -> `POST /api/deid/preview`) and **Audit Log** search/outcome/role filtering plus RFC 4180 CSV download (`buildAuditLogCsv`).

## [0.15.0] - 2026-12-06

### Added
- **Event-Driven AI Pipeline Webhooks (`src/webhooks.rs`, `src/api.rs`, `src/auth.rs`, `src/dimse.rs`, `src/metrics.rs`, `src/openapi.rs`, `src/cli.rs`, `deploy/helm/`, `web/`)**:
  - Added asynchronous HTTP webhook dispatcher emitting `study.ingested` (HTTP upload, directory, STOW-RS, seed, and DIMSE `C-STORE`), `sr.created`, `study.deleted`, `series.deleted`, `retention.completed`, and `webhook.test` events with RFC 2104 `X-Tomo-Signature-256: sha256=<hex>` HMAC-SHA256 signatures, exponential backoff retries, Admin `/api/webhooks` CRUD + `/test` endpoints, `dicom_lance_webhook_deliveries_total` Prometheus metric, `--webhook-url`/`--webhook-secret`/`--webhook-events` (`WEBHOOK_URL`, `WEBHOOK_SECRET`, `WEBHOOK_EVENTS`), and Workstation **Webhooks** modal.
- **Self-Contained Interactive OpenAPI Docs (`GET /api/docs`), Installer & Packaging (`src/openapi.rs`, `scripts/install.sh`, `packaging/homebrew/tomo.rb`, `docs/preview.png`)**:
  - Added CDN-free interactive OpenAPI 3.1 API explorer at `GET /api/docs` (Zero Browser Storage, RAM-only Bearer token input, route/tag filters, 1-click Copy `curl`, and live `GET` execution).
  - Added SHA-256 verified cross-platform CLI installer `scripts/install.sh`, Homebrew formula `packaging/homebrew/tomo.rb`, and refreshed `1600×900` workstation `docs/preview.png`.
- **Configurable PS3.15 De-Identification Profiles (`src/deid.rs`, `src/api.rs`, `src/cli.rs`, `deploy/helm/`)**:
  - Added `DeidProfile` (`basic`, `retain_longitudinal_dates`, `retain_safe_private`, `research_custom`), `DeidDateStrategy`, and JSON `DeidPolicyFile` (`--deid-profile` / `DEID_PROFILE`, `--deid-policy` / `DEID_POLICY`) with deterministic salted per-patient calendar date shifting, allowlisted private creator block retention, custom `keep_tags`/`remove_tags` overrides, `deid_profile` in `/api/stats`, and Admin `POST /api/deid/preview` dry-run tag diff endpoint.
- **Workstation 3D Volume Rendering & Clinical Hanging Protocols (`web/src/cornerstone/`)**:
  - Added Cornerstone3D `ViewportType.VOLUME_3D` mode (**3D VR**) with `TrackballRotateTool` (`web/src/cornerstone/volume3d.ts`, `init.ts`) and CT/MR transfer-function presets (`CT-Bone`, `CT-Pulmonary-Arteries`, `CT-Chest-Contrast-Enhanced`, `CT-Lung`, `CT-AAA`, `CT-Soft-Tissue`, `CT-MIP`, `MR-Default`, `MR-Angio`, `MR-T2-Brain`).
  - Added modality and body-part **Hanging Protocols** (`web/src/cornerstone/hangingProtocols.ts`, including `CT Chest Oncology`, `CT Chest 3D VR`, `CT Bone 3D VR`, `Brain MR Review`, `Brain MR 3D VR`, `3D MPR Orthogonal`, and `Standard 2D Stack`) with `Protocol:` indicator and 1-click **Apply Protocol** workflow.

## [0.14.0] - 2026-12-05

### Added
- **Live Lakehouse SQL API & Interactive SQL Explorer (`src/sql.rs`, `src/api.rs`, `src/auth.rs`, `src/metrics.rs`, `src/openapi.rs`, `web/src/`)**:
  - Added read-only `POST /api/sql` (`Role::Read`) powered by embedded **Apache DataFusion** + `LanceTableProvider`, enforcing `validate_readonly_sql`, row caps (`DEFAULT_SQL_MAX_ROWS=500`, `MAX_SQL_MAX_ROWS=5000`), query timeouts (`DEFAULT_SQL_TIMEOUT_MS=15000`, `MAX_SQL_TIMEOUT_MS=60000`, returning `408 Request Timeout`), `json`/`csv` format negotiation, `"sql_query"` audit events, Prometheus route labels, and OpenAPI 3.1 registration.
  - Added workstation **SQL Explorer** modal (`Q` shortcut, `<dialog closedby="any">` + Safari fallback) with 1-click presets (`Cohort Summary`, `3D Geometry QC`, `Embedding Provenance`, `Frame Transfer Syntaxes`), CSV/JSON downloads, responsive sticky-header results table, and Zero Browser Storage.
- **Multi-Arch Releases & Prebuilt `tomo` CLI Binaries (`Dockerfile`, `.github/workflows/release.yml`, `docs/DEPLOYMENT.md`)**:
  - Upgraded `.github/workflows/release.yml` to build native per-architecture GHCR images on `ubuntu-latest` (`linux/amd64`) and `ubuntu-24.04-arm` (`linux/arm64`) merged into a single multi-arch OCI manifest list (`docker buildx imagetools create`).
  - Added native `tomo` CLI release archives for `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`, and `x86_64-apple-darwin` plus verified `tomo-<tag>-SHA256SUMS.txt` published to GitHub Releases.
- **Bidirectional DIMSE TLS, WADO-RS `BulkDataURI` & OHIF v3 Interop (`src/dimse.rs`, `src/store.rs`, `src/api.rs`, `src/cli.rs`, `deploy/helm/`, `examples/ohif-v3/`)**:
  - Added `MoveDestinationTarget`, `parse_move_destination_uri`, `DimseOutboundTlsConfig`, `--dimse-tls-outbound-ca` / `--dimse-tls-outbound-cert` / `--dimse-tls-outbound-key`, and `tls://host:port[?sni=hostname]` routing support in `DIMSE_MOVE_DESTINATIONS` for both `POST /api/studies/{study}/route` and DIMSE `C-MOVE`.
  - Added PS3.18 `"7FE00010"` `BulkDataURI` emission on pixel-bearing WADO-RS metadata responses (`Host` + `X-Forwarded-Proto` origin aware; omitted for non-pixel series) and `GET /dicomweb/studies/{study}/series/{series}/instances/{sop}/bulkdata/{tag}` (`multipart/related` and `application/octet-stream`).
  - Added a drop-in **OHIF Viewer v3** Compose & `app-config.js` example under `examples/ohif-v3/`.
- **Clinical Workstation UX (`web/src/cornerstone/`, `web/src/api/client.ts`, `web/src/styles.css`)**:
  - Upgraded 3D MPR controls to support **Composite**, **MIP**, **MinIP**, and **Average** (`AvgIP`) projection modes alongside a continuous `1–50 mm` slab thickness slider (`web/src/cornerstone/mprProjection.ts`).
  - Enhanced the **Clinical Reports** drawer (`extractMeasurementBadges`, `collectStudySrSummary`) with quantitative lesion/RADS badge pills and study finding totals alongside `Jump to z` slice navigation.
  - Added 1-click **Copy WADO-RS** and **Copy WADO-URI** buttons (`buildWadoRsSeriesMetadataUrl`, `buildWadoUriInstanceUrl`) with accessible external `role="status"` clipboard confirmation.

## [0.13.0] - 2026-12-03

### Added
- **Embedded Apache DataFusion SQL CLI (`src/sql.rs`, `src/cli.rs`, `docs/LAKEHOUSE.md`, `tests/integration_test.rs`, `tests/pbt_hegel.rs`)**:
  - Added the `tomo query [OPTIONS] <SQL>` subcommand (`table` / `json` / `ndjson` / `csv` output formats, `--file`, `--dataset-uri` / `--data-dir`, and Lance time-travel snapshots via `--series-version` and `--frames-version`) powered by embedded **Apache DataFusion** + `LanceTableProvider` directly inside the `tomo` binary with read-only SQL enforcement (`validate_readonly_sql`) and zero Python or external SQL engine required.
- **Native DIMSE TLS & Mutual TLS (`src/dimse.rs`, `src/cli.rs`, `src/api.rs`, `deploy/helm/dicom-lance/`, `compose.yaml`, `docs/DEPLOYMENT.md`)**:
  - Added `DimseTlsConfig`, `DimseTlsClientConfig`, `build_dimse_tls_acceptor`, `build_dimse_tls_connector`, generalized DIMSE SCP association/command streams over `AsyncRead + AsyncWrite + Unpin`, and exposed `send_c_echo_tls` / `send_c_store_part10_batch_tls` using pure-Rust `tokio-rustls` + `ring` (zero new crates in `Cargo.lock`).
  - Added `--dimse-tls-cert` (`DIMSE_TLS_CERT`), `--dimse-tls-key` (`DIMSE_TLS_KEY`), optional `--dimse-tls-client-ca` (`DIMSE_TLS_CLIENT_CA`) for mTLS, `dimse_tls_enabled` on `/api/stats`, `dimse_tls_handshake` audit entries, and Helm `dimse.tls.*` secret mounts.
- **Legacy DICOM PS3.18 WADO-URI (`src/wado_uri.rs`, `src/api.rs`, `src/metrics.rs`, `src/openapi.rs`)**:
  - Added `GET /wado` (`Role::Read`) supporting `requestType=WADO`, `studyUID`/`seriesUID`/`objectUID`, `contentType` precedence + `Accept` negotiation, `application/dicom` (`transferSyntax`, `anonymize=yes` PS3.15 de-identification), and rendered `image/jpeg` (default) / `image/png` frames (`frameNumber`, `windowCenter`/`windowWidth`, `rows`/`columns`, `imageQuality`), plus `/wado` Prometheus route labels and OpenAPI 3.1.0 schema coverage.
- **Cloud S3 / MinIO Compose Profile & End-to-End CI (`Dockerfile`, `compose.yaml`, `tests/s3_integration.rs`, `examples/lakehouse-sql/`, `.github/workflows/ci.yml`)**:
  - Added `ARG CARGO_FEATURES=""` to `Dockerfile` and an opt-in `profiles: ["s3"]` MinIO stack (`minio`, `minio-init`, `tomo-s3` with `CARGO_FEATURES=cloud-s3`) to `compose.yaml`.
  - Added `--features cloud-s3` S3/MinIO integration test suite (`tests/s3_integration.rs`), upgraded `tomo-lakehouse-sql` (`connect_tomo`, `tomo-sql --lance-dir`) for `s3://` URIs via DuckDB `TYPE lance` `STORAGE_OPTIONS MAP` secrets (`test_s3_minio_duckdb_lakehouse_interop`), and added the `s3-minio` CI job running against live Chainguard MinIO.

### Changed
- **Node 24 GitHub Actions & Refreshed `docs/preview.png` (`.github/workflows/`, `docs/preview.png`)**:
  - Upgraded CI and release actions (`setup-uv@v7`, `setup-buildx-action@v4`, `build-push-action@v7`, `login-action@v4`, `metadata-action@v6`, `setup-helm@v5`), eliminated deprecation annotations, configured `opentomo/tomo` repository metadata & topics, and refreshed `docs/preview.png` (`1600×900`).

## [0.12.0] - 2026-12-03

### Added
- **Zero-`pylance` DuckDB Lakehouse SQL Interop & Multi-Engine Guide (`examples/lakehouse-sql/`, `docs/LAKEHOUSE.md`, `README.md`, `.github/workflows/ci.yml`)**:
  - Added runnable `tomo-lakehouse-sql` (`uv` + `duckdb`, zero `pylance`/`pyarrow` dependencies) and `queries.sql` demonstrating direct SQL `ATTACH ... (TYPE LANCE)`, zero-blob `dicom_series`/`dicom_frames` spatial QC joins, `json_extract_string` inspection on `dicom_json_header`, `lance_fts` BM25 queries, 768-d `lance_vector_search`, and `COPY ... (FORMAT PARQUET)` cohort snapshots, enforced in CI (`uv run ruff check && uv run pytest -v`).
  - Added [`docs/LAKEHOUSE.md`](docs/LAKEHOUSE.md) documenting canonical Lance v2.2 schemas and direct integration patterns for **DuckDB**, **Apache Doris** (`type = 'lance'` catalog, `s3()`/`local()` TVFs, `vector_search`), **Apache DataFusion**, **Polars**, **Apache Spark**, **Ray Data**, and optional `pylance` (`take_blobs`).
- **OIDC / JWKS JWT Bearer RBAC (`src/auth.rs`, `src/api.rs`, `src/cli.rs`, `src/openapi.rs`, `deploy/helm/dicom-lance/`, `compose.yaml`, `docs/DEPLOYMENT.md`)**:
  - Added pure-RustCrypto `OidcVerifier` (`jsonwebtoken` v10) supporting asymmetric signatures (`RS256`/`RS384`/`RS512`/`ES256`/`ES384`/`EdDSA`; rejecting `HS*` and `none`), `.well-known/openid-configuration` discovery + cached JWKS refresh, `--oidc-issuer` (`OIDC_ISSUER`), `--oidc-audience` (`OIDC_AUDIENCE`), `--oidc-jwks-url`, `--oidc-role-claim` (flat URL keys and nested paths like `realm_access.roles`), `--oidc-default-role`, and `--oidc-jwks-ttl-secs` alongside existing static Bearer tokens.
  - Mapped roles monotonically (`Admin > Annotate > Read`), recorded non-reversible `oidc:<12-hex>` actor fingerprints in the audit sink, exposed `oidc_enabled` in `GET /api/stats`, and added Helm `oidc.*` configuration values & Deployment env injection.
- **OCI Helm Chart Publishing (`.github/workflows/release.yml`, `docs/DEPLOYMENT.md`)**:
  - Added `publish-helm` to `.github/workflows/release.yml` packaging and pushing `tomo-<version>.tgz` to `oci://ghcr.io/opentomo/charts/tomo`.
- **Viewer Per-Series ZIP Actions & Keyboard Shortcuts Modal (`web/src/`)**:
  - Exposed single-series **ZIP** and PS3.15 **De-ID** download actions (`downloadSeriesZip`) directly under each sidebar series row plus an `OIDC` header status badge.
  - Added `J`/`K` slice scrubbing, `H` DICOM Header Inspector toggle, `?` hotkey / **Shortcuts (?)** header button, and `<dialog closedby="any">` **Keyboard Shortcuts** modal (`WORKSTATION_SHORTCUTS`), verified with Vitest, Hegel PBT, and Playwright + `axe-core` WCAG 2.2 AA checks.

### Changed
- **OpenTomo Organization & GHCR Migration (`Cargo.toml`, `README.md`, `compose.yaml`, `deploy/`, `docs/DEPLOYMENT.md`, `.github/workflows/`, `docs/preview.png`)**:
  - Moved the repository and container registry to `github.com/opentomo/tomo` / `ghcr.io/opentomo/tomo` and refreshed `docs/preview.png` (`1600×900`) to showcase the `Tomo · Lance v2.2` workstation UI.

## [0.11.0] - 2026-12-02

### Added
- **Tomo Brand & `tomo` CLI Binary Alias (`Cargo.toml`, `src/main.rs`, `Dockerfile`, `src/openapi.rs`, `web/`)**:
  - Added the `tomo` CLI binary alongside `dicom-lance` (`tomo` symlinked in the container image as well), added `-h`/`--help` and `-V`/`--version` flags, updated the OpenAPI title to `Tomo (dicom-lance) API`, and updated the workstation brand heading to `Tomo · Lance v2.2` while maintaining full `dicom-lance` backwards compatibility.
- **PS3.18 Study & Instance WADO-RS Metadata + Thumbnails (`src/store.rs`, `src/api.rs`, `src/metrics.rs`, `src/openapi.rs`)**:
  - Added zero-pixel-I/O study-level (`GET /dicomweb/studies/{study}/metadata`) and instance-level (`GET /dicomweb/studies/{study}/series/{series}/instances/{sop}/metadata`) WADO-RS metadata endpoints (`application/dicom+json`, `Read` role).
  - Added PS3.18 WADO-RS thumbnail endpoints at `/dicomweb/studies/{study}/thumbnail` (deterministic non-`SEG` representative series selection via `read_study_representative_frame_for_render`), `/dicomweb/studies/{study}/series/{series}/thumbnail`, and `/dicomweb/studies/{study}/series/{series}/instances/{sop}/thumbnail` (`image/png` / `image/jpeg`, default `viewport=128,128`).
- **On-the-Fly PS3.15 De-Identified ZIP Export & Single-Series Archives (`src/part10.rs`, `src/api.rs`, `src/metrics.rs`, `web/src/`)**:
  - Added `encode_reconstructed_part10_with_deid`, `?deidentify=true` support on `GET /api/studies/{study}/archive.zip`, and `GET /api/studies/{study}/series/{series}/archive.zip`, stripping PHI and remapping Study/Series/SOP UIDs in `manifest.json`, filenames, and `.dcm` payloads while preserving `CT` <-> `SEG` cross-references and recording `"series_archive_export"` / `"study_archive_export"` (`deidentified`) audit events.
  - Added a per-study **De-ID ZIP** button (`downloadStudyZip(..., { deidentify: true })` and `downloadSeriesZip`) in the sidebar.
- **Series-Level Soft Deletion (`src/store.rs`, `src/api.rs`, `src/metrics.rs`, `web/src/`)**:
  - Added `DicomLanceStore::delete_series` (`DeleteSeriesReport`) and `DELETE /api/studies/{study}/series/{series}` (`Admin` role), preserving sibling series in the same study, recording `dicom_lance_series_deleted_total` + `"series_deleted"` durable audit entries, and exposing two-step **Delete** -> **Confirm**/**Cancel** controls per series row (`deleteSeries`).
- **Interactive Searchable DICOM Header Inspector Drawer (`web/src/cornerstone/dicomTags.ts`, `DicomWorkspace.tsx`, `styles.css`)**:
  - Added the **Header** toolbar button and `DICOM Header Tags` drawer (`extractDicomTagRows`, `filterDicomTagRows`, `formatDicomJsonValue`) with per-SOP RAM caching (Zero Browser Storage), live tag/keyword/value filter, **Copy JSON** action, sticky headers + `@container` stacked layout fallback, and keyboard `Escape` dismissal.

### Changed
- **Zero-Overhead New-Series Ingest Reconciliation (`src/store.rs`)**:
  - Updated `DicomLanceStore::ingest_inner` to scan `dicom_series.lance` once (filtered by incoming `series_instance_uid`s) for both `cohort_tags` preservation and existing series discovery, skipping `dicom_frames.lance` count scans altogether for fresh bulk ingests while keeping single-slice `C-STORE` / `STOW-RS` reconciliation exact.

## [0.10.0] - 2026-11-30

### Added
- **HTTP-to-PACS Study Routing & OpenAPI 3.1.0 Specification (`src/openapi.rs`, `src/api.rs`, `src/auth.rs`, `src/metrics.rs`, `src/main.rs`, `web/src/`)**:
  - Added `POST /api/studies/{study}/route` (`route_study_to_pacs`, `Annotate` role) forwarding reconstructed Part-10 instances via DIMSE `C-STORE` to any AE registered in `DIMSE_MOVE_DESTINATIONS`, exposing AE names (without `host:port` sockets) in `GET /api/stats`, recording `dicom_lance_study_routes_total`, emitting `study_routed` audit events, and adding a sidebar **Send to PACS** action button + native `<dialog closedby="any">` modal (`routeStudyToPacs`).
  - Added pure-Rust OpenAPI `3.1.0` contract generation (`build_openapi_spec` in `src/openapi.rs`) served at `GET /api/openapi.json` (`Read` role) covering all `/healthz`, `/metrics`, `/api/*`, and `/dicomweb/*` endpoints with RBAC role metadata and Bearer security schemes.
- **Policy-Driven Study Retention (`src/store.rs`, `src/api.rs`, `src/metrics.rs`, `web/src/`)**:
  - Added deterministic civil-date & rolling `max_age_days` retention evaluation and execution (`civil_yyyymmdd_from_unix_days`, `resolve_retention_cutoff_date`, `select_retention_candidates`, `DicomLanceStore::apply_retention_policy`, `POST /api/maintenance/retention` for `Admin` role) defaulting to `dry_run: true`, protecting tagged studies via `exclude_tags`, optionally triggering `compact_and_cleanup`, recording `dicom_lance_retention_runs_total`, and emitting `"retention_policy_run"` durable audit entries.
  - Added a **Study Retention Policy** preview & apply workflow (`runRetentionPolicy`) inside the Maintenance modal (`web/src/App.tsx`).
- **Production Helm v3 Chart & CI Coverage (`deploy/helm/dicom-lance/`, `.github/workflows/ci.yml`, `docs/DEPLOYMENT.md`)**:
  - Added Helm v3 chart (`Chart.yaml`, `values.yaml`, `pvc.yaml`, `secret.yaml`, single-writer `deployment.yaml`, `service.yaml`, optional `ingress.yaml`, DIMSE CIDR `networkpolicy.yaml`, and Prometheus `servicemonitor.yaml`) plus `helm lint` / `helm template` CI checks and container smoke coverage for `/api/openapi.json` and `/api/maintenance/retention`.

### Fixed
- **Incremental Series `frame_count` Reconciliation & `C-MOVE` Streaming Progress (`src/store.rs`, `src/dimse.rs`)**:
  - Updated `DicomLanceStore::ingest_inner` (`src/store.rs`) to upsert `dicom_frames.lance` before `dicom_series.lance` and reconcile per-series frame counts via indexed `series_instance_uid` projection so single-slice `C-STORE` / `STOW-RS` uploads and duplicate replays maintain exact counts without touching pixel blobs.
  - Updated `handle_c_move` (`src/dimse.rs`) to emit PS3.7 `C-MOVE-RSP (Pending)` sub-operation progress per 8-instance chunk.

## [0.9.0] - 2026-11-30

### Added
- **Bulk Cohort Tagging & Patient-Stratified Python ML Dataset Loader (`src/store.rs`, `src/api.rs`, `src/metrics.rs`, `web/src/`, `examples/pylance-embeddings/`)**:
  - Added single-commit Lance `MergeInsert` bulk tagging (`DicomLanceStore::bulk_update_series_tags`, `POST /api/tags/bulk` with `BulkUpdateTagsRequest` / `BulkTagReport`), `"bulk_tags_updated"` audit logs, and sidebar **Tag Matching** bulk action modal (`bulkUpdateSeriesTags`).
  - Added `LanceCohortDataset`, `assign_patient_split`, `assign_patient_splits`, and `decode_cohort_tags` in `examples/pylance-embeddings/src/dicom_lance_embed/dataset.py` providing deterministic `patient_id`-grouped `train`/`val`/`test` splits with zero patient/slice leakage, tag & modality filtering, Lance snapshot version pinning, and zero-copy `take_blobs` batch iteration.
- **Scoped RBAC (`read` / `annotate` / `admin`) & Durable Tamper-Evident Audit Sink (`src/auth.rs`, `src/audit.rs`, `src/api.rs`, `src/main.rs`, `src/metrics.rs`, `web/src/`)**:
  - Added `Role` (`Read`, `Annotate`, `Admin`) and `AuthContext` in `src/auth.rs` with `--api-token-read` (`API_TOKEN_READ`), `--api-token-annotate` (`API_TOKEN_ANNOTATE`), `--api-token-admin` (`API_TOKEN_ADMIN`) alongside legacy `--api-token` (`API_TOKEN` as `Admin`), enforcing least-privilege route gating and tracking `dicom_lance_auth_forbidden_total`, `rbac_enabled`, and `current_role` in `GET /api/stats`.
  - Added append-only SHA-256 hash-chained NDJSON audit sink (`AuditSink`, `AuditEntry`, `AuditTailReport`, `verify_audit_file` in `src/audit.rs`) configured via `--audit-log` (`AUDIT_LOG_PATH`) and queryable at Admin `GET /api/audit`, plus role-aware viewer UI (`Role:` badge and disabled write/admin controls when signed in with read/annotate tokens).
- **DIMSE `C-MOVE` Routing, Study DICOM ZIP Export, & Admin Security Audit Log Inspector (`src/dimse.rs`, `src/part10.rs`, `src/api.rs`, `src/main.rs`, `src/metrics.rs`, `web/src/`)**:
  - Added Patient Root (`1.2.840.10008.5.1.4.1.2.1.2`) and Study Root (`1.2.840.10008.5.1.4.1.2.2.2`) `C-MOVE-RQ`/`RSP` routing (`handle_c_move`, `send_c_move`, `parse_move_destinations`, `--dimse-move-dest` / `DIMSE_MOVE_DESTINATIONS`, `DIMSE_STATUS_REFUSED_MOVE_DEST_UNKNOWN`, `dicom_lance_dimse_c_move_instances_sent_total`) sharing a single `Arc<AuditSink>` across both the DIMSE SCP and Axum HTTP server.
  - Added pure-Rust PKZIP 2.0 archive builder & CRC-32 verifier (`build_zip_archive`, `parse_zip_and_verify` in `src/part10.rs`), `GET /api/studies/{study}/archive.zip` (`download_study_zip` packing `manifest.json` + Part-10 `.dcm` files with `study_archive_export` audit events), per-study sidebar **Download ZIP** button, and Admin **Audit Log** responsive `<dialog closedby="any">` inspector modal (`fetchAuditLog`, `SHA-256 Chain Verified`).
- **Deployment & CI Alignment (`compose.yaml`, `deploy/k8s/dicom-lance.yaml`, `docs/DEPLOYMENT.md`, `.github/workflows/ci.yml`)**:
  - Updated container image tags to `0.9.0`, added scoped RBAC / `AUDIT_LOG_PATH` / `DIMSE_MOVE_DESTINATIONS` templates to Compose & Kubernetes manifests, and expanded the Docker CI smoke suite to verify `GET /api/stats` RBAC/audit fields, `POST /api/tags/bulk`, `GET /api/studies/{study}/archive.zip`, and `GET /api/audit`.

## [0.8.0] - 2026-11-29

### Added
- **Side-by-Side 2-Up Study Comparison & Persistent Cohort Tagging (`src/schema.rs`, `src/store.rs`, `src/api.rs`, `src/export.rs`, `src/metrics.rs`, `web/src/`)**:
  - Added **Compare** view mode in `DicomWorkspace.tsx` (`compareSync.ts`) mounting dual `ViewportType.STACK` Cornerstone3D viewports (`COMPARE_LEFT` / `COMPARE_RIGHT`), cross-study secondary series picker, **Sync Scroll** (`ipp_z` millimeter matching via `resolveCompareSliceIndex` with proportional index fallback across non-overlapping regions), **Sync W/L** preset sync, and `[`/`]` shortcut support.
  - Added nullable `cohort_tags` (`DataType::Utf8`, canonical `|tag1|tag2|` encoding) on `dicom_series.lance` with automatic `BatchUDF` evolution for pre-v0.8 datasets, tag preservation across re-ingests, zero-blob `PUT /api/studies/{study}/series/{series}/tags` (`update_series_tags`), `available_tags` in `GET /api/stats`, `?tag=` exact-token filtering on `GET`/`POST /api/search` & `GET /api/export/series`, 23-column series CSV export (`cohort_tags`), `Cohort Tags` drawer (`Tags`), sidebar `.tag-chip` badges, `#facet-tag` facet filter, and `"series_tags_updated"` audit logs.
- **Async Maintenance Jobs & Graceful Shutdown (`src/jobs.rs`, `src/store.rs`, `src/api.rs`, `src/dimse.rs`, `src/metrics.rs`, `web/src/`)**:
  - Added `JobManager` (`src/jobs.rs`), `StoreError::Cancelled`, `compact_and_cleanup_with_progress`, and `reembed_datasets_with_progress` with `?async=true` on `POST /api/maintenance/compact` and `POST /api/maintenance/reembed` returning `202 Accepted` + `Location: /api/jobs/{id}`, plus `GET /api/jobs`, `GET /api/jobs/{id}`, and `POST /api/jobs/{id}/cancel` with cooperative cancellation before Lance commits.
  - Added `dicom_lance_jobs_active` and `dicom_lance_jobs_total` Prometheus metrics, `"async_maintenance_job"` audit events, graceful `SIGINT`/`SIGTERM` shutdown (`serve_with_config_metrics_and_shutdown`, `serve_dimse_scp_with_shutdown`), and a Background Jobs `<progress>` panel inside the Maintenance modal.
- **Embedding Provenance, Facet Filters & Visual Search (`src/schema.rs`, `src/store.rs`, `src/dicom_ingest.rs`, `src/api.rs`, `web/src/`, `examples/pylance-embeddings/`)**:
  - Added `embedding_model` provenance columns to `dicom_series.lance` and `dicom_frames.lance` with automatic legacy `BatchUDF` evolution, `embedding_provenance` (`stale_series_count`, `stale_frames_count`) in `GET /api/stats`, `dicom_lance_stale_series_embeddings` / `dicom_lance_stale_frames_embeddings` metrics, and `only_stale: true` incremental re-embedding (`reembed_datasets`), plus Python `update_embeddings` `embedding_model` provenance sync.
  - Added **Image-to-Archive Visual Search** (`POST /api/search/by-image`, `decode_query_image_to_frame`, `search_similar_by_image`) accepting PNG, JPEG, WebP, or DICOM Part-10 files in the topbar **Visual Search** modal (`searchByImage`).
  - Added Date & Body Part facet filters (`available_body_parts`, `body_part`, `study_date_from`, `study_date_to`) on `GET`/`POST /api/search` and the sidebar `Date & Body Part Filters` disclosure.

## [0.7.0] - 2026-11-29

### Added
- **Viewer Maintenance & Embedder Telemetry Modal (`web/src/`)**:
  - Added active `Embedder:` telemetry pill in the topbar alongside `POST /api/maintenance/reembed` and `POST /api/maintenance/compact` controls inside an accessible native `<dialog closedby="any">` **Maintenance** modal (`reembedDatasets`, `compactDatasets`, scope radios, batch size / version retention forms) preserving Zero Browser Storage and WCAG 2.2 AA `target-size`.
- **Live In-Place Lance Re-Embedding API & CPU ONNX Export CLI (`src/store.rs`, `src/api.rs`, `src/metrics.rs`, `examples/pylance-embeddings/`)**:
  - Added `DicomLanceStore::reembed_datasets` and `POST /api/maintenance/reembed` supporting full-catalog or per-study (`study_uid`) embedding recomputation via `drop_columns` + `add_columns(BatchUDF)` without rewriting `BlobKind::Packed` `pixel_frame_blob` sidecars, rebuilding vector/FTS indexes and updating live cached handles atomically.
  - Added `dicom_lance_reembeds_total` Prometheus counter and structured `"audit"` event `"lance_reembed"` in `src/metrics.rs`.
  - Added CPU-only `dicom-lance-export-onnx` CLI (`onnx_export.py`) in `dicom-lance-embed` to export OpenCLIP / BioMedCLIP vision & text ONNX graphs and `tokenizer.json` (with optional INT8 quantization) for `--features onnx` + `/api/maintenance/reembed`.
- **Optional CPU ONNX Runtime Vision & Multimodal Embedder (`--features onnx`, `src/onnx_embed.rs`, `src/main.rs`)**:
  - Added optional `--features onnx` powered by `ort 2.0.0-rc.15` (`load-dynamic`, `ORT_DYLIB_PATH` / `--onnx-dylib`) and `tokenizers 0.22` (`fancy-regex`, zero C++ regex dependencies) with zero compile-time/runtime footprint on default builds.
  - Supports CPU-only vision models (`--onnx-vision-model` / `ONNX_VISION_MODEL`, e.g., BioMedCLIP, SigLIP, DINOv2) via DICOM VOI windowing + `MONOCHROME1` inversion + bilinear NCHW RGB preprocessing (`clip` / `imagenet` / `zero-one` presets), exact cosine-preserving padding (`<= 768-d`) and deterministic Rademacher projection (`> 768-d`), and optional multimodal text encoding (`--onnx-text-model` + `--onnx-tokenizer`).
  - Added pure-Rust preprocessing/adaptation/pooling Hegel PBT coverage (`tests/pbt_hegel.rs`), synthetic opset-17 ONNX Runtime integration tests (`tests/onnx_integration.rs`), and a dedicated `onnx` GitHub Actions CI job.

## [0.6.0] - 2026-11-28

### Added
- **Viewer Cohort Export & Lance Time-Travel Modal (`web/src/`)**:
  - Added topbar **Export Cohort** native modal `<dialog>` (`closedby="any"` + progressive pointer fallback) with dataset scope (`Series`/`Frames`), export format (`CSV`/`NDJSON`/`JSON`), **Lance snapshot version** selector backed by `GET /api/datasets/versions`, modality/Study UID/limit filters, and Bearer-authenticated download triggers (`fetchDatasetVersions`, `downloadCohortExport`) preserving Zero Browser Storage.
- **Python `pylance` Time-Travel & Cohort Manifest Interop (`examples/pylance-embeddings/`)**:
  - Added `open_lance_dataset(uri, version=...)`, `list_lance_versions(uri)`, and `load_cohort_manifest(path)` (RFC 4180 multi-line CSV, NDJSON, JSON) plus end-to-end Rust <-> Python time-travel parity tests (`uv run pytest`).
- **Lakehouse Cohort Export & Lance Time-Travel API (`src/export.rs`, `src/store.rs`, `src/api.rs`)**:
  - Added `GET /api/datasets/versions` listing committed Lance manifest versions and UTC timestamps for `dicom_series.lance` and `dicom_frames.lance`.
  - Added zero-pixel-I/O cohort export routes at `GET /api/export/series` and `GET /api/export/frames` supporting **RFC 4180 CSV**, **NDJSON**, and **JSON**, metadata filtering, and `?version=<u64>` **Lance time-travel snapshot** checkout with `X-Lance-Dataset-Version` and `Content-Disposition` headers.
- **Prometheus `/metrics` Telemetry & Structured Security Audit Logs (`src/metrics.rs`, `src/api.rs`, `src/dimse.rs`, `src/main.rs`)**:
  - Added lock-free Prometheus text exposition (`GET /metrics`, Bearer-protected when `API_TOKEN` is configured) tracking HTTP request counts and latency buckets (`dicom_lance_http_requests_total`, `dicom_lance_http_request_duration_seconds`), auth failures, streamed WADO-RS bytes, DIMSE associations/active gauge/commands/`C-GET` sub-ops, and live Lance v2.2 row/fragment/version/cache-hit gauges.
  - Added UID-free route normalization (`classify_http_route`), Prometheus label escaping (`escape_prom_label_value`), and structured `tracing` audit events under target `"audit"` (`auth_failure`, `directory_ingest_blocked`, `ingest`, `study_deleted`, `lance_compaction`, `dimse_association`, `dimse_command`).
  - Updated `docs/DEPLOYMENT.md`, `deploy/k8s/dicom-lance.yaml`, and the CI `docker` smoke check for `/metrics`.
- **WADO-RS Part-10 Study / Series / Instance Retrieve (`src/part10.rs`, `src/store.rs`, `src/api.rs`)**:
  - Added zero-new-dependency DICOM Part-10 & DIMSE dataset reconstruction (`build_dicom_object_from_stored`, `encode_reconstructed_part10`, `encode_reconstructed_dimse_dataset`) supporting `ExplicitVRLittleEndian`, `ImplicitVRLittleEndian`, `DeflatedExplicitVRLittleEndian`, and multi-frame `RLELossless`.
  - Added streaming WADO-RS Part-10 retrieve routes at `/dicomweb/studies/{study}`, `/dicomweb/studies/{study}/series/{series}`, and `/dicomweb/studies/{study}/series/{series}/instances/{sop}` via `resolve_instance_handles` + `read_resolved_instance` and PS3.18 `Accept` / `transfer-syntax` negotiation (`multipart/related; type="application/dicom"` and single-part `application/dicom`).
- **DIMSE `C-FIND` & `C-GET` SCP / SCU (`src/dimse.rs`)**:
  - Extended pure-Rust PS3.8 Upper Layer + PS3.7 `DIMSE-C` engine with `0x54` SCP/SCU Role Selection negotiation and sub-operation counter tags (`0000,1020..=1023`).
  - Added Patient Root & Study Root `C-FIND-RQ` SCP (`PATIENT`, `STUDY`, `SERIES`, `IMAGE`) backed by QIDO-RS matching with zero pixel I/O, and `C-GET-RQ` SCP (`STUDY`, `SERIES`, `IMAGE`) streaming in-association `C-STORE-RQ` sub-operations directly from Lance Blob V2, plus `send_c_find` and `send_c_get` SCU helpers.

## [0.5.0] - 2026-11-28

### Added
- **Distribution & Operations Packaging (`compose.yaml`, `deploy/k8s/dicom-lance.yaml`, `docs/DEPLOYMENT.md`, `Dockerfile`)**:
  - Added CPU-only Docker Compose stack (`compose.yaml`) exposing HTTP `:8090` + DIMSE `:11112` on loopback with persistent `dicom_lance_data:/data`, container-native `/healthz` probe, and hardening templates.
  - Added Kubernetes Deployment/Service/PVC/Secret manifests (`deploy/k8s/dicom-lance.yaml`) with single-writer `Recreate` rollout, non-root `securityContext`, CPU-only resource bounds, and HTTP + DIMSE ports, plus `docs/DEPLOYMENT.md` and `Dockerfile` `EXPOSE 8090 11112`.
- **Clinical Workstation UX Polish & CPU-Only AI Workflow (`web/src/`, `examples/pylance-embeddings/`)**:
  - Added inline **Clinical Reports** drawer (`Reports (N)`) in `DicomWorkspace.tsx` paired with imaging series (`parseSrReportSections`, `findNearestSliceIndexForZ`), including clipboard copy with live status feedback and one-click `Jump to z = ... mm` slice links.
  - Added modality-aware window presets (`getPresetsForModality`: CT vs `MR Brain`/`MR Contrast`/`MR Wide`), color-coded 3D MPR crosshairs (`#38bdf8`/`#facc15`/`#34d399`) with live `x, y, z mm` focal coordinates in the Axial HUD, and topbar `DIMSE :port` telemetry pill.
  - Added accessible toolbar separators, `focusgroup="toolbar wrap"` + roving-tabindex arrow/Home/End keyboard fallback, workstation shortcuts (`[`/`]`, `1`–`5`, `R`, `M`, `S`, `Escape`), coarse-pointer touch sizing, and `forced-colors` rules.
  - Updated `examples/pylance-embeddings/README.md` with CPU-only zero-GPU workflows (`RadiomicsEmbedder`, Ollama/`llama.cpp` `/v1/embeddings`, `BioMedCLIP --device cpu`, and `dicom_lance_embed.bench`).
- **Async DIMSE `C-ECHO` / `C-STORE` SCP & Full PS3.18 QIDO-RS Hierarchy (`src/dimse.rs`, `src/main.rs`, `src/api.rs`)**:
  - Implemented pure-Rust PS3.8 Upper Layer PDU + PS3.7 `DIMSE-C` codecs (`A-ASSOCIATE-RQ`/`AC`/`RJ`, `P-DATA-TF` multi-PDU streaming, `A-RELEASE`, `A-ABORT`), Group `0000` command encoding/decoding, and PS3.10 `build_part10_from_dimse_dataset` / `extract_dimse_dataset_from_part10` wrappers.
  - Added `--dimse-port` (`DIMSE_PORT`), `--dimse-host` (`DIMSE_HOST`), `--dimse-ae-title` (`DIMSE_AE_TITLE`), and `--dimse-strict-ae` (`DIMSE_STRICT_AE`) CLI/env options, bounded concurrent associations, PS3.15 de-identification during `C-STORE`, `/api/stats` DIMSE telemetry, and `send_c_echo` / `send_c_store_part10_batch` SCU helpers.
- **Full PS3.18 QIDO-RS Hierarchy (`src/qido.rs`, `src/store.rs`, `src/api.rs`)**:
  - Added zero-pixel-I/O `query_series_rows` and `query_instances` store methods (deduplicating multi-frame SOP instances with `NumberOfFrames`) plus `/dicomweb/series`, `/dicomweb/instances`, and `/dicomweb/studies/{study}/instances` routes alongside enhanced `/dicomweb/studies` and `/dicomweb/studies/{study}/series`.
  - Added DICOM tag & keyword query parsing (`PatientName`, `StudyDate` ranges, `ModalitiesInStudy`, `SOPClassUID`, `InstanceNumber`, UID lists), iterative linear-time wildcard/fuzzy matching, `includefield`, and `limit`/`offset` pagination.
- **Streaming Multi-Frame WADO-RS Responses (`src/api.rs`, `src/store.rs`, `src/codecs.rs`)**:
  - Added `resolve_frame_handles` and `read_resolved_frame_chunk` in `DicomLanceStore` plus `validate_wado_transcode_params` and zero-copy `transcode_frame_bytes_for_wado` in `src/codecs.rs`.
  - Refactored `/dicomweb/.../frames/{frames}` (`wado_instance_frames`) to stream `multipart/related` chunks incrementally via `Body::from_stream` (`WADO_STREAM_CHUNK_FRAMES = 8`) while preserving upfront `404`/`406` validation and byte-identical multipart output.
- **Scale-Aware Lance Vector Indexing & Fast Incremental Index Merges (`src/store.rs`)**:
  - Added `compute_ivf_partitions` (`sqrt(rows)` scaling across `4..=256`), `should_use_ivf_pq` (`>= 25,000` frames -> `IVF_PQ` with `48` sub-vectors / `8`-bit PQ codes + `refine(2)`), and `compute_ivf_nprobes` (`20..=32` probes), plus `study_instance_uid IN (...)` predicate pushdown for `find_similar_frames` series metadata hydration.
  - Updated `ensure_series_indexes` and `ensure_frames_indexes` to use `OptimizeOptions::append()` for incremental ingest deltas (`64.7 ms` 1-study `MergeInsert` vs `606.6 ms` in `v0.4.0`, `9.4x` speedup), keeping full index rebuilds on compaction (`force_rebuild = true`) and scale-tier transitions.
- **Head-to-Head Rust & Python Benchmarks (`src/bin/dicom-lance-bench.rs`, `examples/pylance-embeddings/`, `BENCHMARKS.md`)**:
  - Extended `dicom-lance-bench` with `--compare-flat-files`, `--chunk-studies`, and `--multiframe-batch` (`2.07 ms` p50 TTFB on `16 MiB` `512x512` 32-frame streaming vs `3.99 ms` buffered baseline; `525.1x` fewer files at `10,240` frames and `3.5x–3.9x` faster `/frames-manifest` metadata scans).
  - Added `dicom_lance_embed.bench` (`--frames 2048 --dim 512`) comparing zero-copy `pylance` `take_blobs` (`17.18 ms` p50 batch / `1,855 fps`, `9` files) against SQLite WAL + flat `.raw` files (`13.43 ms` p50 warm-cache, `2,049` files).
- **Tests**:
  - Added Hegel PBT properties and end-to-end integration tests for DIMSE `C-ECHO` / `C-STORE` (uncompressed, `RLELossless`, `strict_ae_title` rejection, and PS3.15 de-identification), full PS3.18 QIDO-RS filtering/pagination/wildcard invariants, streaming multi-frame WADO-RS (`ExplicitVRLittleEndian`, `RLELossless`, `DeflatedImageFrame`, duplicate ordering, upfront `404`), `OptimizeOptions::append()` incremental ingest + KNN recall, IVF scaling helpers, flat-file comparison smoke check, and Python DataLoader benchmark smoke test.

## [0.4.0] - 2026-11-27

### Added
- **WADO-RS `/rendered` Endpoint (`src/render.rs`, `src/store.rs`, `src/api.rs`)**:
  - Added PS3.18 server-side rendering routes at `/dicomweb/studies/{study}/series/{series}/rendered`, `/dicomweb/studies/{study}/series/{series}/instances/{sop}/rendered`, and `/dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}/rendered`.
  - Supports quality-weighted `Accept` negotiation (`image/png`, `image/jpeg` via existing `jpeg-encoder`, `multipart/related`), `window=center,width[,LINEAR|LINEAR_EXACT|SIGMOID]`, aspect-preserving bilinear `viewport=vw,vh`, `quality=1..100`, `iccprofile`, `MONOCHROME1` inversion, `Cache-Control`, and `Vary: Accept`.
- **10k+ Frame Benchmark Suite & `BENCHMARKS.md` (`src/bin/dicom-lance-bench.rs`)**:
  - Added `dicom-lance-bench` CLI measuring bulk ingest, incremental `MergeInsert`, `take_blobs` full/range reads, WADO-RS `/frames` (`ExplicitVRLE`/`RLE`), `/rendered` (PNG/JPEG), `/frames-manifest`, BM25/Vector/Hybrid search, 768-d slice KNN, and `delete_study` + `compact_and_cleanup`.
  - Recorded `10,240`-frame (`320 MiB` raw pixel) release results (`7,301 frames/s` ingest, `1.14 ms` p50 `take_blobs`, `1.67 ms` p50 PNG `/rendered`, `2.84 ms` p50 768-d slice KNN) in `BENCHMARKS.md`.
- **Docker `cargo-chef` Build Caching (`Dockerfile`, `.dockerignore`, `.github/workflows/ci.yml`)**:
  - Updated multi-stage `Dockerfile` to prepare and cache Rust dependency compilation with `lukemathwalker/cargo-chef:latest-rust-1-bookworm` (`--bin dicom-lance`) and expanded the CI container smoke test to assert HTTP 200 PNG magic bytes from `/rendered`.
- **Interactive SEG Controls & 3D MPR SEG Overlays (`web/src/cornerstone/`)**:
  - Added per-segment visibility toggles (`aria-pressed`), a `10%–100%` overlay opacity slider, and **"Center SEG"** camera alignment.
  - Enabled **SEG Overlay** in **3D MPR** across Axial, Sagittal, and Coronal WebGL viewports via an affine tight-bbox 3D mask reslicer (`buildSegVolumeLayers`, `resliceSegVolumesToCanvasRgba`).
- **Measurement -> DICOM SR (`TID 1500`) Round-Trip (`src/sr.rs`, `src/api.rs`, `web/src/cornerstone/measurements.ts`)**:
  - Added `POST /api/studies/{study}/series/{series}/measurements/sr` supporting both `Accept: application/dicom` (Part-10 `ComprehensiveSRStorage` bytes for client `STOW-RS` upload to `/dicomweb/studies`) and `Accept: application/json` (direct server-side ingest inheriting stored de-identified pseudonyms).
  - Added **Measurements** drawer in the viewer (`Length`, `Bidirectional` RECIST, `EllipticalROI`) with editable labels, clinician findings notes, and one-click `Save DICOM SR (STOW-RS)` persistence indexed immediately into Hybrid BM25 + Vector search.
- **DICOM PS3.15 De-identification (`src/deid.rs`, `src/dicom_ingest.rs`)**:
  - Added deterministic salted SHA-256 DICOM PS3.15 Basic Profile de-identification across file meta and nested sequences (`CT`/`SR`/`SEG` cross-references stay aligned via consistent Study/Series/SOP/FrameOfReference UID remapping while private tags, direct PHI, observer sequences, and sub-study timestamps are stripped or generalized).
  - Configurable globally via `--deidentify` / `DEIDENTIFY=true` and `--deidentify-salt` / `DEIDENTIFY_SALT`, or per ingest request via `?deidentify=true` on `/api/ingest/upload`, `/dicomweb/studies` (STOW-RS), and `/api/ingest/seed-phantoms` (`deidentify: true` on `/api/ingest/directory`).
- **Bearer Authentication, CORS Allowlist & Directory Ingest Guard (`src/api.rs`, `src/main.rs`)**:
  - Added fixed-time SHA-256 `Authorization: Bearer` middleware (`--api-token` / `API_TOKEN`) protecting all `/api/*` and `/dicomweb/*` endpoints while keeping `/healthz` and the static SPA shell accessible.
  - Added validated HTTP/HTTPS `--cors-origin` / `CORS_ORIGINS` allowlist support (`AllowOrigin::list`) and automatic disabling (`403 Forbidden`) of `/api/ingest/directory` when binding a non-loopback `--host`.
- **Study Deletion & Lance Compaction Lifecycle (`src/store.rs`, `src/api.rs`)**:
  - Added `DELETE /api/studies/{study}` across both `dicom_series.lance` and `dicom_frames.lance` with zero-row index safety and atomic cache updates.
  - Added `POST /api/maintenance/compact` backed by `lance::dataset::optimize::compact_files` + `CleanupPolicyBuilder` to materialize deletions, re-align scalar/FTS/vector indexes, and reclaim old versions and unreferenced `Blob V2` data files.
- **Viewer Hardening Controls (`web/src/`)**:
  - Added RAM-only Bearer Token unlock/lock session workflow (`ApiUnauthorizedError` + Cornerstone `beforeSend`), Upload modal `De-identify PHI` toggle, server directory-ingest policy enforcement, and WCAG 2.2 AA two-step `Delete` -> `Confirm` study removal in the sidebar.
- **Tests**:
  - Added Rust Hegel PBT properties and integration tests for WADO-RS `/rendered`, `TID 1500` measurement SR STOW-RS round-trip, PS3.15 de-identification (including SEG overlay cross-reference preservation), Bearer auth/CORS/directory-guard enforcement, and `DELETE` + `compact_files`/cleanup lifecycle, plus Vitest, Hegel PBT, and Playwright E2E coverage for 3D MPR SEG overlays and measurements.

### Fixed
- Keyed loaded `frames` and `segmentations` by `seriesUid` in `web/src/cornerstone/DicomWorkspace.tsx` to prevent stale cross-study SEG fetches when switching studies from active 3D MPR SEG overlay mode.
- Normalized binary `1`-encoded mask values to `1.0` coverage in `resliceSegVolumesToCanvasRgba` (`web/src/cornerstone/segOverlay.ts`) to match `compositeSegMasksRgba`.

## [0.3.0] - 2026-11-24

### Added
- **Python / AI Ecosystem Interop (`examples/pylance-embeddings/`, `src/api.rs`)**:
  - Added `POST /api/cache/invalidate` so external Python/ML jobs can hot-reload cached Lance `Dataset` handles without restarting the server.
  - Added `uv`-managed `dicom-lance-embed` package (`examples/pylance-embeddings/`) for zero-copy `pylance` `Blob V2` frame reads into NumPy/PyTorch, columnar embedding evolution (`drop_columns` + `add_columns`) leaving `BlobKind::Packed` sidecar files untouched, and pluggable `RadiomicsEmbedder`, OpenAI-compatible `/v1/embeddings`, and optional `BioMedCLIP` backends.
- **Clinical DICOM Format Depth**:
  - Enabled `cmake`-free compressed codecs in `Cargo.toml`: **JPEG 2000 / HTJ2K** (`openjpeg-sys`, `BSD-2-Clause` compiled via `cc`), **Deflated Explicit VR Little Endian** & **Deflated Image Frame Compression** (`deflate` / `flate2`), **JPEG XL** (`jpegxl` / `jxl-oxide`), **RLE Lossless**, and **JPEG** (with optional C++ JPEG-LS gated behind `--features codec-jpegls`).
  - **WADO-RS `Accept` Transfer-Syntax Negotiation (`src/codecs.rs`, `src/api.rs`)**: Quality-weighted PS3.18 media-type negotiation supporting `1.2.840.10008.1.2.1`, `1.2.840.10008.1.2`, `1.2.840.10008.1.2.5` (pure-Rust DICOM Annex G PackBits RLE encoder), and `1.2.840.10008.1.2.8.1`, with structured `406 Not Acceptable` responses on unsupported syntaxes or compressed byte ranges.
  - **Enhanced Multi-Frame CT/MR (`src/dicom_ingest.rs`, `web/src/cornerstone/seriesMapping.ts`)**: Shared (`5200,9229`) and Per-Frame (`5200,9230`) Functional Groups extraction for per-frame 3D normal sorting, VOI LUT, rescale, and Cornerstone3D per-frame metadata projection.
  - **DICOM SEG Storage & Viewer Overlay (`src/seg.rs`, `src/store.rs`, `src/phantom.rs`, `web/src/cornerstone/`)**: 1-bit packed segmentation unpacking, PS3.3 `RecommendedDisplayCIELabValue` -> sRGB conversion, `GET /api/studies/{study}/series/{series}/segmentations`, CT/MR `find_similar_frames` SEG exclusion filter, seeded 16-frame Chest CT RUL Spiculated Nodule DICOM SEG phantom (`4` series / `128` frames total), and Cornerstone3D Stack **"SEG Overlay"** toggle with affine camera-locked mask rendering and lesion legend.
  - Expanded Rust Hegel PBT, multi-codec & Enhanced/SEG integration tests, frontend Vitest/Hegel PBT, and hermetic WCAG 2.2 AA & live WebGL2 Playwright E2E coverage.

### Fixed
- Reset active `frames` and `sliceIndex` immediately on series switch in `web/src/cornerstone/DicomWorkspace.tsx` to avoid stale slice positions overwriting slider interactions during asynchronous stack mounting.

## [0.2.0] - 2026-11-23

### Added
- **Multimodal 768-d Embeddings (`src/embedding.rs`)**:
  - Default pure-Rust `LocalMultimodalEmbedder` combining non-negative SHA-256 text n-gram/prefix hashing (`512` dims) and pixel radiomics/spatial/gradient descriptors (`256` dims), L2-normalized to unit norm (`l2_normalize`).
  - Pluggable OpenAI-compatible `HttpEmbedder` configured via `--embedder-url` / `EMBEDDER_URL`, `--embedder-model` / `EMBEDDER_MODEL`, and `--embedder-api-key` / `EMBEDDER_API_KEY`.
- **Hybrid BM25 + Vector Search & "Find Similar Slices" (`src/store.rs`, `src/api.rs`)**:
  - `SearchMode::{Hybrid, Bm25, Vector}` powered by Lance `Inverted` BM25 full-text search, `Scanner::nearest` (`MetricType::Cosine`), and deterministic Reciprocal Rank Fusion (`rrf_fuse`, `k = 60`).
  - Automatic `IVF_FLAT` vector index creation when dataset row counts reach `>= 256` (exact Cosine KNN below threshold).
  - `GET /api/studies/{study}/series/{series}/instances/{sop}/frames/{frame}/similar` endpoint for intra/cross-series similar slice lookup.
- **Dataset Handle Caching & Scalar Indexing (`src/store.rs`)**:
  - Cached open `Arc<Dataset>` handles (`series_cache` / `frames_cache`) with atomic cache-hit counters (`cache_hits_series`, `cache_hits_frames` in `/api/stats`), atomic post-ingest refresh, `invalidate_cache`, and `frames_study_uid_btree`.
- **Remote & Cloud Object Storage URIs (`Cargo.toml`, `src/store.rs`, `src/main.rs`)**:
  - `StorageRoot` & `parse_storage_root` supporting `--dataset-uri` (`DATASET_URI`) and URI-aware `--data-dir` for local paths, `file://`, `shared-memory://`, `memory://`, and feature-gated cloud stores (`--features cloud`, `cloud-s3`, `cloud-gcs`, `cloud-azure`).
  - Remote-safe phantom seeding via temporary scratch directory cleanup.
- **Viewer UI Enhancements (`web/src/`)**:
  - Sidebar `Hybrid` / `BM25` / `Vector` search mode toggle.
  - **"Similar Slices"** toolbar button and accessible side panel (`768-d Cosine KNN`) with match percentages and click-to-jump navigation.
- **Automation & Release Packaging**:
  - `.github/workflows/release.yml` to build and push multi-stage runtime images to `ghcr.io/brucearctor/dicom-lance` on version tags (`v*`).
- **Tests**:
  - Rust Hegel PBT properties for `LocalMultimodalEmbedder`, `rrf_fuse`, and `StorageRoot` normalization, plus integration tests for hybrid/vector search, `/similar`, dataset handle caching, mock `/v1/embeddings` `HttpEmbedder`, and `shared-memory://` object store end-to-end flows.
  - Updated Vitest + `@hegeldev/hegel` PBT and hermetic/live Playwright E2E coverage.

### Fixed
- Added `role="region"` to Cornerstone viewport host containers and darkened active toolbar button color (`#0369a1`) to maintain `0` WCAG 2.2 AA (`aria-prohibited-attr`, `color-contrast`, `target-size`) axe-core violations while viewing DICOM canvases and the Similar Slices panel.

## [0.1.0] - 2026-11-23

### Added
- Initial release of `dicom-lance`: DICOM Part-10 ingestion, 3D oblique slice sorting, recursive DICOM SR extraction, 128×128 PNG thumbnails, Lance v2.2 two-dataset schema (`Blob V2` `Packed` sidecar files + `Inverted` BM25 FTS + `BTree` indexes), Axum DICOMweb server (`STOW-RS`, `QIDO-RS`, `WADO-RS` metadata and `take_blobs`/`read_range` frames), and React 19 + TypeScript + Cornerstone3D v4 2D Stack / 3D MPR viewer.
- Rust `hegeltest` and TypeScript `@hegeldev/hegel` property-based tests, integration tests, hermetic WCAG 2.2 AA & live WebGL2 Playwright E2E suites, `cargo-deny` license gate, and multi-stage non-root Docker image.
