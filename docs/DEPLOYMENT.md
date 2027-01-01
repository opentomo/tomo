# Deployment & Operations Guide

Tomo runs cleanly as a single **CPU-only** container (`no GPU required`) serving HTTP/DICOMweb (`8090`), the Cornerstone3D static viewer, and an optional asynchronous DICOM DIMSE `C-ECHO` / `C-STORE` / `C-FIND` / `C-GET` / `C-MOVE` SCP listener (`11112`) backed by persistent Lance v2.2 storage. See the [DICOM PS3.2 Conformance Statement](DICOM_CONFORMANCE_STATEMENT.md) for supported SOP Classes, transfer syntaxes, BCP 195 TLS/mTLS profiles, IHE Radiology profiles, and automated conformance verification.

> **Research / Non-Diagnostic Use Only**: Tomo is an experimental reference implementation. Do not deploy without TLS termination, strong authentication tokens, encrypted storage volumes, and your institution's compliance review.

---

## 1. Docker Compose (Single-Host)

Start the server with the published image (`ghcr.io/opentomo/tomo:0.29.0`) and a persistent named Docker volume mounted at `/data`:

```bash
docker compose up -d
```

- **Viewer & DICOMweb**: `http://127.0.0.1:8090`
- **DIMSE SCP**: `127.0.0.1:11112` (`AE Title: TOMO`)
- **Health Check**: `/healthz` (liveness) and `/readyz` (readiness checking Lance store access and spool backpressure saturation), checked via built-in bash `/dev/tcp` inside the minimal Debian runtime image.

Verify DIMSE connectivity using DCMTK (`echoscu` / `storescu`) and inspect live Lance v2.2 telemetry:

```bash
echoscu -aec TOMO 127.0.0.1 11112
curl -sf http://127.0.0.1:8090/api/stats | jq
```

### Hardened Production Overrides

Before exposing HTTP beyond `localhost` or ingesting external studies:

1. Set `SEED_ON_START=false` once initial phantoms are no longer needed.
2. Set strong Bearer token(s) or OIDC SSO: either legacy `API_TOKEN` (`admin` role), scoped RBAC tiers (`API_TOKEN_READ`, `API_TOKEN_ANNOTATE`, `API_TOKEN_ADMIN`), or OIDC with `--disable-static-tokens` (`DISABLE_STATIC_TOKENS=true`) and optional tenant isolation (`OIDC_TENANT_CLAIM` / `EXPECTED_TENANT`). Set `AUDIT_LOG_PATH=/data/audit.ndjson` (or `--audit-log`) for the append-only SHA-256 hash-chained audit sink inspected via Admin `GET /api/audit`, and/or `--audit-stdout-json` for zero-PHI structured JSON stdout audit logs.
3. Set `CORS_ORIGINS` to your explicit `https://` origin(s) and terminate TLS in front of port `8090` (Caddy, Nginx, Envoy, or Ingress).
4. Set `DEIDENTIFY=true` with an explicit non-default site-specific `DEIDENTIFY_SALT` (required on non-loopback `--host` bindings) for PS3.15 pseudonymization + UID remapping.
5. Set `DIMSE_STRICT_AE=true` (and optional repeatable `--dimse-allowed-calling-ae` / `DIMSE_ALLOWED_CALLING_AES`) when accepting associations on `:11112`, optionally configure `--ingest-mode` (`lance`, `header_only`, `staging`, `both`) and durable WAL study spooling (`--spool-dir`, `--staging-uri`, `--spool-grace-ms`, `--spool-idle-ms`, `--spool-max-wait-ms`, `--spool-max-inflight-bytes`, `--spool-max-history-entries`; env `STAGING_URI`, `SPOOL_MAX_INFLIGHT_BYTES`, `SPOOL_MAX_HISTORY_ENTRIES` — when `STAGING_URI` uses a direct object-store scheme such as `s3://`, `gs://`, `az://`, or `file://`, staged Part-10 DICOM files and `manifest.json` are uploaded natively using `STORAGE_*` / cloud env credentials with remote read fallback on `/route` and `/prefetch`, while `storage://` rewrites `manifest_claim_uri` only), enable native **DIMSE TLS / mTLS** with `DIMSE_TLS_CERT` / `DIMSE_TLS_KEY` / `DIMSE_TLS_CLIENT_CA`, and configure **outbound DIMSE TLS** (`DIMSE_MOVE_DESTINATIONS`) or **outbound STOW-RS** (`--stow-dest` / `STOW_DESTINATIONS`) targets.
6. Bind `PORT=8090` strictly behind your TLS reverse proxy (`ALLOW_DIRECTORY_INGEST` defaults to `false` whenever `HOST` is non-loopback).

---

## 2. Kubernetes Deployment

Apply the CPU-only manifests in [deploy/k8s/tomo.yaml](../deploy/k8s/tomo.yaml) after replacing the placeholder values in `Secret/tomo-secrets` and `CORS_ORIGINS`:

```bash
kubectl apply -f deploy/k8s/tomo.yaml
kubectl rollout status deployment/tomo
```

Or install using the **Helm v3 Chart** (`deploy/helm/tomo/` — or published OCI chart `oci://ghcr.io/opentomo/charts/tomo`), which supports optional `Ingress`, DIMSE `NetworkPolicy` CIDR isolation, Prometheus `ServiceMonitor`, OIDC/JWKS SSO, and scoped RBAC tokens:

```bash
helm upgrade --install tomo ./deploy/helm/tomo \
  --set corsOrigins="https://viewer.example.org" \
  --set networkPolicy.enabled=true \
  --set ingress.enabled=true

# Or directly from GHCR OCI registry on tagged releases:
# helm upgrade --install tomo oci://ghcr.io/opentomo/charts/tomo --version 0.29.0

# Hardened OIDC-only + tenant isolation + zero-PHI stdout audit + OTLP + warehouse + embedder example:
helm upgrade --install tomo ./deploy/helm/tomo \
  --set rbac.disableStaticTokens=true \
  --set oidc.enabled=true \
  --set oidc.issuer="https://idp.example.org" \
  --set oidc.tenantClaim="org.tenant" \
  --set oidc.expectedTenant="east-clinic" \
  --set audit.stdoutJson=true \
  --set otlp.endpoint="http://otel-collector:4317" \
  --set storage.warehouseUri="s3://my-bucket/warehouse" \
  --set storage.tenantSlug="east-clinic" \
  --set storage.registerLanceNamespace=true \
  --set embedder.url="https://embed.example.org/v1/embeddings" \
  --set embedder.model="biomedclip" \
  --set embedder.apiKey="replace-with-embed-token"
```

### Key Manifest Design Decisions

- **Single-Writer Storage (`replicas: 1` + `strategy: Recreate`)**: The default manifest mounts a `ReadWriteOnce` `PersistentVolumeClaim` (`tomo-data`, `50Gi`) at `/data`. Keeping `replicas: 1` with `Recreate` ensures a replacement pod does not race with an active writer during rollouts.
- **Non-Root Security Context**: Runs as `uid=10001` / `gid=10001` (`dicom`), drops all Linux capabilities, disables privilege escalation, and applies `seccompProfile: RuntimeDefault`.
- **No GPU Required**: Requests `500m` CPU / `512Mi` RAM and caps at `2` CPU / `4Gi` RAM; all server-side rendering, 768-d multimodal embeddings, QIDO/WADO-RS, and Lance v2.2 I/O run on CPU.
- **TLS & Network Segmentation**:
  - Expose `Service/tomo` HTTP (`port: 80 -> 8090`) through a TLS-terminating Ingress / Gateway controller.
  - Because plain-TCP DICOM DIMSE (`11112/TCP`) uses unencrypted Upper Layer framing without Bearer auth, enable native **DIMSE TLS / mTLS** (`dimse.tls.enabled=true`, `dimse.tls.existingSecret=...` mounting `tls.crt`, `tls.key`, and optional `ca.crt` for mutual TLS), restrict ingress on port `11112` using a Kubernetes `NetworkPolicy` or trusted internal PACS VLAN/VPN, or omit `DIMSE_PORT` if ingesting exclusively via authenticated HTTPS `STOW-RS`.

---

## 3. Cloud Object Storage (`S3` / `MinIO` / `GCS` / `Azure`)

Default GHCR images use local/POSIX/`file://` storage with zero `cmake` dependencies. To build with native S3/GCS/Azure object stores or test locally against **MinIO**:

- **Compose S3 / MinIO Profile**: Boot an isolated MinIO + `tomo-s3` (`CARGO_FEATURES=cloud-s3`) lakehouse writing directly to `s3://tomo-lakehouse/tomo`:

```bash
docker compose --profile s3 up --build -d
curl -sf http://127.0.0.1:8091/api/stats | jq
```

- **Custom Cloud & Multi-Tenant Deployments**:
  1. Build the binary/image with `--features cloud-all` (or `cloud`, `cloud-s3`, `cloud-gcs`, `cloud-azure`; `Dockerfile` accepts `--build-arg CARGO_FEATURES=cloud-s3` and installs `cmake` automatically when `CARGO_FEATURES` is non-empty).
  2. Configure `DATASET_URI=s3://your-bucket/tomo` (or `gs://...`, or `LANCE_WAREHOUSE_URI` / `--warehouse-uri` with optional `TENANT_SLUG` / `--tenant-slug` and `--register-lance-namespace` for `DirectoryNamespace` registration) and provide cloud workload identity / IAM credentials (`AWS_*`, `AWS_ENDPOINT`, `AWS_ALLOW_HTTP=true` for MinIO HTTP, `AWS_VIRTUAL_HOSTED_STYLE_REQUEST=false` for path-style buckets, `GOOGLE_APPLICATION_CREDENTIALS`, etc.).

---

## 4. CPU-Only Multimodal Embeddings & Python Interop

- **Default**: Pure-Rust `local-multimodal-768` runs inline on CPU at ingest time with zero external dependencies.
- **In-Process CPU ONNX Runtime (`--features onnx`)**: Compile with `cargo build --release --features onnx`, provide `libonnxruntime.so` / `.dylib` via `ORT_DYLIB_PATH` (or `--onnx-dylib`), and configure `ONNX_VISION_MODEL` (plus optional `ONNX_TEXT_MODEL` + `ONNX_TOKENIZER`, `ONNX_IMAGE_SIZE=224`, `ONNX_NORM=clip|imagenet|zero-one`, `ONNX_THREADS=4`).
- **External CPU Embedder**: Point `EMBEDDER_URL` at any OpenAI-compatible `/v1/embeddings` server (such as CPU Ollama or `llama.cpp`, e.g., `http://host.docker.internal:11434/v1/embeddings` with `EMBEDDER_MODEL=nomic-embed-text`).
- **Offline Python Jobs (`pylance` + `tomo-embed`)**: After mutating Lance columns externally on CPU (`RadiomicsEmbedder`, `BioMedCLIP --device cpu`, or batch scripts), trigger the running server to reload its cached `Arc<Dataset>` handles without restarting:

```bash
curl -sf -X POST -H "Authorization: Bearer $API_TOKEN" \
  http://127.0.0.1:8090/api/cache/invalidate
```

---

## 5. Prometheus `/metrics` & Security Audit Logs

Tomo exposes an OpenMetrics / Prometheus text endpoint at **`GET /metrics`** (`text/plain; version=0.0.4; charset=utf-8`):

- **Metrics Covered**:
  - HTTP request counts & latency histogram (`tomo_http_requests_total` with UID-free normalized route labels, `tomo_http_request_duration_seconds_*`)
  - **Security & Lifecycle Counters**: `tomo_auth_failures_total`, `tomo_auth_forbidden_total`, `tomo_ingested_series_total`, `tomo_ingested_frames_total`, `tomo_wado_streamed_bytes_total`, `tomo_studies_deleted_total`, `tomo_series_deleted_total`, `tomo_compactions_total`, `tomo_reembeds_total`, `tomo_jobs_total`, `tomo_study_routes_total`, `tomo_stow_pushes_total`, `tomo_retention_runs_total`, `tomo_webhook_deliveries_total`, `tomo_inference_runs_total`, `tomo_gsps_created_total`, `tomo_sc_created_total`
  - **DIMSE SCP, Spooler & Prefetch Counters**: `tomo_dimse_associations_total`, `tomo_dimse_associations_active`, `tomo_dimse_commands_total`, `tomo_dimse_c_get_instances_sent_total`, `tomo_dimse_c_move_instances_sent_total` (`DIMSE_MOVE_DESTINATIONS` / `--dimse-move-dest AE=host:port`), `tomo_prefetch_runs_total`, `tomo_prefetch_priors_moved_total`, `tomo_spool_studies_active`, `tomo_study_complete_duration_seconds_*`, `tomo_jobs_active`
  - **Optional OTLP Tracing (`--features otlp`)**: Build with `--features otlp` and configure `--otlp-endpoint` (`OTEL_EXPORTER_OTLP_ENDPOINT`) to export OpenTelemetry spans alongside Prometheus `/metrics`.
  - **Live Lance v2.2 Gauges**: `tomo_dataset_rows`, `tomo_dataset_fragments`, `tomo_dataset_version`, `tomo_dataset_cache_hits_total`, `tomo_stale_series_embeddings`, `tomo_stale_frames_embeddings`
- **WADO-RS Metadata, BulkDataURI, Thumbnails, Series Deletion, De-Identified Study/Series ZIP Export, HTTP-to-PACS Routing, Study Retention & OpenAPI 3.1**: `GET /dicomweb/studies/{study}/metadata` and `GET /dicomweb/studies/{study}/series/{series}/instances/{sop}/metadata` (`read` role) stream PS3.18 `application/dicom+json` headers with zero `pixel_frame_blob` I/O and emit PS3.18 `BulkDataURI` links for `"7FE00010"` pixel data (`GET .../instances/{sop}/bulkdata/7FE00010`, supporting `multipart/related` and `application/octet-stream` for drop-in OHIF v3 interop — see [examples/ohif-v3/README.md](../examples/ohif-v3/README.md)); `GET /api/studies/{study}/series/{series}/wsi/pyramid` and `GET /api/studies/{study}/series/{series}/wsi/tiles/{level}/{col}/{row}` (`read` role, `tomo_wsi_tiles_served_total`) serve multi-resolution DICOM Whole-Slide Imaging (`SM`, `1.2.840.10008.5.1.4.1.1.77.1.6`) pyramid tiles (`TILED_FULL` and `TILED_SPARSE`) via O(1) Lance Blob V2 reads; `GET /dicomweb/studies/{study}/thumbnail`, `GET /dicomweb/studies/{study}/series/{series}/thumbnail`, and `GET /dicomweb/studies/{study}/series/{series}/instances/{sop}/thumbnail` (`read` role) render PNG/JPEG previews (default `viewport=128,128`); `DELETE /api/studies/{study}/series/{series}` (`admin` role) deletes a single series and its frames while preserving sibling series in the same study (`series_deleted` audit event); `GET /api/studies/{study}/archive.zip` and `GET /api/studies/{study}/series/{series}/archive.zip` (`read` role, optional `?deidentify=true` PS3.15 Basic Profile de-identification) stream verified PKZIP archives containing `manifest.json` and DICOM Part-10 `.dcm` files (`study_archive_export` / `series_archive_export` audit events); `POST /api/studies/{study}/route` (`annotate` role) forwards a study or series via DIMSE `C-STORE` (plain TCP or `tls://`) to any AE configured in `DIMSE_MOVE_DESTINATIONS` (`study_routed` audit event); `POST /api/maintenance/retention` (`admin` role) previews (`dry_run: true` default) or applies age/date-based study expiration with `exclude_tags` cohort protection and optional compaction (`retention_policy_run` audit event); `GET /api/openapi.json` (`read` role) serves the OpenAPI `3.1.0` contract.
- **Legacy WADO-URI (`GET /wado`)**: `GET /wado?requestType=WADO&studyUID=...&seriesUID=...&objectUID=...` (`read` role) serves DICOM Part-10 objects (`contentType=application/dicom`, optional `transferSyntax`, optional `anonymize=yes` PS3.15 de-identification) and server-side rendered `image/jpeg` (default) / `image/png` frames (`frameNumber`, `windowCenter`/`windowWidth`, `rows`/`columns`, `imageQuality`).
- **Authentication, Scoped RBAC & OIDC/JWKS SSO**: Configure static Bearer tokens via `API_TOKEN` (legacy `admin`), or role-scoped `API_TOKEN_READ`, `API_TOKEN_ANNOTATE`, and `API_TOKEN_ADMIN` (`--api-token-read`, `--api-token-annotate`, `--api-token-admin`), and/or enable asymmetric JWT verification via `OIDC_ISSUER` (`--oidc-issuer`), optional `OIDC_AUDIENCE` (`--oidc-audience`), optional `OIDC_JWKS_URL`, `OIDC_ROLE_CLAIM` (dotted or URL-namespaced claim path such as `realm_access.roles`, default `roles`), `OIDC_DEFAULT_ROLE`, and `OIDC_JWKS_TTL_SECS`. Static tokens and OIDC JWTs work simultaneously: `read` permits searches, QIDO/WADO-RS reads, OpenAPI schema inspection, cohort exports, and `/metrics`; `annotate` adds cohort tagging, bulk tagging, study PACS routing, measurement SR creation, and STOW-RS; `admin` adds study/series deletion, ingest, compaction/re-embedding/retention, cache invalidation, and `GET /api/audit`.
- **Structured & Durable Audit Logs**: Security and lifecycle events (`auth_failure`, `auth_forbidden`, `directory_ingest_blocked`, `ingest`, `study_deleted`, `series_deleted`, `study_archive_export`, `series_archive_export`, `study_routed`, `study_prefetched`, `retention_policy_run`, `lance_compaction`, `lance_reembed`, `async_maintenance_job`, `series_tags_updated`, `bulk_tags_updated`, `webhook_registered`, `webhook_deleted`, `webhook_tested`, `dimse_association`, `dimse_command`) emit to the `tracing` target `"audit"` without logging PHI or raw tokens (`RUST_LOG=info,audit=info`). When `AUDIT_LOG_PATH` (`--audit-log`) is configured, events also append to a SHA-256 hash-chained NDJSON file queryable and verifiable via Admin `GET /api/audit`.
- **Signed Event Webhooks (`WEBHOOK_URL`, `WEBHOOK_SECRET`, `WEBHOOK_EVENTS`)**: Configure at startup (`--webhook-url`, `--webhook-secret`, `--webhook-events`) or dynamically via Admin `GET/POST /api/webhooks`, `DELETE /api/webhooks/{id}`, and `POST /api/webhooks/{id}/test` (or the Workstation **Webhooks** modal). Runtime targets persist atomically to `<data_dir>/webhooks.json` (`0o600` on Unix; validated by `tomo doctor`), excluding startup CLI/env targets. Dispatches asynchronous HTTP `POST` events (`study.ingested`, `study.assembled`, `storage.committed`, `mpps.created`, `mpps.updated`, `prefetch.completed`, `sr.created`, `seg.imported`, `gsps.created`, `rtstruct.created`, `document.created`, `sc.created`, `inference.completed`, `workitem.created`, `workitem.updated`, `study.deleted`, `series.deleted`, `retention.completed`, `webhook.test`) with exponential backoff retries, optional `X-Tomo-Signature-256: sha256=<hex>` HMAC-SHA256 signatures, and `tomo_webhook_deliveries_total` telemetry. The DIMSE SCP also handles Storage Commitment Push Model (`1.2.840.10008.1.20.1`, `N-ACTION` / `N-EVENT-REPORT`) across Lance and WAL staging modes, delivering reverse-association callbacks when the calling AE is registered in `DIMSE_MOVE_DESTINATIONS` / Gateway Peers or same-association events otherwise. The DIMSE SCP also serves **Modality Worklist (MWL) `C-FIND`** (`1.2.840.10008.5.1.4.31`) directly from scheduled items in the shared `UpsWorklist` and **MPPS `N-CREATE` / `N-SET`** (`1.2.840.10008.3.1.2.3.3`) syncing workitem state transitions (`mpps_records.json`, inspectable via `GET /api/gateway/mpps`).
- **Audit Log Streaming Verification, Rotation & Zero-Downtime TLS Reload (`--audit-max-bytes`)**: Audit chain verification streams NDJSON line-by-line in `O(1)` memory. Set `--audit-max-bytes <BYTES>` (`AUDIT_MAX_BYTES` or Helm `audit.maxBytes`) to rotate `audit.ndjson` into timestamped segments linked via genesis `audit_log_rotated` checkpoint records (`rotated_from_seq`, `rotated_from_hash`, `archive_file`) so both archived and active segments independently verify. Both DIMSE SCP and gRPC TLS/mTLS listeners watch certificate/key/CA file metadata every 5s and hot-reload rotated bundles without restarting (retaining the previous valid acceptor on transient parse failures).
- **Horizontal Read-Replica Scaling & Restart-Safe Outbound Auth (`--read-only`, `--dataset-cache-ttl-ms`, `STOW_BEARER_TOKEN_*`)**: Run a **1-Writer + N Read-Replicas** topology on shared object storage (S3/GCS/Azure) by deploying read replicas with `--read-only` (`READ_ONLY=true`) and `--dataset-cache-ttl-ms <MS>` (`DATASET_CACHE_TTL_MS`, e.g. `2000`), or Helm `readOnlyReplica=true`, `replicaCount=3`, `storage.datasetCacheTtlMs=2000`, `dimse.enabled=false` (enabling `RollingUpdate` and blocking all HTTP/gRPC write routes while automatically refreshing cached Lance `Dataset` handles). For queued outbound STOW-RS retries that must survive pod restarts without persisting secrets to disk, provide `STOW_BEARER_TOKEN_<NORMALIZED_AE>` (e.g. `STOW_BEARER_TOKEN_CLOUD_STOW`) or fallback `STOW_DEFAULT_BEARER_TOKEN` via environment/Kubernetes Secret.
- **Live Server-Sent Events (`GET /api/events`)**: Streams real-time event notifications (`connected`, `study.ingested`, `study.assembled`, `prefetch.completed`, `sr.created`, `seg.imported`, `gsps.created`, `rtstruct.created`, `document.created`, `sc.created`, `inference.completed`, `workitem.created`, `workitem.updated`, `study.deleted`, `series.deleted`, `tags.updated`, `retention.completed`) with `tomo_sse_clients_active` and `tomo_sse_events_sent_total` Prometheus metrics.
- **Prior-Study Prefetch (`C-FIND`/`C-MOVE`) (`PREFETCH_*`, `POST /api/studies/{study}/prefetch`)**: Pull relevant prior studies automatically on ingest (`--prefetch-auto` / `PREFETCH_AUTO`, `--prefetch-source-ae` / `PREFETCH_SOURCE_AE` matching an AE in `DIMSE_MOVE_DESTINATIONS`, `--prefetch-move-dest-ae` / `PREFETCH_MOVE_DEST_AE`, `--prefetch-max-priors` / `PREFETCH_MAX_PRIORS`, `--prefetch-lookback-days` / `PREFETCH_LOOKBACK_DAYS`, `--prefetch-no-match-modality` / `PREFETCH_MATCH_MODALITY`, `--prefetch-no-match-body-part` / `PREFETCH_MATCH_BODY_PART`) or on demand via `POST /api/studies/{study}/prefetch` (`annotate` role, supports `dry_run: true` preview) and the Workstation **Fetch Priors** modal. Also configurable in Helm via `prefetch.*` and `dimse.spool.*` (`values.yaml`).
- **Gateway & Spool Observability (`GET /api/gateway/status`)**: Read-role (`read`) endpoint returning zero-PHI live DIMSE/mTLS listener posture, allowed calling AEs, WAL study spooler inflight bytes/utilization/studies and recent assemblies (`study_uid_sha256` only), configured DIMSE / STOW-RS peers (with URL credentials redacted), and live association/route/prefetch counters. Surfaced in the Workstation **Gateway** modal with automatic SSE refresh on `study.assembled` and `prefetch.completed`.
- **Gateway Control Plane (`POST /api/gateway/peers/{ae}/test`, `POST /api/gateway/spool/flush`)**: Admin-role (`admin`) endpoints for running live DIMSE `C-ECHO` (TCP/TLS/mTLS) or STOW-RS `OPTIONS` connectivity probes against configured peers (with sanitized endpoints/errors and `tomo_gateway_peer_tests_total`), and force-flushing all or a single inflight WAL study spooler batch by zero-PHI 64-hex `study_uid_hash` (`tomo_spool_manual_flushes_total`), exposed directly inside the Workstation **Gateway** modal (**Test**, **Flush All**, and per-study **Flush**).
- **Durable Runtime Gateway Peer Registry (`POST /api/gateway/peers`, `DELETE /api/gateway/peers/{ae}`)**: Admin-role (`admin`) CRUD endpoints backed by `<data_dir>/gateway_peers.json` (static CLI/env peers remain immutable and return `409 Conflict`). Runtime peers are immediately shared across HTTP routing, prefetch, probes, and DIMSE SCP `C-MOVE`, emit `"gateway.peers_updated"` SSE events, strip URL credentials from all API responses and audit entries, and are manageable inline in the Workstation **Gateway** modal (**Add Peer** / **Remove**).
- **DICOMweb UPS-RS Worklist & HL7 FHIR R4 `Task` Sync (`--ups-auto-enqueue`, `--ups-auto-label`, `--ups-worklist-path`)**: Configure automated `SCHEDULED` AI/clinical workitem creation on study ingest (`UPS_AUTO_ENQUEUE`, `UPS_AUTO_LABEL`, `UPS_WORKLIST_PATH`, or Helm `ups.*`), managed bidirectionally via `/dicomweb/workitems*`, `/api/workitems*`, and HL7 FHIR R4 `GET/POST /fhir/Task` & `GET/PUT /fhir/Task/{id}`.
- **gRPC Gateway Control Plane, TLS/mTLS & Health (`--gateway-grpc-port`, `--gateway-grpc-tls-*`)**: Enable the typed Protobuf/gRPC `opentomo.gateway.v1.GatewayService` and `grpc.health.v1.Health` listener via `GATEWAY_GRPC_PORT` (default port `50051` when enabled in Helm `grpc.enabled=true`). Shares HTTP static Bearer + OIDC/JWKS tenant-scoped RBAC, supports optional TLS/mTLS via `GATEWAY_GRPC_TLS_CERT`, `GATEWAY_GRPC_TLS_KEY`, and `GATEWAY_GRPC_TLS_CLIENT_CA` (ALPN `h2`, Helm `grpc.tls.*`), and supports gap-free `WatchAssembledStudies` replay via `since_assembled_at_micros`.
- **Outbound SSRF Guardrails & Readiness Probe (`--block-private-outbound`, `GET /readyz`)**: Cloud metadata (`metadata.google.internal`, `metadata.goog`), link-local (`169.254.0.0/16`, `fe80::/10`), and unspecified (`0.0.0.0/8`, `::`) outbound HTTP/STOW-RS URLs are always rejected. Set `--block-private-outbound` (`BLOCK_PRIVATE_OUTBOUND=true` or Helm `security.blockPrivateOutbound=true`) to also reject cleartext `http://`/`stow://`, loopback, RFC1918 private networks, CGNAT (`100.64.0.0/10`), and IPv6 ULA (`fc00::/7`). Standard JSON control-plane HTTP routes enforce an 8 MiB request body cap while upload/STOW-RS/image-search/NIfTI/de-ID-preview routes allow 512 MiB. Kubernetes `readinessProbe` targets unauthenticated `GET /readyz` (checking Lance store access and spool backpressure), while `livenessProbe` targets `GET /healthz`.
- **Interactive AI Inference Runner (`--inference-url`, `--inference-token`)**: Built-in CPU lesion/tissue segmentation models are always enabled via `GET /api/inference/models` and `POST /api/studies/{study}/series/{series}/inference`; optionally configure a remote HTTP NIfTI inference worker with `INFERENCE_URL` (`--inference-url`), `INFERENCE_TOKEN` (`--inference-token`), or Helm `inference.url` / `inference.token`.
- **Configurable PS3.15 De-Identification Profiles & Opt-In Pixel Redaction (`DEID_PROFILE`, `DEID_POLICY`)**: Strictly optional and disabled by default (`DEIDENTIFY=false`). When enabled, select `basic` (default), `retain_longitudinal_dates` (deterministic salted per-patient calendar shift preserving inter-study intervals), `retain_safe_private`, or `research_custom` via `--deid-profile` / `--deid-policy` (JSON `keep_tags`, `remove_tags`, `retain_safe_private_creators`, `scrub_overlays_and_curves`, `mask_pixel_rects`, `auto_mask_burned_in_banner_pct`), emits CID 7050 `DeidentificationMethodCodeSequence (0012,0064)`, and optionally masks uncompressed burned-in pixel PHI via repeatable `--deid-mask-rect X,Y,W,H` or `--deid-mask-burned-in-pct 1..=50` (`DEID_MASK_BURNED_IN_PCT`, off by default). Dry-run tag diffs (including `burned_in_annotation_warning` and `pixel_redaction_configured`) are available via Admin `POST /api/deid/preview` or the Workstation **De-ID Preview** modal.

---

## 6. Compaction, Telemetry, Backups & ARM64 Builds

- **Telemetry & Provenance**: Poll `GET /api/stats` to verify `frames_dataset.storage_version == "2.2"`, `blob_v2_kind_sample == "Packed"`, row counts, `embedding_provenance` stale counts, `available_tags`, cache hits, and active `dimse_port` / `dimse_ae_title`.
- **Async Maintenance & Graceful Shutdown**: Append `?async=true` to `/api/maintenance/compact` or `/api/maintenance/reembed` for non-blocking `202 Accepted` execution polled via `GET /api/jobs` / `GET /api/jobs/{id}` and cancellable via `POST /api/jobs/{id}/cancel`. On `SIGINT`/`SIGTERM`, both HTTP and DIMSE SCP listeners drain cleanly without leaving partially committed Lance manifests.
- **Compaction & Physical Deletion**: Soft deletes via `DELETE /api/studies/{study}` mark rows tombstone-deleted until compacted. Schedule periodic maintenance to collapse append deltas and prune old manifests/blobs:

```bash
curl -sf -X POST -H "Authorization: Bearer $API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"retain_versions": 1, "delete_unverified": true}' \
  http://127.0.0.1:8090/api/maintenance/compact | jq
```

- **Backups**: Snapshot the `/data` volume (or `dicom_series.lance/` + `dicom_frames.lance/` object prefix) during quiet windows or right after compaction.
- **Multi-Arch Containers & Prebuilt `tomo` CLI Binaries**: Tagged releases publish **multi-architecture OCI images** (`linux/amd64` + `linux/arm64`) to `ghcr.io/opentomo/tomo` as well as **prebuilt `tomo` CLI archives** (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-apple-darwin`) with `SHA-256` checksums on GitHub Releases:

```bash
# Pull the multi-arch container image (auto-selects linux/amd64 or linux/arm64)
docker pull ghcr.io/opentomo/tomo:latest

# Or verify and extract a prebuilt tomo CLI binary (example: Linux arm64)
curl -fsSLO https://github.com/opentomo/tomo/releases/download/v0.29.0/tomo-v0.29.0-aarch64-unknown-linux-gnu.tar.gz
curl -fsSLO https://github.com/opentomo/tomo/releases/download/v0.29.0/tomo-v0.29.0-SHA256SUMS.txt
sha256sum -c tomo-v0.29.0-SHA256SUMS.txt --ignore-missing
tar -xzf tomo-v0.29.0-aarch64-unknown-linux-gnu.tar.gz -C /usr/local/bin tomo

# Or build the container locally with zero emulation
docker build -t tomo:0.29.0 .
```

The container image provides `/usr/local/bin/tomo`.

### Offline Diagnostics, De-Identification, Ingest, Export & DICOM Transfer CLI (`tomo doctor`, `tomo dump`, `tomo ingest`, `tomo export`, `tomo deid`, `tomo echo`, `tomo find`, `tomo get`, `tomo send`)

```bash
# Strictly read-only inspection of Lance v2.2 datasets, SHA-256 audit hash-chain, spool WAL, and runtime JSON stores
tomo doctor --data-dir /data --audit-log /data/audit.ndjson --json

# Pure-Rust DICOM Part-10 tag & sequence inspector (supports --tag GGGG,EEEE and --redact-phi)
tomo dump ./study-dir/slice-0.dcm --redact-phi --json
tomo dump ./study-dir/slice-0.dcm --tag 0008,0060 --tag 0028,0010 --json

# Offline DICOM-to-Lance v2.2 Blob V2 batch ingestor (local or s3:// / gs:// / az://, no HTTP server required)
DEID_SALT="<secret>" tomo ingest ./study-dir --dataset-uri /data --deidentify --profile retain_longitudinal_dates --json

# Offline Lance cohort (Parquet, Arrow IPC, CSV, NDJSON, JSON) & 3D NIfTI-1 (.nii.gz / .nii) exporter
tomo export --data-dir /data --kind series --format parquet --output ./series.parquet --json
tomo export --data-dir /data --kind frames --format arrow --limit 1000 --output ./frames.arrow --json
tomo export --data-dir /data --kind nifti --study-uid 1.2.3 --series-uid 1.2.3.1 --output ./volume.nii.gz --json

# Offline HIPAA / DICOM PS3.15 de-identification into a PHI-free remapped UID hierarchy (fail-closed salt guard)
DEID_SALT="<secret>" tomo deid ./study-dir --output ./study-deid --profile retain_longitudinal_dates --json
tomo deid ./study-dir --dry-run --allow-default-salt --json

# Standalone DICOM C-ECHO verification probe (supports plain TCP, tls://host:port[?sni=...], and mTLS)
tomo echo 127.0.0.1:11112 --calling-ae TOMO_ECHO --called-ae TOMO --json
tomo echo tls://pacs.example.org:2762 --called-ae PACS_ARCHIVE --ca-cert ca.crt --client-cert client.crt --client-key client.key --json

# Pure-Rust DICOM C-FIND query (PATIENT, STUDY, SERIES, IMAGE over TCP/TLS/mTLS with optional --redact-phi)
tomo find 127.0.0.1:11112 --called-ae TOMO --level study --modality CT --redact-phi --json
tomo find tls://pacs.example.org:2762 --called-ae PACS_ARCHIVE --level series --study-uid 1.2.3 --ca-cert ca.crt --json

# Pure-Rust DICOM C-GET retrieve (STUDY, SERIES, IMAGE over TCP/TLS/mTLS into PHI-free UID tree)
tomo get 127.0.0.1:11112 --called-ae TOMO --study-uid 1.2.3 --output ./retrieved --json
tomo get tls://pacs.example.org:2762 --called-ae PACS_ARCHIVE --study-uid 1.2.3 --series-uid 1.2.3.1 --ca-cert ca.crt --output ./retrieved --json

# Push DICOM Part-10 files or recursive directories over DIMSE C-STORE (TCP/TLS/mTLS) or DICOMweb STOW-RS
tomo send 127.0.0.1:11112 ./study-dir --calling-ae TOMO_SEND --called-ae TOMO --batch-size 64 --json
tomo send tls://pacs.example.org:2762 ./study-dir --called-ae PACS_ARCHIVE --ca-cert ca.crt --client-cert client.crt --client-key client.key --json
TOMO_BEARER_TOKEN="<token>" tomo send stows://pacs.example.org/dicomweb/studies ./study-dir --batch-size 32 --json
```
