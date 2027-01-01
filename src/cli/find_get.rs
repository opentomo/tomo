use std::path::PathBuf;

use crate::dimse::{validate_ae_title, DimseOutboundTlsConfig};

use super::deid::sanitize_uid_path_component;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum FindLevel {
    Patient,
    Study,
    Series,
    Image,
}

impl FindLevel {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "patient" => Ok(Self::Patient),
            "study" => Ok(Self::Study),
            "series" => Ok(Self::Series),
            "image" | "instance" => Ok(Self::Image),
            other => Err(format!(
                "unsupported query level {other:?}; expected patient, study, series, or image"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Patient => "PATIENT",
            Self::Study => "STUDY",
            Self::Series => "SERIES",
            Self::Image => "IMAGE",
        }
    }

    pub fn sop_class_uid(self) -> &'static str {
        match self {
            Self::Patient => crate::dimse::PATIENT_ROOT_QR_FIND_UID,
            Self::Study | Self::Series | Self::Image => crate::dimse::STUDY_ROOT_QR_FIND_UID,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FindOptions {
    pub target: String,
    pub calling_ae: String,
    pub called_ae: String,
    pub level: FindLevel,
    pub patient_id: Option<String>,
    pub patient_name: Option<String>,
    pub accession_number: Option<String>,
    pub study_uid: Option<String>,
    pub series_uid: Option<String>,
    pub sop_uid: Option<String>,
    pub study_date: Option<String>,
    pub modality: Option<String>,
    pub study_description: Option<String>,
    pub series_description: Option<String>,
    pub body_part: Option<String>,
    pub ca_cert_path: Option<PathBuf>,
    pub client_cert_path: Option<PathBuf>,
    pub client_key_path: Option<PathBuf>,
    pub timeout_secs: u64,
    pub limit: Option<usize>,
    pub redact_phi: bool,
    pub json: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct FindMatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_retrieve_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieve_ae_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patient_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patient_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accession_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_instance_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub study_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modalities_in_study: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_instance_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_part_examined: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sop_instance_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sop_class_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_patient_related_studies: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_study_related_series: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_study_related_instances: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_series_related_instances: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FindReport {
    pub ok: bool,
    pub target: String,
    pub calling_ae: String,
    pub called_ae: String,
    pub level: String,
    pub tls_enabled: bool,
    pub phi_redacted: bool,
    pub total_matches: usize,
    pub returned_matches: usize,
    pub truncated: bool,
    pub latency_ms: u64,
    pub matches: Vec<FindMatch>,
    pub detail: String,
}

fn put_cfind_key(
    obj: &mut dicom_object::InMemDicomObject,
    tag: dicom_core::Tag,
    vr: dicom_core::VR,
    val: Option<&str>,
) {
    let s = val.map(str::trim).unwrap_or("");
    obj.put_element(dicom_core::DataElement::new(
        tag,
        vr,
        dicom_core::PrimitiveValue::from(s),
    ));
}

fn extract_cfind_str(obj: &dicom_object::InMemDicomObject, tag: dicom_core::Tag) -> Option<String> {
    let elem = obj.element_opt(tag).ok()??;
    let s = match elem.value().primitive() {
        Some(dicom_core::PrimitiveValue::Strs(vals)) => vals
            .iter()
            .map(|v| v.trim().trim_end_matches('\0').trim())
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>()
            .join("\\"),
        _ => elem
            .to_str()
            .map(|v| v.trim().trim_end_matches('\0').trim().to_string())
            .unwrap_or_default(),
    };
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn extract_cfind_u32(obj: &dicom_object::InMemDicomObject, tag: dicom_core::Tag) -> Option<u32> {
    extract_cfind_str(obj, tag)?.parse::<u32>().ok()
}

/// Builds a DICOM `C-FIND` identifier dataset for the requested query/retrieve level.
pub fn build_cli_cfind_query(opts: &FindOptions) -> dicom_object::InMemDicomObject {
    use dicom_core::VR;
    use dicom_dictionary_std::tags;

    let mut obj = dicom_object::InMemDicomObject::new_empty();
    put_cfind_key(
        &mut obj,
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        Some(opts.level.as_str()),
    );

    match opts.level {
        FindLevel::Patient => {
            put_cfind_key(
                &mut obj,
                tags::PATIENT_ID,
                VR::LO,
                opts.patient_id.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::PATIENT_NAME,
                VR::PN,
                opts.patient_name.as_deref(),
            );
        }
        FindLevel::Study => {
            put_cfind_key(
                &mut obj,
                tags::STUDY_INSTANCE_UID,
                VR::UI,
                opts.study_uid.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::PATIENT_ID,
                VR::LO,
                opts.patient_id.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::PATIENT_NAME,
                VR::PN,
                opts.patient_name.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::ACCESSION_NUMBER,
                VR::SH,
                opts.accession_number.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::STUDY_DATE,
                VR::DA,
                opts.study_date.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::STUDY_DESCRIPTION,
                VR::LO,
                opts.study_description.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::MODALITIES_IN_STUDY,
                VR::CS,
                opts.modality.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::BODY_PART_EXAMINED,
                VR::CS,
                opts.body_part.as_deref(),
            );
        }
        FindLevel::Series => {
            put_cfind_key(
                &mut obj,
                tags::STUDY_INSTANCE_UID,
                VR::UI,
                opts.study_uid.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                opts.series_uid.as_deref(),
            );
            put_cfind_key(&mut obj, tags::MODALITY, VR::CS, opts.modality.as_deref());
            put_cfind_key(&mut obj, tags::SERIES_NUMBER, VR::IS, None);
            put_cfind_key(
                &mut obj,
                tags::SERIES_DESCRIPTION,
                VR::LO,
                opts.series_description.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::BODY_PART_EXAMINED,
                VR::CS,
                opts.body_part.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::PATIENT_ID,
                VR::LO,
                opts.patient_id.as_deref(),
            );
        }
        FindLevel::Image => {
            put_cfind_key(
                &mut obj,
                tags::STUDY_INSTANCE_UID,
                VR::UI,
                opts.study_uid.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::SERIES_INSTANCE_UID,
                VR::UI,
                opts.series_uid.as_deref(),
            );
            put_cfind_key(
                &mut obj,
                tags::SOP_INSTANCE_UID,
                VR::UI,
                opts.sop_uid.as_deref(),
            );
            put_cfind_key(&mut obj, tags::SOP_CLASS_UID, VR::UI, None);
            put_cfind_key(&mut obj, tags::INSTANCE_NUMBER, VR::IS, None);
            put_cfind_key(&mut obj, tags::MODALITY, VR::CS, opts.modality.as_deref());
        }
    }

    obj
}

/// Converts a DICOM `C-FIND` response dataset into a structured [`FindMatch`], optionally redacting PHI.
pub fn find_match_from_dataset(
    obj: &dicom_object::InMemDicomObject,
    redact_phi: bool,
) -> FindMatch {
    use dicom_dictionary_std::tags;

    FindMatch {
        query_retrieve_level: extract_cfind_str(obj, tags::QUERY_RETRIEVE_LEVEL),
        retrieve_ae_title: extract_cfind_str(obj, tags::RETRIEVE_AE_TITLE),
        patient_id: if redact_phi {
            None
        } else {
            extract_cfind_str(obj, tags::PATIENT_ID)
        },
        patient_name: if redact_phi {
            None
        } else {
            extract_cfind_str(obj, tags::PATIENT_NAME)
        },
        accession_number: if redact_phi {
            None
        } else {
            extract_cfind_str(obj, tags::ACCESSION_NUMBER)
        },
        study_instance_uid: extract_cfind_str(obj, tags::STUDY_INSTANCE_UID),
        study_date: extract_cfind_str(obj, tags::STUDY_DATE),
        study_description: extract_cfind_str(obj, tags::STUDY_DESCRIPTION),
        modalities_in_study: extract_cfind_str(obj, tags::MODALITIES_IN_STUDY),
        series_instance_uid: extract_cfind_str(obj, tags::SERIES_INSTANCE_UID),
        modality: extract_cfind_str(obj, tags::MODALITY),
        series_number: extract_cfind_str(obj, tags::SERIES_NUMBER),
        series_description: extract_cfind_str(obj, tags::SERIES_DESCRIPTION),
        body_part_examined: extract_cfind_str(obj, tags::BODY_PART_EXAMINED),
        sop_instance_uid: extract_cfind_str(obj, tags::SOP_INSTANCE_UID),
        sop_class_uid: extract_cfind_str(obj, tags::SOP_CLASS_UID),
        instance_number: extract_cfind_str(obj, tags::INSTANCE_NUMBER),
        number_of_patient_related_studies: extract_cfind_u32(
            obj,
            tags::NUMBER_OF_PATIENT_RELATED_STUDIES,
        ),
        number_of_study_related_series: extract_cfind_u32(
            obj,
            tags::NUMBER_OF_STUDY_RELATED_SERIES,
        ),
        number_of_study_related_instances: extract_cfind_u32(
            obj,
            tags::NUMBER_OF_STUDY_RELATED_INSTANCES,
        ),
        number_of_series_related_instances: extract_cfind_u32(
            obj,
            tags::NUMBER_OF_SERIES_RELATED_INSTANCES,
        ),
    }
}

/// Executes a pure-Rust DICOM `C-FIND` query over plain TCP, TLS, or mTLS.
pub async fn run_find_query(opts: &FindOptions) -> FindReport {
    let started = std::time::Instant::now();
    let tls_hint = opts.target.to_ascii_lowercase().starts_with("tls://");
    let make_err =
        |calling_ae: String, called_ae: String, tls_enabled: bool, detail: String| FindReport {
            ok: false,
            target: opts.target.trim().to_string(),
            calling_ae,
            called_ae,
            level: opts.level.as_str().to_string(),
            tls_enabled,
            phi_redacted: opts.redact_phi,
            total_matches: 0,
            returned_matches: 0,
            truncated: false,
            latency_ms: started.elapsed().as_millis() as u64,
            matches: Vec::new(),
            detail,
        };

    let calling_ae = match validate_ae_title(&opts.calling_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return make_err(
                opts.calling_ae.clone(),
                opts.called_ae.clone(),
                tls_hint,
                format!("invalid calling AE title: {err}"),
            );
        }
    };
    let called_ae = match validate_ae_title(&opts.called_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return make_err(
                calling_ae,
                opts.called_ae.clone(),
                tls_hint,
                format!("invalid called AE title: {err}"),
            );
        }
    };
    let parsed = match crate::dimse::parse_move_destination_uri(&opts.target) {
        Ok(p) => p,
        Err(err) => {
            return make_err(
                calling_ae,
                called_ae,
                tls_hint,
                format!("invalid DIMSE target: {err}"),
            );
        }
    };
    let outbound_tls = match (
        opts.ca_cert_path.clone(),
        opts.client_cert_path.clone(),
        opts.client_key_path.clone(),
    ) {
        (Some(ca_cert_path), client_cert_path, client_key_path) => Some(DimseOutboundTlsConfig {
            ca_cert_path,
            client_cert_path,
            client_key_path,
        }),
        (None, Some(_), _) | (None, _, Some(_)) => {
            return make_err(
                calling_ae,
                called_ae,
                parsed.use_tls,
                "--client-cert and --client-key require --ca-cert".to_string(),
            );
        }
        (None, None, None) => None,
    };

    let query = build_cli_cfind_query(opts);
    let timeout = std::time::Duration::from_secs(opts.timeout_secs.clamp(1, 300));
    match tokio::time::timeout(
        timeout,
        crate::dimse::send_c_find_to_destination(
            &opts.target,
            &calling_ae,
            &called_ae,
            opts.level.sop_class_uid(),
            &query,
            outbound_tls.as_ref(),
        ),
    )
    .await
    {
        Ok(Ok(datasets)) => {
            let total_matches = datasets.len();
            let mut matches: Vec<FindMatch> = datasets
                .iter()
                .map(|ds| find_match_from_dataset(ds, opts.redact_phi))
                .collect();
            let truncated = if let Some(limit) = opts.limit.map(|n| n.clamp(1, 10_000)) {
                if matches.len() > limit {
                    matches.truncate(limit);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            let returned_matches = matches.len();
            FindReport {
                ok: true,
                target: opts.target.trim().to_string(),
                calling_ae,
                called_ae,
                level: opts.level.as_str().to_string(),
                tls_enabled: parsed.use_tls,
                phi_redacted: opts.redact_phi,
                total_matches,
                returned_matches,
                truncated,
                latency_ms: started.elapsed().as_millis() as u64,
                matches,
                detail: format!(
                    "C-FIND success ({returned_matches}/{total_matches} match(es) at {} level)",
                    opts.level.as_str()
                ),
            }
        }
        Ok(Err(err)) => make_err(
            calling_ae,
            called_ae,
            parsed.use_tls,
            format!("C-FIND failed: {err}"),
        ),
        Err(_) => make_err(
            calling_ae,
            called_ae,
            parsed.use_tls,
            format!("C-FIND timed out after {}s", timeout.as_secs()),
        ),
    }
}

fn print_find_usage() {
    println!(
        "Tomo v{} — Pure-Rust DICOM C-FIND Query Utility\n\n\
         USAGE:\n  tomo find [OPTIONS] <TARGET>\n\n\
         ARGS:\n  \
           <TARGET>                   host:port or tls://host:port[?sni=hostname]\n\n\
         OPTIONS:\n  \
           --level <LEVEL>            patient | study | series | image (default: study)\n  \
           --patient-id <ID>          Filter by PatientID (0010,0020)\n  \
           --patient-name <NAME>      Filter by PatientName (0010,0010)\n  \
           --accession <NUM>          Filter by AccessionNumber (0008,0050)\n  \
           --study-uid <UID>          Filter by StudyInstanceUID (0020,000D)\n  \
           --series-uid <UID>         Filter by SeriesInstanceUID (0020,000E)\n  \
           --sop-uid <UID>            Filter by SOPInstanceUID (0008,0018)\n  \
           --study-date <RANGE>       Filter by StudyDate (YYYYMMDD or YYYYMMDD-YYYYMMDD)\n  \
           --modality <MOD>           Filter by ModalitiesInStudy (study) or Modality (series/image)\n  \
           --study-desc <TEXT>        Filter by StudyDescription (0008,1030)\n  \
           --series-desc <TEXT>       Filter by SeriesDescription (0008,103E)\n  \
           --body-part <PART>         Filter by BodyPartExamined (0018,0015)\n  \
           --calling-ae <AE>          Local calling AE title (default: TOMO_FIND)\n  \
           --called-ae <AE>           Remote called AE title (default: TOMO)\n  \
           --ca-cert <PATH>           PEM CA bundle for DIMSE TLS / mTLS\n  \
           --client-cert <PATH>       PEM client certificate for mTLS\n  \
           --client-key <PATH>        PEM client private key for mTLS\n  \
           --timeout-secs <SECS>      Query timeout in seconds, 1..=300 (default: 15)\n  \
           --limit <N>                Cap returned matches, 1..=10000\n  \
           --redact-phi               Omit PatientID, PatientName, and AccessionNumber\n  \
           --json                     Emit structured JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

pub(super) async fn run_find_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut target: Option<String> = None;
    let mut opts = FindOptions {
        target: String::new(),
        calling_ae: "TOMO_FIND".to_string(),
        called_ae: "TOMO".to_string(),
        level: FindLevel::Study,
        patient_id: None,
        patient_name: None,
        accession_number: None,
        study_uid: None,
        series_uid: None,
        sop_uid: None,
        study_date: None,
        modality: None,
        study_description: None,
        series_description: None,
        body_part: None,
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 15,
        limit: None,
        redact_phi: false,
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_find_usage();
                return Ok(());
            }
            "--level" => {
                i += 1;
                let raw = args.get(i).ok_or("missing value after --level")?;
                opts.level = FindLevel::parse(raw)?;
            }
            "--patient-id" => {
                i += 1;
                opts.patient_id = Some(
                    args.get(i)
                        .ok_or("missing value after --patient-id")?
                        .clone(),
                );
            }
            "--patient-name" => {
                i += 1;
                opts.patient_name = Some(
                    args.get(i)
                        .ok_or("missing value after --patient-name")?
                        .clone(),
                );
            }
            "--accession" => {
                i += 1;
                opts.accession_number = Some(
                    args.get(i)
                        .ok_or("missing value after --accession")?
                        .clone(),
                );
            }
            "--study-uid" => {
                i += 1;
                opts.study_uid = Some(
                    args.get(i)
                        .ok_or("missing value after --study-uid")?
                        .clone(),
                );
            }
            "--series-uid" => {
                i += 1;
                opts.series_uid = Some(
                    args.get(i)
                        .ok_or("missing value after --series-uid")?
                        .clone(),
                );
            }
            "--sop-uid" => {
                i += 1;
                opts.sop_uid = Some(args.get(i).ok_or("missing value after --sop-uid")?.clone());
            }
            "--study-date" => {
                i += 1;
                opts.study_date = Some(
                    args.get(i)
                        .ok_or("missing value after --study-date")?
                        .clone(),
                );
            }
            "--modality" => {
                i += 1;
                opts.modality = Some(args.get(i).ok_or("missing value after --modality")?.clone());
            }
            "--study-desc" => {
                i += 1;
                opts.study_description = Some(
                    args.get(i)
                        .ok_or("missing value after --study-desc")?
                        .clone(),
                );
            }
            "--series-desc" => {
                i += 1;
                opts.series_description = Some(
                    args.get(i)
                        .ok_or("missing value after --series-desc")?
                        .clone(),
                );
            }
            "--body-part" => {
                i += 1;
                opts.body_part = Some(
                    args.get(i)
                        .ok_or("missing value after --body-part")?
                        .clone(),
                );
            }
            "--calling-ae" => {
                i += 1;
                opts.calling_ae = args
                    .get(i)
                    .ok_or("missing value after --calling-ae")?
                    .clone();
            }
            "--called-ae" => {
                i += 1;
                opts.called_ae = args
                    .get(i)
                    .ok_or("missing value after --called-ae")?
                    .clone();
            }
            "--ca-cert" => {
                i += 1;
                opts.ca_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --ca-cert")?,
                ));
            }
            "--client-cert" => {
                i += 1;
                opts.client_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-cert")?,
                ));
            }
            "--client-key" => {
                i += 1;
                opts.client_key_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-key")?,
                ));
            }
            "--timeout-secs" => {
                i += 1;
                opts.timeout_secs = args
                    .get(i)
                    .ok_or("missing value after --timeout-secs")?
                    .parse()?;
            }
            "--limit" => {
                i += 1;
                opts.limit = Some(args.get(i).ok_or("missing value after --limit")?.parse()?);
            }
            "--redact-phi" => {
                opts.redact_phi = true;
            }
            "--json" => {
                opts.json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown find option: {other}").into());
            }
            positional => {
                if target.is_some() {
                    return Err(
                        format!("unexpected extra positional argument: {positional}").into(),
                    );
                }
                target = Some(positional.to_string());
            }
        }
        i += 1;
    }

    let Some(t) = target else {
        print_find_usage();
        return Err("missing <TARGET> (host:port or tls://host:port[?sni=host])".into());
    };
    opts.target = t;

    let report = run_find_query(&opts).await;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "C-FIND [{}] {} -> {} ({}) [{}ms]: {}",
            report.level,
            report.calling_ae,
            report.called_ae,
            report.target,
            report.latency_ms,
            report.detail
        );
        for m in &report.matches {
            let primary_uid = m
                .sop_instance_uid
                .as_deref()
                .or(m.series_instance_uid.as_deref())
                .or(m.study_instance_uid.as_deref())
                .unwrap_or("-");
            let mod_str = m
                .modality
                .as_deref()
                .or(m.modalities_in_study.as_deref())
                .unwrap_or("-");
            let date_str = m.study_date.as_deref().unwrap_or("-");
            let desc_str = m
                .series_description
                .as_deref()
                .or(m.study_description.as_deref())
                .unwrap_or("-");
            if report.phi_redacted {
                println!("  {primary_uid} | {mod_str} | {date_str} | {desc_str}");
            } else {
                let pid = m.patient_id.as_deref().unwrap_or("-");
                println!("  {primary_uid} | {pid} | {mod_str} | {date_str} | {desc_str}");
            }
        }
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum GetLevel {
    Study,
    Series,
    Image,
}

impl GetLevel {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "study" => Ok(Self::Study),
            "series" => Ok(Self::Series),
            "image" | "instance" => Ok(Self::Image),
            other => Err(format!(
                "unsupported C-GET level {other:?}; expected study, series, or image"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Study => "STUDY",
            Self::Series => "SERIES",
            Self::Image => "IMAGE",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GetOptions {
    pub target: String,
    pub output_dir: PathBuf,
    pub calling_ae: String,
    pub called_ae: String,
    pub level: Option<GetLevel>,
    pub study_uid: String,
    pub series_uid: Option<String>,
    pub sop_uid: Option<String>,
    pub ca_cert_path: Option<PathBuf>,
    pub client_cert_path: Option<PathBuf>,
    pub client_key_path: Option<PathBuf>,
    pub timeout_secs: u64,
    pub json: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GetReport {
    pub ok: bool,
    pub target: String,
    pub calling_ae: String,
    pub called_ae: String,
    pub level: String,
    pub tls_enabled: bool,
    pub output_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimse_status: Option<u16>,
    pub completed: u16,
    pub failed: u16,
    pub warning: u16,
    pub files_written: usize,
    pub bytes_written: u64,
    pub latency_ms: u64,
    pub detail: String,
}

/// Validates UID arguments, infers the Study-Root `C-GET` level, and builds the query dataset.
pub fn resolve_get_level_and_query(
    opts: &GetOptions,
) -> Result<(GetLevel, dicom_object::InMemDicomObject), String> {
    use dicom_core::VR;
    use dicom_dictionary_std::tags;

    let study_uid = opts.study_uid.trim();
    if study_uid.is_empty() {
        return Err("missing required --study-uid <UID>".to_string());
    }
    let series_uid = opts
        .series_uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sop_uid = opts
        .sop_uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let level = match opts.level {
        Some(l) => l,
        None => {
            if sop_uid.is_some() {
                GetLevel::Image
            } else if series_uid.is_some() {
                GetLevel::Series
            } else {
                GetLevel::Study
            }
        }
    };

    let mut obj = dicom_object::InMemDicomObject::new_empty();
    put_cfind_key(
        &mut obj,
        tags::QUERY_RETRIEVE_LEVEL,
        VR::CS,
        Some(level.as_str()),
    );
    put_cfind_key(&mut obj, tags::STUDY_INSTANCE_UID, VR::UI, Some(study_uid));

    match level {
        GetLevel::Study => {}
        GetLevel::Series => {
            let sr = series_uid
                .ok_or_else(|| "SERIES-level C-GET requires --series-uid <UID>".to_string())?;
            put_cfind_key(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, Some(sr));
        }
        GetLevel::Image => {
            let sr = series_uid
                .ok_or_else(|| "IMAGE-level C-GET requires --series-uid <UID>".to_string())?;
            let sop =
                sop_uid.ok_or_else(|| "IMAGE-level C-GET requires --sop-uid <UID>".to_string())?;
            put_cfind_key(&mut obj, tags::SERIES_INSTANCE_UID, VR::UI, Some(sr));
            put_cfind_key(&mut obj, tags::SOP_INSTANCE_UID, VR::UI, Some(sop));
        }
    }

    Ok((level, obj))
}

/// Executes a pure-Rust DICOM `C-GET` retrieve over TCP, TLS, or mTLS into a PHI-free UID directory tree.
pub async fn run_get_retrieve(opts: &GetOptions) -> GetReport {
    let started = std::time::Instant::now();
    let tls_hint = opts.target.to_ascii_lowercase().starts_with("tls://");
    let make_err = |calling_ae: String,
                    called_ae: String,
                    level_str: String,
                    tls_enabled: bool,
                    detail: String| GetReport {
        ok: false,
        target: opts.target.trim().to_string(),
        calling_ae,
        called_ae,
        level: level_str,
        tls_enabled,
        output_dir: opts.output_dir.display().to_string(),
        dimse_status: None,
        completed: 0,
        failed: 0,
        warning: 0,
        files_written: 0,
        bytes_written: 0,
        latency_ms: started.elapsed().as_millis() as u64,
        detail,
    };

    let calling_ae = match validate_ae_title(&opts.calling_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return make_err(
                opts.calling_ae.clone(),
                opts.called_ae.clone(),
                opts.level
                    .map(GetLevel::as_str)
                    .unwrap_or("STUDY")
                    .to_string(),
                tls_hint,
                format!("invalid calling AE title: {err}"),
            );
        }
    };
    let called_ae = match validate_ae_title(&opts.called_ae) {
        Ok(ae) => ae,
        Err(err) => {
            return make_err(
                calling_ae,
                opts.called_ae.clone(),
                opts.level
                    .map(GetLevel::as_str)
                    .unwrap_or("STUDY")
                    .to_string(),
                tls_hint,
                format!("invalid called AE title: {err}"),
            );
        }
    };
    let parsed = match crate::dimse::parse_move_destination_uri(&opts.target) {
        Ok(p) => p,
        Err(err) => {
            return make_err(
                calling_ae,
                called_ae,
                opts.level
                    .map(GetLevel::as_str)
                    .unwrap_or("STUDY")
                    .to_string(),
                tls_hint,
                format!("invalid DIMSE target: {err}"),
            );
        }
    };
    let outbound_tls = match (
        opts.ca_cert_path.clone(),
        opts.client_cert_path.clone(),
        opts.client_key_path.clone(),
    ) {
        (Some(ca_cert_path), client_cert_path, client_key_path) => Some(DimseOutboundTlsConfig {
            ca_cert_path,
            client_cert_path,
            client_key_path,
        }),
        (None, Some(_), _) | (None, _, Some(_)) => {
            return make_err(
                calling_ae,
                called_ae,
                opts.level
                    .map(GetLevel::as_str)
                    .unwrap_or("STUDY")
                    .to_string(),
                parsed.use_tls,
                "--client-cert and --client-key require --ca-cert".to_string(),
            );
        }
        (None, None, None) => None,
    };

    let (level, query) = match resolve_get_level_and_query(opts) {
        Ok(pair) => pair,
        Err(err) => {
            return make_err(
                calling_ae,
                called_ae,
                opts.level
                    .map(GetLevel::as_str)
                    .unwrap_or("STUDY")
                    .to_string(),
                parsed.use_tls,
                err,
            );
        }
    };

    let timeout = std::time::Duration::from_secs(opts.timeout_secs.clamp(1, 600));
    let get_res = match tokio::time::timeout(
        timeout,
        crate::dimse::send_c_get_to_destination(
            &opts.target,
            &calling_ae,
            &called_ae,
            crate::dimse::STUDY_ROOT_QR_GET_UID,
            &query,
            crate::dimse::DEFAULT_C_GET_STORAGE_SOP_CLASSES,
            crate::dimse::DEFAULT_C_GET_TRANSFER_SYNTAXES,
            outbound_tls.as_ref(),
        ),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            return make_err(
                calling_ae,
                called_ae,
                level.as_str().to_string(),
                parsed.use_tls,
                format!("C-GET failed: {err}"),
            );
        }
        Err(_) => {
            return make_err(
                calling_ae,
                called_ae,
                level.as_str().to_string(),
                parsed.use_tls,
                format!("C-GET timed out after {}s", timeout.as_secs()),
            );
        }
    };

    let mut files_written = 0usize;
    let mut bytes_written = 0u64;
    let mut write_errors = 0usize;
    let mut first_write_err: Option<String> = None;

    for (idx, part10_bytes) in get_res.instances.iter().enumerate() {
        let (study_raw, series_raw, sop_raw) =
            match dicom_object::from_reader(std::io::Cursor::new(part10_bytes)) {
                Ok(obj) => (
                    obj.element(dicom_dictionary_std::tags::STUDY_INSTANCE_UID)
                        .ok()
                        .and_then(|e| e.to_str().ok())
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|| opts.study_uid.clone()),
                    obj.element(dicom_dictionary_std::tags::SERIES_INSTANCE_UID)
                        .ok()
                        .and_then(|e| e.to_str().ok())
                        .map(|s| s.into_owned())
                        .or_else(|| opts.series_uid.clone())
                        .unwrap_or_else(|| "unknown_series".to_string()),
                    obj.element(dicom_dictionary_std::tags::SOP_INSTANCE_UID)
                        .ok()
                        .and_then(|e| e.to_str().ok())
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|| format!("instance_{idx:06}")),
                ),
                Err(_) => (
                    opts.study_uid.clone(),
                    opts.series_uid
                        .clone()
                        .unwrap_or_else(|| "unknown_series".to_string()),
                    format!("instance_{idx:06}"),
                ),
            };

        let study_seg = sanitize_uid_path_component(&study_raw, "unknown_study");
        let series_seg = sanitize_uid_path_component(&series_raw, "unknown_series");
        let fallback_sop = format!("instance_{idx:06}");
        let sop_seg = sanitize_uid_path_component(&sop_raw, &fallback_sop);

        let dest_dir = opts.output_dir.join(study_seg).join(series_seg);
        if let Err(e) = std::fs::create_dir_all(&dest_dir) {
            write_errors += 1;
            if first_write_err.is_none() {
                first_write_err = Some(format!("failed creating output directory: {e}"));
            }
            continue;
        }
        let dest_file = dest_dir.join(format!("{sop_seg}.dcm"));
        if let Err(e) = std::fs::write(&dest_file, part10_bytes) {
            write_errors += 1;
            if first_write_err.is_none() {
                first_write_err = Some(format!("failed writing retrieved file #{}: {e}", idx + 1));
            }
            continue;
        }
        files_written += 1;
        bytes_written = bytes_written.saturating_add(part10_bytes.len() as u64);
    }

    let ok = get_res.final_status == crate::dimse::DIMSE_STATUS_SUCCESS
        && get_res.failed == 0
        && write_errors == 0;
    let detail = if ok {
        format!(
            "C-GET success ({files_written} file(s), {bytes_written} bytes, status 0x{:04X})",
            get_res.final_status
        )
    } else if let Some(err) = first_write_err {
        err
    } else {
        format!(
            "C-GET finished with status 0x{:04X} (completed={}, failed={}, warning={})",
            get_res.final_status, get_res.completed, get_res.failed, get_res.warning
        )
    };

    GetReport {
        ok,
        target: opts.target.trim().to_string(),
        calling_ae,
        called_ae,
        level: level.as_str().to_string(),
        tls_enabled: parsed.use_tls,
        output_dir: opts.output_dir.display().to_string(),
        dimse_status: Some(get_res.final_status),
        completed: get_res.completed,
        failed: get_res.failed,
        warning: get_res.warning,
        files_written,
        bytes_written,
        latency_ms: started.elapsed().as_millis() as u64,
        detail,
    }
}

fn print_get_usage() {
    println!(
        "Tomo v{} — Pure-Rust DICOM C-GET Retrieve Utility\n\n\
         USAGE:\n  tomo get [OPTIONS] <TARGET>\n\n\
         ARGS:\n  \
           <TARGET>                   host:port or tls://host:port[?sni=hostname]\n\n\
         OPTIONS:\n  \
           -o, --output <DIR>         Output directory for retrieved DICOM Part-10 files (required)\n  \
           --study-uid <UID>          StudyInstanceUID to retrieve (required)\n  \
           --series-uid <UID>         Optional SeriesInstanceUID (implies SERIES level)\n  \
           --sop-uid <UID>            Optional SOPInstanceUID (implies IMAGE level)\n  \
           --level <LEVEL>            Optional explicit level: study | series | image\n  \
           --calling-ae <AE>          Local calling AE title (default: TOMO_GET)\n  \
           --called-ae <AE>           Remote called AE title (default: TOMO)\n  \
           --ca-cert <PATH>           PEM CA bundle for DIMSE TLS / mTLS\n  \
           --client-cert <PATH>       PEM client certificate for mTLS\n  \
           --client-key <PATH>        PEM client private key for mTLS\n  \
           --timeout-secs <SECS>      Retrieve timeout in seconds, 1..=600 (default: 60)\n  \
           --json                     Emit structured JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

pub(super) async fn run_get_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut target: Option<String> = None;
    let mut output_dir: Option<PathBuf> = None;
    let mut study_uid: Option<String> = None;
    let mut opts = GetOptions {
        target: String::new(),
        output_dir: PathBuf::new(),
        calling_ae: "TOMO_GET".to_string(),
        called_ae: "TOMO".to_string(),
        level: None,
        study_uid: String::new(),
        series_uid: None,
        sop_uid: None,
        ca_cert_path: None,
        client_cert_path: None,
        client_key_path: None,
        timeout_secs: 60,
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_get_usage();
                return Ok(());
            }
            "-o" | "--output" => {
                i += 1;
                output_dir = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after -o / --output")?,
                ));
            }
            "--study-uid" => {
                i += 1;
                study_uid = Some(
                    args.get(i)
                        .ok_or("missing value after --study-uid")?
                        .clone(),
                );
            }
            "--series-uid" => {
                i += 1;
                opts.series_uid = Some(
                    args.get(i)
                        .ok_or("missing value after --series-uid")?
                        .clone(),
                );
            }
            "--sop-uid" => {
                i += 1;
                opts.sop_uid = Some(args.get(i).ok_or("missing value after --sop-uid")?.clone());
            }
            "--level" => {
                i += 1;
                let raw = args.get(i).ok_or("missing value after --level")?;
                opts.level = Some(GetLevel::parse(raw)?);
            }
            "--calling-ae" => {
                i += 1;
                opts.calling_ae = args
                    .get(i)
                    .ok_or("missing value after --calling-ae")?
                    .clone();
            }
            "--called-ae" => {
                i += 1;
                opts.called_ae = args
                    .get(i)
                    .ok_or("missing value after --called-ae")?
                    .clone();
            }
            "--ca-cert" => {
                i += 1;
                opts.ca_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --ca-cert")?,
                ));
            }
            "--client-cert" => {
                i += 1;
                opts.client_cert_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-cert")?,
                ));
            }
            "--client-key" => {
                i += 1;
                opts.client_key_path = Some(PathBuf::from(
                    args.get(i).ok_or("missing value after --client-key")?,
                ));
            }
            "--timeout-secs" => {
                i += 1;
                opts.timeout_secs = args
                    .get(i)
                    .ok_or("missing value after --timeout-secs")?
                    .parse()?;
            }
            "--json" => {
                opts.json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown get option: {other}").into());
            }
            positional => {
                if target.is_some() {
                    return Err(
                        format!("unexpected extra positional argument: {positional}").into(),
                    );
                }
                target = Some(positional.to_string());
            }
        }
        i += 1;
    }

    let Some(t) = target else {
        print_get_usage();
        return Err("missing <TARGET> (host:port or tls://host:port[?sni=host])".into());
    };
    let Some(out) = output_dir else {
        print_get_usage();
        return Err("missing required -o / --output <DIR>".into());
    };
    let Some(suid) = study_uid else {
        print_get_usage();
        return Err("missing required --study-uid <UID>".into());
    };
    opts.target = t;
    opts.output_dir = out;
    opts.study_uid = suid;

    let report = run_get_retrieve(&opts).await;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "C-GET [{}] {} -> {} ({}): {} files ({} bytes) [{}ms]: {}",
            report.level,
            report.calling_ae,
            report.called_ae,
            report.target,
            report.files_written,
            report.bytes_written,
            report.latency_ms,
            report.detail
        );
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}
