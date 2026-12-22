# Tomo Benchmarks (`v0.17.0`)

Reproducible storage, DICOMweb retrieval, streaming WADO-RS, server-side rendering, hybrid search, vector KNN, lakehouse cohort/retention/ZIP workflows, and Python ML DataLoader benchmarks for **Tomo** (`v0.17.0`) backed by **Lance v2.2 (`BlobKind::Packed` sidecars + FTS + dynamic IVF_FLAT/IVF_PQ vector + BTree scalar indexes)**.

## Quick Reproduction

Run the bundled release Rust benchmark (with optional `--compare-flat-files` local PACS baseline and multi-frame streaming TTFB):

```bash
# 10,240 frames (128x128) + flat-file PACS comparison + 32-frame WADO-RS streaming
cargo run --release --offline --locked --bin dicom-lance-bench -- \
  --studies 40 --slices 256 --dim 128 --compare-flat-files --multiframe-batch 32

# Diagnostic 512x512 scale (4,096 frames = 2.0 GiB raw pixels)
cargo run --release --offline --locked --bin dicom-lance-bench -- \
  --studies 16 --slices 256 --dim 512 --chunk-studies 8 --iters 60 --compare-flat-files --multiframe-batch 32

# Python ML DataLoader head-to-head: pylance Blob V2 vs SQLite + flat .raw files (512x512, 1.0 GiB)
cd examples/pylance-embeddings
uv run --offline --locked python -m dicom_lance_embed.bench --frames 2048 --dim 512 --batch-size 32 --batches 64
```

Optional Rust CLI flags:

- `--studies N` (default `40`): Number of synthetic CT/MR + SR study pairs (`2 * N` series total).
- `--slices N` (default `256`): Pixel frames per volumetric series (`studies * slices` total frames).
- `--dim N` (default `128`): Pixel width and height for 16-bit monochrome frames.
- `--chunk-studies N` (default `0`, single batch): Chunk size in studies for multi-fragment streaming ingest.
- `--multiframe-batch N` (default `32`): Synthetic Enhanced multi-frame SOP instance size for streaming TTFB/total & study ZIP measurement (`0` disables).
- `--compare-flat-files`: Run an apples-to-apples local flat-file PACS baseline (`.raw` pixel files + `.json` headers) on the same SSD.
- `--iters N` (default `100`): Timed iterations per retrieval/render loop (search/manifest/CSV cap `50`, KNN/stream cap `30`, retention `20`, bulk tag `10`, ZIP `5`).
- `--keep-dir PATH`: Persist generated `.lance` (and optional `flat_pacs/`) directories on disk instead of using an auto-cleaned temporary directory.
- `--json-out PATH`: Write structured JSON telemetry alongside the Markdown summary.

---

## Run A — 10,240-Frame Benchmark & Flat-File Head-to-Head (`128x128`)

### Environment & Dataset Parameters

- **Measured On (`v0.17.0`)**: Apple M2 (8 CPU cores), 24 GiB unified RAM, macOS APFS local NVMe SSD
- **Profile**: `cargo build --release --offline --locked` (`opt-level = 3` crate, `opt-level = 1` workspace dependencies)
- **Dataset**: **40 studies**, **80 series** (40 volumetric CT/MR + 40 paired clinical SR), **10,240 frames** (`128x128` 16-bit LE = **320.0 MiB** raw uncompressed pixel payload + 768-d float32 embeddings + `cohort_tags` + BM25/BTree/`IVF_FLAT` indexes) + 32-frame Enhanced CT probe
- **Storage Comparison**: Lance `2.2` (`BlobKind::Packed`): **`381.81 MiB` across `39` files** (`dicom_series.lance`: `0.34 MiB`, `dicom_frames.lance`: `381.47 MiB`) vs Flat-File PACS: **`321.78 MiB` across `20,480` files** (**`525.1x` fewer files** with Lance)

### Ingestion, Incremental Index Update & Lifecycle

| Operation | Measured Time | Notes |
| --- | ---: | --- |
| Lance Bulk Ingest (`10,240` frames + `80` series + embeddings + FTS/BTree/`IVF_FLAT`) | **3,733.8 ms** (**2,742 fps**) | Full search, scalar, and 768-d `IVF_FLAT` vector index build |
| Flat-File PACS Bulk Write (`20,480` `.raw` + `.json` files, no search/vector index) | **3,047.4 ms** (**3,360 fps**) | Raw filesystem writes without full-text or vector indexing |
| Incremental 1-study `MergeInsert` + `OptimizeOptions::append()` (`256` frames + SR) | **811.7 ms** | Preserves existing `cohort_tags` and reconciles per-series `frame_count` |
| Delete Study + `compact_and_cleanup` | **20.7 ms** | Reclaims deleted study rows/fragments and cleans old versions |

### Query, Retrieval, Streaming, Lakehouse & Rendering Latency

| Operation | Samples | Min (ms) | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) | Throughput (ops/s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `Lance take_blobs` full frame | 100 | 3.98 | **8.90** | 32.85 | 46.49 | 64.57 | **81.5** |
| `Lance take_blobs` range (`0..4096`) | 100 | 1.97 | **5.27** | 12.65 | 23.20 | 38.99 | **158.2** |
| WADO-RS `/frames` (`ExplicitVRLittleEndian`) | 100 | 1.85 | **4.18** | 6.51 | 7.94 | 39.19 | **215.8** |
| WADO-RS `/frames` (`RLELossless` PackBits Annex G) | 100 | 1.93 | **3.99** | 5.89 | 6.77 | 7.18 | **254.8** |
| WADO-RS stream 32-frame **TTFB** (`ExplicitVRLittleEndian`) | 30 | 1.71 | **2.02** | 2.80 | 3.62 | 3.62 | **466.2** |
| WADO-RS stream 32-frame **total** (`ExplicitVRLittleEndian`) | 30 | 2.84 | **3.38** | 4.63 | 6.17 | 6.17 | **284.5** |
| WADO-RS `/rendered` (`image/png`, `viewport=256,256`) | 100 | 2.03 | **2.56** | 5.23 | 5.58 | 6.05 | **332.9** |
| WADO-RS `/rendered` (`image/jpeg`, `quality=85`, `viewport=256,256`) | 100 | 2.19 | **2.63** | 3.66 | 4.35 | 4.46 | **366.6** |
| `GET /frames-manifest` (256-slice series descriptors, zero pixel I/O) | 50 | 1.32 | **1.61** | 2.26 | 2.62 | 2.62 | **603.1** |
| Series Search (`BM25 FTS`) | 50 | 1.03 | **1.38** | 2.34 | 3.29 | 3.29 | **652.7** |
| Series Search (`768-d Vector`) | 50 | 1.35 | **2.04** | 3.01 | 3.85 | 3.85 | **472.4** |
| Series Search (`Hybrid RRF`, `k = 60`) | 50 | 2.71 | **3.45** | 5.22 | 5.74 | 5.74 | **276.2** |
| `Find Similar Slices` (`768-d Cosine KNN` across all frames) | 30 | 3.83 | **4.83** | 11.57 | 12.31 | 12.31 | **188.6** |
| `GET /api/export/series?format=csv` (RFC 4180 zero-blob export) | 50 | 0.81 | **0.97** | 1.44 | 1.57 | 1.57 | **1,012.5** |
| `POST /api/tags/bulk` (`8`-series single-commit `MergeInsert`) | 10 | 0.64 | **0.92** | 7.39 | 7.39 | 7.39 | **659.9** |
| `POST /api/maintenance/retention` (`dry_run`, tag protection) | 20 | 0.72 | **1.02** | 1.42 | 1.61 | 1.61 | **1,022.9** |
| `GET /api/studies/.../archive.zip` (32-frame Part-10 PKZIP) | 5 | 3.41 | **4.68** | 51.41 | 51.41 | 51.41 | **73.0** |
| *Baseline*: Flat PACS per-file full frame `fs::read` (warm cache) | 100 | 0.02 | **0.04** | 0.11 | 0.14 | 0.15 | **20,144.5** |
| *Baseline*: Flat PACS per-file range (`0..4096`) | 100 | 0.02 | **0.02** | 0.02 | 0.02 | 0.02 | **59,921.8** |
| *Baseline*: Flat PACS series manifest (`read_dir` + 256× JSON parse) | 50 | 6.72 | **10.44** | 15.96 | 17.40 | 17.40 | **97.0** |
| *Baseline*: Flat PACS buffered 32-frame multipart (`TTFB = total`) | 30 | 1.28 | **1.47** | 3.04 | 5.43 | 5.43 | **590.2** |

---

## Run B — Diagnostic `512x512` Resolution Benchmark (`2.0 GiB` Pixel Volume)

- **Dataset**: **16 studies**, **32 series**, **4,096 frames** (`512x512` 16-bit LE = **2,048.0 MiB** / **2.0 GiB** raw uncompressed pixel payload, chunked at `8` studies = `2` ingest batches exercising incremental index optimization) + `16.0 MiB` 32-frame Enhanced CT probe
- **Storage**: Lance `2.2` (`Packed`): **`2,072.97 MiB` across `66` files** (`dicom_series.lance`: `0.18 MiB`, `dicom_frames.lance`: `2,072.79 MiB`) vs Flat-File PACS: **`2,048.71 MiB` across `8,192` files** (**`124.1x` fewer files** with Lance)

| Metric | **Tomo** (Lance v2.2 + Axum) | Flat-File PACS (`.raw` + `.json`) | Comparison |
| --- | ---: | ---: | --- |
| Bulk Ingest (8-study chunks) | **7,758.9 ms** (**528 fps**) | 4,064.9 ms (1,008 fps) | Lance builds BM25 + BTree + IVF_FLAT inline |
| Incremental 1-study MergeInsert (`256` frames = `128 MiB`) | **372.8 ms** | — | Incremental `OptimizeOptions::append()` index update |
| Delete Study + `compact_and_cleanup` | **25.9 ms** | — | Full MVCC deletion + Blob V2 cleanup |
| Single Frame Read p50 (`512 KiB`) | **1.94 ms** (`take_blobs`) / **1.66 ms** (WADO-RS) | **0.05 ms** (`fs::read`, warm APFS cache) | Warm local NVMe syscall wins single-file reads |
| Byte-Range Read p50 (`0..4096`) | **1.46 ms** | **0.01 ms** | Syscall-level `read_exact` vs DataFusion plan |
| WADO-RS `/rendered` (`PNG` / `JPEG` `256x256`) | **3.29 ms** PNG / **3.45 ms** JPEG | Not built-in | Native server-side VOI LUT + encode |
| `GET /frames-manifest` (256 slices, zero pixel I/O) | **1.38 ms** p50 (**588.1 ops/s**) | **4.41 ms** p50 (216.0 ops/s) | **3.20x faster** metadata manifest in Lance |
| 32-Frame Enhanced CT WADO-RS (`16.0 MiB`) **TTFB** p50 | **2.62 ms** (streaming total **7.26 ms**) | **5.84 ms** (buffered `TTFB = total`) | **2.23x faster TTFB** + O(1) 8-frame buffer |
| `Find Similar Slices` (768-d KNN across `4,096` `512x512` frames) | **3.58 ms** p50 (**250.7 ops/s**) | Not built-in | Built-in `IVF_FLAT` vector index |
| `GET /api/export/series?format=csv` | **0.74 ms** p50 (**1,332.7 ops/s**) | Not built-in | Columnar metadata scan (zero blob I/O) |
| `POST /api/tags/bulk` (`8` series `MergeInsert`) | **0.80 ms** p50 (**741.2 ops/s**) | Not built-in | Atomic single-commit cohort tag update |
| `POST /api/maintenance/retention` (`dry_run`) | **0.91 ms** p50 (**1,152.2 ops/s**) | Not built-in | Date/tag policy evaluation with zero pixel I/O |
| `GET /api/studies/.../archive.zip` (`16.0 MiB` study) | **33.60 ms** p50 | Not built-in | Full Part-10 reconstruction + PKZIP Deflate/Store |

---

## Run C — Python ML DataLoader Head-to-Head (`pylance` vs SQLite + Flat `.raw` Files)

Measured on the same Apple M2 with `2,048` diagnostic **`512x512`** 16-bit LE frames (**1,024.0 MiB** / **1.0 GiB** raw pixels), decoding random `batch_size=32` mini-batches (`64` batches = `2,048` sampled frames) and a full sequential epoch directly into stacked `float32` NumPy tensors:

| Metric | Lance v2.2 Blob V2 (`pylance`) | SQLite + Flat `.raw` Files | Delta / Ratio |
| --- | ---: | ---: | --- |
| Write / Ingest Time (ms) | **3,364.2** (`609 fps`) | 1,285.8 (`1,593 fps`) | `0.38x` (1-pass columnar + sidecar pack) |
| Total Files on Disk | **9** | **2,049** | **227.7x fewer files** |
| Total Disk Footprint (MiB) | **1,024.11** | **1,024.72** | **-0.61 MiB** (`1.000x` zero bloat) |
| Random Mini-Batch p50 (ms) | **25.52** (`1,266 fps`) | **16.77** (`1,847 fps`) | `0.66x` on warm local APFS cache |
| Random Mini-Batch p95 (ms) | **30.50** | **21.72** | `0.71x` |
| Full Sequential Epoch (ms) | **1,145.9** (`1,787 fps`) | **745.8** (`2,746 fps`) | `0.65x` |
| Filtered Metadata Scan p50 (ms) | **0.54** | **0.18** | SQLite B-tree point query vs Lance DataFusion |

---

## When Lance Wins vs. When Flat Files Are Competitive

1. **Where Tomo Wins Decisively**:
   - **No File/Object Explosion (`124x–525x` fewer files)**: Replacing `20,480` per-frame objects with `39` packed files eliminates inode exhaustion locally and avoids expensive S3/GCS `LIST`, `PUT`, and small-object `GET` request amplification in cloud deployments.
   - **Single-Binary Consolidation & Lakehouse Ops**: Replaces object/file PACS + relational DB + vector engine with one transactional directory (`1.38–3.45 ms` BM25/Vector/Hybrid search, `3.58–4.83 ms` 768-d slice KNN across `4k–10k` frames, `0.80–0.92 ms` atomic bulk cohort tagging, and `0.74–1.02 ms` zero-blob cohort export / retention checks).
   - **Columnar Zero-Pixel-I/O Metadata Manifests (`3.2x–6.5x` faster)**: `/frames-manifest` reads only geometry/UID columns in `1.38–1.61 ms` p50 vs `4.41–10.44 ms` parsing `256` individual JSON sidecars.
   - **Streaming Multi-Frame WADO-RS**: Chunked `Body::from_stream` delivers **`2.62 ms` p50 TTFB** (`2.23x` faster than buffered `5.84 ms` flat-file assembly on `16 MiB` `512×512` volumes) with O(1) memory, while serving **227.7x fewer files** than loose `.raw` files for PyTorch/NumPy epoch loading (`1,787 fps`).
2. **Where Warm Local-NVMe Flat Files Are Competitive**:
   - **Warm OS Page-Cache Point Reads**: When reading single `.raw` files from a warm local APFS SSD (`std::fs::read` at `0.04–0.05 ms`, or random/sequential local Python reads at `16.77 ms` / `745.8 ms` in SQLite vs `25.52 ms` / `1,145.9 ms` in `pylance`), POSIX `open+read` skips DataFusion planning and row-ID indirection (~`1–2 ms` floor in Lance).
   - **Ingest CPU Work on Large Frames**: Inline 768-d embedding computation + FTS/BTree/`IVF_FLAT` indexing puts Lance ingest at `3.73 s` (`128×128`) / `7.76 s` (`512×512`) vs `3.05 s` / `4.06 s` for unindexed `.raw`/`.json` writes.

### Known Trade-Offs

- **Single-writer lock**: Concurrent multi-writer ingestion across independent nodes should shard by study or serialize through an ingestion queue; transactional multi-writer catalogs benefit from Lance's dataset versioning.
- **`IVF_PQ` scale transition**: At `25,000+` indexed frames, the first ingestion crossing `IVF_PQ_MIN_ROWS` retrains centroids/PQ codebooks once before resuming incremental `OptimizeOptions::append()` delta merges.
