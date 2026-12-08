# Tomo (`dicom-lance`)

[![CI](https://github.com/opentomo/tomo/actions/workflows/ci.yml/badge.svg)](https://github.com/opentomo/tomo/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

**Tomo — Open Medical Imaging Lakehouse** powered by **Rust**, **Lance v2.2 (`Blob V2`)** multimodal storage + Hybrid BM25 & 768-d Vector Search, **DICOMweb (`STOW-RS`, `QIDO-RS`, `WADO-RS`, `WADO-URI`, `UPS-RS`)**, **HL7 FHIR R4**, **NIfTI-1 AI Interop**, & **DIMSE/TLS**, and a **React 19 + TypeScript + Cornerstone3D v4** 2D Stack (with Cine loop & HU Histogram), 2-Up Compare, 3D MPR (Composite / MIP / MinIP / Average + slab thickness), & **3D Volume Rendering (`VOLUME_3D`)** workstation with **Hanging Protocols**, **Worklist**, **De-ID Preview**, and **SQL Explorer** *(runs as `tomo` or `dicom-lance` CLI binaries for full backwards compatibility)*.

![Tomo (dicom-lance) Chest CT DICOM SEG Overlay and Clinical Reports Drawer](docs/preview.png)

## Architecture

```mermaid
flowchart LR
    DCM["Part-10 .dcm & DIMSE (:11112)<br/>(Upload / Dir / STOW-RS / C-STORE / Phantoms)"] --> ING["Rust DICOM Ingest<br/>• dicom-object / dicom-pixeldata 0.10<br/>• Sort slices along 3D normal<br/>• Extract DICOM SR text + 128x128 PNG<br/>• Embed 768-d text + pixel radiomics"]
    ING --> SER[("dicom_series.lance (v2.2)<br/>• Study/Series metadata, cohort_tags & SR text<br/>• Inverted BM25 FTS + BTree<br/>• 768-d series_embedding (Cosine KNN / IVF)")]
    ING --> FRM[("dicom_frames.lance (v2.2)<br/>• Geometry/VOI scalars + dicom_json_header<br/>• 768-d frame_embedding (Visual Search / KNN)<br/>• Blob V2 pixel_frame_blob (Packed)")]
    SER & FRM --> API["Axum Server (:8090)<br/>• Cached Arc&lt;Dataset&gt; handles + async jobs<br/>• /api/search (+ facets/tags) & /by-image<br/>• /dicomweb/{studies,series,instances} (QIDO-RS)<br/>• /dicomweb/.../frames/{n} (Streaming + Range)"]
    API <--> UI["React 19 + Cornerstone3D v4<br/>• 2D Stack, 2-Up Compare &amp; 3D MPR<br/>• Cohort Tags, SR Reports &amp; Visual Search<br/>• In-memory cache only (no browser storage)"]
```

## Lance v2.2 Two-Dataset Schema

1. **`dicom_series.lance`** (`data/lance/dicom_series.lance`):
   - Primary merge key: `(study_instance_uid, series_instance_uid)`.
   - Indexed with Lance `Inverted` BM25 FTS (`searchable_text_fts` with positions), `BTree` scalar indexes (`study_instance_uid`, `modality`), and `IVF_FLAT` vector index on `series_embedding` (at `>= 256` rows; exact Cosine KNN below threshold).
   - Holds `sr_text` (extracted from `DICOM SR` `ContentSequence`), `thumbnail_png`, spacing/VOI defaults, `embedding_model` provenance, persistent `cohort_tags` (`Utf8`), and `series_embedding` (`FixedSizeList<Float32, 768>`).
2. **`dicom_frames.lance`** (`data/lance/dicom_frames.lance`):
   - Primary merge key: `(study_instance_uid, series_instance_uid, sop_instance_uid, frame_number)`.
   - Indexed with `BTree` scalar indexes (`study_instance_uid`, `series_instance_uid`, `sop_instance_uid`) and scale-aware vector indexing on `frame_embedding` (`IVF_FLAT` from `256` rows scaling `sqrt(rows)` partitions in `4..=256`, upgrading to `IVF_PQ` with `48` sub-vectors + `refine(2)` at `>= 25,000` frames; incremental `MergeInsert` uses `OptimizeOptions::append()`).
   - Physically sorted along slice normal `cross(row_cosines, col_cosines)`.
   - Projects `dicom_json_header` (`PixelData` stripped, `"00020010"` TransferSyntaxUID injected) for fast WADO-RS metadata reads without touching pixel payloads.
   - Stores decoded frames out-of-line in **`pixel_frame_blob`** (`lance::blob::blob_field_with_options` with `4 KiB` inline threshold -> `BlobKind::Packed` sidecar files), served via cached `Dataset` handles, `Dataset::take_blobs`, and `BlobFile::read` / `BlobFile::read_range`.

## Multimodal Embeddings, Hybrid Search & Cloud Storage

- **Hybrid Search (`Hybrid` / `BM25` / `Vector`), Facets & Visual Search**: Combines Lance BM25 full-text search with 768-d cosine KNN vector search via Reciprocal Rank Fusion (`k = 60`), supports metadata facet filtering (`body_part`, `study_date_from`, `study_date_to`, exact `tag` tokens), and serves **Image-to-Archive Visual Search** (`POST /api/search/by-image`) for PNG/JPEG/WebP/DICOM query frames.
- **2-Up Study Comparison & Cohort Tagging (`src/store.rs`, `web/src/cornerstone/DicomWorkspace.tsx`)**: Compare any two imaging series side by side with `ipp_z` spatial sync (falling back to proportional slice mapping), optional W/L sync, and manage persistent `cohort_tags` via the **Tags** drawer, **Tag Matching** bulk modal (`POST /api/tags/bulk`), or `PUT /api/studies/{study}/series/{series}/tags` without rewriting pixel blobs or embeddings.
- **Find Similar Slices**: Queries `frame_embedding` via Lance `Scanner::nearest` (`MetricType::Cosine`) at `GET /api/studies/{study}/series/{series}/instances/{sop}/frames/{frame}/similar` and provides click-to-jump slice navigation in the viewer.
- **Pluggable Embedder & Model Provenance**: Uses a pure-Rust deterministic `local-multimodal-768` embedder (512-d text n-gram hashing + 256-d pixel radiomics/spatial descriptors) by default, an optional in-process **CPU-only ONNX Runtime** vision/multimodal encoder (`--features onnx` via `--onnx-vision-model`, optional `--onnx-text-model` + `--onnx-tokenizer`, and `ORT_DYLIB_PATH` / `--onnx-dylib` for BioMedCLIP, SigLIP, or DINOv2 with zero Python process), or any OpenAI-compatible `/v1/embeddings` endpoint via `--embedder-url` (`EMBEDDER_URL`), `--embedder-model`, and `--embedder-api-key`. Tracks per-row `embedding_model` provenance in Lance (`only_stale` incremental re-embedding and `/api/stats` stale counts).
- **Cloud & Remote Object Storage**: Supports local paths, `file://`, `shared-memory://`, and `memory://` out of the box via `--dataset-uri` (`DATASET_URI`). Enable native S3/GCS/Azure object stores at compile time with `--features cloud` (`cloud-s3`, `cloud-gcs`, `cloud-azure`; requires `cmake` for `aws-lc-rs`).
- **Lakehouse Cohort Export & Lance Time-Travel (`src/export.rs`, `web/src/App.tsx`)**: Export reproducible research cohorts without touching `pixel_frame_blob` via `GET /api/export/series` and `GET /api/export/frames` (RFC 4180 CSV, NDJSON, JSON, or Snappy-compressed **Apache Parquet** `?format=parquet`), inspect snapshots at `GET /api/datasets/versions`, pin historical `?version=<u64>` snapshots from the UI **Export Cohort** modal, and load matching datasets in Python (`load_cohort_manifest` + `open_lance_dataset(uri, version=...)`).
- **Bidirectional NIfTI-1 AI Interop, HL7 FHIR R4 Bridge & DICOMweb UPS-RS Worklist (`src/nifti.rs`, `src/fhir.rs`, `src/ups.rs`, `src/events.rs`)**: Export reconstructed 3D CT/MR volumes as gzipped NIfTI-1 (`.nii.gz`) with LPS→RAS `sform` affines (`GET /api/studies/{study}/series/{series}/nifti`) and import 3D label masks back as `DICOM SEG` (`POST .../segmentations/nifti`); query read-only HL7 FHIR R4 `/fhir/{metadata,ImagingStudy,DiagnosticReport}` resources; manage AI/clinical worklists via `/dicomweb/workitems*` and `/api/workitems*` (optional `--ups-auto-enqueue`); and stream live server updates over `GET /api/events` (SSE).
- **Open Lakehouse Multi-Engine Interop (Zero `pylance` Required — Embedded `tomo query`, Live `POST /api/sql` + SQL Explorer, DuckDB, Apache Doris, DataFusion, Polars, Spark, & Ray)**: Query `dicom_series.lance` and `dicom_frames.lance` directly via built-in **Apache DataFusion SQL** on the CLI (`tomo query`), over HTTP (`POST /api/sql`, `read` role, JSON/CSV with row/timeout caps), or interactively inside the viewer's **SQL Explorer** (`Q`) — zero Python or external SQL engine needed — or connect external tools like **DuckDB**, **Apache Doris**, **Apache DataFusion**, **Polars**, **Apache Spark**, and **Ray** with zero ETL and zero pixel blob I/O. See [docs/LAKEHOUSE.md](docs/LAKEHOUSE.md) and the CI-tested zero-`pylance` DuckDB suite at [examples/lakehouse-sql/README.md](examples/lakehouse-sql/README.md).
- **Optional Python / PyTorch Zero-Copy Training (`uv` + `pylance`, CPU-only / no GPU required)**: When training ML models directly on pixel arrays, read `pixel_frame_blob` zero-copy into NumPy/PyTorch (`LanceCohortDataset` with patient-stratified `train`/`val`/`test` splits and tag/version filters), compute 768-d embeddings on CPU (`RadiomicsEmbedder`, OpenAI/Ollama `/v1/embeddings`, or optional `BioMedCLIP --device cpu`), write vectors back via Lance columnar evolution without rewriting Blob V2 sidecars, and hot-reload the running server via `POST /api/cache/invalidate`. See [examples/pylance-embeddings/README.md](examples/pylance-embeddings/README.md).

## Clinical DICOM Format Depth

- **Compressed Transfer Syntaxes (`Cargo.toml`, `src/dicom_ingest.rs`)**: Zero-`cmake` decoding across **RLE Lossless** (`1.2.840.10008.1.2.5`), **JPEG Baseline/Extended/Lossless** (`1.2.840.10008.1.2.4.50`/`.51`/`.57`/`.70`), **JPEG 2000 & HTJ2K** (`1.2.840.10008.1.2.4.90`–`.93`, `.201`–`.203` via `cc`-built OpenJPEG `openjpeg-sys`), **Deflated Explicit VR Little Endian** (`1.2.840.10008.1.2.1.99`), **Deflated Image Frame Compression** (`1.2.840.10008.1.2.8.1`), and **JPEG XL Lossless/Recompression** (`1.2.840.10008.1.2.4.110`–`.112` via pure-Rust `jxl-oxide`). Optional C++ JPEG-LS support (`1.2.840.10008.1.2.4.80`/`.81`) is gated behind `--features codec-jpegls`.
- **WADO-RS `Accept` Transfer-Syntax Negotiation (`src/codecs.rs`, `src/api.rs`)**: `GET /dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}` negotiates quality-weighted (`q=...`) DICOM PS3.18 `Accept` headers for `ExplicitVRLittleEndian` (`1.2.840.10008.1.2.1`), `ImplicitVRLittleEndian` (`1.2.840.10008.1.2`), `RLELossless` (`1.2.840.10008.1.2.5` / `image/dicom-rle` via pure-Rust PackBits Annex G encoder), and `DeflatedImageFrame` (`1.2.840.10008.1.2.8.1`), returning `406 Not Acceptable` with supported transfer syntaxes when requested formats are unsupported or combined with HTTP `Range`.
- **WADO-RS Metadata, Thumbnails & `/rendered` Previews (`src/render.rs`, `src/store.rs`, `src/api.rs`)**: Serves PS3.18 study/series/instance JSON metadata (`GET /dicomweb/studies/{study}/metadata`, `.../series/{series}/metadata`, `.../instances/{sop}/metadata` with zero `pixel_frame_blob` I/O — powering the viewer's interactive searchable **DICOM Header** inspector drawer), PS3.18 `/thumbnail` previews (`.../studies/{study}/thumbnail`, `.../series/{series}/thumbnail`, `.../instances/{sop}/thumbnail`, default `viewport=128,128`), and `/rendered` previews with quality-weighted `Accept` negotiation (`image/png`, `image/jpeg`, `multipart/related`), `window=center,width[,LINEAR|LINEAR_EXACT|SIGMOID]`, aspect-preserving bilinear `viewport=vw,vh`, `quality=1..100`, `iccprofile`, and `MONOCHROME1` inversion.
- **Enhanced Multi-Frame CT/MR (`src/dicom_ingest.rs`, `web/src/cornerstone/seriesMapping.ts`)**: Extracts Shared (`5200,9229`) and Per-Frame (`5200,9230`) Functional Groups (`PlanePositionSequence`, `PlaneOrientationSequence`, `PixelMeasuresSequence`, `FrameVOILUTSequence`, `PixelValueTransformationSequence`) for per-frame 3D normal slice sorting, `spacing_z_mm` calculation, and Cornerstone3D per-frame metadata projection.
- **DICOM SEG Storage & 2D/3D MPR Overlay (`src/seg.rs`, `src/phantom.rs`, `web/src/cornerstone/`)**: Unpacks 1-bit packed (`BitsAllocated=1`) binary segmentations into 8-bit Lance Blob V2 frames, decodes `SegmentSequence` labels and `RecommendedDisplayCIELabValue` colors to sRGB, exposes `GET /api/studies/{study}/series/{series}/segmentations`, seeds a 16-frame **RUL Spiculated Nodule DICOM SEG** phantom (`4` series / `128` frames total), excludes `SEG` planes from CT/MR slice KNN, and renders affine-aligned translucent lesion masks in both **2D Stack** and **3D MPR** (Axial / Sagittal / Coronal) with per-segment visibility toggles, a `10%–100%` opacity slider, and **"Center SEG"** camera alignment.
- **Measurement -> DICOM SR (`TID 1500`) Round-Trip (`src/sr.rs`, `src/api.rs`, `web/src/cornerstone/measurements.ts`)**: Serializes Cornerstone3D `Length`, `Bidirectional` (RECIST), and `EllipticalROI` (Area / Mean HU / SD) annotations and clinician notes into DICOM Part-10 `ComprehensiveSRStorage` (`TID 1500`) via `POST /api/studies/{study}/series/{series}/measurements/sr`, stores the new SR series via **STOW-RS** (`POST /dicomweb/studies`, or direct store ingest when server `--deidentify` is active), and indexes it immediately for Hybrid BM25 + Vector search.
- **DICOMweb (WADO-RS BulkDataURI + Legacy WADO-URI `GET /wado`), OHIF v3 Interop & Bidirectional DIMSE TLS/mTLS (`src/dimse.rs`, `src/wado_uri.rs`, `examples/ohif-v3/`)**: Optional pure-Rust asynchronous DICOM Upper Layer (`PS3.8`) + `DIMSE-C` (`PS3.7`) TCP/TLS listener (`--dimse-port`, `--dimse-ae-title`, `--dimse-strict-ae`, `--dimse-tls-cert`, `--dimse-tls-key`, `--dimse-tls-client-ca`) plus **bidirectional outbound DIMSE TLS** destinations (`--dimse-move-dest AE=host:port` or `AE=tls://host:port[?sni=host]` with `--dimse-tls-outbound-ca`, optional `--dimse-tls-outbound-cert`/`--dimse-tls-outbound-key`). WADO-RS metadata emits PS3.18 `BulkDataURI` links (`GET .../instances/{sop}/bulkdata/7FE00010`) validated against **OHIF Viewer v3** in [examples/ohif-v3/README.md](examples/ohif-v3/README.md). Supports legacy **WADO-URI** (`GET /wado?...`), verified study/series PKZIP exports, `POST /api/studies/{study}/route`, and OpenAPI 3.1.0 at `GET /api/openapi.json`.
- **Full PS3.18 QIDO-RS Hierarchy (`src/qido.rs`, `src/store.rs`, `src/api.rs`)**: Serves `GET /dicomweb/studies`, `/dicomweb/series`, `/dicomweb/studies/{study}/series`, `/dicomweb/instances`, `/dicomweb/studies/{study}/instances`, and `/dicomweb/studies/{study}/series/{series}/instances` with DICOM tag (`00100010`, `0020000D`, ...) and keyword (`PatientName`, `StudyDate`, `ModalitiesInStudy`, `SOPClassUID`, `InstanceNumber`, ...) filters, `*`/`?` wildcards, `YYYYMMDD` date ranges, UID lists (`1.2.3\1.2.4`), `fuzzymatching=true`, `includefield=all|<tag>`, and `limit`/`offset` pagination with zero pixel blob reads.

## Production Hardening & Storage Lifecycle

- **Configurable PS3.15 De-identification Profiles (`src/deid.rs`)**: Enable server-wide via `--deidentify` (`DEIDENTIFY=true`) with `--deidentify-salt` (`DEIDENTIFY_SALT`), `--deid-profile` (`basic`, `retain_longitudinal_dates`, `retain_safe_private`, `research_custom`), optional `--deid-policy <PATH>` JSON tag/creator rules, per-request `?deidentify=true` on upload / STOW-RS / seed / archive ZIP endpoints (`De-identify PHI` checkbox in the Upload modal or **De-ID ZIP** in the study sidebar), and dry-run tag diffs via Admin `POST /api/deid/preview`. Strips non-allowlisted private tags and direct PHI/observer attributes, shifts or generalizes dates while preserving longitudinal intervals, pseudonymizes patient identifiers, and deterministically remaps Study/Series/SOP/FrameOfReference UIDs so multi-series `CT`/`SR`/`SEG` links remain intact.
- **Scoped RBAC & CORS Allowlist (`src/auth.rs`, `src/api.rs`, `src/main.rs`)**: Enable fixed-time `Authorization: Bearer` checks on all `/api/*` and `/dicomweb/*` routes with `--api-token` (`API_TOKEN`, legacy `admin`), or role-scoped `--api-token-read` (`API_TOKEN_READ`), `--api-token-annotate` (`API_TOKEN_ANNOTATE`), and `--api-token-admin` (`API_TOKEN_ADMIN`), plus repeatable `--cors-origin` (`CORS_ORIGINS`). Binding a non-loopback `--host` automatically disables `/api/ingest/directory` (`403 Forbidden`) unless `--allow-directory-ingest` is explicitly set.
- **Prometheus Telemetry, Webhooks & Durable Hash-Chained Audit Sink (`src/metrics.rs`, `src/webhooks.rs`, `src/audit.rs`)**: Exposes lock-free OpenMetrics/Prometheus gauges & counters at `GET /metrics` alongside structured `"audit"` logs, an optional append-only SHA-256 hash-chained NDJSON sink (`--audit-log` / `AUDIT_LOG_PATH`, Admin `GET /api/audit`), and signed event-driven webhooks (`--webhook-url`, `--webhook-secret`, `--webhook-events`, Admin `/api/webhooks` + Workstation **Webhooks** modal) with exponential backoff retries and `X-Tomo-Signature-256` HMAC-SHA256 signatures.
- **Study & Series Deletion, Retention Policy, Async Jobs, Compaction & Live Re-Embedding (`src/store.rs`, `src/jobs.rs`, `web/src/App.tsx`)**: Remove entire studies (`DELETE /api/studies/{study}`) or individual series (`DELETE /api/studies/{study}/series/{series}`) across both Lance datasets with two-step `Delete` -> `Confirm` confirmation in the sidebar (`dicom_lance_studies_deleted_total`, `dicom_lance_series_deleted_total`), evaluate or apply tag-protected expiration policies via `POST /api/maintenance/retention` (`dry_run: true` preview + **Study Retention Policy** in the **Maintenance** modal), compact deleted fragments & old versions/blobs via `POST /api/maintenance/compact`, inspect active embedders or incrementally recompute stale embeddings via `POST /api/maintenance/reembed`, and run long maintenance asynchronously via `?async=true` + `/api/jobs/{id}` (`202 Accepted` progress polling and cooperative cancellation) alongside graceful `SIGINT`/`SIGTERM` shutdown.

```bash
# Hardened server startup with PS3.15 de-identification, Bearer auth, and CORS allowlist
API_TOKEN="replace-with-strong-token" DEIDENTIFY=true DEIDENTIFY_SALT="site-secret-salt" \
  CORS_ORIGINS="https://viewer.example.org" cargo run --release -- --port 8090 --data-dir ./data

# Upload DICOM with per-request PS3.15 de-identification enabled
curl -sf -H "Authorization: Bearer replace-with-strong-token" \
  -F "files=@/path/to/slice.dcm" "http://127.0.0.1:8090/api/ingest/upload?deidentify=true" | jq

# Delete a study and compact/prune superseded Lance fragments and Blob V2 data files
curl -sf -X DELETE -H "Authorization: Bearer replace-with-strong-token" \
  "http://127.0.0.1:8090/api/studies/1.2.826.0.1.3680043.10.5432.1001" | jq
curl -sf -X POST -H "Authorization: Bearer replace-with-strong-token" \
  -H "Content-Type: application/json" -d '{"retain_versions":1,"delete_unverified":true}' \
  "http://127.0.0.1:8090/api/maintenance/compact" | jq
```

## Quickstart

### Local Build

```bash
# 1. Build the TypeScript Cornerstone3D frontend
cd web && npm install && npm run build && cd ..

# 2. Run the Rust server and auto-seed the 3D CT (+ Lung-RADS SR + RUL Nodule SEG) & Brain MRI phantoms
cargo run --release -- --seed-on-start --port 8090 --data-dir ./data
```

### Docker, Compose, Prebuilt CLI & Kubernetes (CPU-Only / No GPU)

```bash
# Run the published multi-arch container image from GHCR (linux/amd64 & linux/arm64, CPU-only)
docker run --rm -p 8090:8090 -e SEED_ON_START=true ghcr.io/opentomo/tomo:latest

# Or install the prebuilt `tomo` CLI binary (Linux/macOS x86_64 & arm64, SHA-256 verified):
curl -fsSL https://raw.githubusercontent.com/opentomo/tomo/main/scripts/install.sh | bash
# Or via Homebrew:
brew install ./packaging/homebrew/tomo.rb

# Browse interactive self-contained OpenAPI 3.1 API docs at:
#   http://127.0.0.1:8090/api/docs

# Or start HTTP (:8090) + DIMSE SCP (:11112) with persistent storage via Docker Compose
docker compose up -d

# Or deploy to Kubernetes (raw manifests or production Helm v3 chart with Ingress/NetworkPolicy/ServiceMonitor)
kubectl apply -f deploy/k8s/dicom-lance.yaml
helm upgrade --install dicom-lance ./deploy/helm/dicom-lance

# Or build locally (multi-stage Dockerfile with cargo-chef dependency layer caching)
docker build -t dicom-lance .
docker run --rm -p 8090:8090 -e SEED_ON_START=true dicom-lance
```

See [compose.yaml](compose.yaml), [deploy/k8s/dicom-lance.yaml](deploy/k8s/dicom-lance.yaml), and [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) for production hardening, TLS reverse-proxy setup, DIMSE isolation, and Lance compaction runbooks. Open **http://127.0.0.1:8090** in your browser.

### Example `curl` Commands

```bash
# Prometheus /metrics exposition & Lance dataset versions / telemetry
curl -s http://127.0.0.1:8090/metrics | head -n 30
curl -s http://127.0.0.1:8090/api/datasets/versions | jq
curl -s http://127.0.0.1:8090/api/stats | jq

# Zero-pixel-I/O Lakehouse cohort export (CSV / NDJSON / JSON) with Lance time-travel & cohort tags
curl -sf "http://127.0.0.1:8090/api/export/series?format=csv&modality=CT" -o /tmp/cohort_series.csv
curl -sf "http://127.0.0.1:8090/api/export/frames?format=ndjson&version=1&limit=100" -o /tmp/cohort_frames_v1.ndjson

# Tag series (single or bulk matching results) and filter search + export by persistent cohort tag
curl -sf -X PUT -H "Content-Type: application/json" -d '{"tags":["baseline","lung-rads-4b"]}' \
  "http://127.0.0.1:8090/api/studies/1.2.826.0.1.3680043.10.5432.1001/series/1.2.826.0.1.3680043.10.5432.1001.1/tags" | jq
curl -sf -X POST -H "Content-Type: application/json" \
  -d '{"series":[{"study_instance_uid":"1.2.826.0.1.3680043.10.5432.2001","series_instance_uid":"1.2.826.0.1.3680043.10.5432.2001.1"}],"add_tags":["control"]}' \
  "http://127.0.0.1:8090/api/tags/bulk" | jq
curl -s "http://127.0.0.1:8090/api/search?tag=lung-rads-4b&body_part=CHEST" | jq

# Download full study DICOM Part-10 ZIP archive (+ manifest.json), inspect OpenAPI 3.1, & verify audit log
curl -sf "http://127.0.0.1:8090/api/studies/1.2.826.0.1.3680043.10.5432.2001/archive.zip" -o /tmp/brain_mr.zip
curl -s http://127.0.0.1:8090/api/openapi.json | jq '.info'
curl -s "http://127.0.0.1:8090/api/audit?limit=20" | jq

# Image-to-Archive Visual Search (PNG / JPEG / WebP / DICOM)
curl -sf -F "file=@/tmp/chest_ct.png" -F "text_hint=nodule" "http://127.0.0.1:8090/api/search/by-image" | jq

# Async incremental re-embedding job (202 Accepted) + status poll
curl -sf -X POST -H "Content-Type: application/json" -d '{"only_stale":true}' \
  "http://127.0.0.1:8090/api/maintenance/reembed?async=true" | jq

# Hybrid BM25 + 768-d vector search across DICOM metadata, SR findings & radiomics
curl -s "http://127.0.0.1:8090/api/search?q=spiculated+right+upper+lobe&mode=hybrid" | jq

# Cosine KNN "Find Similar Slices" for Chest CT nodule slice 23
curl -s "http://127.0.0.1:8090/api/studies/1.2.826.0.1.3680043.10.5432.1001/series/1.2.826.0.1.3680043.10.5432.1001.1/instances/1.2.826.0.1.3680043.10.5432.1001.1.23/frames/1/similar?limit=5" | jq

# WADO-RS series metadata (projects JSON column only; zero blob I/O)
curl -s "http://127.0.0.1:8090/dicomweb/studies/1.2.826.0.1.3680043.10.5432.1001/series/1.2.826.0.1.3680043.10.5432.1001.1/metadata" | jq 'length'

# WADO-RS frame byte-range read via Lance BlobFile::read_range
curl -i -H "Range: bytes=0-1023" \
  "http://127.0.0.1:8090/dicomweb/studies/1.2.826.0.1.3680043.10.5432.1001/series/1.2.826.0.1.3680043.10.5432.1001.1/instances/1.2.826.0.1.3680043.10.5432.1001.1.23/frames/1"

# WADO-RS /rendered windowed lung slice (PNG) & resized JPEG
curl -sf -H "Accept: image/png" \
  "http://127.0.0.1:8090/dicomweb/studies/1.2.826.0.1.3680043.10.5432.1001/series/1.2.826.0.1.3680043.10.5432.1001.1/rendered?window=-600,1500&viewport=512,512" \
  -o /tmp/chest_ct.png

# WADO-RS Part-10 Retrieve (Study / Series / Instance)
curl -sf -H "Accept: application/dicom; transfer-syntax=1.2.840.10008.1.2.1" \
  "http://127.0.0.1:8090/dicomweb/studies/1.2.826.0.1.3680043.10.5432.1001/series/1.2.826.0.1.3680043.10.5432.1001.1/instances/1.2.826.0.1.3680043.10.5432.1001.1.23" \
  -o /tmp/slice23.dcm
curl -sf "http://127.0.0.1:8090/dicomweb/studies/1.2.826.0.1.3680043.10.5432.1001/series/1.2.826.0.1.3680043.10.5432.1001.1" \
  -o /tmp/series_part10.multipart

# Full PS3.18 QIDO-RS queries across studies, series, and instances
curl -s "http://127.0.0.1:8090/dicomweb/studies?PatientName=Rivera*&ModalitiesInStudy=CT" | jq
curl -s "http://127.0.0.1:8090/dicomweb/series?Modality=SEG&includefield=00100010" | jq
curl -s "http://127.0.0.1:8090/dicomweb/studies/1.2.826.0.1.3680043.10.5432.1001/instances?InstanceNumber=23&includefield=all" | jq

# Optional bidirectional DIMSE SCP listener (C-ECHO / C-STORE / C-FIND / C-GET / C-MOVE)
cargo run --release -- --port 8090 --dimse-port 11112 --dimse-ae-title DICOMLANCE --dimse-move-dest PACS2=127.0.0.1:11113 --data-dir ./data
echoscu -aec DICOMLANCE 127.0.0.1 11112
storescu -aec DICOMLANCE 127.0.0.1 11112 /path/to/study/*.dcm
findscu -S -aec DICOMLANCE 127.0.0.1 11112 -k QueryRetrieveLevel=STUDY -k PatientName="Rivera*"
getscu -S -aec DICOMLANCE 127.0.0.1 11112 -k QueryRetrieveLevel=SERIES -k SeriesInstanceUID=1.2.826.0.1.3680043.10.5432.2001.1
movescu -S -aec DICOMLANCE -aem PACS2 127.0.0.1 11112 -k QueryRetrieveLevel=STUDY -k StudyInstanceUID=1.2.826.0.1.3680043.10.5432.2001
```

## Benchmarks & Head-to-Head Comparisons

Measured in release mode on an Apple M2 (`24 GiB` RAM, local APFS NVMe SSD, `v0.10.0`) across **`10,240 × 128×128`** (`320.0 MiB`) and diagnostic **`4,096 × 512×512`** (`2.0 GiB`) volumes:

- **Ingest & File Consolidation**: **`2,465.2 ms`** (**`4,154 frames/sec`**) with inline embeddings + BM25/BTree/`IVF_FLAT` indexes (`1.14x` faster than writing `20,480` individual `.raw`/`.json` files on disk) across **`39` files** (`525.1x` fewer files than flat PACS); `2.0 GiB` diagnostic `512×512` ingested in **`7,803.5 ms`** (`66` files vs `8,192` files).
- **Incremental Index Maintenance & Lakehouse Ops**: **`173.4 ms`** 1-study `MergeInsert` (`256` frames + SR) with frame-count reconciliation; **`0.84–1.04 ms` p50** bulk cohort tagging (`8` series `MergeInsert`), **`1.07–1.90 ms` p50** zero-blob CSV cohort export, and **`1.09–1.37 ms` p50** retention dry-run evaluation.
- **Zero-Pixel-I/O Metadata & Streaming WADO-RS**: `/frames-manifest` in **`2.16–2.23 ms` p50** (**`2.6x` faster** than directory scan + JSON header parsing), and 32-frame `16 MiB` `512×512` WADO-RS streaming at **`2.99 ms` p50 TTFB** (**`2.11x` faster TTFB** than buffered flat-file multipart assembly).
- **Python ML DataLoader (`pylance` `take_blobs`, `2,048 × 512×512` = `1.0 GiB`)**: Full sequential epoch in **`1,224.4 ms`** (**`1,673 frames/sec`**, **`1.07x` faster** than SQLite WAL + `2,048` loose `.raw` files at `1,311.1 ms` / `1,562 fps`) from **`9` files** (`227.7x` fewer files; random 32-frame mini-batches **`33.65 ms` p50** vs **`26.60 ms` p50** warm cache).

See [BENCHMARKS.md](BENCHMARKS.md), `src/bin/dicom-lance-bench.rs`, and `examples/pylance-embeddings/src/dicom_lance_embed/bench.py` for full tables, trade-offs, and reproduction commands.

## Test Suites

```bash
# Rust Hegel PBT (`hegeltest`: MIME round-trip, HTTP Range/u64::MAX, SQLi validation,
# 3D oblique slice permutation invariance, thumbnail rendering, SR recursion, Lance Blob V2 oracle)
# + end-to-end & negative/error-path integration tests
cargo test --locked

# Frontend TypeScript check, production build, and Vitest + `@hegeldev/hegel` PBT suite
cd web
npm run build
npm test

# Install Chromium once if not using a preinstalled binary (or set PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH)
npx playwright install chromium

# Hermetic Playwright E2E + axe-core WCAG 2.2 AA + zero browser storage
npm run test:e2e

# Live Rust + Lance v2.2 + Cornerstone3D WebGL2 E2E (requires `cargo build --locked` first)
npm run test:e2e:live
```

## Security & Clinical Disclaimer

- **Research / Non-Diagnostic Use Only**: `dicom-lance` is an experimental reference implementation. It is **not** FDA-cleared, CE-marked, or intended for primary clinical diagnosis.
- **Network Exposure**: By default the HTTP server binds to `127.0.0.1:8090` without authentication enabled. For shared or network-exposed deployments, configure `--api-token` (`API_TOKEN`), `--cors-origin` (`CORS_ORIGINS`), `--deidentify` (`DEIDENTIFY=true`), and TLS termination via a reverse proxy before serving traffic. See [SECURITY.md](SECURITY.md) for deployment guidance.

## Contributing, Changelog & License

See [CHANGELOG.md](CHANGELOG.md) for release notes. Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md).

Licensed under the [Apache License, Version 2.0](LICENSE).
