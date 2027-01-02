use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{CONTENT_TYPE, LOCATION};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use axum::Json;
use bytes::Bytes;
use serde::Deserialize;

use crate::encapsulated_pdf::EncapsulatedPdfSummary;
use crate::fhir::{
    build_capability_statement, build_diagnostic_report, build_fhir_task, build_imaging_study,
    build_kos_document_reference, build_pdf_document_reference, build_searchset_bundle,
    fhir_operation_outcome, fhir_priority_to_ups, fhir_task_status_to_ups, match_fhir_date_param,
    parse_fhir_task_create, parse_fhir_task_update, FHIR_JSON_CONTENT_TYPE,
};
use crate::kos::KosSummary;
use crate::store::{DicomLanceStore, SeriesSummary, StudySummary};
use crate::ups::{
    parse_create_ups_payload, parse_ups_state_change_payload, workitem_to_dicom_json,
    ChangeUpsStateRequest, CreateUpsWorkitemRequest, UpsError, UpsFilter, UpsPriority, UpsState,
    UpsWorkitem,
};

use super::dicomweb::extract_request_origin;
use super::*;

#[derive(Debug, Deserialize, Default)]
pub(super) struct FhirImagingStudyQuery {
    patient: Option<String>,
    modality: Option<String>,
    started: Option<String>,
    identifier: Option<String>,
    _count: Option<usize>,
    _offset: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct FhirDiagnosticReportQuery {
    patient: Option<String>,
    imaging_study: Option<String>,
    study: Option<String>,
    date: Option<String>,
    _count: Option<usize>,
    _offset: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct FhirDocumentReferenceQuery {
    patient: Option<String>,
    #[serde(rename = "type")]
    doc_type: Option<String>,
    category: Option<String>,
    related: Option<String>,
    date: Option<String>,
    identifier: Option<String>,
    _count: Option<usize>,
    _offset: Option<usize>,
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct FhirTaskQuery {
    status: Option<String>,
    priority: Option<String>,
    patient: Option<String>,
    focus: Option<String>,
    code: Option<String>,
    _count: Option<usize>,
    _offset: Option<usize>,
}

fn is_fhir_diagnostic_report_series(ser: &SeriesSummary) -> bool {
    ser.modality.eq_ignore_ascii_case("SR")
        || (!ser.modality.eq_ignore_ascii_case("PR")
            && !ser.modality.eq_ignore_ascii_case("SEG")
            && !ser.modality.eq_ignore_ascii_case("RTSTRUCT")
            && !ser.modality.eq_ignore_ascii_case("DOC")
            && !ser.modality.eq_ignore_ascii_case("KO")
            && !ser.sr_text.trim().is_empty())
}

fn fhir_json_response(
    status: StatusCode,
    payload: serde_json::Value,
) -> Result<Response, ApiError> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, FHIR_JSON_CONTENT_TYPE)
        .body(Body::from(serde_json::to_vec(&payload).unwrap_or_default()))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

fn matches_fhir_patient_filter(patient_id: &str, patient_name: &str, filter: Option<&str>) -> bool {
    let Some(raw) = filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let clean = raw
        .strip_prefix("Patient/")
        .unwrap_or(raw)
        .to_ascii_lowercase();
    patient_id.to_ascii_lowercase().contains(&clean)
        || patient_name.to_ascii_lowercase().contains(&clean)
}

fn matches_fhir_identifier_filter(study: &StudySummary, filter: Option<&str>) -> bool {
    let Some(raw) = filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let clean = raw.split('|').next_back().unwrap_or(raw).trim();
    let stripped = clean.strip_prefix("urn:oid:").unwrap_or(clean);
    study.study_instance_uid == stripped
        || (!study.accession_number.is_empty()
            && study.accession_number.eq_ignore_ascii_case(stripped))
}

pub(super) async fn fhir_metadata(State(state): State<AppState>) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    fhir_json_response(
        StatusCode::OK,
        build_capability_statement(env!("CARGO_PKG_VERSION")),
    )
}

pub(super) async fn fhir_search_imaging_studies(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FhirImagingStudyQuery>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();
    let rows = state.store.query_series_rows(None, None, None).await?;
    let mut studies = DicomLanceStore::group_studies(rows);
    studies.sort_by(|a, b| a.study_instance_uid.cmp(&b.study_instance_uid));

    let mod_filter = query
        .modality
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split('|').next_back().unwrap_or(s).to_ascii_uppercase());

    let mut matched = Vec::new();
    for st in &studies {
        if !matches_fhir_patient_filter(&st.patient_id, &st.patient_name, query.patient.as_deref())
        {
            continue;
        }
        if !matches_fhir_identifier_filter(st, query.identifier.as_deref()) {
            continue;
        }
        if let Some(m) = mod_filter.as_deref() {
            if !st.modalities.iter().any(|sm| sm.eq_ignore_ascii_case(m)) {
                continue;
            }
        }
        if let Some(started) = query
            .started
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match match_fhir_date_param(&st.study_date, started) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(msg) => {
                    return fhir_json_response(
                        StatusCode::BAD_REQUEST,
                        fhir_operation_outcome("error", "invalid", &msg),
                    );
                }
            }
        }
        let full_url = if base_url.is_empty() {
            format!("/fhir/ImagingStudy/{}", st.study_instance_uid)
        } else {
            format!("{base_url}/fhir/ImagingStudy/{}", st.study_instance_uid)
        };
        matched.push((full_url, build_imaging_study(st, &base_url)));
    }

    let total = matched.len();
    let offset = query._offset.unwrap_or(0).min(total);
    let count = query._count.unwrap_or(50).clamp(1, 200);
    let paged = matched.into_iter().skip(offset).take(count).collect();
    fhir_json_response(StatusCode::OK, build_searchset_bundle(paged, total))
}

pub(super) async fn fhir_get_imaging_study(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();
    let rows = state.store.query_series_rows(Some(&id), None, None).await?;
    let studies = DicomLanceStore::group_studies(rows);
    let Some(study) = studies.into_iter().next() else {
        return fhir_json_response(
            StatusCode::NOT_FOUND,
            fhir_operation_outcome(
                "error",
                "not-found",
                &format!("ImagingStudy/{id} not found"),
            ),
        );
    };
    fhir_json_response(StatusCode::OK, build_imaging_study(&study, &base_url))
}

pub(super) async fn fhir_search_diagnostic_reports(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FhirDiagnosticReportQuery>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();
    let rows = state.store.query_series_rows(None, None, None).await?;
    let mut studies = DicomLanceStore::group_studies(rows);
    studies.sort_by(|a, b| a.study_instance_uid.cmp(&b.study_instance_uid));

    let study_filter = query
        .imaging_study
        .as_deref()
        .or(query.study.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_prefix("ImagingStudy/").unwrap_or(s));

    let mut matched = Vec::new();
    for st in &studies {
        if let Some(target_study) = study_filter {
            if st.study_instance_uid != target_study {
                continue;
            }
        }
        if !matches_fhir_patient_filter(&st.patient_id, &st.patient_name, query.patient.as_deref())
        {
            continue;
        }
        if let Some(date_param) = query
            .date
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match match_fhir_date_param(&st.study_date, date_param) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(msg) => {
                    return fhir_json_response(
                        StatusCode::BAD_REQUEST,
                        fhir_operation_outcome("error", "invalid", &msg),
                    );
                }
            }
        }
        for ser in &st.series {
            if is_fhir_diagnostic_report_series(ser) {
                let full_url = if base_url.is_empty() {
                    format!("/fhir/DiagnosticReport/{}", ser.series_instance_uid)
                } else {
                    format!(
                        "{base_url}/fhir/DiagnosticReport/{}",
                        ser.series_instance_uid
                    )
                };
                matched.push((full_url, build_diagnostic_report(st, ser)));
            }
        }
    }

    let total = matched.len();
    let offset = query._offset.unwrap_or(0).min(total);
    let count = query._count.unwrap_or(50).clamp(1, 200);
    let paged = matched.into_iter().skip(offset).take(count).collect();
    fhir_json_response(StatusCode::OK, build_searchset_bundle(paged, total))
}

pub(super) async fn fhir_get_diagnostic_report(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let rows = state.store.query_series_rows(None, None, None).await?;
    let studies = DicomLanceStore::group_studies(rows);

    for st in &studies {
        if let Some(sr) = st
            .series
            .iter()
            .find(|s| s.series_instance_uid == id && is_fhir_diagnostic_report_series(s))
        {
            return fhir_json_response(StatusCode::OK, build_diagnostic_report(st, sr));
        }
    }
    for st in &studies {
        if st.study_instance_uid == id {
            if let Some(sr) = st
                .series
                .iter()
                .find(|s| is_fhir_diagnostic_report_series(s))
            {
                return fhir_json_response(StatusCode::OK, build_diagnostic_report(st, sr));
            }
        }
    }

    fhir_json_response(
        StatusCode::NOT_FOUND,
        fhir_operation_outcome(
            "error",
            "not-found",
            &format!("DiagnosticReport/{id} not found"),
        ),
    )
}

enum StudyDocumentItem {
    Pdf(EncapsulatedPdfSummary),
    Kos(KosSummary),
}

impl StudyDocumentItem {
    fn sop_instance_uid(&self) -> &str {
        match self {
            Self::Pdf(p) => &p.sop_instance_uid,
            Self::Kos(k) => &k.kos_sop_instance_uid,
        }
    }

    fn series_instance_uid(&self) -> &str {
        match self {
            Self::Pdf(p) => &p.series_instance_uid,
            Self::Kos(k) => &k.kos_series_instance_uid,
        }
    }

    fn content_date<'a>(&'a self, study_date: &'a str) -> &'a str {
        let d = match self {
            Self::Pdf(p) => p.content_date.as_str(),
            Self::Kos(k) => k.content_date.as_str(),
        };
        if d.trim().is_empty() {
            study_date
        } else {
            d
        }
    }

    fn matches_category(&self, token: &str) -> bool {
        match self {
            Self::Pdf(_) => {
                token.eq_ignore_ascii_case("RAD")
                    || token.eq_ignore_ascii_case("DOC")
                    || token.eq_ignore_ascii_case("PDF")
            }
            Self::Kos(_) => token.eq_ignore_ascii_case("KO") || token.eq_ignore_ascii_case("KOS"),
        }
    }

    fn matches_doc_type(&self, token: &str) -> bool {
        let lower = token.to_ascii_lowercase();
        match self {
            Self::Pdf(p) => {
                lower == "18748-4"
                    || lower == "pdf"
                    || lower == "doc"
                    || p.document_title.to_ascii_lowercase().contains(&lower)
            }
            Self::Kos(k) => {
                lower == "ko"
                    || lower == "kos"
                    || k.title.code_value.eq_ignore_ascii_case(token)
                    || k.title.code_meaning.to_ascii_lowercase().contains(&lower)
            }
        }
    }

    fn to_fhir_resource(&self, study: &StudySummary, base_url: &str) -> serde_json::Value {
        match self {
            Self::Pdf(p) => build_pdf_document_reference(study, p, base_url),
            Self::Kos(k) => build_kos_document_reference(study, k, base_url),
        }
    }
}

fn collect_study_documents(study: &StudySummary) -> Vec<StudyDocumentItem> {
    let mut items = Vec::new();
    for ser in &study.series {
        if ser.modality.eq_ignore_ascii_case("DOC") {
            for part in ser.sr_text.split("\n---\n") {
                let trimmed = part.trim();
                if let Ok(pdf) = serde_json::from_str::<EncapsulatedPdfSummary>(trimmed) {
                    items.push(StudyDocumentItem::Pdf(pdf));
                }
            }
        } else if ser.modality.eq_ignore_ascii_case("KO") {
            for part in ser.sr_text.split("\n---\n") {
                let trimmed = part.trim();
                if let Ok(kos) = serde_json::from_str::<KosSummary>(trimmed) {
                    items.push(StudyDocumentItem::Kos(kos));
                }
            }
        }
    }
    items
}

fn token_value(raw: &str) -> &str {
    raw.split('|').next_back().unwrap_or(raw).trim()
}

pub(super) async fn fhir_search_document_references(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FhirDocumentReferenceQuery>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();
    let rows = state.store.query_series_rows(None, None, None).await?;
    let mut studies = DicomLanceStore::group_studies(rows);
    studies.sort_by(|a, b| a.study_instance_uid.cmp(&b.study_instance_uid));

    let related_filter = query
        .related
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_prefix("ImagingStudy/").unwrap_or(s));
    let category_filter = query
        .category
        .as_deref()
        .map(token_value)
        .filter(|s| !s.is_empty());
    let type_filter = query
        .doc_type
        .as_deref()
        .map(token_value)
        .filter(|s| !s.is_empty());
    let identifier_filter = query
        .identifier
        .as_deref()
        .map(token_value)
        .map(|s| s.strip_prefix("urn:oid:").unwrap_or(s))
        .filter(|s| !s.is_empty());

    let mut matched: Vec<(String, String, String, serde_json::Value)> = Vec::new();
    for st in &studies {
        if let Some(target_study) = related_filter {
            if st.study_instance_uid != target_study {
                continue;
            }
        }
        if !matches_fhir_patient_filter(&st.patient_id, &st.patient_name, query.patient.as_deref())
        {
            continue;
        }
        for item in collect_study_documents(st) {
            if let Some(cat) = category_filter {
                if !item.matches_category(cat) {
                    continue;
                }
            }
            if let Some(ty) = type_filter {
                if !item.matches_doc_type(ty) {
                    continue;
                }
            }
            if let Some(ident) = identifier_filter {
                if item.sop_instance_uid() != ident
                    && item.series_instance_uid() != ident
                    && st.study_instance_uid != ident
                {
                    continue;
                }
            }
            if let Some(date_param) = query
                .date
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match match_fhir_date_param(item.content_date(&st.study_date), date_param) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(msg) => {
                        return fhir_json_response(
                            StatusCode::BAD_REQUEST,
                            fhir_operation_outcome("error", "invalid", &msg),
                        );
                    }
                }
            }
            let id = item.sop_instance_uid().to_string();
            let full_url = if base_url.is_empty() {
                format!("/fhir/DocumentReference/{id}")
            } else {
                format!("{base_url}/fhir/DocumentReference/{id}")
            };
            let resource = item.to_fhir_resource(st, &base_url);
            matched.push((st.study_instance_uid.clone(), id, full_url, resource));
        }
    }

    matched.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let total = matched.len();
    let offset = query._offset.unwrap_or(0).min(total);
    let count = query._count.unwrap_or(50).clamp(1, 200);
    let paged = matched
        .into_iter()
        .skip(offset)
        .take(count)
        .map(|(_, _, full_url, resource)| (full_url, resource))
        .collect();
    fhir_json_response(StatusCode::OK, build_searchset_bundle(paged, total))
}

pub(super) async fn fhir_get_document_reference(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();
    let rows = state.store.query_series_rows(None, None, None).await?;
    let studies = DicomLanceStore::group_studies(rows);

    for st in &studies {
        if let Some(item) = collect_study_documents(st)
            .into_iter()
            .find(|doc| doc.sop_instance_uid() == id || doc.series_instance_uid() == id)
        {
            return fhir_json_response(StatusCode::OK, item.to_fhir_resource(st, &base_url));
        }
    }

    fhir_json_response(
        StatusCode::NOT_FOUND,
        fhir_operation_outcome(
            "error",
            "not-found",
            &format!("DocumentReference/{id} not found"),
        ),
    )
}

pub(super) async fn fhir_search_tasks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FhirTaskQuery>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();

    let status_filter = match query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match fhir_task_status_to_ups(raw) {
            Ok(st) => Some(st),
            Err(msg) => {
                return fhir_json_response(
                    StatusCode::BAD_REQUEST,
                    fhir_operation_outcome("error", "invalid", &msg),
                );
            }
        },
        None => None,
    };

    let priority_filter = match query
        .priority
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match fhir_priority_to_ups(raw) {
            Ok(pr) => Some(pr),
            Err(msg) => {
                return fhir_json_response(
                    StatusCode::BAD_REQUEST,
                    fhir_operation_outcome("error", "invalid", &msg),
                );
            }
        },
        None => None,
    };

    let focus_study = query
        .focus
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_prefix("ImagingStudy/").unwrap_or(s).to_string());
    let patient_filter = query
        .patient
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_prefix("Patient/").unwrap_or(s).to_string());
    let code_filter = query
        .code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split('|').next_back().unwrap_or(s).to_string());

    let filter = UpsFilter {
        state: status_filter,
        priority: priority_filter,
        worklist_label: code_filter,
        study_instance_uid: focus_study,
        patient_id: patient_filter,
        modality: None,
    };
    let items = state.worklist.list(&filter);
    let total = items.len();
    let offset = query._offset.unwrap_or(0).min(total);
    let count = query._count.unwrap_or(50).clamp(1, 200);

    let paged: Vec<(String, serde_json::Value)> = items
        .into_iter()
        .skip(offset)
        .take(count)
        .map(|item| {
            let full_url = if base_url.is_empty() {
                format!("/fhir/Task/{}", item.workitem_uid)
            } else {
                format!("{base_url}/fhir/Task/{}", item.workitem_uid)
            };
            let task = build_fhir_task(&item, &base_url);
            (full_url, task)
        })
        .collect();

    fhir_json_response(StatusCode::OK, build_searchset_bundle(paged, total))
}

pub(super) async fn fhir_create_task(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth_ext: Option<Extension<AuthContext>>,
    Json(payload): Json<serde_json::Value>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();

    let mut req = match parse_fhir_task_create(&payload) {
        Ok(r) => r,
        Err(msg) => {
            return fhir_json_response(
                StatusCode::BAD_REQUEST,
                fhir_operation_outcome("error", "invalid", &msg),
            );
        }
    };

    enrich_ups_request_from_store(&state, &mut req).await;
    let item = match state.worklist.create(req) {
        Ok(it) => it,
        Err(UpsError::BadRequest(msg)) => {
            return fhir_json_response(
                StatusCode::BAD_REQUEST,
                fhir_operation_outcome("error", "invalid", &msg),
            );
        }
        Err(UpsError::Conflict(msg)) => {
            return fhir_json_response(
                StatusCode::CONFLICT,
                fhir_operation_outcome("error", "conflict", &msg),
            );
        }
        Err(UpsError::NotFound(msg)) => {
            return fhir_json_response(
                StatusCode::NOT_FOUND,
                fhir_operation_outcome("error", "not-found", &msg),
            );
        }
    };

    record_ups_created_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &item);
    let task_json = build_fhir_task(&item, &base_url);
    let location = format!("/fhir/Task/{}", item.workitem_uid);
    Response::builder()
        .status(StatusCode::CREATED)
        .header(CONTENT_TYPE, FHIR_JSON_CONTENT_TYPE)
        .header(LOCATION, location)
        .body(Body::from(
            serde_json::to_vec(&task_json).unwrap_or_default(),
        ))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn fhir_get_task(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();
    let Some(item) = state.worklist.get(&id) else {
        return fhir_json_response(
            StatusCode::NOT_FOUND,
            fhir_operation_outcome("error", "not-found", &format!("Task/{id} not found")),
        );
    };
    fhir_json_response(StatusCode::OK, build_fhir_task(&item, &base_url))
}

pub(super) async fn fhir_update_task(
    State(state): State<AppState>,
    headers: HeaderMap,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(id): AxumPath<String>,
    Json(payload): Json<serde_json::Value>,
) -> Result<Response, ApiError> {
    state.metrics.record_fhir_request();
    let base_url = extract_request_origin(&headers).unwrap_or_default();

    let mut req = match parse_fhir_task_update(&payload) {
        Ok(r) => r,
        Err(msg) => {
            return fhir_json_response(
                StatusCode::BAD_REQUEST,
                fhir_operation_outcome("error", "invalid", &msg),
            );
        }
    };

    let Some(existing) = state.worklist.get(&id) else {
        return fhir_json_response(
            StatusCode::NOT_FOUND,
            fhir_operation_outcome("error", "not-found", &format!("Task/{id} not found")),
        );
    };

    if req.transaction_uid.is_none() && existing.state == UpsState::InProgress {
        req.transaction_uid = existing.transaction_uid.clone();
    }

    let updated = match state.worklist.change_state(&id, req, false) {
        Ok(it) => it,
        Err(UpsError::BadRequest(msg)) => {
            return fhir_json_response(
                StatusCode::BAD_REQUEST,
                fhir_operation_outcome("error", "invalid", &msg),
            );
        }
        Err(UpsError::Conflict(msg)) => {
            return fhir_json_response(
                StatusCode::CONFLICT,
                fhir_operation_outcome("error", "conflict", &msg),
            );
        }
        Err(UpsError::NotFound(msg)) => {
            return fhir_json_response(
                StatusCode::NOT_FOUND,
                fhir_operation_outcome("error", "not-found", &msg),
            );
        }
    };

    record_ups_updated_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &updated);
    fhir_json_response(StatusCode::OK, build_fhir_task(&updated, &base_url))
}

pub(super) async fn auto_enqueue_ups_after_ingest(state: &AppState, study_uids: &[String]) {
    if !state.worklist.auto_enqueue_enabled() || study_uids.is_empty() {
        return;
    }
    for study_uid in study_uids {
        if let Ok(rows) = state
            .store
            .query_series_rows(Some(study_uid), None, None)
            .await
        {
            let created = state.worklist.auto_enqueue_for_series_rows(&rows);
            for item in created {
                emit_domain_event(
                    state,
                    "workitem.created",
                    serde_json::json!({
                        "workitem_uid": item.workitem_uid,
                        "state": item.state,
                        "worklist_label": item.worklist_label,
                        "study_instance_uid": item.study_instance_uid,
                        "series_instance_uid": item.series_instance_uid,
                        "modality": item.modality,
                    }),
                );
            }
        }
    }
}

fn parse_ups_filter_pairs(
    pairs: &[(String, String)],
) -> Result<(UpsFilter, usize, usize), ApiError> {
    let mut filter = UpsFilter::default();
    let mut limit = 100usize;
    let mut offset = 0usize;
    for (k, v) in pairs {
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        match k.trim().to_ascii_lowercase().as_str() {
            "state" | "procedurestepstate" | "00741000" => {
                if !val.eq_ignore_ascii_case("ALL") {
                    filter.state = Some(UpsState::parse(val)?);
                }
            }
            "priority" | "scheduledproceduresteppriority" | "00741200" => {
                filter.priority = Some(UpsPriority::parse(val)?);
            }
            "worklist_label" | "worklistlabel" | "00741202" => {
                filter.worklist_label = Some(val.to_string());
            }
            "study" | "study_instance_uid" | "studyinstanceuid" | "0020000d" => {
                filter.study_instance_uid = Some(val.to_string());
            }
            "patient_id" | "patientid" | "00100020" => {
                filter.patient_id = Some(val.to_string());
            }
            "modality" | "00080060" => {
                filter.modality = Some(val.to_string());
            }
            "limit" => {
                limit = val.parse::<usize>().unwrap_or(100).clamp(1, 500);
            }
            "offset" => {
                offset = val.parse::<usize>().unwrap_or(0);
            }
            _ => {}
        }
    }
    Ok((filter, offset, limit))
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct UpsCreateQuery {
    workitem: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct UpsCancelRequest {
    #[serde(default)]
    reason: Option<String>,
    #[serde(rename = "00741238")]
    dicom_reason: Option<serde_json::Value>,
}

pub(super) async fn ups_search_workitems(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let (filter, offset, limit) = parse_ups_filter_pairs(&pairs)?;
    let items: Vec<serde_json::Value> = state
        .worklist
        .list(&filter)
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|w| workitem_to_dicom_json(&w))
        .collect();
    let status = if items.is_empty() {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::OK
    };
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(if items.is_empty() {
            Body::empty()
        } else {
            Body::from(serde_json::to_vec(&items).unwrap_or_default())
        })
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn ups_create_workitem(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Query(query): Query<UpsCreateQuery>,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, ApiError> {
    let mut req = parse_create_ups_payload(&body, query.workitem.as_deref())?;
    enrich_ups_request_from_store(&state, &mut req).await;
    let created = state.worklist.create(req)?;
    record_ups_created_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &created);
    let location = format!("/dicomweb/workitems/{}", created.workitem_uid);
    Response::builder()
        .status(StatusCode::CREATED)
        .header(CONTENT_TYPE, "application/dicom+json")
        .header("location", location)
        .body(Body::from(
            serde_json::to_vec(&workitem_to_dicom_json(&created)).unwrap_or_default(),
        ))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn ups_get_workitem(
    State(state): State<AppState>,
    AxumPath(uid): AxumPath<String>,
) -> Result<Response, ApiError> {
    let item = state
        .worklist
        .get(&uid)
        .ok_or_else(|| ApiError::NotFound(format!("UPS workitem not found: {uid}")))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(
            serde_json::to_vec(&workitem_to_dicom_json(&item)).unwrap_or_default(),
        ))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn ups_change_state_dicomweb(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(uid): AxumPath<String>,
    Json(body): Json<serde_json::Value>,
) -> Result<Response, ApiError> {
    let req = parse_ups_state_change_payload(&body)?;
    let updated = state.worklist.change_state(&uid, req, true)?;
    record_ups_updated_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &updated);
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/dicom+json")
        .body(Body::from(
            serde_json::to_vec(&workitem_to_dicom_json(&updated)).unwrap_or_default(),
        ))
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

pub(super) async fn ups_cancel_request(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(uid): AxumPath<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let reason = if !body.is_empty() {
        serde_json::from_slice::<UpsCancelRequest>(&body)
            .ok()
            .and_then(|parsed| {
                parsed.reason.or_else(|| {
                    parsed
                        .dicom_reason
                        .as_ref()
                        .and_then(|v| v.get("Value"))
                        .and_then(|arr| arr.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|first| first.as_str())
                        .map(str::to_string)
                })
            })
    } else {
        None
    };
    let (pending_ack, updated) = state.worklist.cancel_request(&uid, reason.as_deref())?;
    record_ups_updated_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &updated);
    let status = if pending_ack {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(updated)).into_response())
}

pub(super) async fn api_list_mpps(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<impl IntoResponse, ApiError> {
    let status_filter = match pairs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("status"))
        .map(|(_, v)| v.trim())
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(
            crate::ups::MppsStatus::parse(raw).map_err(|e| ApiError::BadRequest(e.to_string()))?,
        ),
        None => None,
    };
    let items = state.worklist.list_mpps(status_filter);
    Ok(Json(serde_json::json!({
        "count": items.len(),
        "items": items,
    })))
}

pub(super) async fn api_list_workitems(
    State(state): State<AppState>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<impl IntoResponse, ApiError> {
    let (filter, offset, limit) = parse_ups_filter_pairs(&pairs)?;
    let all = state.worklist.list(&filter);
    let total = all.len();
    let workitems: Vec<UpsWorkitem> = all.into_iter().skip(offset).take(limit).collect();
    Ok(Json(serde_json::json!({
        "workitems": workitems,
        "total": total,
        "open_count": state.worklist.open_count(),
        "auto_enqueue": state.worklist.auto_enqueue_enabled(),
        "auto_label": state.worklist.auto_label(),
    })))
}

pub(super) async fn api_create_workitem(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    Json(mut req): Json<CreateUpsWorkitemRequest>,
) -> Result<impl IntoResponse, ApiError> {
    enrich_ups_request_from_store(&state, &mut req).await;
    let created = state.worklist.create(req)?;
    record_ups_created_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &created);
    Ok((StatusCode::CREATED, Json(created)))
}

pub(super) async fn api_change_workitem_state(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(uid): AxumPath<String>,
    Json(req): Json<ChangeUpsStateRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let updated = state.worklist.change_state(&uid, req, false)?;
    record_ups_updated_audit_and_webhook(&state, auth_ext.as_ref().map(|Extension(c)| c), &updated);
    Ok(Json(updated))
}

pub(super) async fn api_delete_workitem(
    State(state): State<AppState>,
    auth_ext: Option<Extension<AuthContext>>,
    AxumPath(uid): AxumPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let removed = state.worklist.delete(&uid)?;
    state.audit.record(
        "workitem_deleted",
        "ok",
        auth_ext.as_ref().map(|Extension(c)| c),
        serde_json::json!({
            "workitem_uid": removed.workitem_uid,
            "study_instance_uid": removed.study_instance_uid,
        }),
    );
    Ok(Json(removed))
}

async fn enrich_ups_request_from_store(state: &AppState, req: &mut CreateUpsWorkitemRequest) {
    let Some(study_uid) = req.study_instance_uid.as_deref() else {
        return;
    };
    if let Ok(rows) = state
        .store
        .query_series_rows(Some(study_uid), None, None)
        .await
    {
        if let Some(first) = rows
            .iter()
            .find(|r| {
                req.series_instance_uid
                    .as_deref()
                    .is_none_or(|su| su == r.series_instance_uid)
            })
            .or_else(|| rows.first())
        {
            if req
                .patient_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                req.patient_id = Some(first.patient_id.clone());
            }
            if req
                .patient_name
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                req.patient_name = Some(first.patient_name.clone());
            }
            if req.modality.as_deref().is_none_or(|s| s.trim().is_empty()) {
                req.modality = Some(first.modality.clone());
            }
        }
    }
}

fn record_ups_created_audit_and_webhook(
    state: &AppState,
    auth: Option<&AuthContext>,
    item: &UpsWorkitem,
) {
    state.audit.record(
        "workitem_created",
        "ok",
        auth,
        serde_json::json!({
            "workitem_uid": item.workitem_uid,
            "state": item.state,
            "priority": item.priority,
            "study_instance_uid": item.study_instance_uid,
            "worklist_label": item.worklist_label,
        }),
    );
    emit_domain_event(
        state,
        "workitem.created",
        serde_json::json!({
            "workitem_uid": item.workitem_uid,
            "state": item.state,
            "priority": item.priority,
            "study_instance_uid": item.study_instance_uid,
            "series_instance_uid": item.series_instance_uid,
            "worklist_label": item.worklist_label,
        }),
    );
}

pub(super) fn record_ups_updated_audit_and_webhook(
    state: &AppState,
    auth: Option<&AuthContext>,
    item: &UpsWorkitem,
) {
    state.audit.record(
        "workitem_updated",
        "ok",
        auth,
        serde_json::json!({
            "workitem_uid": item.workitem_uid,
            "state": item.state,
            "transaction_uid": item.transaction_uid,
            "study_instance_uid": item.study_instance_uid,
        }),
    );
    emit_domain_event(
        state,
        "workitem.updated",
        serde_json::json!({
            "workitem_uid": item.workitem_uid,
            "state": item.state,
            "transaction_uid": item.transaction_uid,
            "study_instance_uid": item.study_instance_uid,
            "output_summary": item.output_summary,
        }),
    );
}
