use std::net::SocketAddr;
use std::sync::Arc;

use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, Length, VR};
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use tokio::io::AsyncWrite;

use crate::audit::AuditSink;
use crate::metrics::{audit_dimse_command, AppMetrics};

use super::pdu::*;
use super::qr_scp::send_c_find_rsp;
use super::scu::{build_single_sop_rq, scu_open_association};
use super::*;

fn unix_secs_to_dicom_date(secs: u64) -> String {
    let z = (secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}{m:02}{d:02}")
}

pub(super) fn dicom_wildcard_match(pattern: &str, value: &str, case_insensitive: bool) -> bool {
    let p_str = if case_insensitive {
        pattern.to_ascii_lowercase()
    } else {
        pattern.to_string()
    };
    let v_str = if case_insensitive {
        value.to_ascii_lowercase()
    } else {
        value.to_string()
    };
    let p: Vec<char> = p_str.chars().collect();
    let v: Vec<char> = v_str.chars().collect();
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

pub(super) fn dicom_date_range_match(pattern: &str, date_val: &str) -> bool {
    let p = pattern.trim();
    if p.is_empty() || p == "*" {
        return true;
    }
    if let Some((start, end)) = p.split_once('-') {
        let s = start.trim();
        let e = end.trim();
        if !s.is_empty() && date_val < s {
            return false;
        }
        if !e.is_empty() && date_val > e {
            return false;
        }
        return true;
    }
    date_val == p
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_mwl_c_find<W: AsyncWrite + Unpin>(
    stream: &mut W,
    pc_id: u8,
    cmd: &DimseCommand,
    ts_uid: &str,
    ds_bytes: &[u8],
    local_ae: &str,
    worklist: Option<&Arc<crate::ups::UpsWorklist>>,
    peer: SocketAddr,
    calling_ae: &str,
    metrics: &Arc<AppMetrics>,
    audit: &Arc<AuditSink>,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let query_ds = match decode_dimse_object_bytes(MODALITY_WORKLIST_FIND_UID, ts_uid, ds_bytes) {
        Ok(ds) => ds,
        Err(err) => {
            tracing::warn!(%err, "failed parsing MWL C-FIND query dataset");
            metrics.record_dimse_command("c_find", "failure");
            audit_dimse_command(peer, calling_ae, "c_find_mwl", "failure", 0, false);
            return send_c_find_rsp(
                stream,
                pc_id,
                MODALITY_WORKLIST_FIND_UID,
                cmd.message_id,
                DIMSE_STATUS_INVALID_ATTRIBUTE,
                None,
                peer_max_pdu,
            )
            .await;
        }
    };

    let q_pid = dimse_tag_str(&query_ds, tags::PATIENT_ID);
    let q_pname = dimse_tag_str(&query_ds, tags::PATIENT_NAME);
    let q_study = dimse_tag_str(&query_ds, tags::STUDY_INSTANCE_UID);
    let q_acc = dimse_tag_str(&query_ds, tags::ACCESSION_NUMBER);
    let q_req_proc = dimse_tag_str(&query_ds, TAG_REQUESTED_PROC_ID);

    let sps_query = query_ds
        .element_opt(TAG_SPS_SEQUENCE)
        .ok()
        .flatten()
        .and_then(|e| e.items())
        .and_then(|items| items.first());
    let q_station = sps_query.and_then(|s| dimse_tag_str(s, TAG_SPS_STATION_AE));
    let q_modality = sps_query.and_then(|s| dimse_tag_str(s, tags::MODALITY));
    let q_sched_date = sps_query.and_then(|s| dimse_tag_str(s, TAG_SPS_START_DATE));
    let q_sps_id = sps_query.and_then(|s| dimse_tag_str(s, TAG_SPS_ID));

    let items = worklist
        .map(|wl| {
            wl.list(&crate::ups::UpsFilter {
                state: Some(crate::ups::UpsState::Scheduled),
                ..Default::default()
            })
        })
        .unwrap_or_default();

    let mut match_count = 0usize;
    for item in items {
        let station = item.assigned_to.as_deref().unwrap_or(local_ae);
        let acc = item.accession_number.as_deref().unwrap_or("");
        let sched_date = item
            .scheduled_date
            .clone()
            .unwrap_or_else(|| unix_secs_to_dicom_date(item.created_at_unix_secs));

        if let Some(ref p) = q_pid {
            if !dicom_wildcard_match(p, &item.patient_id, false) {
                continue;
            }
        }
        if let Some(ref p) = q_pname {
            if !dicom_wildcard_match(p, &item.patient_name, true) {
                continue;
            }
        }
        if let Some(ref p) = q_study {
            if p != "*" && item.study_instance_uid != *p {
                continue;
            }
        }
        if let Some(ref p) = q_acc {
            if !dicom_wildcard_match(p, acc, false) {
                continue;
            }
        }
        if let Some(ref p) = q_req_proc {
            if !dicom_wildcard_match(p, &item.workitem_uid, false) {
                continue;
            }
        }
        if let Some(ref p) = q_station {
            if !dicom_wildcard_match(p, station, true) {
                continue;
            }
        }
        if let Some(ref p) = q_modality {
            if !dicom_wildcard_match(p, &item.modality, true) {
                continue;
            }
        }
        if let Some(ref p) = q_sched_date {
            if !dicom_date_range_match(p, &sched_date) {
                continue;
            }
        }
        if let Some(ref p) = q_sps_id {
            if !dicom_wildcard_match(p, &item.workitem_uid, false) {
                continue;
            }
        }

        let mut rsp_ds = InMemDicomObject::new_empty();
        put_dimse_str(
            &mut rsp_ds,
            tags::SPECIFIC_CHARACTER_SET,
            VR::CS,
            "ISO_IR 192",
        );
        put_dimse_str(&mut rsp_ds, tags::PATIENT_ID, VR::LO, &item.patient_id);
        put_dimse_str(&mut rsp_ds, tags::PATIENT_NAME, VR::PN, &item.patient_name);
        put_dimse_str(&mut rsp_ds, tags::ACCESSION_NUMBER, VR::SH, acc);
        put_dimse_str(
            &mut rsp_ds,
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            &item.study_instance_uid,
        );
        put_dimse_str(
            &mut rsp_ds,
            TAG_REQUESTED_PROC_ID,
            VR::SH,
            &item.workitem_uid,
        );
        put_dimse_str(
            &mut rsp_ds,
            TAG_REQUESTED_PROC_DESC,
            VR::LO,
            &item.procedure_step_label,
        );

        let mut sps_rsp = InMemDicomObject::new_empty();
        put_dimse_str(&mut sps_rsp, tags::MODALITY, VR::CS, &item.modality);
        put_dimse_str(&mut sps_rsp, TAG_SPS_STATION_AE, VR::AE, station);
        put_dimse_str(&mut sps_rsp, TAG_SPS_START_DATE, VR::DA, &sched_date);
        put_dimse_str(&mut sps_rsp, TAG_SPS_START_TIME, VR::TM, "080000");
        put_dimse_str(&mut sps_rsp, TAG_SPS_ID, VR::SH, &item.workitem_uid);
        put_dimse_str(
            &mut sps_rsp,
            TAG_SPS_DESCRIPTION,
            VR::LO,
            &item.procedure_step_label,
        );
        rsp_ds.put_element(DataElement::new(
            TAG_SPS_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(vec![sps_rsp], Length::UNDEFINED),
        ));

        let encoded = encode_dimse_object_bytes(rsp_ds, MODALITY_WORKLIST_FIND_UID, ts_uid)?;
        send_c_find_rsp(
            stream,
            pc_id,
            MODALITY_WORKLIST_FIND_UID,
            cmd.message_id,
            DIMSE_STATUS_PENDING,
            Some(&encoded),
            peer_max_pdu,
        )
        .await?;
        match_count += 1;
    }

    metrics.record_dimse_command("c_find", "success");
    audit_dimse_command(
        peer,
        calling_ae,
        "c_find_mwl",
        "success",
        match_count,
        false,
    );
    audit.record(
        "dimse_command",
        "success",
        None,
        serde_json::json!({
            "peer": peer.to_string(),
            "calling_ae": calling_ae,
            "command": "c_find_mwl",
            "matches": match_count,
        }),
    );
    send_c_find_rsp(
        stream,
        pc_id,
        MODALITY_WORKLIST_FIND_UID,
        cmd.message_id,
        DIMSE_STATUS_SUCCESS,
        None,
        peer_max_pdu,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_dimse_n_status_rsp<W: AsyncWrite + Unpin>(
    stream: &mut W,
    pc_id: u8,
    command_field: u16,
    sop_class_uid: &str,
    sop_instance_uid: Option<&str>,
    msg_id: Option<u16>,
    status: u16,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let rsp = DimseCommand {
        affected_sop_class_uid: sop_class_uid.to_string(),
        command_field,
        message_id_being_responded_to: msg_id,
        data_set_type: DIMSE_NO_DATASET,
        status: Some(status),
        affected_sop_instance_uid: sop_instance_uid.map(str::to_string),
        ..DimseCommand::default()
    };
    write_pdata_message(
        stream,
        pc_id,
        true,
        &encode_dimse_command(&rsp),
        peer_max_pdu,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_n_create<W: AsyncWrite + Unpin>(
    stream: &mut W,
    pc_id: u8,
    cmd: &DimseCommand,
    ts_uid: &str,
    ds_bytes: Option<&[u8]>,
    config: &DimseConfig,
    peer: SocketAddr,
    calling_ae: &str,
    metrics: &Arc<AppMetrics>,
    audit: &Arc<AuditSink>,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let sop_class = cmd.sop_class_uid();
    if sop_class != MPPS_SOP_CLASS_UID {
        metrics.record_dimse_command("n_create", "failure");
        audit_dimse_command(peer, calling_ae, "n_create", "failure", 0, false);
        return send_dimse_n_status_rsp(
            stream,
            pc_id,
            CMD_N_CREATE_RSP,
            sop_class,
            cmd.affected_sop_instance_uid.as_deref(),
            cmd.message_id,
            DIMSE_STATUS_REFUSED_UNSUPPORTED,
            peer_max_pdu,
        )
        .await;
    }
    let Some(bytes) = ds_bytes else {
        metrics.record_dimse_command("n_create", "failure");
        audit_dimse_command(peer, calling_ae, "n_create", "failure", 0, false);
        return send_dimse_n_status_rsp(
            stream,
            pc_id,
            CMD_N_CREATE_RSP,
            MPPS_SOP_CLASS_UID,
            cmd.affected_sop_instance_uid.as_deref(),
            cmd.message_id,
            DIMSE_STATUS_MISSING_ATTRIBUTE,
            peer_max_pdu,
        )
        .await;
    };
    let ds = match decode_dimse_object_bytes(MPPS_SOP_CLASS_UID, ts_uid, bytes) {
        Ok(ds) => ds,
        Err(err) => {
            tracing::warn!(%peer, calling_ae, error = %err, "invalid MPPS N-CREATE dataset");
            metrics.record_dimse_command("n_create", "failure");
            return send_dimse_n_status_rsp(
                stream,
                pc_id,
                CMD_N_CREATE_RSP,
                MPPS_SOP_CLASS_UID,
                cmd.affected_sop_instance_uid.as_deref(),
                cmd.message_id,
                DIMSE_STATUS_INVALID_ATTRIBUTE_VALUE,
                peer_max_pdu,
            )
            .await;
        }
    };
    let status = match dimse_tag_str(&ds, TAG_PPS_STATUS) {
        Some(raw) => match crate::ups::MppsStatus::parse(&raw) {
            Ok(s) => s,
            Err(_) => {
                metrics.record_dimse_command("n_create", "failure");
                return send_dimse_n_status_rsp(
                    stream,
                    pc_id,
                    CMD_N_CREATE_RSP,
                    MPPS_SOP_CLASS_UID,
                    cmd.affected_sop_instance_uid.as_deref(),
                    cmd.message_id,
                    DIMSE_STATUS_INVALID_ATTRIBUTE_VALUE,
                    peer_max_pdu,
                )
                .await;
            }
        },
        None => crate::ups::MppsStatus::InProgress,
    };
    let sched_item = ds
        .element_opt(TAG_SCHEDULED_STEP_ATTRS_SEQ)
        .ok()
        .flatten()
        .and_then(|e| e.items())
        .and_then(|items| items.first());

    let req = crate::ups::CreateMppsRequest {
        mpps_uid: cmd.affected_sop_instance_uid.clone(),
        status: Some(status),
        calling_ae: calling_ae.to_string(),
        station_ae: dimse_tag_str(&ds, TAG_PPS_STATION_AE),
        modality: dimse_tag_str(&ds, tags::MODALITY),
        patient_id: dimse_tag_str(&ds, tags::PATIENT_ID),
        patient_name: dimse_tag_str(&ds, tags::PATIENT_NAME),
        study_instance_uid: sched_item
            .and_then(|s| dimse_tag_str(s, tags::STUDY_INSTANCE_UID))
            .or_else(|| dimse_tag_str(&ds, tags::STUDY_INSTANCE_UID)),
        accession_number: sched_item
            .and_then(|s| dimse_tag_str(s, tags::ACCESSION_NUMBER))
            .or_else(|| dimse_tag_str(&ds, tags::ACCESSION_NUMBER)),
        requested_procedure_id: sched_item.and_then(|s| dimse_tag_str(s, TAG_REQUESTED_PROC_ID)),
        scheduled_step_id: sched_item.and_then(|s| dimse_tag_str(s, TAG_SPS_ID)),
        procedure_step_id: dimse_tag_str(&ds, TAG_PPS_ID),
        procedure_step_description: dimse_tag_str(&ds, TAG_PPS_DESCRIPTION),
        start_date: dimse_tag_str(&ds, TAG_PPS_START_DATE),
        start_time: dimse_tag_str(&ds, TAG_PPS_START_TIME),
    };

    let Some(ref worklist) = config.worklist else {
        metrics.record_dimse_command("n_create", "failure");
        return send_dimse_n_status_rsp(
            stream,
            pc_id,
            CMD_N_CREATE_RSP,
            MPPS_SOP_CLASS_UID,
            cmd.affected_sop_instance_uid.as_deref(),
            cmd.message_id,
            DIMSE_STATUS_PROCESSING_FAILURE_N,
            peer_max_pdu,
        )
        .await;
    };

    match worklist.create_mpps(req) {
        Ok(rec) => {
            metrics.record_dimse_command("n_create", "success");
            audit_dimse_command(peer, calling_ae, "n_create", "success", 1, false);
            let study_hash = rec
                .study_instance_uid
                .as_deref()
                .map(crate::spool::sha256_hex);
            audit.record(
                "dimse_command",
                "success",
                None,
                serde_json::json!({
                    "peer": peer.to_string(),
                    "calling_ae": calling_ae,
                    "command": "n_create",
                    "status": rec.status.as_str(),
                    "modality": rec.modality,
                    "linked_workitem": rec.linked_workitem_uid.is_some(),
                    "study_uid_sha256": study_hash,
                }),
            );
            if let Some(ref wh) = config.webhooks {
                wh.dispatch_event(
                    "mpps.created",
                    serde_json::json!({
                        "calling_ae": calling_ae,
                        "status": rec.status.as_str(),
                        "modality": rec.modality,
                        "linked_workitem": rec.linked_workitem_uid.is_some(),
                        "study_uid_sha256": study_hash,
                    }),
                );
            }
            send_dimse_n_status_rsp(
                stream,
                pc_id,
                CMD_N_CREATE_RSP,
                MPPS_SOP_CLASS_UID,
                Some(&rec.mpps_uid),
                cmd.message_id,
                DIMSE_STATUS_SUCCESS,
                peer_max_pdu,
            )
            .await
        }
        Err(err) => {
            let code = match err {
                crate::ups::MppsError::DuplicateUid(_) => DIMSE_STATUS_DUPLICATE_SOP_INSTANCE,
                crate::ups::MppsError::InvalidStatus(_) => DIMSE_STATUS_INVALID_ATTRIBUTE_VALUE,
                _ => DIMSE_STATUS_PROCESSING_FAILURE_N,
            };
            metrics.record_dimse_command("n_create", "failure");
            audit_dimse_command(peer, calling_ae, "n_create", "failure", 0, false);
            send_dimse_n_status_rsp(
                stream,
                pc_id,
                CMD_N_CREATE_RSP,
                MPPS_SOP_CLASS_UID,
                cmd.affected_sop_instance_uid.as_deref(),
                cmd.message_id,
                code,
                peer_max_pdu,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_n_set<W: AsyncWrite + Unpin>(
    stream: &mut W,
    pc_id: u8,
    cmd: &DimseCommand,
    ts_uid: &str,
    ds_bytes: Option<&[u8]>,
    config: &DimseConfig,
    peer: SocketAddr,
    calling_ae: &str,
    metrics: &Arc<AppMetrics>,
    audit: &Arc<AuditSink>,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let sop_class = cmd.sop_class_uid();
    if sop_class != MPPS_SOP_CLASS_UID {
        metrics.record_dimse_command("n_set", "failure");
        audit_dimse_command(peer, calling_ae, "n_set", "failure", 0, false);
        return send_dimse_n_status_rsp(
            stream,
            pc_id,
            CMD_N_SET_RSP,
            sop_class,
            cmd.requested_sop_instance_uid.as_deref(),
            cmd.message_id,
            DIMSE_STATUS_REFUSED_UNSUPPORTED,
            peer_max_pdu,
        )
        .await;
    }
    let Some(mpps_uid) = cmd
        .requested_sop_instance_uid
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        metrics.record_dimse_command("n_set", "failure");
        return send_dimse_n_status_rsp(
            stream,
            pc_id,
            CMD_N_SET_RSP,
            MPPS_SOP_CLASS_UID,
            None,
            cmd.message_id,
            DIMSE_STATUS_MISSING_ATTRIBUTE,
            peer_max_pdu,
        )
        .await;
    };
    let Some(bytes) = ds_bytes else {
        metrics.record_dimse_command("n_set", "failure");
        return send_dimse_n_status_rsp(
            stream,
            pc_id,
            CMD_N_SET_RSP,
            MPPS_SOP_CLASS_UID,
            Some(mpps_uid),
            cmd.message_id,
            DIMSE_STATUS_MISSING_ATTRIBUTE,
            peer_max_pdu,
        )
        .await;
    };
    let ds = match decode_dimse_object_bytes(MPPS_SOP_CLASS_UID, ts_uid, bytes) {
        Ok(ds) => ds,
        Err(err) => {
            tracing::warn!(%peer, calling_ae, error = %err, "invalid MPPS N-SET dataset");
            metrics.record_dimse_command("n_set", "failure");
            return send_dimse_n_status_rsp(
                stream,
                pc_id,
                CMD_N_SET_RSP,
                MPPS_SOP_CLASS_UID,
                Some(mpps_uid),
                cmd.message_id,
                DIMSE_STATUS_INVALID_ATTRIBUTE_VALUE,
                peer_max_pdu,
            )
            .await;
        }
    };
    let status = match dimse_tag_str(&ds, TAG_PPS_STATUS) {
        Some(raw) => match crate::ups::MppsStatus::parse(&raw) {
            Ok(s) => Some(s),
            Err(_) => {
                metrics.record_dimse_command("n_set", "failure");
                return send_dimse_n_status_rsp(
                    stream,
                    pc_id,
                    CMD_N_SET_RSP,
                    MPPS_SOP_CLASS_UID,
                    Some(mpps_uid),
                    cmd.message_id,
                    DIMSE_STATUS_INVALID_ATTRIBUTE_VALUE,
                    peer_max_pdu,
                )
                .await;
            }
        },
        None => None,
    };
    let mut performed_series = Vec::new();
    if let Some(items) = ds
        .element_opt(TAG_PERFORMED_SERIES_SEQ)
        .ok()
        .flatten()
        .and_then(|e| e.items())
    {
        for item in items {
            let series_instance_uid =
                dimse_tag_str(item, tags::SERIES_INSTANCE_UID).unwrap_or_default();
            if series_instance_uid.is_empty() {
                continue;
            }
            let referenced_instance_count = item
                .element_opt(TAG_REFERENCED_IMAGE_SEQ)
                .ok()
                .flatten()
                .and_then(|e| e.items())
                .map_or(0, |v| v.len());
            performed_series.push(crate::ups::MppsPerformedSeries {
                series_instance_uid,
                series_description: dimse_tag_str(item, tags::SERIES_DESCRIPTION),
                protocol_name: dimse_tag_str(item, TAG_PROTOCOL_NAME),
                performing_physician: dimse_tag_str(item, TAG_PERFORMING_PHYSICIAN),
                referenced_instance_count,
            });
        }
    }

    let Some(ref worklist) = config.worklist else {
        metrics.record_dimse_command("n_set", "failure");
        return send_dimse_n_status_rsp(
            stream,
            pc_id,
            CMD_N_SET_RSP,
            MPPS_SOP_CLASS_UID,
            Some(mpps_uid),
            cmd.message_id,
            DIMSE_STATUS_PROCESSING_FAILURE_N,
            peer_max_pdu,
        )
        .await;
    };

    match worklist.update_mpps(
        mpps_uid,
        crate::ups::UpdateMppsRequest {
            status,
            end_date: dimse_tag_str(&ds, TAG_PPS_END_DATE),
            end_time: dimse_tag_str(&ds, TAG_PPS_END_TIME),
            performed_series,
        },
    ) {
        Ok(rec) => {
            let total_instances: usize = rec
                .performed_series
                .iter()
                .map(|s| s.referenced_instance_count)
                .sum();
            let study_hash = rec
                .study_instance_uid
                .as_deref()
                .map(crate::spool::sha256_hex);
            metrics.record_dimse_command("n_set", "success");
            audit_dimse_command(peer, calling_ae, "n_set", "success", 1, false);
            audit.record(
                "dimse_command",
                "success",
                None,
                serde_json::json!({
                    "peer": peer.to_string(),
                    "calling_ae": calling_ae,
                    "command": "n_set",
                    "status": rec.status.as_str(),
                    "performed_series_count": rec.performed_series.len(),
                    "performed_instance_count": total_instances,
                    "linked_workitem": rec.linked_workitem_uid.is_some(),
                    "study_uid_sha256": study_hash,
                }),
            );
            if let Some(ref wh) = config.webhooks {
                wh.dispatch_event(
                    "mpps.updated",
                    serde_json::json!({
                        "calling_ae": calling_ae,
                        "status": rec.status.as_str(),
                        "performed_series_count": rec.performed_series.len(),
                        "performed_instance_count": total_instances,
                        "linked_workitem": rec.linked_workitem_uid.is_some(),
                        "study_uid_sha256": study_hash,
                    }),
                );
            }
            send_dimse_n_status_rsp(
                stream,
                pc_id,
                CMD_N_SET_RSP,
                MPPS_SOP_CLASS_UID,
                Some(&rec.mpps_uid),
                cmd.message_id,
                DIMSE_STATUS_SUCCESS,
                peer_max_pdu,
            )
            .await
        }
        Err(err) => {
            let code = match err {
                crate::ups::MppsError::NotFound(_) => DIMSE_STATUS_NO_SUCH_OBJECT_INSTANCE,
                crate::ups::MppsError::InvalidStatus(_) => DIMSE_STATUS_INVALID_ATTRIBUTE_VALUE,
                _ => DIMSE_STATUS_PROCESSING_FAILURE_N,
            };
            metrics.record_dimse_command("n_set", "failure");
            audit_dimse_command(peer, calling_ae, "n_set", "failure", 0, false);
            send_dimse_n_status_rsp(
                stream,
                pc_id,
                CMD_N_SET_RSP,
                MPPS_SOP_CLASS_UID,
                Some(mpps_uid),
                cmd.message_id,
                code,
                peer_max_pdu,
            )
            .await
        }
    }
}

/// Builds a DICOM MPPS `N-CREATE-RQ` dataset (`IN PROGRESS`).
#[allow(clippy::too_many_arguments)]
pub fn build_mpps_create_dataset(
    station_ae: &str,
    modality: &str,
    patient_id: &str,
    patient_name: &str,
    study_instance_uid: &str,
    accession_number: &str,
    requested_procedure_id: &str,
    start_date: &str,
    start_time: &str,
) -> InMemDicomObject {
    let mut ds = InMemDicomObject::new_empty();
    put_dimse_str(&mut ds, TAG_PPS_STATUS, VR::CS, "IN PROGRESS");
    put_dimse_str(&mut ds, TAG_PPS_STATION_AE, VR::AE, station_ae);
    put_dimse_str(&mut ds, tags::MODALITY, VR::CS, modality);
    put_dimse_str(&mut ds, tags::PATIENT_ID, VR::LO, patient_id);
    put_dimse_str(&mut ds, tags::PATIENT_NAME, VR::PN, patient_name);
    put_dimse_str(&mut ds, TAG_PPS_START_DATE, VR::DA, start_date);
    put_dimse_str(&mut ds, TAG_PPS_START_TIME, VR::TM, start_time);
    put_dimse_str(&mut ds, TAG_PPS_ID, VR::SH, requested_procedure_id);

    let mut ssa = InMemDicomObject::new_empty();
    put_dimse_str(
        &mut ssa,
        tags::STUDY_INSTANCE_UID,
        VR::UI,
        study_instance_uid,
    );
    put_dimse_str(&mut ssa, tags::ACCESSION_NUMBER, VR::SH, accession_number);
    put_dimse_str(
        &mut ssa,
        TAG_REQUESTED_PROC_ID,
        VR::SH,
        requested_procedure_id,
    );
    put_dimse_str(&mut ssa, TAG_SPS_ID, VR::SH, requested_procedure_id);
    ds.put_element(DataElement::new(
        TAG_SCHEDULED_STEP_ATTRS_SEQ,
        VR::SQ,
        DataSetSequence::new(vec![ssa], Length::UNDEFINED),
    ));
    ds
}

/// Builds a DICOM MPPS `N-SET-RQ` dataset (`COMPLETED` / `DISCONTINUED`).
pub fn build_mpps_set_dataset(
    status: &str,
    end_date: &str,
    end_time: &str,
    performed_series: &[crate::ups::MppsPerformedSeries],
) -> InMemDicomObject {
    let mut ds = InMemDicomObject::new_empty();
    put_dimse_str(&mut ds, TAG_PPS_STATUS, VR::CS, status);
    put_dimse_str(&mut ds, TAG_PPS_END_DATE, VR::DA, end_date);
    put_dimse_str(&mut ds, TAG_PPS_END_TIME, VR::TM, end_time);
    if !performed_series.is_empty() {
        let items: Vec<InMemDicomObject> = performed_series
            .iter()
            .map(|s| {
                let mut item = InMemDicomObject::new_empty();
                put_dimse_str(
                    &mut item,
                    tags::SERIES_INSTANCE_UID,
                    VR::UI,
                    &s.series_instance_uid,
                );
                if let Some(ref desc) = s.series_description {
                    put_dimse_str(&mut item, tags::SERIES_DESCRIPTION, VR::LO, desc);
                }
                if let Some(ref proto) = s.protocol_name {
                    put_dimse_str(&mut item, TAG_PROTOCOL_NAME, VR::LO, proto);
                }
                if let Some(ref phys) = s.performing_physician {
                    put_dimse_str(&mut item, TAG_PERFORMING_PHYSICIAN, VR::PN, phys);
                }
                if s.referenced_instance_count > 0 {
                    let ref_imgs: Vec<InMemDicomObject> = (0..s.referenced_instance_count)
                        .map(|idx| {
                            let mut img = InMemDicomObject::new_empty();
                            put_dimse_str(
                                &mut img,
                                TAG_REFERENCED_SOP_CLASS_UID,
                                VR::UI,
                                "1.2.840.10008.5.1.4.1.1.2",
                            );
                            put_dimse_str(
                                &mut img,
                                TAG_REFERENCED_SOP_INSTANCE_UID,
                                VR::UI,
                                &format!("{}.{}", s.series_instance_uid, idx + 1),
                            );
                            img
                        })
                        .collect();
                    item.put_element(DataElement::new(
                        TAG_REFERENCED_IMAGE_SEQ,
                        VR::SQ,
                        DataSetSequence::new(ref_imgs, Length::UNDEFINED),
                    ));
                }
                item
            })
            .collect();
        ds.put_element(DataElement::new(
            TAG_PERFORMED_SERIES_SEQ,
            VR::SQ,
            DataSetSequence::new(items, Length::UNDEFINED),
        ));
    }
    ds
}

/// Sends a DICOM MPPS `N-CREATE-RQ` to `addr` and returns the created `SOPInstanceUID` on success.
pub async fn send_mpps_n_create(
    addr: SocketAddr,
    calling_ae: &str,
    called_ae: &str,
    mpps_uid: Option<&str>,
    dataset: &InMemDicomObject,
) -> Result<String, DimseError> {
    let rq = build_single_sop_rq(calling_ae, called_ae, MPPS_SOP_CLASS_UID)?;
    let (mut stream, ac) = scu_open_association(addr, &rq).await?;
    let accepted = ac
        .presentation_contexts
        .iter()
        .find(|pc| pc.result == 0)
        .ok_or_else(|| DimseError::Protocol("MPPS presentation context rejected".to_string()))?;
    let ts_uid = accepted
        .transfer_syntax
        .as_deref()
        .unwrap_or("1.2.840.10008.1.2.1");
    let ds_bytes = encode_dimse_object_bytes(dataset.clone(), MPPS_SOP_CLASS_UID, ts_uid)?;
    let cmd = DimseCommand {
        affected_sop_class_uid: MPPS_SOP_CLASS_UID.to_string(),
        command_field: CMD_N_CREATE_RQ,
        message_id: Some(1),
        data_set_type: DIMSE_DATASET_PRESENT,
        affected_sop_instance_uid: mpps_uid.map(str::to_string),
        ..DimseCommand::default()
    };
    write_pdata_message(
        &mut stream,
        accepted.id,
        true,
        &encode_dimse_command(&cmd),
        ac.max_pdu_length,
    )
    .await?;
    write_pdata_message(
        &mut stream,
        accepted.id,
        false,
        &ds_bytes,
        ac.max_pdu_length,
    )
    .await?;

    let read_cfg = DimseConfig::default();
    let (_, rsp, _) = read_dimse_message(&mut stream, &read_cfg)
        .await?
        .ok_or_else(|| {
            DimseError::Protocol("association closed before N-CREATE-RSP".to_string())
        })?;
    write_pdu(&mut stream, PDU_RELEASE_RQ, &[0u8; 4]).await?;
    let _ = read_pdu(&mut stream, 1024).await;
    let status = rsp.status.unwrap_or(DIMSE_STATUS_PROCESSING_FAILURE_N);
    if status != DIMSE_STATUS_SUCCESS {
        return Err(DimseError::Protocol(format!(
            "MPPS N-CREATE-RSP failed with status 0x{status:04X}"
        )));
    }
    Ok(rsp
        .affected_sop_instance_uid
        .or_else(|| mpps_uid.map(str::to_string))
        .unwrap_or_default())
}

/// Sends a DICOM MPPS `N-SET-RQ` to `addr` to update or finalize an existing MPPS instance.
pub async fn send_mpps_n_set(
    addr: SocketAddr,
    calling_ae: &str,
    called_ae: &str,
    mpps_uid: &str,
    dataset: &InMemDicomObject,
) -> Result<(), DimseError> {
    let rq = build_single_sop_rq(calling_ae, called_ae, MPPS_SOP_CLASS_UID)?;
    let (mut stream, ac) = scu_open_association(addr, &rq).await?;
    let accepted = ac
        .presentation_contexts
        .iter()
        .find(|pc| pc.result == 0)
        .ok_or_else(|| DimseError::Protocol("MPPS presentation context rejected".to_string()))?;
    let ts_uid = accepted
        .transfer_syntax
        .as_deref()
        .unwrap_or("1.2.840.10008.1.2.1");
    let ds_bytes = encode_dimse_object_bytes(dataset.clone(), MPPS_SOP_CLASS_UID, ts_uid)?;
    let cmd = DimseCommand {
        affected_sop_class_uid: String::new(),
        requested_sop_class_uid: Some(MPPS_SOP_CLASS_UID.to_string()),
        command_field: CMD_N_SET_RQ,
        message_id: Some(1),
        data_set_type: DIMSE_DATASET_PRESENT,
        requested_sop_instance_uid: Some(mpps_uid.to_string()),
        ..DimseCommand::default()
    };
    write_pdata_message(
        &mut stream,
        accepted.id,
        true,
        &encode_dimse_command(&cmd),
        ac.max_pdu_length,
    )
    .await?;
    write_pdata_message(
        &mut stream,
        accepted.id,
        false,
        &ds_bytes,
        ac.max_pdu_length,
    )
    .await?;

    let read_cfg = DimseConfig::default();
    let (_, rsp, _) = read_dimse_message(&mut stream, &read_cfg)
        .await?
        .ok_or_else(|| DimseError::Protocol("association closed before N-SET-RSP".to_string()))?;
    write_pdu(&mut stream, PDU_RELEASE_RQ, &[0u8; 4]).await?;
    let _ = read_pdu(&mut stream, 1024).await;
    let status = rsp.status.unwrap_or(DIMSE_STATUS_PROCESSING_FAILURE_N);
    if status != DIMSE_STATUS_SUCCESS {
        return Err(DimseError::Protocol(format!(
            "MPPS N-SET-RSP failed with status 0x{status:04X}"
        )));
    }
    Ok(())
}
