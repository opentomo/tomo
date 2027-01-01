use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct DumpOptions {
    pub path: PathBuf,
    pub filter_tags: Vec<dicom_core::Tag>,
    pub redact_phi: bool,
    pub max_depth: usize,
    pub json: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DumpElement {
    pub tag: String,
    pub vr: String,
    pub keyword: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Vec<DumpElement>>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DumpMetaSummary {
    pub transfer_syntax_uid: String,
    pub media_storage_sop_class_uid: String,
    pub media_storage_sop_instance_uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub columns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bits_allocated: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_frames: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DumpReport {
    pub ok: bool,
    pub path: String,
    pub file_bytes: u64,
    pub phi_redacted: bool,
    pub total_elements: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<DumpMetaSummary>,
    pub elements: Vec<DumpElement>,
    pub detail: String,
}

fn is_dump_phi_tag(tag: dicom_core::Tag) -> bool {
    matches!(
        (tag.0, tag.1),
        (0x0010, 0x0010) // PatientName
            | (0x0010, 0x0020) // PatientID
            | (0x0010, 0x0021) // IssuerOfPatientID
            | (0x0010, 0x0030) // PatientBirthDate
            | (0x0010, 0x0040) // PatientSex
            | (0x0010, 0x1000) // OtherPatientIDs
            | (0x0010, 0x1002) // OtherPatientIDsSequence
            | (0x0010, 0x1010) // PatientAge
            | (0x0010, 0x1040) // PatientAddress
            | (0x0010, 0x4000) // PatientComments
            | (0x0008, 0x0050) // AccessionNumber
            | (0x0008, 0x0080) // InstitutionName
            | (0x0008, 0x0081) // InstitutionAddress
            | (0x0008, 0x0090) // ReferringPhysicianName
            | (0x0008, 0x1010) // StationName
            | (0x0008, 0x1048) // PhysiciansOfRecord
            | (0x0008, 0x1050) // PerformingPhysicianName
            | (0x0008, 0x1070) // OperatorsName
            | (0x0018, 0x1000) // DeviceSerialNumber
            | (0x0020, 0x0010) // StudyID
            | (0x0032, 0x1032) // RequestingPhysician
    )
}

fn format_dump_string_capped(raw: String) -> String {
    const MAX_LEN: usize = 256;
    if raw.chars().count() > MAX_LEN {
        let prefix: String = raw.chars().take(MAX_LEN).collect();
        format!("{prefix}...")
    } else {
        raw
    }
}

fn format_dump_primitive(
    vr: dicom_core::VR,
    tag: dicom_core::Tag,
    val: &dicom_core::PrimitiveValue,
) -> String {
    use dicom_core::{PrimitiveValue, VR};
    if tag == dicom_dictionary_std::tags::PIXEL_DATA
        || matches!(vr, VR::OB | VR::OW | VR::OF | VR::OD | VR::UN)
    {
        return format!("<binary {} bytes>", val.to_bytes().len());
    }
    match val {
        PrimitiveValue::Empty => String::new(),
        PrimitiveValue::Str(s) => {
            format_dump_string_capped(s.trim().trim_end_matches('\0').trim().to_string())
        }
        PrimitiveValue::Strs(vals) => {
            let joined = vals
                .iter()
                .map(|s| s.trim().trim_end_matches('\0').trim())
                .collect::<Vec<_>>()
                .join("\\");
            format_dump_string_capped(joined)
        }
        PrimitiveValue::U8(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::U16(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::I16(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::U32(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::I32(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::U64(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::I64(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::F32(v) if v.len() > 16 => format!("<{} values>", v.len()),
        PrimitiveValue::F64(v) if v.len() > 16 => format!("<{} values>", v.len()),
        other => format_dump_string_capped(
            other
                .to_str()
                .trim()
                .trim_end_matches('\0')
                .trim()
                .to_string(),
        ),
    }
}

fn dump_dataset_elements(
    ds: &dicom_object::InMemDicomObject,
    filter_tags: &[dicom_core::Tag],
    redact_phi: bool,
    depth: usize,
    max_depth: usize,
) -> (Vec<DumpElement>, usize) {
    use dicom_core::dictionary::DataDictionary;
    use dicom_core::DicomValue;

    let dict = dicom_dictionary_std::StandardDataDictionary;
    let mut elements = Vec::new();
    let mut total = 0usize;

    for elem in ds {
        let tag = elem.header().tag;
        if depth == 0 && !filter_tags.is_empty() && !filter_tags.contains(&tag) {
            continue;
        }
        let vr = elem.vr();
        let keyword = dict
            .by_tag(tag)
            .map(|e| e.alias.to_string())
            .unwrap_or_else(|| {
                if tag.0 % 2 == 1 {
                    "PrivateTag".to_string()
                } else {
                    "Unknown".to_string()
                }
            });
        total += 1;

        if redact_phi && is_dump_phi_tag(tag) {
            elements.push(DumpElement {
                tag: format!("({:04X},{:04X})", tag.0, tag.1),
                vr: vr.to_string().into(),
                keyword,
                value: "[REDACTED]".to_string(),
                items: Vec::new(),
            });
            continue;
        }

        match elem.value() {
            DicomValue::Primitive(p) => {
                elements.push(DumpElement {
                    tag: format!("({:04X},{:04X})", tag.0, tag.1),
                    vr: vr.to_string().into(),
                    keyword,
                    value: format_dump_primitive(vr, tag, p),
                    items: Vec::new(),
                });
            }
            DicomValue::Sequence(seq) => {
                let raw_items = seq.items();
                if depth < max_depth {
                    let mut dumped_items = Vec::with_capacity(raw_items.len());
                    for item in raw_items {
                        let (children, sub_total) = dump_dataset_elements(
                            item,
                            filter_tags,
                            redact_phi,
                            depth + 1,
                            max_depth,
                        );
                        total += sub_total;
                        dumped_items.push(children);
                    }
                    elements.push(DumpElement {
                        tag: format!("({:04X},{:04X})", tag.0, tag.1),
                        vr: vr.to_string().into(),
                        keyword,
                        value: format!("<sequence: {} item(s)>", raw_items.len()),
                        items: dumped_items,
                    });
                } else {
                    elements.push(DumpElement {
                        tag: format!("({:04X},{:04X})", tag.0, tag.1),
                        vr: vr.to_string().into(),
                        keyword,
                        value: format!(
                            "<sequence: {} item(s) (max depth reached)>",
                            raw_items.len()
                        ),
                        items: Vec::new(),
                    });
                }
            }
            DicomValue::PixelSequence(seq) => {
                elements.push(DumpElement {
                    tag: format!("({:04X},{:04X})", tag.0, tag.1),
                    vr: vr.to_string().into(),
                    keyword,
                    value: format!(
                        "<encapsulated pixel sequence: {} fragment(s)>",
                        seq.fragments().len()
                    ),
                    items: Vec::new(),
                });
            }
        }
    }

    (elements, total)
}

/// Inspects a DICOM Part-10 file's metadata, pixel summary, and dataset tags/sequences.
pub fn run_dump_file(opts: &DumpOptions) -> DumpReport {
    let raw_bytes = match std::fs::read(&opts.path) {
        Ok(b) => b,
        Err(e) => {
            return DumpReport {
                ok: false,
                path: opts.path.display().to_string(),
                file_bytes: 0,
                phi_redacted: opts.redact_phi,
                total_elements: 0,
                meta: None,
                elements: Vec::new(),
                detail: format!("failed reading {}: {e}", opts.path.display()),
            };
        }
    };
    let file_bytes = raw_bytes.len() as u64;
    let obj = match dicom_object::from_reader(std::io::Cursor::new(&raw_bytes)) {
        Ok(o) => o,
        Err(e) => {
            return DumpReport {
                ok: false,
                path: opts.path.display().to_string(),
                file_bytes,
                phi_redacted: opts.redact_phi,
                total_elements: 0,
                meta: None,
                elements: Vec::new(),
                detail: format!("failed parsing DICOM {}: {e}", opts.path.display()),
            };
        }
    };

    let meta = obj.meta();
    let meta_summary = DumpMetaSummary {
        transfer_syntax_uid: meta.transfer_syntax().to_string(),
        media_storage_sop_class_uid: meta.media_storage_sop_class_uid().to_string(),
        media_storage_sop_instance_uid: meta.media_storage_sop_instance_uid().to_string(),
        rows: obj
            .element(dicom_dictionary_std::tags::ROWS)
            .ok()
            .and_then(|e| e.to_int::<u32>().ok()),
        columns: obj
            .element(dicom_dictionary_std::tags::COLUMNS)
            .ok()
            .and_then(|e| e.to_int::<u32>().ok()),
        bits_allocated: obj
            .element(dicom_dictionary_std::tags::BITS_ALLOCATED)
            .ok()
            .and_then(|e| e.to_int::<u32>().ok()),
        number_of_frames: obj
            .element(dicom_dictionary_std::tags::NUMBER_OF_FRAMES)
            .ok()
            .and_then(|e| e.to_str().ok())
            .and_then(|s| s.trim().parse::<u32>().ok()),
    };

    let max_depth = opts.max_depth.clamp(1, 16);
    let (elements, total_elements) =
        dump_dataset_elements(&obj, &opts.filter_tags, opts.redact_phi, 0, max_depth);

    DumpReport {
        ok: true,
        path: opts.path.display().to_string(),
        file_bytes,
        phi_redacted: opts.redact_phi,
        total_elements,
        meta: Some(meta_summary),
        elements,
        detail: format!("parsed {total_elements} element(s) ({file_bytes} bytes)"),
    }
}

fn print_dump_elements_text(elements: &[DumpElement], indent: usize) {
    let pad = "  ".repeat(indent);
    for elem in elements {
        println!(
            "{pad}{} {} {} = {}",
            elem.tag, elem.vr, elem.keyword, elem.value
        );
        for (idx, item) in elem.items.iter().enumerate() {
            println!("{pad}  Item #{}", idx + 1);
            print_dump_elements_text(item, indent + 2);
        }
    }
}

fn print_dump_usage() {
    println!(
        "Tomo v{} — Pure-Rust DICOM Part-10 Tag & Sequence Inspector\n\n\
         USAGE:\n  tomo dump [OPTIONS] <FILE>\n\n\
         ARGS:\n  \
           <FILE>                     DICOM Part-10 file to inspect\n\n\
         OPTIONS:\n  \
           --tag <GGGG,EEEE>          Filter top-level elements by hex tag (repeatable)\n  \
           --redact-phi               Replace PHI element values with [REDACTED]\n  \
           --max-depth <N>            Maximum sequence recursion depth, 1..=16 (default: 6)\n  \
           --json                     Emit structured JSON report\n  \
           -h, --help                 Print help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

pub(super) async fn run_dump_subcommand(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut path: Option<PathBuf> = None;
    let mut opts = DumpOptions {
        path: PathBuf::new(),
        filter_tags: Vec::new(),
        redact_phi: false,
        max_depth: 6,
        json: false,
    };

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_dump_usage();
                return Ok(());
            }
            "--tag" => {
                i += 1;
                let raw = args.get(i).ok_or("missing value after --tag")?;
                opts.filter_tags
                    .push(crate::deid::parse_dicom_tag_hex(raw)?);
            }
            "--redact-phi" => {
                opts.redact_phi = true;
            }
            "--max-depth" => {
                i += 1;
                opts.max_depth = args
                    .get(i)
                    .ok_or("missing value after --max-depth")?
                    .parse()?;
            }
            "--json" => {
                opts.json = true;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown dump option: {other}").into());
            }
            positional => {
                if path.is_some() {
                    return Err(
                        format!("unexpected extra positional argument: {positional}").into(),
                    );
                }
                path = Some(PathBuf::from(positional));
            }
        }
        i += 1;
    }

    let Some(p) = path else {
        print_dump_usage();
        return Err("missing <FILE> argument".into());
    };
    opts.path = p;

    let report = run_dump_file(&opts);
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "DUMP {} [{} bytes]: {}",
            report.path, report.file_bytes, report.detail
        );
        if let Some(ref meta) = report.meta {
            println!(
                "  TS={} SOPClass={} Rows={} Cols={} Bits={} Frames={}",
                meta.transfer_syntax_uid,
                meta.media_storage_sop_class_uid,
                meta.rows
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                meta.columns
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                meta.bits_allocated
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                meta.number_of_frames
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".to_string()),
            );
        }
        print_dump_elements_text(&report.elements, 1);
    }

    if report.ok {
        Ok(())
    } else {
        Err(report.detail.into())
    }
}
