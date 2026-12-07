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

/// Builds an OpenAPI 3.1.0 specification describing all active `dicom-lance` HTTP and DICOMweb routes.
pub fn build_openapi_spec() -> Value {
    let version = env!("CARGO_PKG_VERSION");
    let mut paths = Map::new();

    add_path(
        &mut paths,
        "/healthz",
        json!({
            "get": {
                "summary": "Liveness and readiness probe",
                "tags": ["Operations"],
                "x-required-role": "public",
                "responses": {
                    "200": { "description": "Server healthy" }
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
        "/api/stats",
        json!({ "get": op("Store telemetry, Lance v2.2 stats, RBAC role, and DIMSE config", "read", &["Operations"], None) }),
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
        "/api/datasets/versions",
        json!({ "get": op("List committed Lance dataset snapshot versions for time-travel", "read", &["Lakehouse"], None) }),
    );
    add_path(
        &mut paths,
        "/api/export/series",
        json!({ "get": op("Export filtered dicom_series cohort metadata (CSV, NDJSON, JSON)", "read", &["Lakehouse"], None) }),
    );
    add_path(
        &mut paths,
        "/api/export/frames",
        json!({ "get": op("Export filtered dicom_frames cohort metadata (CSV, NDJSON, JSON)", "read", &["Lakehouse"], None) }),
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
            "get": op("Hybrid BM25 + 768-d vector study search with facet & tag filters", "read", &["Search"], None),
            "post": op("Hybrid BM25 + 768-d vector study search (JSON body)", "read", &["Search"], None)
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
        json!({ "get": op("PS3.18 WADO-RS study Part-10 retrieve", "read", &["DICOMweb"], None) }),
    );
    add_path(
        &mut paths,
        "/dicomweb/studies/{study}/metadata",
        json!({ "get": op("PS3.18 WADO-RS study metadata JSON (zero pixel blob I/O)", "read", &["DICOMweb"], None) }),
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
        json!({ "get": op("PS3.18 WADO-RS instance bulkdata retrieve (supports pixel data tag 7FE00010)", "read", &["DICOMweb"], None) }),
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
            "title": "Tomo (dicom-lance) API",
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
