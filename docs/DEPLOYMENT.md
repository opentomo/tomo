# Deployment & Operations Guide

`dicom-lance` runs cleanly as a single **CPU-only** container (`no GPU required`) serving HTTP/DICOMweb (`8090`), the Cornerstone3D static viewer, and an optional asynchronous DICOM DIMSE `C-ECHO` / `C-STORE` / `C-FIND` / `C-GET` / `C-MOVE` SCP listener (`11112`) backed by persistent Lance v2.2 storage.

> **Research / Non-Diagnostic Use Only**: `dicom-lance` is an experimental reference implementation. Do not deploy without TLS termination, strong authentication tokens, encrypted storage volumes, and your institution's compliance review.

---

## 1. Docker Compose (Single-Host)

Start the server with the published image (`ghcr.io/opentomo/tomo:0.16.0`) and a persistent named Docker volume mounted at `/data`:

```bash
docker compose up -d
```

- **Viewer & DICOMweb**: `http://127.0.0.1:8090`
- **DIMSE SCP**: `127.0.0.1:11112` (`AE Title: DICOMLANCE`)
- **Health Check**: `/healthz` checked via built-in bash `/dev/tcp` inside the minimal Debian runtime image.

Verify DIMSE connectivity using DCMTK (`echoscu` / `storescu`) and inspect live Lance v2.2 telemetry:

```bash
echoscu -aec DICOMLANCE 127.0.0.1 11112
curl -sf http://127.0.0.1:8090/api/stats | jq
```

### Hardened Production Overrides

Before exposing HTTP beyond `localhost` or ingesting external studies:

1. Set `SEED_ON_START=false` once initial phantoms are no longer needed.
2. Set strong Bearer token(s): either legacy `API_TOKEN` (`admin` role) or scoped RBAC tiers (`API_TOKEN_READ`, `API_TOKEN_ANNOTATE`, `API_TOKEN_ADMIN`, comma-separated per tier). Set `AUDIT_LOG_PATH=/data/audit.ndjson` (or `--audit-log`) to enable the append-only SHA-256 hash-chained audit sink inspected via Admin `GET /api/audit`.
3. Set `CORS_ORIGINS` to your explicit `https://` origin(s) and terminate TLS in front of port `8090` (Caddy, Nginx, Envoy, or Ingress).
4. Set `DEIDENTIFY=true` with a persistent site-specific `DEIDENTIFY_SALT` for PS3.15 pseudonymization + UID remapping.
5. Set `DIMSE_STRICT_AE=true` when accepting associations on `:11112`, enable native **DIMSE TLS / mTLS** with `DIMSE_TLS_CERT` (`--dimse-tls-cert`), `DIMSE_TLS_KEY` (`--dimse-tls-key`), and optional `DIMSE_TLS_CLIENT_CA` (`--dimse-tls-client-ca`, or Helm `dimse.tls.enabled=true` + `dimse.tls.existingSecret`), and configure bidirectional **outbound DIMSE TLS** destinations using `DIMSE_MOVE_DESTINATIONS="PACS_TLS=tls://pacs.internal:2762?sni=pacs.internal"` + `DIMSE_TLS_OUTBOUND_CA` (`--dimse-tls-outbound-ca`, optional `--dimse-tls-outbound-cert`/`--dimse-tls-outbound-key` for mTLS).
6. Bind `PORT=8090` strictly behind your TLS reverse proxy (`ALLOW_DIRECTORY_INGEST` defaults to `false` whenever `HOST` is non-loopback).

---

## 2. Kubernetes Deployment

Apply the CPU-only manifests in [deploy/k8s/dicom-lance.yaml](../deploy/k8s/dicom-lance.yaml) after replacing the placeholder values in `Secret/dicom-lance-secrets` and `CORS_ORIGINS`:

```bash
kubectl apply -f deploy/k8s/dicom-lance.yaml
kubectl rollout status deployment/dicom-lance
```

Or install using the **Helm v3 Chart** (`deploy/helm/dicom-lance/` — or published OCI chart `oci://ghcr.io/opentomo/charts/tomo`), which supports optional `Ingress`, DIMSE `NetworkPolicy` CIDR isolation, Prometheus `ServiceMonitor`, OIDC/JWKS SSO, and scoped RBAC tokens:

```bash
helm upgrade --install tomo ./deploy/helm/dicom-lance \
  --set corsOrigins="https://viewer.example.org" \
  --set networkPolicy.enabled=true \
  --set ingress.enabled=true

# Or directly from GHCR OCI registry on tagged releases:
# helm upgrade --install tomo oci://ghcr.io/opentomo/charts/tomo --version 0.16.0
```

### Key Manifest Design Decisions

- **Single-Writer Storage (`replicas: 1` + `strategy: Recreate`)**: The default manifest mounts a `ReadWriteOnce` `PersistentVolumeClaim` (`dicom-lance-data`, `50Gi`) at `/data`. Keeping `replicas: 1` with `Recreate` ensures a replacement pod does not race with an active writer during rollouts.
- **Non-Root Security Context**: Runs as `uid=10001` / `gid=10001` (`dicom`), drops all Linux capabilities, disables privilege escalation, and applies `seccompProfile: RuntimeDefault`.
- **No GPU Required**: Requests `500m` CPU / `512Mi` RAM and caps at `2` CPU / `4Gi` RAM; all server-side rendering, 768-d multimodal embeddings, QIDO/WADO-RS, and Lance v2.2 I/O run on CPU.
- **TLS & Network Segmentation**:
  - Expose `Service/dicom-lance` HTTP (`port: 80 -> 8090`) through a TLS-terminating Ingress / Gateway controller.
  - Because plain-TCP DICOM DIMSE (`11112/TCP`) uses unencrypted Upper Layer framing without Bearer auth, enable native **DIMSE TLS / mTLS** (`dimse.tls.enabled=true`, `dimse.tls.existingSecret=...` mounting `tls.crt`, `tls.key`, and optional `ca.crt` for mutual TLS), restrict ingress on port `11112` using a Kubernetes `NetworkPolicy` or trusted internal PACS VLAN/VPN, or omit `DIMSE_PORT` if ingesting exclusively via authenticated HTTPS `STOW-RS`.

---

## 3. Cloud Object Storage (`S3` / `MinIO` / `GCS` / `Azure`)

Default GHCR images use local/POSIX/`file://` storage with zero `cmake` dependencies. To build with native S3/GCS/Azure object stores or test locally against **MinIO**:

- **Compose S3 / MinIO Profile**: Boot an isolated MinIO + `tomo-s3` (`CARGO_FEATURES=cloud-s3`) lakehouse writing directly to `s3://tomo-lakehouse/tomo`:

```bash
docker compose --profile s3 up --build -d
curl -sf http://127.0.0.1:8091/api/stats | jq
```

- **Custom Cloud Deployments**:
  1. Build the binary/image with `--features cloud` (or `cloud-s3`, `cloud-gcs`, `cloud-azure`; `Dockerfile` accepts `--build-arg CARGO_FEATURES=cloud-s3` and installs `cmake` automatically when `CARGO_FEATURES` is non-empty).
  2. Configure `DATASET_URI=s3://your-bucket/dicom-lance` (or `gs://...`) and provide cloud workload identity / IAM credentials (`AWS_*`, `AWS_ENDPOINT`, `AWS_ALLOW_HTTP=true` for MinIO HTTP, `AWS_VIRTUAL_HOSTED_STYLE_REQUEST=false` for path-style buckets, `GOOGLE_APPLICATION_CREDENTIALS`, etc.).

---

## 4. CPU-Only Multimodal Embeddings & Python Interop

- **Default**: Pure-Rust `local-multimodal-768` runs inline on CPU at ingest time with zero external dependencies.
- **In-Process CPU ONNX Runtime (`--features onnx`)**: Compile with `cargo build --release --features onnx`, provide `libonnxruntime.so` / `.dylib` via `ORT_DYLIB_PATH` (or `--onnx-dylib`), and configure `ONNX_VISION_MODEL` (plus optional `ONNX_TEXT_MODEL` + `ONNX_TOKENIZER`, `ONNX_IMAGE_SIZE=224`, `ONNX_NORM=clip|imagenet|zero-one`, `ONNX_THREADS=4`).
- **External CPU Embedder**: Point `EMBEDDER_URL` at any OpenAI-compatible `/v1/embeddings` server (such as CPU Ollama or `llama.cpp`, e.g., `http://host.docker.internal:11434/v1/embeddings` with `EMBEDDER_MODEL=nomic-embed-text`).
- **Offline Python Jobs (`pylance` + `dicom-lance-embed`)**: After mutating Lance columns externally on CPU (`RadiomicsEmbedder`, `BioMedCLIP --device cpu`, or batch scripts), trigger the running server to reload its cached `Arc<Dataset>` handles without restarting:

```bash
curl -sf -X POST -H "Authorization: Bearer $API_TOKEN" \
  http://127.0.0.1:8090/api/cache/invalidate
```

---

## 5. Prometheus `/metrics` & Security Audit Logs

`dicom-lance` exposes an OpenMetrics / Prometheus text endpoint at **`GET /metrics`** (`text/plain; version=0.0.4; charset=utf-8`):

- **Metrics Covered**:
  - HTTP request counts & latency histogram (`dicom_lance_http_requests_total` with UID-free normalized route labels, `dicom_lance_http_request_duration_seconds_*`)
  - **Security & Lifecycle Counters**: `dicom_lance_auth_failures_total`, `dicom_lance_auth_forbidden_total`, `dicom_lance_ingested_series_total`, `dicom_lance_ingested_frames_total`, `dicom_lance_wado_streamed_bytes_total`, `dicom_lance_studies_deleted_total`, `dicom_lance_series_deleted_total`, `dicom_lance_compactions_total`, `dicom_lance_reembeds_total`, `dicom_lance_jobs_total`, `dicom_lance_study_routes_total`, `dicom_lance_retention_runs_total`, `dicom_lance_webhook_deliveries_total`
  - **DIMSE SCP & Move Counters**: `dicom_lance_dimse_associations_total`, `dicom_lance_dimse_associations_active`, `dicom_lance_dimse_commands_total`, `dicom_lance_dimse_c_get_instances_sent_total`, `dicom_lance_dimse_c_move_instances_sent_total` (`DIMSE_MOVE_DESTINATIONS` / `--dimse-move-dest AE=host:port`), `dicom_lance_jobs_active`
  - **Live Lance v2.2 Gauges**: `dicom_lance_dataset_rows`, `dicom_lance_dataset_fragments`, `dicom_lance_dataset_version`, `dicom_lance_dataset_cache_hits_total`, `dicom_lance_stale_series_embeddings`, `dicom_lance_stale_frames_embeddings`
- **WADO-RS Metadata, BulkDataURI, Thumbnails, Series Deletion, De-Identified Study/Series ZIP Export, HTTP-to-PACS Routing, Study Retention & OpenAPI 3.1**: `GET /dicomweb/studies/{study}/metadata` and `GET /dicomweb/studies/{study}/series/{series}/instances/{sop}/metadata` (`read` role) stream PS3.18 `application/dicom+json` headers with zero `pixel_frame_blob` I/O and emit PS3.18 `BulkDataURI` links for `"7FE00010"` pixel data (`GET .../instances/{sop}/bulkdata/7FE00010`, supporting `multipart/related` and `application/octet-stream` for drop-in OHIF v3 interop — see [examples/ohif-v3/README.md](../examples/ohif-v3/README.md)); `GET /dicomweb/studies/{study}/thumbnail`, `GET /dicomweb/studies/{study}/series/{series}/thumbnail`, and `GET /dicomweb/studies/{study}/series/{series}/instances/{sop}/thumbnail` (`read` role) render PNG/JPEG previews (default `viewport=128,128`); `DELETE /api/studies/{study}/series/{series}` (`admin` role) deletes a single series and its frames while preserving sibling series in the same study (`series_deleted` audit event); `GET /api/studies/{study}/archive.zip` and `GET /api/studies/{study}/series/{series}/archive.zip` (`read` role, optional `?deidentify=true` PS3.15 Basic Profile de-identification) stream verified PKZIP archives containing `manifest.json` and DICOM Part-10 `.dcm` files (`study_archive_export` / `series_archive_export` audit events); `POST /api/studies/{study}/route` (`annotate` role) forwards a study or series via DIMSE `C-STORE` (plain TCP or `tls://`) to any AE configured in `DIMSE_MOVE_DESTINATIONS` (`study_routed` audit event); `POST /api/maintenance/retention` (`admin` role) previews (`dry_run: true` default) or applies age/date-based study expiration with `exclude_tags` cohort protection and optional compaction (`retention_policy_run` audit event); `GET /api/openapi.json` (`read` role) serves the OpenAPI `3.1.0` contract.
- **Legacy WADO-URI (`GET /wado`)**: `GET /wado?requestType=WADO&studyUID=...&seriesUID=...&objectUID=...` (`read` role) serves DICOM Part-10 objects (`contentType=application/dicom`, optional `transferSyntax`, optional `anonymize=yes` PS3.15 de-identification) and server-side rendered `image/jpeg` (default) / `image/png` frames (`frameNumber`, `windowCenter`/`windowWidth`, `rows`/`columns`, `imageQuality`).
- **Authentication, Scoped RBAC & OIDC/JWKS SSO**: Configure static Bearer tokens via `API_TOKEN` (legacy `admin`), or role-scoped `API_TOKEN_READ`, `API_TOKEN_ANNOTATE`, and `API_TOKEN_ADMIN` (`--api-token-read`, `--api-token-annotate`, `--api-token-admin`), and/or enable asymmetric JWT verification via `OIDC_ISSUER` (`--oidc-issuer`), optional `OIDC_AUDIENCE` (`--oidc-audience`), optional `OIDC_JWKS_URL`, `OIDC_ROLE_CLAIM` (dotted or URL-namespaced claim path such as `realm_access.roles`, default `roles`), `OIDC_DEFAULT_ROLE`, and `OIDC_JWKS_TTL_SECS`. Static tokens and OIDC JWTs work simultaneously: `read` permits searches, QIDO/WADO-RS reads, OpenAPI schema inspection, cohort exports, and `/metrics`; `annotate` adds cohort tagging, bulk tagging, study PACS routing, measurement SR creation, and STOW-RS; `admin` adds study/series deletion, ingest, compaction/re-embedding/retention, cache invalidation, and `GET /api/audit`.
- **Structured & Durable Audit Logs**: Security and lifecycle events (`auth_failure`, `auth_forbidden`, `directory_ingest_blocked`, `ingest`, `study_deleted`, `series_deleted`, `study_archive_export`, `series_archive_export`, `study_routed`, `retention_policy_run`, `lance_compaction`, `lance_reembed`, `async_maintenance_job`, `series_tags_updated`, `bulk_tags_updated`, `webhook_registered`, `webhook_deleted`, `webhook_tested`, `dimse_association`, `dimse_command`) emit to the `tracing` target `"audit"` without logging PHI or raw tokens (`RUST_LOG=info,audit=info`). When `AUDIT_LOG_PATH` (`--audit-log`) is configured, events also append to a SHA-256 hash-chained NDJSON file queryable and verifiable via Admin `GET /api/audit`.
- **Signed Event Webhooks (`WEBHOOK_URL`, `WEBHOOK_SECRET`, `WEBHOOK_EVENTS`)**: Configure at startup (`--webhook-url`, `--webhook-secret`, `--webhook-events`) or dynamically via Admin `GET/POST /api/webhooks`, `DELETE /api/webhooks/{id}`, and `POST /api/webhooks/{id}/test` (or the Workstation **Webhooks** modal). Dispatches asynchronous HTTP `POST` events (`study.ingested`, `sr.created`, `seg.imported`, `workitem.created`, `workitem.updated`, `study.deleted`, `series.deleted`, `retention.completed`, `webhook.test`) with exponential backoff retries, optional `X-Tomo-Signature-256: sha256=<hex>` HMAC-SHA256 signatures, and `dicom_lance_webhook_deliveries_total` telemetry.
- **Live Server-Sent Events (`GET /api/events`)**: Streams real-time event notifications (`connected`, `study.ingested`, `sr.created`, `seg.imported`, `workitem.created`, `workitem.updated`, `study.deleted`, `series.deleted`, `tags.updated`, `retention.completed`) with `dicom_lance_sse_clients_active` and `dicom_lance_sse_events_sent_total` Prometheus metrics.
- **DICOMweb UPS-RS Worklist (`--ups-auto-enqueue`, `--ups-auto-label`, `--ups-worklist-path`)**: Configure automated `SCHEDULED` AI/clinical workitem creation on study ingest (`UPS_AUTO_ENQUEUE`, `UPS_AUTO_LABEL`, `UPS_WORKLIST_PATH`, or Helm `ups.*`), managed via `/dicomweb/workitems*` and `/api/workitems*`.
- **Configurable PS3.15 De-Identification Profiles (`DEID_PROFILE`, `DEID_POLICY`)**: Select `basic` (default), `retain_longitudinal_dates` (deterministic salted per-patient calendar shift preserving inter-study intervals), `retain_safe_private`, or `research_custom` via `--deid-profile` / `--deid-policy` (JSON `keep_tags`, `remove_tags`, `retain_safe_private_creators`), and dry-run tag diffs via Admin `POST /api/deid/preview` or the Workstation **De-ID Preview** modal.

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
curl -fsSLO https://github.com/opentomo/tomo/releases/download/v0.16.0/tomo-v0.16.0-aarch64-unknown-linux-gnu.tar.gz
curl -fsSLO https://github.com/opentomo/tomo/releases/download/v0.16.0/tomo-v0.16.0-SHA256SUMS.txt
sha256sum -c tomo-v0.16.0-SHA256SUMS.txt --ignore-missing
tar -xzf tomo-v0.16.0-aarch64-unknown-linux-gnu.tar.gz -C /usr/local/bin tomo

# Or build the container locally with zero emulation
docker build -t dicom-lance:0.16.0 .
```

The container image provides both `/usr/local/bin/dicom-lance` and `/usr/local/bin/tomo` (symlinked aliases), so either CLI name works seamlessly.
