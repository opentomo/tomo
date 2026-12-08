use std::cmp::Ordering;
use std::fmt::Write;
use std::sync::Arc;

use arrow_array::{BooleanArray, Float64Array, Int32Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use serde::Serialize;

use crate::codecs::{split_quoted_aware, unquote};
use crate::store::{FrameCohortRow, SeriesSummary};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CohortFormat {
    Csv,
    Ndjson,
    Json,
    Parquet,
}

impl CohortFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Ndjson => "ndjson",
            Self::Json => "json",
            Self::Parquet => "parquet",
        }
    }

    pub fn extension(self) -> &'static str {
        self.as_str()
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Csv => "text/csv; charset=utf-8",
            Self::Ndjson => "application/x-ndjson; charset=utf-8",
            Self::Json => "application/json",
            Self::Parquet => "application/vnd.apache.parquet",
        }
    }
}

/// Resolves requested cohort export format from `?format=` query param or `Accept` negotiation.
pub fn negotiate_cohort_format(
    format_param: Option<&str>,
    accept_header: Option<&str>,
) -> Result<CohortFormat, String> {
    if let Some(raw_fmt) = format_param.map(str::trim).filter(|s| !s.is_empty()) {
        return match raw_fmt.to_ascii_lowercase().as_str() {
            "csv" => Ok(CohortFormat::Csv),
            "ndjson" | "jsonl" => Ok(CohortFormat::Ndjson),
            "json" => Ok(CohortFormat::Json),
            "parquet" | "pq" => Ok(CohortFormat::Parquet),
            other => Err(format!(
                "unsupported export format {other:?}; supported formats: csv, ndjson, json, parquet"
            )),
        };
    }

    let raw_accept = match accept_header.map(str::trim).filter(|s| !s.is_empty()) {
        Some(h) => h,
        None => return Ok(CohortFormat::Csv),
    };

    let mut best: Option<(f32, u8, usize, CohortFormat)> = None;
    for (order, range_str) in split_quoted_aware(raw_accept, ',').into_iter().enumerate() {
        let segments = split_quoted_aware(&range_str, ';');
        let Some(base_raw) = segments.first() else {
            continue;
        };
        let base = unquote(base_raw).to_ascii_lowercase();
        if base.is_empty() {
            continue;
        }
        let mut q = 1.0f32;
        let mut bad_q = false;
        for seg in segments.iter().skip(1) {
            if let Some((k, v)) = seg.split_once('=') {
                if k.trim().eq_ignore_ascii_case("q") {
                    match unquote(v).parse::<f32>() {
                        Ok(parsed) if (0.0..=1.0).contains(&parsed) => q = parsed,
                        _ => {
                            bad_q = true;
                            break;
                        }
                    }
                }
            }
        }
        if bad_q || q <= 0.0 {
            continue;
        }
        let matched = match base.as_str() {
            "text/csv" | "application/csv" => Some((2u8, CohortFormat::Csv)),
            "application/x-ndjson" | "application/ndjson" | "application/jsonl" => {
                Some((2u8, CohortFormat::Ndjson))
            }
            "application/json" => Some((2u8, CohortFormat::Json)),
            "application/vnd.apache.parquet" | "application/x-parquet" | "application/parquet" => {
                Some((2u8, CohortFormat::Parquet))
            }
            "*/*" | "text/*" | "application/*" => Some((0u8, CohortFormat::Csv)),
            _ => None,
        };
        if let Some((spec, fmt)) = matched {
            let replace = match best {
                None => true,
                Some((bq, bspec, border, _)) => {
                    matches!(
                        q.total_cmp(&bq),
                        Ordering::Greater
                    ) || (q.total_cmp(&bq) == Ordering::Equal
                        && (spec > bspec || (spec == bspec && order < border)))
                }
            };
            if replace {
                best = Some((q, spec, order, fmt));
            }
        }
    }

    best.map(|(_, _, _, fmt)| fmt).ok_or_else(|| {
        format!("unsupported Accept header {raw_accept:?} for cohort export; supported: text/csv, application/x-ndjson, application/json, application/vnd.apache.parquet")
    })
}

/// Escapes a single CSV value according to RFC 4180.
pub fn escape_csv_field(raw: &str) -> String {
    if raw.contains([',', '"', '\n', '\r']) {
        let mut out = String::with_capacity(raw.len() + 2);
        out.push('"');
        for ch in raw.chars() {
            if ch == '"' {
                out.push_str("\"\"");
            } else {
                out.push(ch);
            }
        }
        out.push('"');
        out
    } else {
        raw.to_string()
    }
}

/// Parses an entire RFC 4180 CSV document (including quoted fields containing newlines) into records.
pub fn parse_csv_records_rfc4180(csv: &str) -> Vec<Vec<String>> {
    let mut records = Vec::new();
    let mut row = Vec::new();
    let mut cur = String::new();
    let mut chars = csv.chars().peekable();
    let mut in_quotes = false;
    let mut at_field_start = true;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(ch);
            }
        } else if at_field_start && ch == '"' {
            in_quotes = true;
            at_field_start = false;
        } else if ch == ',' {
            row.push(std::mem::take(&mut cur));
            at_field_start = true;
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            if !row.is_empty() || !cur.is_empty() || !at_field_start {
                row.push(std::mem::take(&mut cur));
                records.push(std::mem::take(&mut row));
            }
            at_field_start = true;
        } else {
            cur.push(ch);
            at_field_start = false;
        }
    }
    if !row.is_empty() || !cur.is_empty() || !at_field_start {
        row.push(cur);
        records.push(row);
    }
    records
}

/// Parses a single RFC 4180 CSV record row into field values.
pub fn parse_csv_row_rfc4180(line: &str) -> Vec<String> {
    parse_csv_records_rfc4180(line)
        .into_iter()
        .next()
        .unwrap_or_else(|| vec![String::new()])
}

fn push_csv_row(out: &mut String, cols: &[&str]) {
    for (idx, col) in cols.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&escape_csv_field(col));
    }
    out.push('\n');
}

/// Formats `SeriesSummary` rows into RFC 4180 CSV with a header row.
pub fn format_series_cohort_csv(rows: &[SeriesSummary]) -> String {
    let mut out = String::with_capacity(256 + rows.len() * 192);
    out.push_str(
        "study_instance_uid,series_instance_uid,patient_id,patient_name,accession_number,study_date,study_description,modality,series_number,series_description,body_part_examined,instance_count,frame_count,rows,columns,spacing_x_mm,spacing_y_mm,spacing_z_mm,window_center_default,window_width_default,is_volumetric,sr_text,cohort_tags\n",
    );
    for r in rows {
        let sn = r.series_number.to_string();
        let ic = r.instance_count.to_string();
        let fc = r.frame_count.to_string();
        let rw = r.rows.to_string();
        let cl = r.columns.to_string();
        let sx = format!("{:.6}", r.spacing_x_mm);
        let sy = format!("{:.6}", r.spacing_y_mm);
        let sz = format!("{:.6}", r.spacing_z_mm);
        let wc = format!("{:.3}", r.window_center_default);
        let ww = format!("{:.3}", r.window_width_default);
        let vol = if r.is_volumetric { "true" } else { "false" };
        let tags = r.cohort_tags.join(";");
        push_csv_row(
            &mut out,
            &[
                &r.study_instance_uid,
                &r.series_instance_uid,
                &r.patient_id,
                &r.patient_name,
                &r.accession_number,
                &r.study_date,
                &r.study_description,
                &r.modality,
                &sn,
                &r.series_description,
                &r.body_part_examined,
                &ic,
                &fc,
                &rw,
                &cl,
                &sx,
                &sy,
                &sz,
                &wc,
                &ww,
                vol,
                &r.sr_text,
                &tags,
            ],
        );
    }
    out
}

/// Formats `FrameCohortRow` slices into RFC 4180 CSV with a header row (zero pixel data).
pub fn format_frames_cohort_csv(rows: &[FrameCohortRow]) -> String {
    let mut out = String::with_capacity(320 + rows.len() * 256);
    out.push_str(
        "study_instance_uid,series_instance_uid,sop_instance_uid,sop_class_uid,modality,patient_id,patient_name,study_date,series_description,instance_number,frame_number,slice_sort_index,rows,columns,samples_per_pixel,bits_allocated,pixel_representation,photometric_interpretation,transfer_syntax_uid,rescale_slope,rescale_intercept,window_center,window_width,slice_location,slice_thickness,pixel_spacing_row_mm,pixel_spacing_col_mm,ipp_x,ipp_y,ipp_z\n",
    );
    for r in rows {
        let inum = r.instance_number.to_string();
        let fnum = r.frame_number.to_string();
        let sidx = r.slice_sort_index.to_string();
        let rw = r.rows.to_string();
        let cl = r.columns.to_string();
        let spp = r.samples_per_pixel.to_string();
        let bits = r.bits_allocated.to_string();
        let prep = r.pixel_representation.to_string();
        let slope = format!("{:.6}", r.rescale_slope);
        let intercept = format!("{:.6}", r.rescale_intercept);
        let wc = format!("{:.3}", r.window_center);
        let ww = format!("{:.3}", r.window_width);
        let sloc = format!("{:.6}", r.slice_location);
        let sthick = format!("{:.6}", r.slice_thickness);
        let psr = format!("{:.6}", r.pixel_spacing_row_mm);
        let psc = format!("{:.6}", r.pixel_spacing_col_mm);
        let ix = format!("{:.6}", r.ipp_x);
        let iy = format!("{:.6}", r.ipp_y);
        let iz = format!("{:.6}", r.ipp_z);
        push_csv_row(
            &mut out,
            &[
                &r.study_instance_uid,
                &r.series_instance_uid,
                &r.sop_instance_uid,
                &r.sop_class_uid,
                &r.modality,
                &r.patient_id,
                &r.patient_name,
                &r.study_date,
                &r.series_description,
                &inum,
                &fnum,
                &sidx,
                &rw,
                &cl,
                &spp,
                &bits,
                &prep,
                &r.photometric_interpretation,
                &r.transfer_syntax_uid,
                &slope,
                &intercept,
                &wc,
                &ww,
                &sloc,
                &sthick,
                &psr,
                &psc,
                &ix,
                &iy,
                &iz,
            ],
        );
    }
    out
}

/// Formats serializable cohort rows as NDJSON (one JSON object per line).
pub fn format_cohort_ndjson<T: Serialize>(rows: &[T]) -> Result<String, serde_json::Error> {
    let mut out = String::with_capacity(rows.len() * 256);
    for row in rows {
        let json = serde_json::to_string(row)?;
        let _ = writeln!(out, "{json}");
    }
    Ok(out)
}

fn write_parquet_batch(batch: &RecordBatch) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .build();
    let mut writer = ArrowWriter::try_new(&mut buf, batch.schema(), Some(props))
        .map_err(|e| format!("parquet writer init error: {e}"))?;
    writer
        .write(batch)
        .map_err(|e| format!("parquet write error: {e}"))?;
    writer
        .close()
        .map_err(|e| format!("parquet close error: {e}"))?;
    Ok(buf)
}

/// Encodes `SeriesSummary` rows into a Snappy-compressed Apache Parquet byte stream (zero pixel blob I/O).
pub fn format_series_cohort_parquet(rows: &[SeriesSummary]) -> Result<Vec<u8>, String> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("study_instance_uid", DataType::Utf8, false),
        Field::new("series_instance_uid", DataType::Utf8, false),
        Field::new("patient_id", DataType::Utf8, false),
        Field::new("patient_name", DataType::Utf8, false),
        Field::new("accession_number", DataType::Utf8, false),
        Field::new("study_date", DataType::Utf8, false),
        Field::new("study_description", DataType::Utf8, false),
        Field::new("modality", DataType::Utf8, false),
        Field::new("series_number", DataType::Int32, false),
        Field::new("series_description", DataType::Utf8, false),
        Field::new("body_part_examined", DataType::Utf8, false),
        Field::new("instance_count", DataType::Int32, false),
        Field::new("frame_count", DataType::Int32, false),
        Field::new("rows", DataType::Int32, false),
        Field::new("columns", DataType::Int32, false),
        Field::new("spacing_x_mm", DataType::Float64, false),
        Field::new("spacing_y_mm", DataType::Float64, false),
        Field::new("spacing_z_mm", DataType::Float64, false),
        Field::new("window_center_default", DataType::Float64, false),
        Field::new("window_width_default", DataType::Float64, false),
        Field::new("is_volumetric", DataType::Boolean, false),
        Field::new("sr_text", DataType::Utf8, false),
        Field::new("cohort_tags", DataType::Utf8, false),
    ]));

    let cohort_tags: Vec<String> = rows.iter().map(|r| r.cohort_tags.join(";")).collect();
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.study_instance_uid.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.series_instance_uid.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.patient_id.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.patient_name.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.accession_number.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.study_date.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.study_description.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.modality.as_str()))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.series_number))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.series_description.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.body_part_examined.as_str()))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.instance_count))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.frame_count))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.rows))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.columns))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.spacing_x_mm))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.spacing_y_mm))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.spacing_z_mm))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.window_center_default))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.window_width_default))),
            Arc::new(BooleanArray::from(rows.iter().map(|r| r.is_volumetric).collect::<Vec<_>>())),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.sr_text.as_str()))),
            Arc::new(StringArray::from_iter_values(cohort_tags.iter().map(String::as_str))),
        ],
    )
    .map_err(|e| format!("series parquet batch error: {e}"))?;

    write_parquet_batch(&batch)
}

/// Encodes `FrameCohortRow` slices into a Snappy-compressed Apache Parquet byte stream (zero pixel data).
pub fn format_frames_cohort_parquet(rows: &[FrameCohortRow]) -> Result<Vec<u8>, String> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("study_instance_uid", DataType::Utf8, false),
        Field::new("series_instance_uid", DataType::Utf8, false),
        Field::new("sop_instance_uid", DataType::Utf8, false),
        Field::new("sop_class_uid", DataType::Utf8, false),
        Field::new("modality", DataType::Utf8, false),
        Field::new("patient_id", DataType::Utf8, false),
        Field::new("patient_name", DataType::Utf8, false),
        Field::new("study_date", DataType::Utf8, false),
        Field::new("series_description", DataType::Utf8, false),
        Field::new("instance_number", DataType::Int32, false),
        Field::new("frame_number", DataType::Int32, false),
        Field::new("slice_sort_index", DataType::Int32, false),
        Field::new("rows", DataType::Int32, false),
        Field::new("columns", DataType::Int32, false),
        Field::new("samples_per_pixel", DataType::Int32, false),
        Field::new("bits_allocated", DataType::Int32, false),
        Field::new("pixel_representation", DataType::Int32, false),
        Field::new("photometric_interpretation", DataType::Utf8, false),
        Field::new("transfer_syntax_uid", DataType::Utf8, false),
        Field::new("rescale_slope", DataType::Float64, false),
        Field::new("rescale_intercept", DataType::Float64, false),
        Field::new("window_center", DataType::Float64, false),
        Field::new("window_width", DataType::Float64, false),
        Field::new("slice_location", DataType::Float64, false),
        Field::new("slice_thickness", DataType::Float64, false),
        Field::new("pixel_spacing_row_mm", DataType::Float64, false),
        Field::new("pixel_spacing_col_mm", DataType::Float64, false),
        Field::new("ipp_x", DataType::Float64, false),
        Field::new("ipp_y", DataType::Float64, false),
        Field::new("ipp_z", DataType::Float64, false),
    ]));

    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.study_instance_uid.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.series_instance_uid.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.sop_instance_uid.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.sop_class_uid.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.modality.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.patient_id.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.patient_name.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.study_date.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.series_description.as_str()))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.instance_number))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.frame_number))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.slice_sort_index))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.rows))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.columns))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.samples_per_pixel))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.bits_allocated))),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.pixel_representation))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.photometric_interpretation.as_str()))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.transfer_syntax_uid.as_str()))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.rescale_slope))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.rescale_intercept))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.window_center))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.window_width))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.slice_location))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.slice_thickness))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.pixel_spacing_row_mm))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.pixel_spacing_col_mm))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.ipp_x))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.ipp_y))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|r| r.ipp_z))),
        ],
    )
    .map_err(|e| format!("frames parquet batch error: {e}"))?;

    write_parquet_batch(&batch)
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    use super::*;

    #[test]
    fn parquet_series_export_encodes_readable_snappy_file() {
        let rows = vec![SeriesSummary {
            study_instance_uid: "1.2.3".to_string(),
            series_instance_uid: "1.2.3.1".to_string(),
            patient_id: "PAT-1".to_string(),
            patient_name: "Rivera^Elena".to_string(),
            accession_number: "ACC-1".to_string(),
            study_date: "20261206".to_string(),
            study_description: "CT Chest".to_string(),
            modality: "CT".to_string(),
            body_part_examined: "CHEST".to_string(),
            series_number: 1,
            series_description: "Axial Lung".to_string(),
            instance_count: 64,
            frame_count: 64,
            rows: 192,
            columns: 192,
            spacing_x_mm: 1.25,
            spacing_y_mm: 1.25,
            spacing_z_mm: 2.5,
            window_center_default: -600.0,
            window_width_default: 1500.0,
            is_volumetric: true,
            sr_text: String::new(),
            cohort_tags: vec!["baseline".to_string()],
            thumbnail_url: None,
            score: None,
        }];

        let bytes = format_series_cohort_parquet(&rows).expect("encode series parquet");
        assert_eq!(&bytes[..4], b"PAR1");
        let reader = ParquetRecordBatchReaderBuilder::try_new(Bytes::from(bytes))
            .unwrap()
            .build()
            .unwrap();
        let batches: Vec<RecordBatch> = reader.collect::<Result<Vec<_>, _>>().unwrap();
        let total: usize = batches.iter().map(|b| b.num_rows()).sum();
        assert_eq!(total, 1);
    }
}
