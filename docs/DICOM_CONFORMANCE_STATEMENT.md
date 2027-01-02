# Tomo DICOM Conformance Statement (PS3.2)

**Product**: Tomo — Open Medical Imaging Lakehouse & Gateway  
**Version**: `0.31.0`  
**Status**: Research / Non-Diagnostic Reference Implementation (Apache-2.0)  
**Standard Alignment**: DICOM PS3.2 (Conformance), PS3.3 (IODs), PS3.4 (Service Classes), PS3.7 (DIMSE), PS3.8 (Upper Layer), PS3.10 (Media Storage / File Format), PS3.15 (Security & System Management Profiles), PS3.18 (DICOMweb)

> **Important**: Tomo is an open-source reference implementation. It is **not** FDA-cleared, CE-marked, or intended for primary clinical diagnosis.

---

## 1. Implementation Identification

| Attribute | Constant (`tomo::dimse`) | Value |
| --- | --- | --- |
| Application Context Name | `APPLICATION_CONTEXT_UID` | `1.2.840.10008.3.1.1.1` |
| Implementation Class UID | `IMPL_CLASS_UID` | `1.2.826.0.1.3680043.10.5432.0.5` |
| Implementation Version Name | `IMPL_VERSION_NAME` | `TOMO050` |

- Default Local AE Title: `TOMO` (configurable via `--dimse-ae-title` / `DIMSE_AE_TITLE`, accepting comma-separated additional Called AE Titles).
- Default DIMSE TCP/TLS Listen Port: disabled unless `--dimse-port` / `DIMSE_PORT` is specified (typically `11112`).
- Default Maximum PDU Length: `65536` bytes.
- Default Maximum Dataset Size: `256 MiB` (`268435456` bytes).
- Default Maximum Concurrent Associations: `16`.
- Default Association I/O Timeout: `60s`.

---

## 2. Networking Overview & Association Policies

Tomo provides a pure-Rust asynchronous DICOM Upper Layer (`PS3.8`), `DIMSE-C` (`PS3.7`), and `DIMSE-N` (Storage Commitment Push Model) implementation operating as both **SCP** and **SCU**, alongside a **PS3.18 DICOMweb** HTTP/HTTPS server, an **HL7 FHIR R4** bridge, and a **gRPC/Protobuf** control and event plane.

### 2.1 AE Title & Allowlist Semantics

1. **Called AE Title Validation (`--dimse-strict-ae` / `DIMSE_STRICT_AE`)**:
   - When `strict_ae_title` is `false` (default), associations with any syntactically valid Called AE Title are accepted for interoperability in isolated lab networks.
   - When `strict_ae_title` is `true`, the Called AE Title must match the primary `ae_title` or an entry in `additional_called_aes` (comma-separated in `--dimse-ae-title`). Otherwise Tomo sends `A-ASSOCIATE-RJ` with `result=1` (rejected-permanent), `source=1` (DICOM UL service-user), `reason=7` (called-AE-title-not-recognized) and records a `dimse_association` audit event.
2. **Calling AE Allowlist (`--dimse-allowed-calling-ae` / `DIMSE_ALLOWED_CALLING_AES` and `PUT /api/gateway/calling-aes`)**:
   - When configured (statically via CLI/env or dynamically via `CallingAeRegistry`), the Calling AE Title must match an entry in the allowlist (trimmed exact match).
   - Unauthorized Calling AE Titles are rejected with `A-ASSOCIATE-RJ` (`result=1`, `source=1`, `reason=3` — calling-AE-title-not-recognized) and audited with `reason: "calling_ae_not_recognized"`.
3. **Presentation Context Negotiation (`negotiate_presentation_contexts`)**:
   - `result = 0`: Acceptance — selects the first matching transfer syntax according to the server preference order in Section 4.1.
   - `result = 3`: Abstract syntax not supported.
   - `result = 4`: Transfer syntaxes not supported.

### 2.2 Character Set Handling (`ISO_IR 192` UTF-8)

- Generated Structured Report (`TID 1500` `ComprehensiveSRStorage`) and Grayscale Softcopy Presentation State (`GSPS` `PR`) objects, as well as DIMSE `C-FIND-RSP` identifier datasets (`PATIENT`, `STUDY`, `SERIES`, `IMAGE`), declare `SpecificCharacterSet` `(0008,0005)` = `ISO_IR 192` (UTF-8).
- Ingested datasets carrying `SpecificCharacterSet = ISO_IR 192` preserve non-ASCII UTF-8 strings (including `PatientName`, `StudyDescription`, `SeriesDescription`, and SR content values) losslessly across DIMSE `C-STORE`, Lance v2.2 storage, DIMSE `C-FIND`, QIDO-RS, and WADO-RS metadata JSON.

---

## 3. Supported DIMSE-C SOP Classes

### 3.1 Verification, Query/Retrieve, and Modality Worklist

| Service / Model | Role | Constant (`tomo::dimse`) | SOP Class UID |
| --- | --- | --- | --- |
| Verification (`C-ECHO`) | SCP / SCU | `VERIFICATION_SOP_CLASS_UID` | `1.2.840.10008.1.1` |
| Patient Root Q/R Information Model — `FIND` | SCP / SCU | `PATIENT_ROOT_QR_FIND_UID` | `1.2.840.10008.5.1.4.1.2.1.1` |
| Patient Root Q/R Information Model — `MOVE` | SCP / SCU | `PATIENT_ROOT_QR_MOVE_UID` | `1.2.840.10008.5.1.4.1.2.1.2` |
| Patient Root Q/R Information Model — `GET` | SCP / SCU | `PATIENT_ROOT_QR_GET_UID` | `1.2.840.10008.5.1.4.1.2.1.3` |
| Study Root Q/R Information Model — `FIND` | SCP / SCU | `STUDY_ROOT_QR_FIND_UID` | `1.2.840.10008.5.1.4.1.2.2.1` |
| Study Root Q/R Information Model — `MOVE` | SCP / SCU | `STUDY_ROOT_QR_MOVE_UID` | `1.2.840.10008.5.1.4.1.2.2.2` |
| Study Root Q/R Information Model — `GET` | SCP / SCU | `STUDY_ROOT_QR_GET_UID` | `1.2.840.10008.5.1.4.1.2.2.3` |
| Modality Worklist Information Model — `FIND` | SCP / SCU | `MODALITY_WORKLIST_FIND_UID` | `1.2.840.10008.5.1.4.31` |
| Modality Performed Procedure Step (`N-CREATE` / `N-SET`) | SCP / SCU | `MPPS_SOP_CLASS_UID` | `1.2.840.10008.3.1.2.3.3` |
| Storage Commitment Push Model (`N-ACTION` / `N-EVENT-REPORT`) | SCP / SCU | `STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID` | `1.2.840.10008.1.20.1` |

#### Modality Worklist (MWL) SCP & MPPS (`1.2.840.10008.5.1.4.31` / `1.2.840.10008.3.1.2.3.3`)

- MWL SCP answers `C-FIND` queries directly from scheduled items in the shared `UpsWorklist` (supporting DICOM wildcard matching and date ranges inside `ScheduledProcedureStepSequence (0040,0100)`), returning `SpecificCharacterSet = ISO_IR 192`.
- MPPS SCP handles `N-CREATE` (`IN PROGRESS`, rejecting duplicate UIDs with `0x0111`) and `N-SET` (`COMPLETED` / `DISCONTINUED`, rejecting post-finalization updates with `0x0110`), persisting records to `mpps_records.json` and automatically synchronizing linked `UpsWorklist` state (`SCHEDULED` -> `IN PROGRESS` -> `COMPLETED` / `CANCELED`).
- Emits zero-PHI `dimse_command` audit entries, Prometheus counters (`n_create`, `n_set`, `c_find`), and `mpps.created` / `mpps.updated` webhook events; inspect via `GET /api/gateway/mpps`.

#### Storage Commitment Push Model (`1.2.840.10008.1.20.1`)

- Accepts `N-ACTION-RQ` (Action Type ID `1`) with `TransactionUID (0008,1195)` and `ReferencedSOPSequence (0008,1199)` and replies immediately with `N-ACTION-RSP` (`0x0000`).
- Verifies durability across both `DicomLanceStore` (`dicom_frames.lance`) and `StudySpooler` (pending WAL batches and completed `IngestMode::Staging` batches), reporting `0x0112` (No such object instance) or `0x0119` (Class/Instance conflict) in `FailedSOPSequence (0008,1198)`.
- Delivers `N-EVENT-REPORT-RQ` (Event Type ID `1` all committed, `2` failures present) via **reverse association** (PS3.4 J.3.3.1.1, `RoleSelection` `scu_role=0, scp_role=1`) when the calling AE is registered in `DIMSE_MOVE_DESTINATIONS` or Gateway Peers, or on the **same association** (PS3.4 J.3.3.1.2) otherwise.
- Emits zero-PHI `dimse_command` audit entries, Prometheus counters (`command="n_action"` / `"n_event_report"`), and `storage.committed` webhook events.

### 3.2 Storage SOP Classes (`DEFAULT_C_GET_STORAGE_SOP_CLASSES`)

Tomo accepts Storage SOP Classes as an SCP via `C-STORE` and proposes the following 30 clinical and AI Storage SOP Classes during `C-GET` (`DEFAULT_C_GET_STORAGE_SOP_CLASSES`):

| # | SOP Class Name | SOP Class UID |
| --- | --- | --- |
| 1 | CT Image Storage | `1.2.840.10008.5.1.4.1.1.2` |
| 2 | Enhanced CT Image Storage | `1.2.840.10008.5.1.4.1.1.2.1` |
| 3 | MR Image Storage | `1.2.840.10008.5.1.4.1.1.4` |
| 4 | Enhanced MR Image Storage | `1.2.840.10008.5.1.4.1.1.4.1` |
| 5 | Computed Radiography Image Storage | `1.2.840.10008.5.1.4.1.1.1` |
| 6 | Digital X-Ray Image Storage — For Presentation | `1.2.840.10008.5.1.4.1.1.1.1` |
| 7 | Digital X-Ray Image Storage — For Processing | `1.2.840.10008.5.1.4.1.1.1.1.1` |
| 8 | Digital Mammography X-Ray Image Storage — For Presentation | `1.2.840.10008.5.1.4.1.1.1.2` |
| 9 | Digital Mammography X-Ray Image Storage — For Processing | `1.2.840.10008.5.1.4.1.1.1.2.1` |
| 10 | Ultrasound Image Storage | `1.2.840.10008.5.1.4.1.1.6.1` |
| 11 | Ultrasound Multi-Frame Image Storage | `1.2.840.10008.5.1.4.1.1.3.1` |
| 12 | Secondary Capture Image Storage | `1.2.840.10008.5.1.4.1.1.7` |
| 13 | Multi-Frame True Color Secondary Capture Image Storage | `1.2.840.10008.5.1.4.1.1.7.4` |
| 14 | X-Ray Angiographic Image Storage | `1.2.840.10008.5.1.4.1.1.12.1` |
| 15 | X-Ray Radiofluoroscopic Image Storage | `1.2.840.10008.5.1.4.1.1.12.2` |
| 16 | Breast Tomosynthesis Image Storage | `1.2.840.10008.5.1.4.1.1.13.1.3` |
| 17 | Nuclear Medicine Image Storage | `1.2.840.10008.5.1.4.1.1.20` |
| 18 | Positron Emission Tomography Image Storage | `1.2.840.10008.5.1.4.1.1.128` |
| 19 | Segmentation Storage | `1.2.840.10008.5.1.4.1.1.66.4` |
| 20 | Grayscale Softcopy Presentation State Storage | `1.2.840.10008.5.1.4.1.1.11.1` |
| 21 | Basic Text SR Storage | `1.2.840.10008.5.1.4.1.1.88.11` |
| 22 | Enhanced SR Storage | `1.2.840.10008.5.1.4.1.1.88.22` |
| 23 | Comprehensive SR Storage | `1.2.840.10008.5.1.4.1.1.88.33` |
| 24 | Comprehensive 3D SR Storage | `1.2.840.10008.5.1.4.1.1.88.34` |
| 25 | Key Object Selection Document Storage | `1.2.840.10008.5.1.4.1.1.88.59` |
| 26 | Encapsulated PDF Storage | `1.2.840.10008.5.1.4.1.1.104.1` |
| 27 | RT Structure Set Storage | `1.2.840.10008.5.1.4.1.1.481.3` |
| 28 | RT Dose Storage | `1.2.840.10008.5.1.4.1.1.481.2` |
| 29 | RT Plan Storage | `1.2.840.10008.5.1.4.1.1.481.5` |
| 30 | VL Whole Slide Microscopy Image Storage | `1.2.840.10008.5.1.4.1.1.77.1.6` |

---

## 4. Transfer Syntaxes

### 4.1 `SUPPORTED_DIMSE_TRANSFER_SYNTAXES` (SCP Preference Order)

| Priority | Transfer Syntax Name | Transfer Syntax UID |
| --- | --- | --- |
| 1 | Explicit VR Little Endian | `1.2.840.10008.1.2.1` |
| 2 | Implicit VR Little Endian | `1.2.840.10008.1.2` |
| 3 | RLE Lossless | `1.2.840.10008.1.2.5` |
| 4 | JPEG Baseline (Process 1) | `1.2.840.10008.1.2.4.50` |
| 5 | JPEG Extended (Process 2 & 4) | `1.2.840.10008.1.2.4.51` |
| 6 | JPEG Lossless, Non-Hierarchical (Process 14) | `1.2.840.10008.1.2.4.57` |
| 7 | JPEG Lossless, Non-Hierarchical, First-Order Prediction (SV1) | `1.2.840.10008.1.2.4.70` |
| 8 | JPEG 2000 Image Compression (Lossless Only) | `1.2.840.10008.1.2.4.90` |
| 9 | JPEG 2000 Image Compression | `1.2.840.10008.1.2.4.91` |
| 10 | JPEG 2000 Part 2 Multi-Component (Lossless Only) | `1.2.840.10008.1.2.4.92` |
| 11 | JPEG 2000 Part 2 Multi-Component | `1.2.840.10008.1.2.4.93` |
| 12 | High-Throughput JPEG 2000 (Lossless Only) | `1.2.840.10008.1.2.4.201` |
| 13 | High-Throughput JPEG 2000 with RPCL (Lossless Only) | `1.2.840.10008.1.2.4.202` |
| 14 | High-Throughput JPEG 2000 | `1.2.840.10008.1.2.4.203` |
| 15 | Deflated Explicit VR Little Endian | `1.2.840.10008.1.2.1.99` |
| 16 | JPEG XL Lossless | `1.2.840.10008.1.2.4.110` |
| 17 | JPEG XL JPEG Recompression | `1.2.840.10008.1.2.4.111` |
| 18 | JPEG XL | `1.2.840.10008.1.2.4.112` |

### 4.2 `DEFAULT_C_GET_TRANSFER_SYNTAXES` (SCU Proposal Order)

| Priority | Transfer Syntax Name | Transfer Syntax UID |
| --- | --- | --- |
| 1 | Explicit VR Little Endian | `1.2.840.10008.1.2.1` |
| 2 | Implicit VR Little Endian | `1.2.840.10008.1.2` |
| 3 | JPEG 2000 Image Compression (Lossless Only) | `1.2.840.10008.1.2.4.90` |
| 4 | JPEG 2000 Image Compression | `1.2.840.10008.1.2.4.91` |
| 5 | JPEG Lossless SV1 | `1.2.840.10008.1.2.4.70` |
| 6 | JPEG Baseline (Process 1) | `1.2.840.10008.1.2.4.50` |
| 7 | RLE Lossless | `1.2.840.10008.1.2.5` |
| 8 | HTJ2K Lossless Only | `1.2.840.10008.1.2.4.201` |
| 9 | HTJ2K RPCL Lossless Only | `1.2.840.10008.1.2.4.202` |
| 10 | HTJ2K | `1.2.840.10008.1.2.4.203` |

### 4.3 Part-10 Export & Outbound Transcoding

`Part10TransferSyntax` supports emitting DICOM Part-10 objects in:
- Explicit VR Little Endian (`1.2.840.10008.1.2.1`)
- Implicit VR Little Endian (`1.2.840.10008.1.2`)
- Deflated Explicit VR Little Endian (`1.2.840.10008.1.2.1.99`)
- RLE Lossless (`1.2.840.10008.1.2.5`)

WADO-RS frame retrieval additionally supports `JPEG Baseline` (`1.2.840.10008.1.2.4.50`) and `Deflated Image Frame Compression` (`1.2.840.10008.1.2.8.1`). Optional JPEG-LS decoding (`1.2.840.10008.1.2.4.80`, `1.2.840.10008.1.2.4.81`) is available via compile-time feature `--features codec-jpegls`.

---

## 5. DIMSE Status Codes

| Status Code | Constant (`tomo::dimse`) | Meaning |
| --- | --- | --- |
| `0x0000` | `DIMSE_STATUS_SUCCESS` | Operation completed successfully |
| `0xFF00` | `DIMSE_STATUS_PENDING` | Matches are continuing / sub-operations in progress |
| `0xFE00` | `DIMSE_STATUS_CANCEL` | Matching / sub-operations terminated due to `C-CANCEL-RQ` |
| `0xB000` | `DIMSE_STATUS_WARNING_SUBOPS_FAILURES` | Sub-operations complete — one or more failures or warnings |
| `0xA900` | `DIMSE_STATUS_INVALID_ATTRIBUTE` | Identifier does not match SOP Class (invalid or missing key) |
| `0xA801` | `DIMSE_STATUS_REFUSED_MOVE_DEST_UNKNOWN` | Move destination AE Title unknown |
| `0x0122` | `DIMSE_STATUS_REFUSED_UNSUPPORTED` | SOP Class not supported |
| `0xC000` | `DIMSE_STATUS_PROCESSING_FAILURE` | Processing failure |

On the SCU side (`C-FIND` / MWL), Tomo also recognizes `0xFF01` (pending with optional keys not supported) as a valid pending status.

---

## 6. Security Profiles (DICOM PS3.15)

### 6.1 Transport Layer Security — BCP 195 TLS & mTLS (PS3.15 Annex B)

- Implemented with `tokio-rustls` + `ring` cryptographic provider using `with_safe_default_protocol_versions()` (TLS 1.2 / TLS 1.3).
- **Inbound DIMSE SCP TLS**: Enabled via `--dimse-tls-cert` / `DIMSE_TLS_CERT` and `--dimse-tls-key` / `DIMSE_TLS_KEY`.
- **Inbound Mutual TLS (mTLS)**: Adding `--dimse-tls-client-ca` / `DIMSE_TLS_CLIENT_CA` enforces client-certificate verification via `WebPkiClientVerifier`. Connections without a valid certificate signed by the configured CA fail the TLS handshake. Plaintext Upper Layer connections to a TLS-enabled listener are rejected.
- **Outbound DIMSE SCU TLS / mTLS**: Move and routing destinations using `tls://host:port[?sni=hostname]` validate server certificates against `--dimse-tls-outbound-ca` / `DIMSE_TLS_OUTBOUND_CA`, with optional client credentials via `--dimse-tls-outbound-cert` / `--dimse-tls-outbound-key`.

### 6.2 De-Identification Profiles (PS3.15 Annex E)

All de-identification and pixel-redaction features are **strictly optional / opt-in** (disabled by default; nothing is scrubbed or masked unless explicitly enabled via `--deidentify` / `DEIDENTIFY=true`, `?anonymize=yes`, `?deidentify=true`, or `tomo deid`).

Configured via `--deid-profile` / `DEID_PROFILE` and optional JSON policy file `--deid-policy` / `DEID_POLICY`:

| Profile | Enum / Key | Behavior |
| --- | --- | --- |
| Basic Application Level Confidentiality Profile | `basic` | Strips expanded PS3.15 Table E.1-1 direct PHI (patient demographics/contact, staff, order/admission/visit/comments, device/procedure-step IDs, private tags, and optional repeating Curve `50xx` / Overlay `60xx` groups); replaces Action `Z` Type 2 attributes (`PatientBirthDate`, `PatientSex`, `StudyTime`, `ReferringPhysicianName`, `StudyID`, `ContentCreatorName`) with zero-length values; preserves mandatory Type 1/2 IOD attributes; generalizes dates to year (or strips); pseudonymizes `PatientID`, `PatientName`, and `AccessionNumber`; deterministically remaps Study/Series/SOP/FrameOfReference/Transaction/Fiducial/RT UIDs with salted SHA-256 (`2.25.<u128>`). |
| Retain Longitudinal Temporal Information | `retain_longitudinal_dates` | Same as `basic`, plus applies a deterministic salted per-patient calendar shift (`shift_longitudinal`) preserving inter-study intervals. |
| Retain Safe Private Option | `retain_safe_private` | Same as `basic`, while retaining private tag blocks belonging to configured safe private creator prefixes (e.g., `SIEMENS CSA`, `GEMS_ACQU_01`, `GEMS_PARM_01`, `PHILIPS IMAGING DD`, `TOMO_RESEARCH`, `TOMO SAFE`). |
| Research Custom Policy | `research_custom` | Applies caller-supplied `keep_tags`, `remove_tags`, `date_strategy`, `retain_safe_private_creators`, `scrub_overlays_and_curves`, `mask_pixel_rects`, and `auto_mask_burned_in_banner_pct` JSON rules. |

- **CID 7050 `DeidentificationMethodCodeSequence (0012,0064)`**: Emitted at the root dataset when de-identification runs — `113100` (Basic Profile), `113101` (Clean Pixel Data Option — **only** when uncompressed pixel masking actually modified pixels), `113106` (Full Dates Retained), `113107` (Modified Longitudinal Dates), and `113111` (Retain Safe Private Option).
- **Optional Repeating Group Scrubbing (`scrub_overlays_and_curves`)**: Removes even repeating Curve (`50xx,xxxx`) and Overlay (`60xx,xxxx`) groups when de-identification is active (default `true` when enabled; set `scrub_overlays_and_curves: false` in policy/preview or list specific tags in `keep_tags` to retain them).
- **Opt-In Burned-In Pixel PHI Redaction**: Disabled by default (`mask_pixel_rects: []`, `auto_mask_burned_in_banner_pct: null`). Explicitly configure rectangular masks (`--deid-mask-rect X,Y,W,H` / `--mask-rect`) and/or top-and-bottom banner percentages (`--deid-mask-burned-in-pct 1..=50` / `DEID_MASK_BURNED_IN_PCT`, skipped when `BurnedInAnnotation (0028,0301)` is explicitly `NO`). Applies to uncompressed native 8-bit and 16-bit grayscale/RGB (`SamplesPerPixel` 1 or 3, interleaved or planar) across all frames, and sets `BurnedInAnnotation (0028,0301)` to `NO` plus CID 7050 `113101` only when pixels were actually masked. Encapsulated `PixelSequence` data is never silently re-encoded (logs a warning and skips masking).

Dry-run previews are available via `POST /api/deid/preview` (`admin` role, including `burned_in_annotation_warning` and `pixel_redaction_configured`) and `tomo deid --dry-run`.

### 6.3 Outbound `PeerEgressPolicy`

Durable per-peer egress transformations stored in `<data_dir>/peer_policies.json` and managed via `/api/gateway/peers/{ae}/policy` (HTTP) and `GetPeerPolicy` / `UpsertPeerPolicy` / `DeletePeerPolicy` (gRPC):

- `target_transfer_syntax`: Optional Part-10 transcoding target (`1.2.840.10008.1.2.1`, `1.2.840.10008.1.2`, `1.2.840.10008.1.2.1.99`, `1.2.840.10008.1.2.5`).
- `tag_overrides`: Map of `GGGGEEEE` tag hex strings to replacement string values.
- `strip_tags`: Set of `GGGGEEEE` tags to remove before egress.
- `strip_private_tags`: Removes odd-group private elements before egress.
- **Protected Tags** (cannot be overridden or stripped): File Meta Group `0002`, `PixelData` `(7FE0,0010)`, `SOPClassUID` `(0008,0016)`, `SOPInstanceUID` `(0008,0018)`, `StudyInstanceUID` `(0020,000D)`, and `SeriesInstanceUID` `(0020,000E)`.

---

## 7. DICOMweb Services (PS3.18)

| Service | HTTP Method & Path | Notes |
| --- | --- | --- |
| **QIDO-RS** (Studies / Series / Instances) | `GET /dicomweb/studies`, `/dicomweb/series`, `/dicomweb/studies/{study}/series`, `/dicomweb/instances`, `/dicomweb/studies/{study}/instances`, `/dicomweb/studies/{study}/series/{series}/instances` | Tag & keyword matching, wildcards (`*`/`?`), `YYYYMMDD` date ranges, UID lists, `fuzzymatching=true`, `includefield=all\|<tag>`, `limit`/`offset` |
| **STOW-RS** (Store) | `POST /dicomweb/studies`, `POST /dicomweb/studies/{study}` | `multipart/related; type="application/dicom"`; optional `?deidentify=true`; study-scoped responses emit `ReferencedSOPSequence` (`00081199`) / `FailedSOPSequence` (`00081198`) with status codes `200`/`202`/`409`/`400` |
| **WADO-RS** (Retrieve Part-10) | `GET /dicomweb/studies/{study}`, `.../series/{series}`, `.../instances/{sop}` | Supports transfer syntax negotiation and zero-blob-I/O `ETag` / `If-None-Match` (`304`) |
| **WADO-RS** (Metadata JSON) | `GET /dicomweb/studies/{study}/metadata`, `.../series/{series}/metadata`, `.../instances/{sop}/metadata` | Zero pixel-blob I/O; emits `BulkDataURI` for `7FE00010` and `00420011` (`EncapsulatedDocument`) |
| **WADO-RS** (BulkData) | `GET /dicomweb/studies/{study}/series/{series}/instances/{sop}/bulkdata/{tag}` | `7FE00010` and `00420011`; `multipart/related`, `application/octet-stream`, `application/pdf`, HTTP `Range` (`206`/`416`), and `ETag` / `If-None-Match` (`304`) |
| **WADO-RS** (Frames) | `GET /dicomweb/.../instances/{sop}/frames/{frames}` | Streaming, HTTP `Range`, quality-weighted `Accept` TS negotiation, and `ETag` / `If-None-Match` (`304`) |
| **WADO-RS** (Rendered & Thumbnails) | `GET /dicomweb/studies/{study}/rendered`, `.../thumbnail`, `.../series/{series}/rendered`, `.../thumbnail`, `.../instances/{sop}/rendered`, `.../thumbnail`, `.../frames/{frames}/rendered`, `.../thumbnail` | `image/png`, `image/jpeg`, `window`, `viewport`, `quality`, `MONOCHROME1`, `multipart/related` for multi-frame, and `ETag` / `If-None-Match` (`304`) |
| **WADO-URI** (Legacy) | `GET /wado?requestType=WADO&studyUID=...&seriesUID=...&objectUID=...` | `application/dicom` (`transferSyntax`, `anonymize=yes`), `image/jpeg`, `image/png` |
| **UPS-RS** (Workitems) | `GET/POST /dicomweb/workitems`, `GET /dicomweb/workitems/{uid}`, `PUT /dicomweb/workitems/{uid}/state`, `POST /dicomweb/workitems/{uid}/cancelrequest` | Enforces `TransactionUID` locking & terminal state immutability |

### 7.1 HL7 FHIR R4 Bridge

| Resource / Operation | HTTP Method & Path | Notes |
| --- | --- | --- |
| **CapabilityStatement** | `GET /fhir/metadata` | Declares `Patient`, `$everything`, `ImagingStudy`, `DiagnosticReport`, `DocumentReference`, and `Task` |
| **Patient** | `GET /fhir/Patient`, `GET /fhir/Patient/{id}` | Deduplicated from stored DICOM studies with optional `PatientBirthDate` / `PatientSex` and `HumanName` parsing |
| **Patient `$everything`** | `GET /fhir/Patient/{id}/$everything` | Returns `searchset` `Bundle` with `Patient`, `ImagingStudy`, `DiagnosticReport`, `DocumentReference`, and `Task` (optional `start`/`end` window) |
| **ImagingStudy / DiagnosticReport / DocumentReference** | `GET /fhir/ImagingStudy[/{id}]`, `GET /fhir/DiagnosticReport[/{id}]`, `GET /fhir/DocumentReference[/{id}]` | Links `subject.reference` to `Patient/{id}`; `DocumentReference` exposes Encapsulated PDF (`DOC`) and KOS (`KO`) manifests |
| **Task** | `GET/POST /fhir/Task`, `GET/PUT /fhir/Task/{id}` | Bidirectional sync with the shared `UpsWorklist` |

---

## 8. IHE Radiology Profiles

| Profile | Role / Capability | Implementation |
| --- | --- | --- |
| **AIR** (AI Results) | Generator / Consumer | Generates & serves valid DICOM **SEG** (`1.2.840.10008.5.1.4.1.1.66.4`), **SR TID 1500** (`1.2.840.10008.5.1.4.1.1.88.33`), **Key Object Selection (`KO`)** (`1.2.840.10008.5.1.4.1.1.88.59`, `GET/POST /api/studies/{study}/key-objects`, `GET .../dicom`), **GSPS** (`1.2.840.10008.5.1.4.1.1.11.1`), **SC** (`1.2.840.10008.5.1.4.1.1.7`), **RTSTRUCT** (`1.2.840.10008.5.1.4.1.1.481.3`, `GET/POST /api/studies/{study}/series/{series}/rtstructs` with 3D ROI contour overlays), **Encapsulated PDF** (`1.2.840.10008.5.1.4.1.1.104.1`, `GET /api/studies/{study}/documents`, `POST /api/studies/{study}/series/{series}/documents/pdf`, `GET .../instances/{sop}/pdf`), and **Whole-Slide Imaging (SM)** (`1.2.840.10008.5.1.4.1.1.77.1.6`, `GET /api/studies/{study}/series/{series}/wsi/pyramid`, `GET .../wsi/tiles/{level}/{col}/{row}` supporting `TILED_FULL` and `TILED_SPARSE`) referencing parent CT/MR SOPs |
| **AIW-I** (AI Workflow for Imaging) | Worklist Manager | `UPS-RS` state machine (`SCHEDULED` → `IN PROGRESS` → `COMPLETED` / `CANCELED`) with `TransactionUID` enforcement and bidirectional HL7 FHIR R4 `Task` sync (`/fhir/Task`) |
| **SWF.b** (Scheduled Workflow) | Modality Worklist SCU | `MODALITY_WORKLIST_FIND_UID` (`1.2.840.10008.5.1.4.31`) queries via `POST /api/gateway/mwl/query` and gRPC `QueryMwl` (PS3.4 Annex K `ScheduledProcedureStepSequence` `(0040,0100)`) |
| **ATNA-aligned** (Audit & Secure Node) | Secure Transport & Audit | BCP 195 TLS/mTLS for DIMSE, OIDC/Bearer RBAC for HTTP, append-only SHA-256 hash-chained NDJSON audit sink (`AUDIT_LOG_PATH`, `GET /api/audit`), and zero-PHI structured JSON stdout audit logs (`--audit-stdout-json`) |

---

## 9. gRPC / Protobuf Control & Event Plane

Defined in [`proto/opentomo/gateway/v1/gateway.proto`](../proto/opentomo/gateway/v1/gateway.proto) and [`proto/grpc/health/v1/health.proto`](../proto/grpc/health/v1/health.proto) (linted via [`proto/buf.yaml`](../proto/buf.yaml)):

- **Authentication & Transport**: Shares HTTP RBAC parity (both static Bearer tokens and OIDC/JWKS JWT verification including `role_claim`, `tenant_claim`, and `expected_tenant` enforcement), with optional TLS/mTLS (`--gateway-grpc-tls-cert`, `--gateway-grpc-tls-key`, `--gateway-grpc-tls-client-ca`, negotiating HTTP/2 ALPN `h2`).
- **Health Checking**: `grpc.health.v1.Health` (`Check` / `Watch`) reports `SERVING` / `NOT_SERVING` for `""` and `opentomo.gateway.v1.GatewayService`.
- **Service**: `opentomo.gateway.v1.GatewayService`
- **Unary RPCs**:
  1. `GetStatus`
  2. `UpsertPeer`
  3. `DeletePeer`
  4. `TestPeer`
  5. `ReplaceCallingAes`
  6. `GetPeerPolicy`
  7. `UpsertPeerPolicy`
  8. `DeletePeerPolicy`
  9. `EnqueueOutbound`
  10. `GetOutboundStatus`
  11. `RetryOutboundJob`
  12. `TriggerPrefetch`
  13. `QueryMwl`
  14. `FlushSpool`
- **Server-Streaming RPC**:
  15. `WatchAssembledStudies` → `stream AssembledStudyEvent` (zero-PHI SHA-256 hashed UIDs; accepts optional `since_assembled_at_micros` cursor for gap-free replay of buffered assemblies followed by deduplicated live streaming)

---

## 10. Automated Conformance Verification

- **Rust Automated Conformance Tests** (`tests/conformance_test.rs`, run via `cargo test --locked --test conformance_test`):
  - Asserts every compiled UID constant in `tomo::dimse` matches this document verbatim.
  - Validates PS3.10 headers, UID syntax, File Meta ↔ Dataset consistency, Type 1/2 attributes, and referential integrity for CT, MR, SEG, SR (TID 1500), GSPS, and SC.
  - Verifies UPS-RS (`AIW-I`) state transitions and `409 Conflict` error handling.
  - Verifies PS3.15 de-identification profiles and `PeerEgressPolicy` transformations.
  - Verifies `ISO_IR 192` UTF-8 round-trip over DIMSE `C-STORE`, `C-FIND`, and WADO-RS metadata.
- **Cross-Vendor Conformance Script** (`scripts/conformance.sh`, run in the `conformance` CI job):
  1. `buf lint proto`
  2. DCMTK DIMSE interoperability (`echoscu`, `storescu` across 4 transfer syntaxes, `findscu` Study/Patient Root, `getscu`, 2-hop `movescu` + `storescp`, `--dimse-strict-ae` rejection)
  3. DCMTK `wlmscpfs` Modality Worklist (`IHE RAD SWF.b`)
  4. BCP 195 TLS / mTLS DIMSE verification with `openssl` and `echoscu +tls`
  5. David Clunie's `dciodvfy` (`dicom3tools`) + `dcmftest` validation across CT, MR, SEG, SR, GSPS, SC, and PS3.15 de-identified outputs
  6. Live Orthanc cross-PACS interoperability (`C-STORE`, `STOW-RS`, peer probes, and cross-vendor `C-MOVE` prior prefetch)
