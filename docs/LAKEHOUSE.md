# Open Lakehouse & Multi-Engine SQL Interop

Tomo stores every ingested DICOM study directly in open **Lance v2.2** tables (`dicom_series.lance` and `dicom_frames.lance` under `<data-dir>/lance/`). You do **not** need `pylance` or a running Tomo HTTP server to query cohorts, parse DICOM JSON headers, run BM25/vector search, or export curated cohorts for BI and downstream pipelines — any SQL, dataframe, or distributed engine that speaks **Lance** can read Tomo's tables in place.

Because Tomo isolates decoded frame pixel payloads in out-of-line **Blob V2 (`pixel_frame_blob`)** columns, analytical queries that project scalar metadata, `dicom_json_header`, `cohort_tags`, or `768`-d embeddings perform **zero pixel blob I/O**.

---

## 1. Lance v2.2 Dataset Layout & Schemas

By default (`--data-dir ./data`, or `--dataset-uri s3://bucket/prefix` with `--features cloud`), Tomo writes two companion datasets defined in [`src/schema.rs`](../src/schema.rs):

### `dicom_series.lance` (Series Catalog, SR Text & Tags)

Primary merge key: `(study_instance_uid, series_instance_uid)`.

| Column | Arrow Type | Notes / Indexes |
| --- | --- | --- |
| `study_instance_uid`, `series_instance_uid` | `Utf8` | Composite MergeInsert key; BTree scalar index on `study_instance_uid` |
| `patient_id`, `patient_name`, `accession_number`, `study_date` | `Utf8` | Study/patient identifiers (`YYYYMMDD` study date) |
| `modality`, `body_part_examined`, `series_number` | `Utf8` / `Int32` | BTree scalar index on `modality` |
| `study_description`, `series_description` | `Utf8` | Series/study text descriptors |
| `instance_count`, `frame_count`, `rows`, `columns` | `Int32` | Reconciled frame & slice counts |
| `spacing_x_mm`, `spacing_y_mm`, `spacing_z_mm` | `Float64` | Physical voxel spacing (`mm`) |
| `window_center_default`, `window_width_default` | `Float64` | Default VOI W/L preset |
| `is_volumetric` | `Boolean` | Volumetric series flag |
| `sr_text`, `searchable_text` | `Utf8` | Extracted DICOM SR content + inverted **BM25 FTS** index on `searchable_text` |
| `series_embedding` | `FixedSizeList<Float32, 768>` | Cosine KNN / `IVF_FLAT` vector index (`>= 256` rows) |
| `thumbnail_png` | `Binary` | Embedded `128×128` PNG preview |
| `updated_at_micros` | `Int64` | Last ingest/update timestamp (`μs`) |
| `embedding_model` | `Utf8` | Embedding provenance identifier |
| `cohort_tags` | `Utf8` | Persistent comma-delimited curation tags |

### `dicom_frames.lance` (Slice Geometry, DICOM JSON & Blob V2 Pixels)

Primary merge key: `(study_instance_uid, series_instance_uid, sop_instance_uid, frame_number)`, physically sorted along slice normal `cross(row_cosines, col_cosines)`.

| Column | Arrow Type | Notes / Indexes |
| --- | --- | --- |
| `study_instance_uid`, `series_instance_uid`, `sop_instance_uid` | `Utf8` | BTree scalar indexes on all three UIDs |
| `sop_class_uid`, `instance_number`, `frame_number`, `slice_sort_index` | `Utf8` / `Int32` | Deterministic 3D ordering index |
| `rows`, `columns`, `samples_per_pixel`, `bits_allocated`, `bits_stored`, `high_bit`, `pixel_representation` | `Int32` | Frame pixel encoding metadata |
| `photometric_interpretation`, `transfer_syntax_uid` | `Utf8` | Source transfer syntax & photometric interpretation |
| `rescale_slope`, `rescale_intercept`, `window_center`, `window_width` | `Float64` | Rescale & per-frame VOI LUT parameters |
| `slice_location`, `slice_thickness`, `pixel_spacing_row_mm`, `pixel_spacing_col_mm` | `Float64` | Slice geometry in `mm` |
| `ipp_x`, `ipp_y`, `ipp_z`, `iop` | `Float64` / `FixedSizeList<Float64, 6>` | 3D ImagePositionPatient & ImageOrientationPatient |
| `dicom_json_header` | `Utf8` | Stripped PS3.18 DICOM JSON metadata (zero pixel bytes) |
| `frame_embedding` | `FixedSizeList<Float32, 768>` | Scale-aware vector index (`IVF_FLAT` >= 256, `IVF_PQ` >= 25k) |
| `pixel_frame_blob` | `Binary` (`lance:encoding=blob`, 4 KiB threshold) | **Blob V2** packed out-of-line pixel frame sidecar |
| `embedding_model` | `Utf8` | Per-frame embedding provenance |

> [!NOTE]
> Lance writes follow a single-writer model on a local filesystem. When querying local `./data/lance` read/write from an external tool alongside Tomo, stop the server first or point external readers at an immutable cloud prefix / snapshot copy.

---

## 1a. Embedded Apache DataFusion SQL CLI (`tomo query` — Zero Extra Tools)

You can run read-only ANSI SQL (`SELECT`, `WITH`, `SHOW`, `DESCRIBE`, `EXPLAIN`) directly inside the `tomo` binary using embedded **Apache DataFusion** + `LanceTableProvider` — no Python, no DuckDB CLI, and no running server required:

```bash
# Pretty ASCII table summary across studies and 3D slice geometry
tomo query --data-dir ./data \
  "SELECT s.modality, COUNT(f.sop_instance_uid) AS frames, MIN(f.ipp_z) AS z_min, MAX(f.ipp_z) AS z_max
   FROM dicom_series s
   JOIN dicom_frames f USING (study_instance_uid, series_instance_uid)
   GROUP BY s.modality
   ORDER BY s.modality"

# Machine-readable JSON / NDJSON / CSV + Lance time-travel snapshots
tomo query --data-dir ./data --format json --series-version 1 \
  "SELECT patient_name, modality, frame_count, cohort_tags FROM dicom_series" | jq

# Query S3/GCS/Azure directly (when built with `--features cloud`)
tomo query --dataset-uri s3://your-bucket/tomo --format csv "SELECT * EXCLUDE (thumbnail_png, series_embedding) FROM dicom_series"
```

### In-Server HTTP SQL API (`POST /api/sql`) & Workstation SQL Explorer

The running Tomo HTTP server exposes read-only Apache DataFusion execution over `POST /api/sql` (`read` role, row-capped and timeout-bounded with compact `<binary N bytes>` and `<vector[N]>` placeholders for blobs/embeddings) as well as the interactive **SQL Explorer** (`Q`) modal in the viewer:

```bash
curl -sf -X POST -H "Authorization: Bearer $API_TOKEN_READ" \
  -H "Content-Type: application/json" \
  -d '{"sql":"SELECT modality, COUNT(*) AS series FROM dicom_series GROUP BY modality","max_rows":500}' \
  http://127.0.0.1:8090/api/sql | jq
```

---

## 2. DuckDB (`lance` Extension — Zero `pylance` Required)

Runnable example & automated pytest suite: [`examples/lakehouse-sql/`](../examples/lakehouse-sql/README.md).

```sql
INSTALL lance;
LOAD lance;

-- Mount Tomo's directory as a DuckDB catalog (works on local or s3:// URIs)
ATTACH './data/lance' AS tomo (TYPE LANCE);

-- 1. Zero-blob JOIN for cohort geometry QC
SELECT
    s.patient_name,
    s.modality,
    COUNT(f.sop_instance_uid) AS frames,
    ROUND(MIN(f.ipp_z), 2) AS z_min_mm,
    ROUND(MAX(f.ipp_z), 2) AS z_max_mm
FROM tomo.main.dicom_series s
JOIN tomo.main.dicom_frames f
  USING (study_instance_uid, series_instance_uid)
GROUP BY 1, 2
ORDER BY 1, 2;

-- 2. Inspect PS3.18 DICOM JSON tags straight in SQL
SELECT
    sop_instance_uid,
    json_extract_string(dicom_json_header, '$."00080060".Value[0]') AS modality,
    json_extract_string(dicom_json_header, '$."00020010".Value[0]') AS transfer_syntax_uid
FROM tomo.main.dicom_frames
LIMIT 5;

-- 3. Lance BM25 FTS & 768-d Vector Search
SELECT patient_name, modality, _score
FROM lance_fts('./data/lance/dicom_series.lance', 'searchable_text', 'spiculated nodule', k=5);

-- 4. Materialize a curated cohort to Parquet without touching pixel_frame_blob
COPY (SELECT * EXCLUDE (thumbnail_png, series_embedding) FROM tomo.main.dicom_series)
TO '/tmp/tomo_cohort.parquet' (FORMAT PARQUET);
```

For cloud / MinIO S3 object storage in DuckDB (tested against live MinIO in CI using `TYPE lance, PROVIDER config, STORAGE_OPTIONS MAP {...}`):

```sql
CREATE OR REPLACE SECRET tomo_lance (
    TYPE lance,
    PROVIDER config,
    STORAGE_OPTIONS MAP {
        'aws_access_key_id': 'minioadmin',
        'aws_secret_access_key': 'minioadmin',
        'aws_endpoint': 'http://127.0.0.1:9000',
        'aws_region': 'us-east-1',
        'aws_allow_http': 'true',
        'aws_virtual_hosted_style_request': 'false'
    },
    SCOPE 's3://tomo-lakehouse/'
);
ATTACH 's3://tomo-lakehouse/tomo/lance' AS tomo (TYPE LANCE);
SELECT modality, frame_count FROM tomo.main.dicom_series ORDER BY modality;
```

(On AWS EC2/EKS with IAM roles, omit explicit keys and use `CREATE SECRET (TYPE lance, PROVIDER credential_chain, SCOPE 's3://your-bucket/')`.)

---

## 3. Apache Doris (Lance Catalog, TVFs & `vector_search`)

Apache Doris can query Tomo's object-store or local Lance datasets directly using either a registered **Lance Catalog** or ad-hoc **`s3()` / `local()` Table-Valued Functions**:

```sql
-- Option A: Register a persistent Lance Filesystem Catalog pointing at Tomo's S3/MinIO prefix
CREATE CATALOG tomo_lance PROPERTIES (
    'type' = 'lance',
    'lance.catalog.type' = 'filesystem',
    'lance.path' = 's3://your-bucket/tomo/',
    's3.endpoint' = 'https://s3.us-east-1.amazonaws.com',
    's3.region' = 'us-east-1',
    's3.access_key' = 'YOUR_ACCESS_KEY',
    's3.secret_key' = 'YOUR_SECRET_KEY',
    'use_path_style' = 'true'
);

SELECT modality, COUNT(*) AS series, SUM(frame_count) AS total_frames
FROM tomo_lance.`default`.dicom_series
GROUP BY modality;

-- Combine SQL cohort filters with Lance ANN vector search on series_embedding
SELECT study_instance_uid, patient_name, series_description
FROM tomo_lance.`default`.dicom_series
WHERE vector_search(series_embedding, [/* 768 floats */], 'k=10')
  AND body_part_examined = 'CHEST';
```

Or ad-hoc via TVFs without creating a catalog:

```sql
SELECT patient_id, modality, frame_count, cohort_tags
FROM s3(
    "uri" = "s3://your-bucket/tomo/dicom_series.lance",
    "s3.endpoint" = "https://s3.us-east-1.amazonaws.com",
    "s3.region" = "us-east-1",
    "s3.access_key" = "YOUR_ACCESS_KEY",
    "s3.secret_key" = "YOUR_SECRET_KEY",
    "use_path_style" = "true",
    "format" = "lance"
)
WHERE modality = 'CT';
```

---

## 4. Other Tools (`Apache DataFusion`, `Polars`, `Apache Spark`, `Ray Data`, & `pylance`)

Because Tomo writes canonical **Lance v2.2** tables (and supports time-travel HTTP snapshots at `GET /api/datasets/versions` and CSV / NDJSON / JSON / Snappy **Apache Parquet** `?format=parquet` exports at `/api/export/{series,frames}`, plus 3D gzipped **NIfTI-1** `.nii.gz` volume export & segmentation import at `/api/studies/{study}/series/{series}/{nifti,segmentations/nifti}`), you can pick the right engine per workload:

| Workload | Recommended Tools | Requires `pylance`? |
| --- | --- | --- |
| Ad-hoc cohort SQL, DICOM JSON inspection, Parquet snapshots | **DuckDB** (`examples/lakehouse-sql/`), **Apache DataFusion** (`lance-datafusion`) | No |
| MPP warehouse federation & hybrid SQL + `vector_search` | **Apache Doris** (`type = lance` catalog or `s3`/`local` TVF) | No |
| Lightweight dataframe slicing & feature aggregation | **Polars** (via Lance scan / Arrow IPC / Parquet export) | No (optional) |
| Distributed batch transforms & multimodal ETL | **Apache Spark**, **Ray Data** (`lance-spark` / `lance-ray`) | No / Engine-managed |
| Zero-copy `Blob V2` (`pixel_frame_blob`) -> NumPy / PyTorch training & live vector writeback | **`pylance`** (`examples/pylance-embeddings/`) | Yes (`take_blobs`) |
