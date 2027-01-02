use serde_json::{json, Map, Value};

fn bearer_security() -> Value {
    json!([{ "bearerAuth": [] }])
}

fn op(summary: &str, role: &str, tags: &[&str], extra: Option<Value>) -> Value {
    let mut obj = json!({
        "summary": summary,
        "tags": tags,
        "security": bearer_security(),
        "x-required-role": role,
        "responses": {
            "200": { "description": "Success" },
            "401": { "description": "Unauthorized (missing or invalid Bearer token)" },
            "403": { "description": "Forbidden (insufficient RBAC role)" }
        }
    });
    if let (Some(base), Some(Value::Object(add))) = (obj.as_object_mut(), extra) {
        for (k, v) in add {
            base.insert(k, v);
        }
    }
    obj
}

fn add_path(paths: &mut Map<String, Value>, path: &str, spec: Value) {
    paths.insert(path.to_string(), spec);
}

/// Builds an OpenAPI 3.1.0 specification describing all active `tomo` HTTP and DICOMweb routes.
pub fn build_openapi_spec() -> Value {
    let version = env!("CARGO_PKG_VERSION");
    let mut paths = Map::new();

    add_path(
        &mut paths,
        "/healthz",
        json!({
            "get": {
                "summary": "Liveness probe",
                "tags": ["Operations"],
                "x-required-role": "public",
                "responses": {
                    "200": { "description": "Server alive" }
                }
            }
        }),
    );
    add_path(
        &mut paths,
        "/readyz",
        json!({
            "get": {
                "summary": "Readiness probe checking Lance dataset access and spool backpressure",
                "tags": ["Operations"],
                "x-required-role": "public",
                "responses": {
                    "200": { "description": "Server ready to serve traffic" },
                    "503": { "description": "Store unavailable or spool backpressure saturated" }
                }
            }
        }),
    );
    add_path(
        &mut paths,
        "/metrics",
        json!({ "get": op("Prometheus / OpenMetrics telemetry exposition", "read", &["Operations"], None) }),
    );
    add_path(
        &mut paths,
        "/api/openapi.json",
        json!({ "get": op("OpenAPI 3.1.0 API specification", "read", &["Operations"], None) }),
    );
    add_path(
        &mut paths,
        "/api/docs",
        json!({
            "get": {
                "summary": "Interactive self-contained OpenAPI 3.1 API explorer UI",
                "tags": ["Operations"],
                "x-required-role": "public",
                "responses": {
                    "200": { "description": "Self-contained interactive HTML API documentation explorer" }
                }
            }
        }),
    );
    add_path(
        &mut paths,
        "/api/stats",
        json!({ "get": op("Store telemetry, Lance v2.2 stats, RBAC role, and DIMSE config", "read", &["Operations"], None) }),
    );
    add_path(
        &mut paths,
        "/api/gateway/status",
        json!({ "get": op("Inspect live DIMSE/TLS listener posture, WAL study spooler backpressure, recent zero-PHI assemblies, and configured DIMSE/STOW-RS peers", "read", &["Gateway"], None) }),
    );
    add_path(
        &mut paths,
        "/api/gateway/peers",
        json!({
            "post": op(
                "Register or update a durable runtime DIMSE or STOW-RS gateway peer",
                "admin",
                &["Gateway"],
                Some(json!({
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["ae_title", "endpoint"],
                                    "properties": {
                                        "ae_title": { "type": "string" },
                                        "endpoint": { "type": "string", "description": "host:port, tls://host:port[?sni=host], stow://..., or stows://..." }
                                    }
                                }
                            }
                        }
                    }
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/gateway/peers/{ae}",
        json!({
            "delete": op(
                "Remove a durable runtime gateway peer (static CLI/env peers return 409 Conflict)",
                "admin",
                &["Gateway"],
                Some(json!({
                    "parameters": [
                        { "name": "ae", "in": "path", "required": true, "schema": { "type": "string" } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/gateway/peers/{ae}/test",
        json!({
            "post": op(
                "Run live DIMSE C-ECHO or STOW-RS connectivity probe against a configured gateway peer",
                "admin",
                &["Gateway"],
                Some(json!({
                    "parameters": [
                        { "name": "ae", "in": "path", "required": true, "schema": { "type": "string" } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/gateway/peers/{ae}/policy",
        json!({
            "get": op(
                "Inspect the per-peer outbound egress tag-coercion and transfer-syntax transcoding policy",
                "read",
                &["Gateway"],
                Some(json!({
                    "parameters": [
                        { "name": "ae", "in": "path", "required": true, "schema": { "type": "string" } }
                    ]
                })),
            ),
            "put": op(
                "Create or replace the durable per-peer outbound egress policy",
                "admin",
                &["Gateway"],
                Some(json!({
                    "parameters": [
                        { "name": "ae", "in": "path", "required": true, "schema": { "type": "string" } }
                    ],
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "properties": {
                                        "target_transfer_syntax": { "type": "string", "description": "Explicit VR LE, Implicit VR LE, Deflated Explicit VR LE, or RLE Lossless UID" },
                                        "tag_overrides": { "type": "object", "additionalProperties": { "type": "string" } },
                                        "strip_tags": { "type": "array", "items": { "type": "string" } },
                                        "strip_private_tags": { "type": "boolean" }
                                    }
                                }
                            }
                        }
                    }
                })),
            ),
            "delete": op(
                "Remove the per-peer outbound egress policy",
                "admin",
                &["Gateway"],
                Some(json!({
                    "parameters": [
                        { "name": "ae", "in": "path", "required": true, "schema": { "type": "string" } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/gateway/mwl/query",
        json!({
            "post": op(
                "Query a configured DIMSE peer using Modality Worklist (MWL 1.2.840.10008.5.1.4.31) C-FIND",
                "read",
                &["Gateway"],
                Some(json!({
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["source_ae"],
                                    "properties": {
                                        "source_ae": { "type": "string" },
                                        "scheduled_station_ae": { "type": "string" },
                                        "modality": { "type": "string" },
                                        "scheduled_date": { "type": "string", "description": "YYYYMMDD or DICOM date range" },
                                        "accession_number": { "type": "string" },
                                        "patient_id": { "type": "string" },
                                        "study_instance_uid": { "type": "string" },
                                        "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                                    }
                                }
                            }
                        }
                    }
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/gateway/spool/flush",
        json!({
            "post": op(
                "Force-flush all or one inflight WAL study spooler batch by zero-PHI SHA-256 hash",
                "admin",
                &["Gateway"],
                Some(json!({
                    "requestBody": {
                        "required": false,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "properties": {
                                        "study_uid_hash": { "type": "string", "description": "Optional 64-char hex SHA-256 study digest to flush a single inflight study" }
                                    }
                                }
                            }
                        }
                    }
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/gateway/calling-aes",
        json!({
            "put": op(
                "Replace the durable runtime Calling AE allowlist without restarting the DIMSE SCP",
                "admin",
                &["Gateway"],
                Some(json!({
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["calling_aes"],
                                    "properties": {
                                        "calling_aes": { "type": "array", "items": { "type": "string" } }
                                    }
                                }
                            }
                        }
                    }
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/gateway/outbound",
        json!({
            "post": op(
                "Enqueue a study or series for durable WAL-backed outbound STOW-RS or DIMSE C-STORE delivery",
                "annotate",
                &["Gateway"],
                Some(json!({
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["study_uid"],
                                    "properties": {
                                        "study_uid": { "type": "string", "description": "Raw StudyInstanceUID or 64-char hex SHA-256 study digest" },
                                        "series_uid": { "type": "string" },
                                        "destination_ae": { "type": "string" },
                                        "destination_url": { "type": "string" },
                                        "bearer_token": { "type": "string", "description": "Ephemeral in-memory token; never persisted to disk" },
                                        "idempotency_key": { "type": "string" }
                                    }
                                }
                            }
                        }
                    }
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/gateway/outbound/status",
        json!({ "get": op("Inspect durable WAL outbound writeback queue counts and recent zero-PHI jobs", "read", &["Gateway"], None) }),
    );
    add_path(
        &mut paths,
        "/api/gateway/outbound/{id}/retry",
        json!({
            "post": op(
                "Re-queue a dead-lettered outbound writeback job back to pending for immediate retry",
                "admin",
                &["Gateway"],
                Some(json!({
                    "parameters": [
                        { "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/audit",
        json!({
            "get": op(
                "Tail and verify SHA-256 hash-chained NDJSON security audit log",
                "admin",
                &["Security"],
                Some(json!({
                    "parameters": [
                        { "name": "limit", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 500 } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/deid/preview",
        json!({
            "post": op(
                "Dry-run preview PS3.15 de-identification diff over DICOM+JSON or a stored series",
                "admin",
                &["Security"],
                None,
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/webhooks",
        json!({
            "get": op("List configured pipeline webhook targets and recent delivery attempts", "admin", &["Webhooks"], None),
            "post": op("Register an HTTP/HTTPS HMAC-SHA256 webhook target for lifecycle events", "admin", &["Webhooks"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/webhooks/{id}",
        json!({
            "delete": op("Remove a registered webhook target", "admin", &["Webhooks"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/webhooks/{id}/test",
        json!({
            "post": op("Send a synchronous HMAC-signed webhook.test ping and record delivery status", "admin", &["Webhooks"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/events",
        json!({
            "get": op(
                "Stream live server-sent events (SSE) for ingests, tags, SR/SEG creation, jobs, and worklist updates",
                "read",
                &["Operations"],
                Some(json!({
                    "parameters": [
                        { "name": "topics", "in": "query", "required": false, "schema": { "type": "string" } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/datasets/versions",
        json!({ "get": op("List committed Lance dataset snapshot versions for time-travel", "read", &["Lakehouse"], None) }),
    );
    add_path(
        &mut paths,
        "/api/export/series",
        json!({ "get": op("Export filtered dicom_series cohort metadata (CSV, NDJSON, JSON, Parquet, Arrow IPC)", "read", &["Lakehouse"], None) }),
    );
    add_path(
        &mut paths,
        "/api/export/frames",
        json!({ "get": op("Export filtered dicom_frames cohort metadata (CSV, NDJSON, JSON, Parquet, Arrow IPC)", "read", &["Lakehouse"], None) }),
    );
    add_path(
        &mut paths,
        "/api/cache/invalidate",
        json!({ "post": op("Hot-reload cached Lance dataset handles after external mutations", "admin", &["Operations"], None) }),
    );
    add_path(
        &mut paths,
        "/api/search",
        json!({
            "get": op("Hybrid BM25 + 768-d vector study search with facet, tag, and acquisition filters (manufacturer, institution, protocol, kernel, max_slice_thickness_mm, max_ctdi_vol)", "read", &["Search"], None),
            "post": op("Hybrid BM25 + 768-d vector study search (JSON body) with facet, tag, and acquisition filters", "read", &["Search"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/search/by-image",
        json!({ "post": op("Image-to-archive visual similarity search (PNG, JPEG, WebP, DICOM)", "read", &["Search"], None) }),
    );
    add_path(
        &mut paths,
        "/api/sql",
        json!({
            "post": op(
                "Execute bounded read-only Apache DataFusion SQL over dicom_series and dicom_frames (JSON or CSV)",
                "read",
                &["Lakehouse"],
                Some(json!({
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["sql"],
                                    "properties": {
                                        "sql": { "type": "string" },
                                        "max_rows": { "type": "integer", "minimum": 1, "maximum": 5000 },
                                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000 },
                                        "series_version": { "type": "integer", "minimum": 1 },
                                        "frames_version": { "type": "integer", "minimum": 1 },
                                        "format": { "type": "string", "enum": ["json", "csv"] }
                                    }
                                }
                            }
                        }
                    }
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/sql/saved",
        json!({
            "get": op("List durable server-side saved read-only SQL queries", "read", &["Lakehouse"], None),
            "post": op("Save a validated read-only SQL query to durable disk storage", "annotate", &["Lakehouse"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/sql/saved/{id}",
        json!({
            "delete": op("Delete a durable saved SQL query", "admin", &["Lakehouse"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/tags/bulk",
        json!({ "post": op("Bulk add/remove persistent cohort tags across matching series", "annotate", &["Cohorts"], None) }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}",
        json!({ "delete": op("Delete all series and frames for a study across Lance datasets", "admin", &["Studies"], None) }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}",
        json!({ "delete": op("Soft-delete a single DICOM series and its frames from Lance", "admin", &["Studies"], None) }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/archive.zip",
        json!({
            "get": op(
                "Download verified PKZIP archive of study Part-10 DICOM files + manifest.json (supports ?deidentify=true PS3.15 de-identification)",
                "read",
                &["Studies"],
                Some(json!({
                    "parameters": [
                        { "name": "deidentify", "in": "query", "required": false, "schema": { "type": "boolean" } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/archive.zip",
        json!({
            "get": op(
                "Download verified PKZIP archive of a single series Part-10 DICOM files + manifest.json (supports ?deidentify=true PS3.15 de-identification)",
                "read",
                &["Studies"],
                Some(json!({
                    "parameters": [
                        { "name": "deidentify", "in": "query", "required": false, "schema": { "type": "boolean" } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/route",
        json!({
            "post": op(
                "Forward study or series instances to a configured DIMSE MoveDestination via C-STORE",
                "annotate",
                &["DIMSE"],
                Some(json!({
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "required": ["destination_ae"],
                                    "properties": {
                                        "destination_ae": { "type": "string" },
                                        "series_uid": { "type": "string" }
                                    }
                                }
                            }
                        }
                    }
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/sql/saved",
        json!({
            "get": op("List durable server-side saved read-only SQL queries", "read", &["Lakehouse"], None),
            "post": op("Save a validated read-only SQL query to durable disk storage", "annotate", &["Lakehouse"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/sql/saved/{id}",
        json!({
            "delete": op("Delete a durable saved SQL query", "admin", &["Lakehouse"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/frames-manifest",
        json!({ "get": op("Fetch zero-blob per-frame geometry and metadata manifest for viewer setup", "read", &["Studies"], None) }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/segmentations",
        json!({ "get": op("List paired DICOM SEG metadata and frame mappings for a series", "read", &["Studies"], None) }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/presentation-states",
        json!({
            "get": op("List paired DICOM GSPS (PR) softcopy presentation states for a series", "read", &["Studies"], None),
            "post": op("Create and ingest a DICOM GSPS (PR) Part-10 presentation state (W/L, LUT invert, rotation, flip, text annotations)", "annotate", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/rtstructs",
        json!({
            "get": op("List paired DICOM RT Structure Sets (RTSTRUCT) and 3D ROI contours for a series", "read", &["Studies"], None),
            "post": op("Create and ingest a DICOM RT Structure Set (RTSTRUCT) Part-10 object with 3D ROI contours", "annotate", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/documents",
        json!({
            "get": op("List DICOM Encapsulated PDF (DOC) documents associated with a study", "read", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/key-objects",
        json!({
            "get": op("List DICOM Key Object Selection (KOS / KO) documents for a study", "read", &["Studies"], None),
            "post": op("Create and ingest a DICOM Key Object Selection (KOS) Part-10 document with CID 7010 title code", "annotate", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/key-objects/{series}/{sop}/dicom",
        json!({
            "get": op("Download a DICOM Key Object Selection (KOS) document as Part-10 application/dicom", "read", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/documents/pdf",
        json!({
            "post": op("Wrap a raw application/pdf payload into a DICOM Encapsulated PDF Part-10 object and ingest into Lance Blob V2", "annotate", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/instances/{sop}/pdf",
        json!({
            "get": op("Stream raw PDF bytes from a stored DICOM Encapsulated PDF instance", "read", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/wsi/pyramid",
        json!({
            "get": op("Return multi-resolution pyramid metadata for a DICOM Whole-Slide Imaging (SM) series", "read", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/wsi/tiles/{level}/{col}/{row}",
        json!({
            "get": op("Render and stream a single WSI pyramid tile (JPEG/PNG) via O(1) Lance Blob V2 lookup", "read", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/secondary-capture",
        json!({
            "post": op("Render and ingest a DICOM Secondary Capture (SC) Part-10 RGB image with optional burned-in overlays", "annotate", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/prefetch",
        json!({
            "post": op("Query a configured peer PACS via DIMSE C-FIND and prefetch matching prior studies via C-MOVE into local Lance storage", "annotate", &["Studies"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/nifti",
        json!({
            "get": op(
                "Export an imaging series as a NIfTI-1 (.nii.gz or .nii) 3D volume with LPS-to-RAS affine header",
                "read",
                &["AI Interop"],
                Some(json!({
                    "parameters": [
                        { "name": "gzip", "in": "query", "required": false, "schema": { "type": "boolean" } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/segmentations/nifti",
        json!({
            "post": op(
                "Import a NIfTI-1 (.nii or .nii.gz) discrete label mask into a paired bit-packed DICOM SEG series",
                "annotate",
                &["AI Interop"],
                Some(json!({
                    "requestBody": {
                        "required": true,
                        "content": {
                            "multipart/form-data": { "schema": { "type": "object" } },
                            "application/octet-stream": { "schema": { "type": "string", "format": "binary" } }
                        }
                    }
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/sql/saved",
        json!({
            "get": op("List durable server-side saved read-only SQL queries", "read", &["Lakehouse"], None),
            "post": op("Save a validated read-only SQL query to durable disk storage", "annotate", &["Lakehouse"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/sql/saved/{id}",
        json!({
            "delete": op("Delete a durable saved SQL query", "admin", &["Lakehouse"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/inference/models",
        json!({
            "get": op(
                "List available built-in CPU and optional remote HTTP AI inference models",
                "read",
                &["AI Interop"],
                None,
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/inference",
        json!({
            "post": op(
                "Run AI inference on a series volume, optionally creating paired DICOM SEG + TID 1500 SR series and completing a linked UPS-RS workitem",
                "annotate",
                &["AI Interop"],
                Some(json!({
                    "requestBody": {
                        "required": false,
                        "content": {
                            "application/json": { "schema": { "type": "object" } }
                        }
                    }
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/sql/saved",
        json!({
            "get": op("List durable server-side saved read-only SQL queries", "read", &["Lakehouse"], None),
            "post": op("Save a validated read-only SQL query to durable disk storage", "annotate", &["Lakehouse"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/sql/saved/{id}",
        json!({
            "delete": op("Delete a durable saved SQL query", "admin", &["Lakehouse"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/measurements/sr",
        json!({ "post": op("Serialize viewer measurements into DICOM SR (TID 1500)", "annotate", &["Annotations"], None) }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/tags",
        json!({ "put": op("Replace persistent cohort_tags on a single series", "annotate", &["Cohorts"], None) }),
    );
    add_path(
        &mut paths,
        "/api/studies/{study}/series/{series}/instances/{sop}/frames/{frame}/similar",
        json!({ "get": op("768-d Cosine KNN similar slice search for a reference frame", "read", &["Search"], None) }),
    );
    add_path(
        &mut paths,
        "/api/series/{study}/{series}/thumbnail",
        json!({ "get": op("Fetch pre-rendered 128x128 series PNG thumbnail", "read", &["Studies"], None) }),
    );
    add_path(
        &mut paths,
        "/api/ingest/seed-phantoms",
        json!({ "post": op("Seed built-in 3D CT, Lung-RADS SR, RUL Nodule SEG, and Brain MRI phantoms", "admin", &["Ingest"], None) }),
    );
    add_path(
        &mut paths,
        "/api/ingest/upload",
        json!({ "post": op("Upload DICOM Part-10 files with optional PS3.15 de-identification", "admin", &["Ingest"], None) }),
    );
    add_path(
        &mut paths,
        "/api/ingest/directory",
        json!({ "post": op("Ingest DICOM files from a local server directory (loopback default)", "admin", &["Ingest"], None) }),
    );
    add_path(
        &mut paths,
        "/api/maintenance/compact",
        json!({ "post": op("Compact Lance fragments and prune obsolete versions/Blob V2 files", "admin", &["Maintenance"], None) }),
    );
    add_path(
        &mut paths,
        "/api/maintenance/reembed",
        json!({ "post": op("Recompute 768-d series/frame embeddings in-place via Lance schema evolution", "admin", &["Maintenance"], None) }),
    );
    add_path(
        &mut paths,
        "/api/maintenance/retention",
        json!({
            "post": op(
                "Evaluate or apply policy-driven study retention with dry-run preview and cohort tag protection",
                "admin",
                &["Maintenance"],
                Some(json!({
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "properties": {
                                        "older_than_date": { "type": "string" },
                                        "max_age_days": { "type": "integer", "minimum": 0 },
                                        "modality": { "type": "string" },
                                        "exclude_tags": { "type": "array", "items": { "type": "string" } },
                                        "dry_run": { "type": "boolean" },
                                        "compact_after": { "type": "boolean" },
                                        "retain_versions": { "type": "integer", "minimum": 1 }
                                    }
                                }
                            }
                        }
                    }
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/api/sql/saved",
        json!({
            "get": op("List durable server-side saved read-only SQL queries", "read", &["Lakehouse"], None),
            "post": op("Save a validated read-only SQL query to durable disk storage", "annotate", &["Lakehouse"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/sql/saved/{id}",
        json!({
            "delete": op("Delete a durable saved SQL query", "admin", &["Lakehouse"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/jobs",
        json!({ "get": op("List recent and active async maintenance jobs", "read", &["Maintenance"], None) }),
    );
    add_path(
        &mut paths,
        "/api/jobs/{id}",
        json!({ "get": op("Inspect async maintenance job progress and outcome", "read", &["Maintenance"], None) }),
    );
    add_path(
        &mut paths,
        "/api/jobs/{id}/cancel",
        json!({ "post": op("Request cooperative cancellation of a running async maintenance job", "admin", &["Maintenance"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies",
        json!({
            "get": op("PS3.18 QIDO-RS study query", "read", &["DICOMweb"], None),
            "post": op("PS3.18 STOW-RS DICOM Part-10 store request", "annotate", &["DICOMweb"], None)
        }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}",
        json!({
            "get": op("PS3.18 WADO-RS study Part-10 retrieve", "read", &["DICOMweb"], None),
            "post": op("PS3.18 study-scoped STOW-RS store (validates StudyInstanceUID; returns 200/202/409 with 00081199/00081198)", "annotate", &["DICOMweb"], None)
        }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/metadata",
        json!({ "get": op("PS3.18 WADO-RS study metadata JSON (zero pixel blob I/O)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/rendered",
        json!({ "get": op("PS3.18 WADO-RS server-side rendered study preview (PNG/JPEG)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/thumbnail",
        json!({ "get": op("PS3.18 WADO-RS study thumbnail preview (PNG/JPEG, default 128x128)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/series",
        json!({ "get": op("PS3.18 QIDO-RS cross-study series query", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series",
        json!({ "get": op("PS3.18 QIDO-RS study series query", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}",
        json!({ "get": op("PS3.18 WADO-RS series Part-10 retrieve", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/instances",
        json!({ "get": op("PS3.18 QIDO-RS cross-study instance query", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/instances",
        json!({ "get": op("PS3.18 QIDO-RS study instance query", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/instances",
        json!({ "get": op("PS3.18 QIDO-RS series instance query", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}",
        json!({ "get": op("PS3.18 WADO-RS single instance Part-10 retrieve", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}/metadata",
        json!({ "get": op("PS3.18 WADO-RS single instance metadata JSON (zero pixel blob I/O)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}/bulkdata/{tag}",
        json!({ "get": op("PS3.18 WADO-RS instance bulkdata retrieve (pixel data 7FE00010, EncapsulatedDocument 00420011, HTTP Range 206/416, ETag/304)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/metadata",
        json!({ "get": op("PS3.18 WADO-RS series metadata JSON (zero pixel blob I/O)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/rendered",
        json!({ "get": op("PS3.18 WADO-RS server-side rendered series preview (PNG/JPEG)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/thumbnail",
        json!({ "get": op("PS3.18 WADO-RS series thumbnail preview (PNG/JPEG, default 128x128)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}/rendered",
        json!({ "get": op("PS3.18 WADO-RS server-side rendered instance preview (PNG/JPEG)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}/thumbnail",
        json!({ "get": op("PS3.18 WADO-RS instance thumbnail preview (PNG/JPEG, default 128x128)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}",
        json!({ "get": op("PS3.18 WADO-RS streaming frame retrieve with Accept & Range support", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}/rendered",
        json!({ "get": op("PS3.18 WADO-RS server-side rendered frame preview (PNG/JPEG)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/series/{series}/instances/{sop}/frames/{frames}/thumbnail",
        json!({ "get": op("PS3.18 WADO-RS frame thumbnail preview (PNG/JPEG, default 128x128, multipart for multiple frames)", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/workitems",
        json!({
            "get": op("PS3.18 UPS-RS search workitems (application/dicom+json)", "read", &["UPS-RS Worklist"], None),
            "post": op("PS3.18 UPS-RS create workitem (application/dicom+json or JSON)", "annotate", &["UPS-RS Worklist"], None)
        }),
    );
    add_path(
        &mut paths,
        "/dicomweb/workitems/{uid}",
        json!({ "get": op("PS3.18 UPS-RS retrieve single workitem (application/dicom+json)", "read", &["UPS-RS Worklist"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/workitems/{uid}/state",
        json!({ "put": op("PS3.18 UPS-RS transition workitem state with TransactionUID (0008,1195)", "annotate", &["UPS-RS Worklist"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/workitems/{uid}/cancelrequest",
        json!({ "post": op("PS3.18 UPS-RS request cancellation of a workitem", "annotate", &["UPS-RS Worklist"], None) }),
    );
    add_path(
        &mut paths,
        "/api/gateway/mpps",
        json!({ "get": op("List Modality Performed Procedure Step (MPPS) records", "read", &["Gateway"], None) }),
    );
    add_path(
        &mut paths,
        "/api/workitems",
        json!({
            "get": op("List workstation AI & clinical UPS workitems", "read", &["UPS-RS Worklist"], None),
            "post": op("Create a workstation UPS workitem", "annotate", &["UPS-RS Worklist"], None)
        }),
    );
    add_path(
        &mut paths,
        "/api/workitems/{uid}",
        json!({ "delete": op("Delete a UPS workitem from the worklist", "admin", &["UPS-RS Worklist"], None) }),
    );
    add_path(
        &mut paths,
        "/api/workitems/{uid}/state",
        json!({ "put": op("Claim, complete, or cancel a UPS workitem", "annotate", &["UPS-RS Worklist"], None) }),
    );
    add_path(
        &mut paths,
        "/api/workitems/{uid}/cancel",
        json!({ "post": op("Cancel a SCHEDULED or request cancel on IN PROGRESS UPS workitem", "annotate", &["UPS-RS Worklist"], None) }),
    );
    add_path(
        &mut paths,
        "/fhir/metadata",
        json!({ "get": op("HL7 FHIR R4 CapabilityStatement for Patient, $everything, ImagingStudy, DiagnosticReport, DocumentReference & bidirectional Task bridge", "read", &["FHIR R4"], None) }),
    );
    add_path(
        &mut paths,
        "/fhir/Patient",
        json!({
            "get": op(
                "HL7 FHIR R4 search Patient resources aggregated from stored DICOM studies",
                "read",
                &["FHIR R4"],
                Some(json!({
                    "parameters": [
                        { "name": "identifier", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "name", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "gender", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "birthdate", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "_count", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 200 } },
                        { "name": "_offset", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 0 } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/fhir/Patient/{id}",
        json!({ "get": op("HL7 FHIR R4 read Patient resource by logical ID or DICOM PatientID", "read", &["FHIR R4"], None) }),
    );
    add_path(
        &mut paths,
        "/fhir/Patient/{id}/$everything",
        json!({
            "get": op(
                "HL7 FHIR R4 Patient/$everything operation returning Patient, ImagingStudy, DiagnosticReport, DocumentReference, and Task resources",
                "read",
                &["FHIR R4"],
                Some(json!({
                    "parameters": [
                        { "name": "start", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "end", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "_count", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 500 } },
                        { "name": "_offset", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 0 } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/fhir/ImagingStudy",
        json!({
            "get": op(
                "HL7 FHIR R4 search ImagingStudy resources mapped from Lance studies with WADO-RS Endpoint links",
                "read",
                &["FHIR R4"],
                Some(json!({
                    "parameters": [
                        { "name": "patient", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "modality", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "started", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "identifier", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "_count", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 200 } },
                        { "name": "_offset", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 0 } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/fhir/ImagingStudy/{id}",
        json!({ "get": op("HL7 FHIR R4 read ImagingStudy resource by StudyInstanceUID", "read", &["FHIR R4"], None) }),
    );
    add_path(
        &mut paths,
        "/fhir/DiagnosticReport",
        json!({
            "get": op(
                "HL7 FHIR R4 search DiagnosticReport resources mapped from DICOM Structured Reports (SR)",
                "read",
                &["FHIR R4"],
                Some(json!({
                    "parameters": [
                        { "name": "patient", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "imaging_study", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "study", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "date", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "_count", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 200 } },
                        { "name": "_offset", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 0 } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/fhir/DiagnosticReport/{id}",
        json!({ "get": op("HL7 FHIR R4 read DiagnosticReport resource by SR SeriesInstanceUID or StudyInstanceUID", "read", &["FHIR R4"], None) }),
    );
    add_path(
        &mut paths,
        "/fhir/DocumentReference",
        json!({
            "get": op(
                "HL7 FHIR R4 search DocumentReference resources mapped from DICOM Encapsulated PDF (DOC) and Key Object Selection (KO / IHE XDS-I.b) objects",
                "read",
                &["FHIR R4"],
                Some(json!({
                    "parameters": [
                        { "name": "patient", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "type", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "category", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "related", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "date", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "identifier", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "_count", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 200 } },
                        { "name": "_offset", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 0 } }
                    ]
                })),
            )
        }),
    );
    add_path(
        &mut paths,
        "/fhir/DocumentReference/{id}",
        json!({ "get": op("HL7 FHIR R4 read DocumentReference resource by SOPInstanceUID or SeriesInstanceUID", "read", &["FHIR R4"], None) }),
    );
    add_path(
        &mut paths,
        "/fhir/Task",
        json!({
            "get": op(
                "HL7 FHIR R4 search Task resources backed by UPS-RS worklist",
                "read",
                &["FHIR R4"],
                Some(json!({
                    "parameters": [
                        { "name": "status", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "priority", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "patient", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "focus", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "code", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "_count", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 200 } },
                        { "name": "_offset", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 0 } }
                    ]
                })),
            ),
            "post": op(
                "HL7 FHIR R4 create Task synchronized with a new UPS-RS workitem",
                "annotate",
                &["FHIR R4"],
                None,
            )
        }),
    );
    add_path(
        &mut paths,
        "/fhir/Task/{id}",
        json!({
            "get": op("HL7 FHIR R4 read Task resource by UPS Workitem UID", "read", &["FHIR R4"], None),
            "put": op("HL7 FHIR R4 update Task state/owner/output synchronized to UPS-RS", "annotate", &["FHIR R4"], None)
        }),
    );
    add_path(
        &mut paths,
        "/wado",
        json!({
            "get": op(
                "PS3.18 legacy WADO-URI instance retrieve (application/dicom with optional anonymize=yes, or image/jpeg & image/png rendered frames)",
                "read",
                &["DICOMweb"],
                Some(json!({
                    "parameters": [
                        { "name": "requestType", "in": "query", "required": true, "schema": { "type": "string", "enum": ["WADO"] } },
                        { "name": "studyUID", "in": "query", "required": true, "schema": { "type": "string" } },
                        { "name": "seriesUID", "in": "query", "required": true, "schema": { "type": "string" } },
                        { "name": "objectUID", "in": "query", "required": true, "schema": { "type": "string" } },
                        { "name": "contentType", "in": "query", "required": false, "schema": { "type": "string", "enum": ["application/dicom", "image/jpeg", "image/png"] } },
                        { "name": "transferSyntax", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "anonymize", "in": "query", "required": false, "schema": { "type": "string", "enum": ["yes", "no"] } },
                        { "name": "frameNumber", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1 } },
                        { "name": "windowCenter", "in": "query", "required": false, "schema": { "type": "number" } },
                        { "name": "windowWidth", "in": "query", "required": false, "schema": { "type": "number" } },
                        { "name": "rows", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 4096 } },
                        { "name": "columns", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 4096 } },
                        { "name": "imageQuality", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 100 } }
                    ]
                })),
            )
        }),
    );

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Tomo API",
            "version": version,
            "description": "Tomo — Open Medical Imaging Lakehouse: DICOM Part-10 ingestion, Lance v2.2 Blob V2 multimodal storage, Hybrid BM25 + 768-d Vector Search, DICOMweb (STOW-RS/QIDO-RS/WADO-RS), DIMSE routing, PS3.15 de-identified exports, RBAC, and tamper-evident audit logging.",
            "license": {
                "name": "Apache-2.0"
            }
        },
        "components": {
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "bearerFormat": "JWT / opaque token",
                    "description": "Scoped static Bearer token (API_TOKEN / API_TOKEN_READ / API_TOKEN_ANNOTATE / API_TOKEN_ADMIN) or OIDC/JWKS JWT Bearer token (OIDC_ISSUER)."
                }
            }
        },
        "paths": Value::Object(paths)
    })
}

/// Self-contained, CDN-free interactive HTML explorer for `GET /api/openapi.json` (Zero Browser Storage).
pub fn render_openapi_docs_html() -> &'static str {
    r###"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Tomo API Explorer (OpenAPI 3.1)</title>
  <style>
    :root {
      color-scheme: dark light;
      --bg: #0c121b;
      --surface: #131c29;
      --elevated: #1b2738;
      --border: #2a3950;
      --text: #eef3fa;
      --muted: #9eb0c7;
      --accent: #38bdf8;
      --get: #10b981;
      --post: #38bdf8;
      --put: #f59e0b;
      --del: #ef4444;
    }
    @media (prefers-color-scheme: light) {
      :root {
        --bg: #f5f7fb;
        --surface: #ffffff;
        --elevated: #edf2f8;
        --border: #cbd5e1;
        --text: #0f172a;
        --muted: #475569;
        --accent: #0284c7;
        --get: #059669;
        --post: #0284c7;
        --put: #d97706;
        --del: #dc2626;
      }
    }
    * { box-sizing: border-box; }
    body {
      margin: 0;
      font-family: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      background: var(--bg);
      color: var(--text);
      line-height: 1.5;
    }
    header {
      padding: 1.25rem 1.5rem;
      border-bottom: 1px solid var(--border);
      background: var(--surface);
      display: flex;
      flex-wrap: wrap;
      justify-content: space-between;
      align-items: center;
      gap: 1rem;
    }
    header h1 { margin: 0; font-size: 1.25rem; }
    header p { margin: 0.2rem 0 0; color: var(--muted); font-size: 0.9rem; }
    .controls {
      max-width: 1120px;
      margin: 1rem auto;
      padding: 0 1.5rem;
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(220px, 1fr));
      gap: 0.75rem;
      align-items: end;
    }
    label { display: block; font-size: 0.8rem; font-weight: 600; color: var(--muted); margin-bottom: 0.25rem; }
    input[type="text"], input[type="password"] {
      width: 100%;
      padding: 0.5rem 0.65rem;
      border: 1px solid var(--border);
      border-radius: 0.4rem;
      background: var(--surface);
      color: var(--text);
      font-size: 0.9rem;
    }
    button {
      padding: 0.5rem 0.85rem;
      border: 1px solid var(--border);
      border-radius: 0.4rem;
      background: var(--elevated);
      color: var(--text);
      cursor: pointer;
      font-weight: 600;
      font-size: 0.85rem;
    }
    button.primary {
      background: var(--accent);
      color: #06121e;
      border-color: transparent;
    }
    main { max-width: 1120px; margin: 0 auto 3rem; padding: 0 1.5rem; }
    .tag-bar { display: flex; flex-wrap: wrap; gap: 0.4rem; margin-bottom: 1rem; }
    .tag-pill.active { background: var(--accent); color: #06121e; border-color: transparent; }
    details.op-card {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 0.5rem;
      margin-bottom: 0.65rem;
      overflow: hidden;
    }
    details.op-card summary {
      list-style: none;
      cursor: pointer;
      padding: 0.65rem 0.9rem;
      display: flex;
      flex-wrap: wrap;
      align-items: center;
      gap: 0.65rem;
    }
    .method {
      display: inline-block;
      min-width: 4.1rem;
      text-align: center;
      padding: 0.15rem 0.45rem;
      border-radius: 0.3rem;
      font-size: 0.75rem;
      font-weight: 700;
      color: #06121e;
      text-transform: uppercase;
    }
    .m-get { background: var(--get); }
    .m-post { background: var(--post); }
    .m-put { background: var(--put); }
    .m-delete { background: var(--del); color: #ffffff; }
    .path { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 0.9rem; font-weight: 600; }
    .summary-txt { color: var(--muted); font-size: 0.85rem; flex: 1 1 240px; }
    .role-badge {
      font-size: 0.72rem;
      padding: 0.12rem 0.45rem;
      border-radius: 999px;
      border: 1px solid var(--border);
      background: var(--elevated);
      color: var(--text);
    }
    .op-body {
      padding: 0.85rem 0.95rem 1rem;
      border-top: 1px solid var(--border);
      background: var(--bg);
      display: flex;
      flex-direction: column;
      gap: 0.65rem;
    }
    .op-actions { display: flex; flex-wrap: wrap; gap: 0.5rem; align-items: center; }
    pre.resp {
      margin: 0;
      padding: 0.75rem;
      border-radius: 0.4rem;
      border: 1px solid var(--border);
      background: var(--surface);
      overflow: auto;
      max-height: 280px;
      font-size: 0.8rem;
    }
    .status-banner {
      padding: 0.6rem 0.85rem;
      border-radius: 0.4rem;
      border: 1px solid var(--border);
      background: var(--elevated);
      margin-bottom: 1rem;
      font-size: 0.88rem;
    }
  </style>
</head>
<body>
  <header>
    <div>
      <h1 id="api-title">Tomo OpenAPI 3.1 Explorer</h1>
      <p id="api-desc">Self-contained interactive API docs &middot; Zero external CDNs &middot; Zero browser storage</p>
    </div>
    <div style="display:flex;gap:0.5rem;flex-wrap:wrap">
      <a href="/" style="color:var(--accent);font-weight:600;text-decoration:none">Open Workstation UI</a>
      <a href="/api/openapi.json" style="color:var(--accent);font-weight:600;text-decoration:none">Raw openapi.json</a>
    </div>
  </header>

  <section class="controls" aria-label="Explorer Controls">
    <div>
      <label for="filter-input">Filter endpoints</label>
      <input id="filter-input" type="text" placeholder="Search path, summary, role, tag..." />
    </div>
    <div>
      <label for="bearer-input">Bearer Token (RAM-only)</label>
      <input id="bearer-input" type="password" autocomplete="off" placeholder="Optional API_TOKEN or OIDC JWT" />
    </div>
    <div>
      <button id="reload-btn" type="button" class="primary">Reload OpenAPI Spec</button>
    </div>
  </section>

  <main>
    <div id="status-banner" class="status-banner" role="status">Loading OpenAPI 3.1 specification...</div>
    <div id="tag-bar" class="tag-bar" role="group" aria-label="Filter by API tag"></div>
    <div id="ops-root"></div>
  </main>

  <script>
    const filterEl = document.getElementById('filter-input');
    const bearerEl = document.getElementById('bearer-input');
    const reloadBtn = document.getElementById('reload-btn');
    const statusEl = document.getElementById('status-banner');
    const tagBarEl = document.getElementById('tag-bar');
    const opsRootEl = document.getElementById('ops-root');
    const titleEl = document.getElementById('api-title');
    const descEl = document.getElementById('api-desc');

    let operations = [];
    let activeTag = 'ALL';

    function authHeaders() {
      const tok = bearerEl.value.trim();
      return tok ? { Authorization: 'Bearer ' + tok } : {};
    }

    function escHtml(raw) {
      return String(raw)
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;');
    }

    function buildCurl(op) {
      const url = window.location.origin + op.path;
      const tokFlag = bearerEl.value.trim() ? ' -H "Authorization: Bearer $API_TOKEN"' : '';
      return op.method === 'get'
        ? `curl -sS${tokFlag} "${url}"`
        : `curl -sS -X ${op.method.toUpperCase()}${tokFlag} "${url}"`;
    }

    function renderTags() {
      const tags = new Set(['ALL']);
      operations.forEach((o) => (o.tags || []).forEach((t) => tags.add(t)));
      tagBarEl.innerHTML = '';
      Array.from(tags).forEach((t) => {
        const b = document.createElement('button');
        b.type = 'button';
        b.className = 'tag-pill' + (activeTag === t ? ' active' : '');
        b.textContent = t;
        b.onclick = () => { activeTag = t; renderTags(); renderOps(); };
        tagBarEl.appendChild(b);
      });
    }

    function renderOps() {
      const q = filterEl.value.trim().toLowerCase();
      const filtered = operations.filter((o) => {
        if (activeTag !== 'ALL' && !(o.tags || []).includes(activeTag)) return false;
        if (!q) return true;
        return (
          o.path.toLowerCase().includes(q) ||
          o.method.includes(q) ||
          (o.summary || '').toLowerCase().includes(q) ||
          (o.role || '').toLowerCase().includes(q) ||
          (o.tags || []).some((t) => t.toLowerCase().includes(q))
        );
      });

      opsRootEl.innerHTML = '';
      filtered.forEach((op) => {
        const card = document.createElement('details');
        card.className = 'op-card';

        const summary = document.createElement('summary');
        summary.innerHTML = `
          <span class="method m-${escHtml(op.method)}">${escHtml(op.method)}</span>
          <span class="path">${escHtml(op.path)}</span>
          <span class="summary-txt">${escHtml(op.summary || '')}</span>
          <span class="role-badge">role: ${escHtml(op.role || 'read')}</span>
        `;
        card.appendChild(summary);

        const body = document.createElement('div');
        body.className = 'op-body';

        if (op.parameters && op.parameters.length > 0) {
          const pTxt = op.parameters.map((p) => `${p.name} (${p.in}${p.required ? ', required' : ''})`).join(', ');
          const pEl = document.createElement('div');
          pEl.style.fontSize = '0.84rem';
          pEl.innerHTML = `<strong>Parameters:</strong> ${escHtml(pTxt)}`;
          body.appendChild(pEl);
        }

        const reqRow = document.createElement('div');
        reqRow.className = 'op-actions';
        const urlInput = document.createElement('input');
        urlInput.type = 'text';
        urlInput.value = op.path;
        urlInput.style.flex = '1 1 260px';
        reqRow.appendChild(urlInput);

        const copyBtn = document.createElement('button');
        copyBtn.type = 'button';
        copyBtn.textContent = 'Copy curl';
        copyBtn.onclick = async () => {
          const cmd = buildCurl({ ...op, path: urlInput.value.trim() || op.path });
          if (navigator.clipboard) await navigator.clipboard.writeText(cmd);
          copyBtn.textContent = 'Copied';
          setTimeout(() => { copyBtn.textContent = 'Copy curl'; }, 1200);
        };
        reqRow.appendChild(copyBtn);

        const respPre = document.createElement('pre');
        respPre.className = 'resp';
        respPre.hidden = true;

        if (op.method === 'get') {
          const tryBtn = document.createElement('button');
          tryBtn.type = 'button';
          tryBtn.className = 'primary';
          tryBtn.textContent = 'Try GET';
          tryBtn.onclick = async () => {
            respPre.hidden = false;
            respPre.textContent = 'Executing GET request...';
            try {
              const target = urlInput.value.trim() || op.path;
              const r = await fetch(target, { headers: authHeaders() });
              const text = await r.text();
              let formatted = text;
              try { formatted = JSON.stringify(JSON.parse(text), null, 2); } catch {}
              respPre.textContent = `HTTP ${r.status} ${r.statusText}\n\n${formatted.slice(0, 8000)}`;
            } catch (err) {
              respPre.textContent = 'Request failed: ' + err;
            }
          };
          reqRow.appendChild(tryBtn);
        }

        body.appendChild(reqRow);
        body.appendChild(respPre);
        card.appendChild(body);
        opsRootEl.appendChild(card);
      });
    }

    async function loadSpec() {
      statusEl.textContent = 'Loading /api/openapi.json...';
      try {
        const r = await fetch('/api/openapi.json', { headers: authHeaders() });
        if (!r.ok) {
          statusEl.textContent = r.status === 401
            ? 'HTTP 401 Unauthorized: enter a Bearer token above and click Reload OpenAPI Spec.'
            : `Failed to fetch /api/openapi.json (HTTP ${r.status}).`;
          return;
        }
        const spec = await r.json();
        titleEl.textContent = `${spec.info?.title || 'Tomo API'} v${spec.info?.version || ''}`;
        descEl.textContent = spec.info?.description || descEl.textContent;
        operations = [];
        for (const [path, methods] of Object.entries(spec.paths || {})) {
          for (const [method, details] of Object.entries(methods || {})) {
            operations.push({
              path,
              method: method.toLowerCase(),
              summary: details.summary || '',
              tags: details.tags || ['General'],
              role: details['x-required-role'] || 'read',
              parameters: details.parameters || [],
            });
          }
        }
        statusEl.textContent = `Loaded OpenAPI ${spec.openapi || '3.1.0'} with ${operations.length} operations.`;
        renderTags();
        renderOps();
      } catch (err) {
        statusEl.textContent = 'Error loading /api/openapi.json: ' + err;
      }
    }

    filterEl.addEventListener('input', renderOps);
    reloadBtn.addEventListener('click', loadSpec);
    loadSpec();
  </script>
</body>
</html>
"###
}
