use std::collections::BTreeSet;

use serde_json::json;

use crate::store::{InstanceSummary, SearchMode, SeriesSummary, StudySummary};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IncludeFields {
    pub all: bool,
    pub tags: BTreeSet<String>,
}

impl IncludeFields {
    pub fn includes(&self, tag: &str) -> bool {
        self.all || self.tags.contains(tag)
    }
}

#[derive(Debug, Clone, Default)]
pub struct QidoQuery {
    // Tomo search extensions
    pub q: Option<String>,
    pub mode: Option<SearchMode>,

    // Study attributes
    pub study_instance_uid: Option<String>,
    pub patient_id: Option<String>,
    pub patient_name: Option<String>,
    pub accession_number: Option<String>,
    pub study_date: Option<String>,
    pub study_description: Option<String>,
    pub modalities_in_study: Option<String>,

    // Series attributes
    pub series_instance_uid: Option<String>,
    pub modality: Option<String>,
    pub series_number: Option<i32>,
    pub series_description: Option<String>,
    pub body_part_examined: Option<String>,

    // Instance attributes
    pub sop_instance_uid: Option<String>,
    pub sop_class_uid: Option<String>,
    pub instance_number: Option<i32>,

    // Query control modifiers
    pub limit: usize,
    pub offset: usize,
    pub fuzzy_matching: bool,
    pub include_fields: IncludeFields,
}

fn canonical_tag_for_param(raw_key: &str) -> Option<&'static str> {
    match raw_key.trim().to_ascii_lowercase().as_str() {
        "0020000d" | "studyinstanceuid" => Some("0020000D"),
        "00100020" | "patientid" | "patient_id" => Some("00100020"),
        "00100010" | "patientname" => Some("00100010"),
        "00080050" | "accessionnumber" => Some("00080050"),
        "00080020" | "studydate" => Some("00080020"),
        "00081030" | "studydescription" => Some("00081030"),
        "00080061" | "modalitiesinstudy" => Some("00080061"),
        "0020000e" | "seriesinstanceuid" => Some("0020000E"),
        "00080060" | "modality" => Some("00080060"),
        "00200011" | "seriesnumber" => Some("00200011"),
        "0008103e" | "seriesdescription" => Some("0008103E"),
        "00180015" | "bodypartexamined" => Some("00180015"),
        "00080018" | "sopinstanceuid" => Some("00080018"),
        "00080016" | "sopclassuid" => Some("00080016"),
        "00200013" | "instancenumber" => Some("00200013"),
        _ => None,
    }
}

fn parse_bool_flag(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes"
    )
}

impl QidoQuery {
    pub fn from_pairs(pairs: Vec<(String, String)>) -> Result<Self, String> {
        let mut q = Self {
            limit: 100,
            offset: 0,
            ..Default::default()
        };

        for (raw_k, raw_v) in pairs {
            let key_lower = raw_k.trim().to_ascii_lowercase();
            let val = raw_v.trim().to_string();
            if val.is_empty() {
                continue;
            }
            match key_lower.as_str() {
                "q" => q.q = Some(val),
                "mode" => match val.to_ascii_lowercase().as_str() {
                    "hybrid" => q.mode = Some(SearchMode::Hybrid),
                    "bm25" => q.mode = Some(SearchMode::Bm25),
                    "vector" => q.mode = Some(SearchMode::Vector),
                    other => return Err(format!("invalid search mode: {other}")),
                },
                "limit" => {
                    let parsed = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid limit: {val}"))?;
                    q.limit = parsed.clamp(1, 1000);
                }
                "offset" => {
                    q.offset = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid offset: {val}"))?;
                }
                "fuzzymatching" | "fuzzy" => {
                    q.fuzzy_matching = parse_bool_flag(&val);
                }
                "includefield" => {
                    for seg in val.split(',') {
                        let s = seg.trim();
                        if s.eq_ignore_ascii_case("all") {
                            q.include_fields.all = true;
                        } else if let Some(tag) = canonical_tag_for_param(s) {
                            q.include_fields.tags.insert(tag.to_string());
                        } else if s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                            q.include_fields.tags.insert(s.to_ascii_uppercase());
                        }
                    }
                }
                "0020000d" | "studyinstanceuid" => q.study_instance_uid = Some(val),
                "00100020" | "patientid" | "patient_id" => q.patient_id = Some(val),
                "00100010" | "patientname" => q.patient_name = Some(val),
                "00080050" | "accessionnumber" => q.accession_number = Some(val),
                "00080020" | "studydate" => q.study_date = Some(val),
                "00081030" | "studydescription" => q.study_description = Some(val),
                "00080061" | "modalitiesinstudy" => q.modalities_in_study = Some(val),
                "00080060" | "modality" => q.modality = Some(val),
                "0020000e" | "seriesinstanceuid" => q.series_instance_uid = Some(val),
                "00200011" | "seriesnumber" => {
                    let parsed = val
                        .parse::<i32>()
                        .map_err(|_| format!("invalid SeriesNumber: {val}"))?;
                    q.series_number = Some(parsed);
                }
                "0008103e" | "seriesdescription" => q.series_description = Some(val),
                "00180015" | "bodypartexamined" => q.body_part_examined = Some(val),
                "00080018" | "sopinstanceuid" => q.sop_instance_uid = Some(val),
                "00080016" | "sopclassuid" => q.sop_class_uid = Some(val),
                "00200013" | "instancenumber" => {
                    let parsed = val
                        .parse::<i32>()
                        .map_err(|_| format!("invalid InstanceNumber: {val}"))?;
                    q.instance_number = Some(parsed);
                }
                _ => {}
            }
        }
        Ok(q)
    }

    pub fn single_exact_uid(raw: Option<&str>) -> Option<&str> {
        let s = raw?.trim();
        if s.is_empty() || s.contains('\\') || s.contains('*') || s.contains('?') {
            None
        } else {
            Some(s)
        }
    }

    pub fn exact_modality_filter(&self) -> Option<&str> {
        let m = self
            .modality
            .as_deref()
            .or(self.modalities_in_study.as_deref())?
            .trim();
        if m.is_empty()
            || m.eq_ignore_ascii_case("ALL")
            || m.contains('*')
            || m.contains('?')
            || m.contains('\\')
        {
            None
        } else {
            Some(m)
        }
    }
}

/// Iterative linear-time DICOM wildcard (`*` / `?`) + optional fuzzy substring matcher.
pub fn match_dicom_wildcard(
    pattern: &str,
    value: &str,
    case_insensitive: bool,
    fuzzy: bool,
) -> bool {
    let pat_norm = if case_insensitive || fuzzy {
        pattern.to_ascii_lowercase()
    } else {
        pattern.to_string()
    };
    let val_norm = if case_insensitive || fuzzy {
        value.to_ascii_lowercase()
    } else {
        value.to_string()
    };

    if pat_norm == "*" {
        return true;
    }

    if fuzzy && !pat_norm.contains('*') && !pat_norm.contains('?') {
        return val_norm.contains(&pat_norm);
    }

    let p: Vec<char> = pat_norm.chars().collect();
    let v: Vec<char> = val_norm.chars().collect();
    let (mut pi, mut vi) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while vi < v.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == v[vi]) {
            pi += 1;
            vi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = vi;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            vi = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Matches a DICOM DA query (`YYYYMMDD`, `YYYYMMDD-YYYYMMDD`, `-YYYYMMDD`, or `YYYYMMDD-`).
pub fn match_dicom_date_range(query: &str, dicom_date: &str) -> bool {
    let q = query.trim();
    let d = dicom_date.trim();
    if q.is_empty() || q == "*" {
        return true;
    }
    if d.is_empty() {
        return false;
    }
    if let Some((start, end)) = q.split_once('-') {
        let start = start.trim();
        let end = end.trim();
        let ge_start = start.is_empty() || d >= start;
        let le_end = end.is_empty() || d <= end;
        ge_start && le_end
    } else {
        d == q
    }
}

/// Matches single UID or backslash-separated UID list (`1.2.3\1.2.4`).
pub fn match_uid_list(query: &str, uid: &str) -> bool {
    let q = query.trim();
    if q.is_empty() || q == "*" {
        return true;
    }
    q.split('\\')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|candidate| {
            if candidate.contains('*') || candidate.contains('?') {
                match_dicom_wildcard(candidate, uid, false, false)
            } else {
                candidate == uid
            }
        })
}

fn match_modality_filter(pattern: &str, value: &str) -> bool {
    pattern
        .split('\\')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|item| item.eq_ignore_ascii_case("ALL") || match_dicom_wildcard(item, value, true, false))
}

pub fn filter_studies(mut studies: Vec<StudySummary>, q: &QidoQuery) -> Vec<StudySummary> {
    studies.retain(|s| {
        if let Some(ref uid_q) = q.study_instance_uid {
            if !match_uid_list(uid_q, &s.study_instance_uid) {
                return false;
            }
        }
        if let Some(ref pid_q) = q.patient_id {
            if !match_dicom_wildcard(pid_q, &s.patient_id, true, q.fuzzy_matching) {
                return false;
            }
        }
        if let Some(ref pn_q) = q.patient_name {
            if !match_dicom_wildcard(pn_q, &s.patient_name, true, true) {
                return false;
            }
        }
        if let Some(ref acc_q) = q.accession_number {
            if !match_dicom_wildcard(acc_q, &s.accession_number, true, q.fuzzy_matching) {
                return false;
            }
        }
        if let Some(ref date_q) = q.study_date {
            if !match_dicom_date_range(date_q, &s.study_date) {
                return false;
            }
        }
        if let Some(ref desc_q) = q.study_description {
            if !match_dicom_wildcard(desc_q, &s.study_description, true, true) {
                return false;
            }
        }
        let mod_filter = q.modalities_in_study.as_deref().or(q.modality.as_deref());
        if let Some(mod_q) = mod_filter {
            if !s.modalities.iter().any(|m| match_modality_filter(mod_q, m)) {
                return false;
            }
        }
        true
    });
    paginate(studies, q.offset, q.limit)
}

pub fn filter_series(mut series: Vec<SeriesSummary>, q: &QidoQuery) -> Vec<SeriesSummary> {
    series.retain(|ser| {
        if let Some(ref uid_q) = q.study_instance_uid {
            if !match_uid_list(uid_q, &ser.study_instance_uid) {
                return false;
            }
        }
        if let Some(ref suid_q) = q.series_instance_uid {
            if !match_uid_list(suid_q, &ser.series_instance_uid) {
                return false;
            }
        }
        if let Some(ref pid_q) = q.patient_id {
            if !match_dicom_wildcard(pid_q, &ser.patient_id, true, q.fuzzy_matching) {
                return false;
            }
        }
        if let Some(ref pn_q) = q.patient_name {
            if !match_dicom_wildcard(pn_q, &ser.patient_name, true, true) {
                return false;
            }
        }
        if let Some(ref date_q) = q.study_date {
            if !match_dicom_date_range(date_q, &ser.study_date) {
                return false;
            }
        }
        if let Some(mod_q) = q.modality.as_deref().or(q.modalities_in_study.as_deref()) {
            if !match_modality_filter(mod_q, &ser.modality) {
                return false;
            }
        }
        if let Some(num) = q.series_number {
            if ser.series_number != num {
                return false;
            }
        }
        if let Some(ref desc_q) = q.series_description {
            if !match_dicom_wildcard(desc_q, &ser.series_description, true, true) {
                return false;
            }
        }
        if let Some(ref bp_q) = q.body_part_examined {
            if !match_dicom_wildcard(bp_q, &ser.body_part_examined, true, q.fuzzy_matching) {
                return false;
            }
        }
        true
    });
    paginate(series, q.offset, q.limit)
}

pub fn filter_instances(mut instances: Vec<InstanceSummary>, q: &QidoQuery) -> Vec<InstanceSummary> {
    instances.retain(|inst| {
        if let Some(ref uid_q) = q.study_instance_uid {
            if !match_uid_list(uid_q, &inst.study_instance_uid) {
                return false;
            }
        }
        if let Some(ref suid_q) = q.series_instance_uid {
            if !match_uid_list(suid_q, &inst.series_instance_uid) {
                return false;
            }
        }
        if let Some(ref sop_q) = q.sop_instance_uid {
            if !match_uid_list(sop_q, &inst.sop_instance_uid) {
                return false;
            }
        }
        if let Some(ref sc_q) = q.sop_class_uid {
            if !match_uid_list(sc_q, &inst.sop_class_uid) {
                return false;
            }
        }
        if let Some(inst_num) = q.instance_number {
            if inst.instance_number != inst_num {
                return false;
            }
        }
        if let Some(mod_q) = q.modality.as_deref().or(q.modalities_in_study.as_deref()) {
            if !match_modality_filter(mod_q, &inst.modality) {
                return false;
            }
        }
        if let Some(num) = q.series_number {
            if inst.series_number != num {
                return false;
            }
        }
        if let Some(ref pn_q) = q.patient_name {
            if !match_dicom_wildcard(pn_q, &inst.patient_name, true, true) {
                return false;
            }
        }
        if let Some(ref pid_q) = q.patient_id {
            if !match_dicom_wildcard(pid_q, &inst.patient_id, true, q.fuzzy_matching) {
                return false;
            }
        }
        if let Some(ref date_q) = q.study_date {
            if !match_dicom_date_range(date_q, &inst.study_date) {
                return false;
            }
        }
        true
    });
    paginate(instances, q.offset, q.limit)
}

pub fn paginate<T>(items: Vec<T>, offset: usize, limit: usize) -> Vec<T> {
    items.into_iter().skip(offset).take(limit.max(1)).collect()
}

pub fn format_study_qido_json(s: &StudySummary, include: &IncludeFields) -> serde_json::Value {
    let instance_total: i32 = s.series.iter().map(|sr| sr.instance_count.max(0)).sum();
    let retrieve_url = format!("/dicomweb/studies/{}", s.study_instance_uid);
    let mut map = serde_json::Map::new();
    map.insert(
        "0020000D".to_string(),
        json!({ "vr": "UI", "Value": [s.study_instance_uid] }),
    );
    map.insert(
        "00100020".to_string(),
        json!({ "vr": "LO", "Value": [s.patient_id] }),
    );
    map.insert(
        "00100010".to_string(),
        json!({ "vr": "PN", "Value": [{ "Alphabetic": s.patient_name }] }),
    );
    map.insert(
        "00080050".to_string(),
        json!({ "vr": "SH", "Value": [s.accession_number] }),
    );
    map.insert(
        "00080020".to_string(),
        json!({ "vr": "DA", "Value": [s.study_date] }),
    );
    map.insert(
        "00081030".to_string(),
        json!({ "vr": "LO", "Value": [s.study_description] }),
    );
    map.insert(
        "00080061".to_string(),
        json!({ "vr": "CS", "Value": s.modalities }),
    );
    map.insert(
        "00201206".to_string(),
        json!({ "vr": "IS", "Value": [s.series.len()] }),
    );
    map.insert(
        "00201208".to_string(),
        json!({ "vr": "IS", "Value": [instance_total] }),
    );
    map.insert(
        "00081190".to_string(),
        json!({ "vr": "UR", "Value": [retrieve_url] }),
    );
    if let Some(study_time) = s.series.iter().find_map(|ser| ser.study_time.as_deref()) {
        map.insert(
            "00080030".to_string(),
            json!({ "vr": "TM", "Value": [study_time] }),
        );
    }
    if let Some(inst_name) = s
        .series
        .iter()
        .find_map(|ser| ser.institution_name.as_deref())
    {
        map.insert(
            "00080080".to_string(),
            json!({ "vr": "LO", "Value": [inst_name] }),
        );
    }
    let _ = include;
    serde_json::Value::Object(map)
}

pub fn format_series_qido_json(ser: &SeriesSummary, include: &IncludeFields) -> serde_json::Value {
    let retrieve_url = format!(
        "/dicomweb/studies/{}/series/{}",
        ser.study_instance_uid, ser.series_instance_uid
    );
    let mut map = serde_json::Map::new();
    map.insert(
        "0020000D".to_string(),
        json!({ "vr": "UI", "Value": [ser.study_instance_uid] }),
    );
    map.insert(
        "0020000E".to_string(),
        json!({ "vr": "UI", "Value": [ser.series_instance_uid] }),
    );
    map.insert(
        "00080060".to_string(),
        json!({ "vr": "CS", "Value": [ser.modality] }),
    );
    map.insert(
        "00200011".to_string(),
        json!({ "vr": "IS", "Value": [ser.series_number] }),
    );
    map.insert(
        "0008103E".to_string(),
        json!({ "vr": "LO", "Value": [ser.series_description] }),
    );
    map.insert(
        "00180015".to_string(),
        json!({ "vr": "CS", "Value": [ser.body_part_examined] }),
    );
    map.insert(
        "00201209".to_string(),
        json!({ "vr": "IS", "Value": [ser.instance_count] }),
    );
    map.insert(
        "00081190".to_string(),
        json!({ "vr": "UR", "Value": [retrieve_url] }),
    );
    if include.includes("00100020") {
        map.insert(
            "00100020".to_string(),
            json!({ "vr": "LO", "Value": [ser.patient_id] }),
        );
    }
    if include.includes("00100010") {
        map.insert(
            "00100010".to_string(),
            json!({ "vr": "PN", "Value": [{ "Alphabetic": ser.patient_name }] }),
        );
    }
    if include.includes("00080020") {
        map.insert(
            "00080020".to_string(),
            json!({ "vr": "DA", "Value": [ser.study_date] }),
        );
    }
    if include.includes("00081030") {
        map.insert(
            "00081030".to_string(),
            json!({ "vr": "LO", "Value": [ser.study_description] }),
        );
    }
    if include.includes("00080050") {
        map.insert(
            "00080050".to_string(),
            json!({ "vr": "SH", "Value": [ser.accession_number] }),
        );
    }
    if let Some(ref station) = ser.station_name {
        map.insert(
            "00081010".to_string(),
            json!({ "vr": "SH", "Value": [station] }),
        );
    }
    if let Some(ref mfr) = ser.manufacturer {
        map.insert(
            "00080070".to_string(),
            json!({ "vr": "LO", "Value": [mfr] }),
        );
    }
    if let Some(ref model) = ser.manufacturer_model_name {
        map.insert(
            "00081090".to_string(),
            json!({ "vr": "LO", "Value": [model] }),
        );
    }
    if let Some(ref proto) = ser.protocol_name {
        map.insert(
            "00181030".to_string(),
            json!({ "vr": "LO", "Value": [proto] }),
        );
    }
    if let Some(ref kernel) = ser.convolution_kernel {
        map.insert(
            "00181210".to_string(),
            json!({ "vr": "SH", "Value": [kernel] }),
        );
    }
    if let Some(thickness) = ser.slice_thickness_mm {
        map.insert(
            "00180050".to_string(),
            json!({ "vr": "DS", "Value": [thickness.to_string()] }),
        );
    }
    serde_json::Value::Object(map)
}

pub fn format_instance_qido_json(
    inst: &InstanceSummary,
    include: &IncludeFields,
) -> serde_json::Value {
    let retrieve_url = format!(
        "/dicomweb/studies/{}/series/{}/instances/{}",
        inst.study_instance_uid, inst.series_instance_uid, inst.sop_instance_uid
    );
    let mut map = serde_json::Map::new();
    map.insert(
        "0020000D".to_string(),
        json!({ "vr": "UI", "Value": [inst.study_instance_uid] }),
    );
    map.insert(
        "0020000E".to_string(),
        json!({ "vr": "UI", "Value": [inst.series_instance_uid] }),
    );
    map.insert(
        "00080018".to_string(),
        json!({ "vr": "UI", "Value": [inst.sop_instance_uid] }),
    );
    map.insert(
        "00080016".to_string(),
        json!({ "vr": "UI", "Value": [inst.sop_class_uid] }),
    );
    map.insert(
        "00200013".to_string(),
        json!({ "vr": "IS", "Value": [inst.instance_number] }),
    );
    map.insert(
        "00280008".to_string(),
        json!({ "vr": "IS", "Value": [inst.number_of_frames] }),
    );
    map.insert(
        "00280010".to_string(),
        json!({ "vr": "US", "Value": [inst.rows] }),
    );
    map.insert(
        "00280011".to_string(),
        json!({ "vr": "US", "Value": [inst.columns] }),
    );
    map.insert(
        "00020010".to_string(),
        json!({ "vr": "UI", "Value": [inst.transfer_syntax_uid] }),
    );
    map.insert(
        "00081190".to_string(),
        json!({ "vr": "UR", "Value": [retrieve_url] }),
    );
    if include.includes("00080060") {
        map.insert(
            "00080060".to_string(),
            json!({ "vr": "CS", "Value": [inst.modality] }),
        );
    }
    if include.includes("00200011") {
        map.insert(
            "00200011".to_string(),
            json!({ "vr": "IS", "Value": [inst.series_number] }),
        );
    }
    if include.includes("0008103E") {
        map.insert(
            "0008103E".to_string(),
            json!({ "vr": "LO", "Value": [inst.series_description] }),
        );
    }
    if include.includes("00100020") {
        map.insert(
            "00100020".to_string(),
            json!({ "vr": "LO", "Value": [inst.patient_id] }),
        );
    }
    if include.includes("00100010") {
        map.insert(
            "00100010".to_string(),
            json!({ "vr": "PN", "Value": [{ "Alphabetic": inst.patient_name }] }),
        );
    }
    if include.includes("00080020") {
        map.insert(
            "00080020".to_string(),
            json!({ "vr": "DA", "Value": [inst.study_date] }),
        );
    }
    if include.includes("00081030") {
        map.insert(
            "00081030".to_string(),
            json!({ "vr": "LO", "Value": [inst.study_description] }),
        );
    }
    serde_json::Value::Object(map)
}
