use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;

use dicom_core::{DataElement, PrimitiveValue, VR};
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::audit::AuditSink;
use crate::metrics::{audit_dimse_command, AppMetrics};
use crate::part10::{
    encode_reconstructed_dimse_dataset, encode_reconstructed_part10, Part10TransferSyntax,
};
use crate::qido::{filter_instances, filter_series, filter_studies, QidoQuery};
use crate::store::{DicomLanceStore, ResolvedInstanceHandle};

use super::mwl_mpps::handle_mwl_c_find;
use super::pdu::*;
use super::*;

pub(super) async fn send_c_find_rsp<W: AsyncWrite + Unpin>(
    stream: &mut W,
    pc_id: u8,
    sop_class: &str,
    msg_id: Option<u16>,
    status: u16,
    dataset_bytes: Option<&[u8]>,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let rsp = DimseCommand {
        affected_sop_class_uid: sop_class.to_string(),
        command_field: CMD_C_FIND_RSP,
        message_id: None,
        message_id_being_responded_to: msg_id,
        move_destination: None,
        priority: None,
        data_set_type: if dataset_bytes.is_some() {
            DIMSE_DATASET_PRESENT
        } else {
            DIMSE_NO_DATASET
        },
        status: Some(status),
        affected_sop_instance_uid: None,
        number_of_remaining_subops: None,
        number_of_completed_subops: None,
        number_of_failed_subops: None,
        number_of_warning_subops: None,
        ..DimseCommand::default()
    };
    write_pdata_message(
        stream,
        pc_id,
        true,
        &encode_dimse_command(&rsp),
        peer_max_pdu,
    )
    .await?;
    if let Some(ds) = dataset_bytes {
        write_pdata_message(stream, pc_id, false, ds, peer_max_pdu).await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_c_get_rsp<W: AsyncWrite + Unpin>(
    stream: &mut W,
    pc_id: u8,
    sop_class: &str,
    msg_id: Option<u16>,
    status: u16,
    remaining: u16,
    completed: u16,
    failed: u16,
    warning: u16,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let rsp = DimseCommand {
        affected_sop_class_uid: sop_class.to_string(),
        command_field: CMD_C_GET_RSP,
        message_id: None,
        message_id_being_responded_to: msg_id,
        move_destination: None,
        priority: None,
        data_set_type: DIMSE_NO_DATASET,
        status: Some(status),
        affected_sop_instance_uid: None,
        number_of_remaining_subops: Some(remaining),
        number_of_completed_subops: Some(completed),
        number_of_failed_subops: Some(failed),
        number_of_warning_subops: Some(warning),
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
pub(super) async fn send_c_move_rsp<W: AsyncWrite + Unpin>(
    stream: &mut W,
    pc_id: u8,
    sop_class: &str,
    msg_id: Option<u16>,
    status: u16,
    remaining: u16,
    completed: u16,
    failed: u16,
    warning: u16,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let rsp = DimseCommand {
        affected_sop_class_uid: sop_class.to_string(),
        command_field: CMD_C_MOVE_RSP,
        message_id: None,
        message_id_being_responded_to: msg_id,
        move_destination: None,
        priority: None,
        data_set_type: DIMSE_NO_DATASET,
        status: Some(status),
        affected_sop_instance_uid: None,
        number_of_remaining_subops: Some(remaining),
        number_of_completed_subops: Some(completed),
        number_of_failed_subops: Some(failed),
        number_of_warning_subops: Some(warning),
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
pub(super) async fn handle_c_find<W: AsyncWrite + Unpin>(
    stream: &mut W,
    pc_id: u8,
    cmd: &DimseCommand,
    ts_uid: &str,
    ds_bytes: &[u8],
    local_ae: &str,
    store: &Arc<DicomLanceStore>,
    worklist: Option<&Arc<crate::ups::UpsWorklist>>,
    peer: SocketAddr,
    calling_ae: &str,
    metrics: &Arc<AppMetrics>,
    audit: &Arc<AuditSink>,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    if cmd.affected_sop_class_uid == MODALITY_WORKLIST_FIND_UID {
        return handle_mwl_c_find(
            stream,
            pc_id,
            cmd,
            ts_uid,
            ds_bytes,
            local_ae,
            worklist,
            peer,
            calling_ae,
            metrics,
            audit,
            peer_max_pdu,
        )
        .await;
    }

    let query_ds = match decode_dimse_object_bytes(&cmd.affected_sop_class_uid, ts_uid, ds_bytes) {
        Ok(ds) => ds,
        Err(err) => {
            tracing::warn!(%err, "failed parsing C-FIND query dataset");
            metrics.record_dimse_command("c_find", "failure");
            audit_dimse_command(peer, calling_ae, "c_find", "failure", 0, false);
            return send_c_find_rsp(
                stream,
                pc_id,
                &cmd.affected_sop_class_uid,
                cmd.message_id,
                DIMSE_STATUS_INVALID_ATTRIBUTE,
                None,
                peer_max_pdu,
            )
            .await;
        }
    };

    let level = dimse_tag_str(&query_ds, tags::QUERY_RETRIEVE_LEVEL)
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_default();
    let level_valid = matches!(level.as_str(), "STUDY" | "SERIES" | "IMAGE")
        || (level == "PATIENT" && cmd.affected_sop_class_uid == PATIENT_ROOT_QR_FIND_UID);
    if !level_valid {
        metrics.record_dimse_command("c_find", "failure");
        audit_dimse_command(peer, calling_ae, "c_find", "failure", 0, false);
        return send_c_find_rsp(
            stream,
            pc_id,
            &cmd.affected_sop_class_uid,
            cmd.message_id,
            DIMSE_STATUS_INVALID_ATTRIBUTE,
            None,
            peer_max_pdu,
        )
        .await;
    }

    let q = match qido_query_from_dimse_dataset(&query_ds) {
        Ok(q) => q,
        Err(_) => {
            metrics.record_dimse_command("c_find", "failure");
            audit_dimse_command(peer, calling_ae, "c_find", "failure", 0, false);
            return send_c_find_rsp(
                stream,
                pc_id,
                &cmd.affected_sop_class_uid,
                cmd.message_id,
                DIMSE_STATUS_INVALID_ATTRIBUTE,
                None,
                peer_max_pdu,
            )
            .await;
        }
    };

    let exact_pid = q
        .patient_id
        .as_deref()
        .filter(|p| !p.contains('*') && !p.contains('?') && !q.fuzzy_matching);

    let mut matches: Vec<InMemDicomObject> = Vec::new();
    match level.as_str() {
        "PATIENT" => {
            let rows = store
                .query_series_rows(
                    QidoQuery::single_exact_uid(q.study_instance_uid.as_deref()),
                    q.exact_modality_filter(),
                    exact_pid,
                )
                .await
                .map_err(|e| DimseError::Protocol(e.to_string()))?;
            let studies = filter_studies(DicomLanceStore::group_studies(rows), &q);
            let mut by_patient: BTreeMap<String, (String, usize)> = BTreeMap::new();
            for st in studies {
                by_patient
                    .entry(st.patient_id)
                    .and_modify(|e| e.1 += 1)
                    .or_insert((st.patient_name, 1));
            }
            for (pid, (pname, study_cnt)) in by_patient {
                let mut obj = InMemDicomObject::new_empty();
                put_dimse_str(&mut obj, tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192");
                put_dimse_str(&mut obj, tags::QUERY_RETRIEVE_LEVEL, VR::CS, "PATIENT");
                put_dimse_str(&mut obj, tags::RETRIEVE_AE_TITLE, VR::AE, local_ae);
                put_dimse_str(&mut obj, tags::PATIENT_ID, VR::LO, &pid);
                put_dimse_str(&mut obj, tags::PATIENT_NAME, VR::PN, &pname);
                put_dimse_is(
                    &mut obj,
                    tags::NUMBER_OF_PATIENT_RELATED_STUDIES,
                    study_cnt as i32,
                );
                matches.push(obj);
            }
        }
        "STUDY" => {
            let rows = store
                .query_series_rows(
                    QidoQuery::single_exact_uid(q.study_instance_uid.as_deref()),
                    q.exact_modality_filter(),
                    exact_pid,
                )
                .await
                .map_err(|e| DimseError::Protocol(e.to_string()))?;
            let studies = filter_studies(DicomLanceStore::group_studies(rows), &q);
            for st in studies {
                let instance_total: i32 = st.series.iter().map(|sr| sr.instance_count.max(0)).sum();
                let mut obj = InMemDicomObject::new_empty();
                put_dimse_str(&mut obj, tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192");
                put_dimse_str(&mut obj, tags::QUERY_RETRIEVE_LEVEL, VR::CS, "STUDY");
                put_dimse_str(&mut obj, tags::RETRIEVE_AE_TITLE, VR::AE, local_ae);
                put_dimse_str(
                    &mut obj,
                    tags::STUDY_INSTANCE_UID,
                    VR::UI,
                    &st.study_instance_uid,
                );
                put_dimse_str(&mut obj, tags::PATIENT_ID, VR::LO, &st.patient_id);
                put_dimse_str(&mut obj, tags::PATIENT_NAME, VR::PN, &st.patient_name);
                put_dimse_str(
                    &mut obj,
                    tags::ACCESSION_NUMBER,
                    VR::SH,
                    &st.accession_number,
                );
                put_dimse_str(&mut obj, tags::STUDY_DATE, VR::DA, &st.study_date);
                put_dimse_str(
                    &mut obj,
                    tags::STUDY_DESCRIPTION,
                    VR::LO,
                    &st.study_description,
                );
                if !st.modalities.is_empty() {
                    obj.put_element(DataElement::new(
                        tags::MODALITIES_IN_STUDY,
                        VR::CS,
                        PrimitiveValue::from(st.modalities.join("\\")),
                    ));
                }
                if let Some(body_part) = st
                    .series
                    .iter()
                    .find(|sr| !sr.body_part_examined.trim().is_empty())
                    .map(|sr| sr.body_part_examined.trim())
                {
                    put_dimse_str(&mut obj, tags::BODY_PART_EXAMINED, VR::CS, body_part);
                }
                put_dimse_is(
                    &mut obj,
                    tags::NUMBER_OF_STUDY_RELATED_SERIES,
                    st.series.len() as i32,
                );
                put_dimse_is(
                    &mut obj,
                    tags::NUMBER_OF_STUDY_RELATED_INSTANCES,
                    instance_total,
                );
                matches.push(obj);
            }
        }
        "SERIES" => {
            let rows = store
                .query_series_rows(
                    QidoQuery::single_exact_uid(q.study_instance_uid.as_deref()),
                    q.exact_modality_filter(),
                    exact_pid,
                )
                .await
                .map_err(|e| DimseError::Protocol(e.to_string()))?;
            for ser in filter_series(rows, &q) {
                let mut obj = InMemDicomObject::new_empty();
                put_dimse_str(&mut obj, tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192");
                put_dimse_str(&mut obj, tags::QUERY_RETRIEVE_LEVEL, VR::CS, "SERIES");
                put_dimse_str(&mut obj, tags::RETRIEVE_AE_TITLE, VR::AE, local_ae);
                put_dimse_str(
                    &mut obj,
                    tags::STUDY_INSTANCE_UID,
                    VR::UI,
                    &ser.study_instance_uid,
                );
                put_dimse_str(
                    &mut obj,
                    tags::SERIES_INSTANCE_UID,
                    VR::UI,
                    &ser.series_instance_uid,
                );
                put_dimse_str(&mut obj, tags::MODALITY, VR::CS, &ser.modality);
                put_dimse_is(&mut obj, tags::SERIES_NUMBER, ser.series_number);
                put_dimse_str(
                    &mut obj,
                    tags::SERIES_DESCRIPTION,
                    VR::LO,
                    &ser.series_description,
                );
                put_dimse_str(
                    &mut obj,
                    tags::BODY_PART_EXAMINED,
                    VR::CS,
                    &ser.body_part_examined,
                );
                put_dimse_is(
                    &mut obj,
                    tags::NUMBER_OF_SERIES_RELATED_INSTANCES,
                    ser.instance_count,
                );
                put_dimse_str(&mut obj, tags::PATIENT_ID, VR::LO, &ser.patient_id);
                put_dimse_str(&mut obj, tags::PATIENT_NAME, VR::PN, &ser.patient_name);
                put_dimse_str(&mut obj, tags::STUDY_DATE, VR::DA, &ser.study_date);
                matches.push(obj);
            }
        }
        "IMAGE" => {
            let rows = store
                .query_instances(
                    QidoQuery::single_exact_uid(q.study_instance_uid.as_deref()),
                    QidoQuery::single_exact_uid(q.series_instance_uid.as_deref()),
                    QidoQuery::single_exact_uid(q.sop_instance_uid.as_deref()),
                    QidoQuery::single_exact_uid(q.sop_class_uid.as_deref()),
                    q.instance_number,
                )
                .await
                .map_err(|e| DimseError::Protocol(e.to_string()))?;
            for inst in filter_instances(rows, &q) {
                let mut obj = InMemDicomObject::new_empty();
                put_dimse_str(&mut obj, tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192");
                put_dimse_str(&mut obj, tags::QUERY_RETRIEVE_LEVEL, VR::CS, "IMAGE");
                put_dimse_str(&mut obj, tags::RETRIEVE_AE_TITLE, VR::AE, local_ae);
                put_dimse_str(
                    &mut obj,
                    tags::STUDY_INSTANCE_UID,
                    VR::UI,
                    &inst.study_instance_uid,
                );
                put_dimse_str(
                    &mut obj,
                    tags::SERIES_INSTANCE_UID,
                    VR::UI,
                    &inst.series_instance_uid,
                );
                put_dimse_str(
                    &mut obj,
                    tags::SOP_INSTANCE_UID,
                    VR::UI,
                    &inst.sop_instance_uid,
                );
                put_dimse_str(&mut obj, tags::SOP_CLASS_UID, VR::UI, &inst.sop_class_uid);
                put_dimse_is(&mut obj, tags::INSTANCE_NUMBER, inst.instance_number);
                put_dimse_is(&mut obj, tags::NUMBER_OF_FRAMES, inst.number_of_frames);
                obj.put_element(DataElement::new(
                    tags::ROWS,
                    VR::US,
                    PrimitiveValue::from(inst.rows.max(0) as u16),
                ));
                obj.put_element(DataElement::new(
                    tags::COLUMNS,
                    VR::US,
                    PrimitiveValue::from(inst.columns.max(0) as u16),
                ));
                put_dimse_str(&mut obj, tags::MODALITY, VR::CS, &inst.modality);
                put_dimse_is(&mut obj, tags::SERIES_NUMBER, inst.series_number);
                put_dimse_str(&mut obj, tags::PATIENT_ID, VR::LO, &inst.patient_id);
                put_dimse_str(&mut obj, tags::PATIENT_NAME, VR::PN, &inst.patient_name);
                matches.push(obj);
            }
        }
        _ => {}
    }

    let match_count = matches.len();
    for obj in matches {
        let rsp_ds = encode_dimse_object_bytes(obj, &cmd.affected_sop_class_uid, ts_uid)?;
        send_c_find_rsp(
            stream,
            pc_id,
            &cmd.affected_sop_class_uid,
            cmd.message_id,
            DIMSE_STATUS_PENDING,
            Some(&rsp_ds),
            peer_max_pdu,
        )
        .await?;
    }

    metrics.record_dimse_command("c_find", "success");
    audit_dimse_command(peer, calling_ae, "c_find", "success", match_count, false);
    send_c_find_rsp(
        stream,
        pc_id,
        &cmd.affected_sop_class_uid,
        cmd.message_id,
        DIMSE_STATUS_SUCCESS,
        None,
        peer_max_pdu,
    )
    .await
}

fn split_uid_list(raw: Option<String>) -> Vec<String> {
    raw.unwrap_or_default()
        .split('\\')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "*")
        .map(str::to_string)
        .collect()
}

async fn resolve_qr_instances(
    store: &Arc<DicomLanceStore>,
    sop_class_uid: &str,
    ts_uid: &str,
    ds_bytes: &[u8],
) -> Result<Result<Vec<(Arc<lance::Dataset>, ResolvedInstanceHandle)>, u16>, DimseError> {
    let query_ds = match decode_dimse_object_bytes(sop_class_uid, ts_uid, ds_bytes) {
        Ok(ds) => ds,
        Err(err) => {
            tracing::warn!(%err, "failed parsing C-GET/C-MOVE identifier dataset");
            return Ok(Err(DIMSE_STATUS_INVALID_ATTRIBUTE));
        }
    };

    let level = dimse_tag_str(&query_ds, tags::QUERY_RETRIEVE_LEVEL)
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_default();
    if !matches!(level.as_str(), "STUDY" | "SERIES" | "IMAGE") {
        return Ok(Err(DIMSE_STATUS_INVALID_ATTRIBUTE));
    }

    let mut study_uids = split_uid_list(dimse_tag_str(&query_ds, tags::STUDY_INSTANCE_UID));
    let series_uids = split_uid_list(dimse_tag_str(&query_ds, tags::SERIES_INSTANCE_UID));
    let sop_uids = split_uid_list(dimse_tag_str(&query_ds, tags::SOP_INSTANCE_UID));

    if study_uids.is_empty() && series_uids.is_empty() && sop_uids.is_empty() {
        return Ok(Err(DIMSE_STATUS_INVALID_ATTRIBUTE));
    }

    if study_uids.is_empty() {
        let instances = store
            .query_instances(
                None,
                (series_uids.len() == 1).then(|| series_uids[0].as_str()),
                (sop_uids.len() == 1).then(|| sop_uids[0].as_str()),
                None,
                None,
            )
            .await
            .map_err(|e| DimseError::Protocol(e.to_string()))?;
        let mut seen = HashMap::new();
        for inst in instances {
            if !series_uids.is_empty()
                && !series_uids.iter().any(|s| s == &inst.series_instance_uid)
            {
                continue;
            }
            if !sop_uids.is_empty() && !sop_uids.iter().any(|s| s == &inst.sop_instance_uid) {
                continue;
            }
            if seen.insert(inst.study_instance_uid.clone(), ()).is_none() {
                study_uids.push(inst.study_instance_uid);
            }
        }
    }

    let series_opt = (series_uids.len() == 1).then(|| series_uids[0].as_str());
    let sop_opt = (sop_uids.len() == 1).then(|| sop_uids[0].as_str());

    let mut resolved_batches: Vec<(Arc<lance::Dataset>, ResolvedInstanceHandle)> = Vec::new();
    for st_uid in &study_uids {
        match store
            .resolve_instance_handles(st_uid, series_opt, sop_opt)
            .await
        {
            Ok((ds, handles)) => {
                for h in handles {
                    if !series_uids.is_empty()
                        && !series_uids.iter().any(|s| s == &h.series_instance_uid)
                    {
                        continue;
                    }
                    if !sop_uids.is_empty() && !sop_uids.iter().any(|s| s == &h.sop_instance_uid) {
                        continue;
                    }
                    resolved_batches.push((Arc::clone(&ds), h));
                }
            }
            Err(crate::store::StoreError::NotFound(_)) => {}
            Err(err) => return Err(DimseError::Protocol(err.to_string())),
        }
    }

    Ok(Ok(resolved_batches))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_c_get<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    pc_id: u8,
    cmd: &DimseCommand,
    ts_uid: &str,
    ds_bytes: &[u8],
    pc_contexts: &HashMap<u8, (String, String)>,
    store: &Arc<DicomLanceStore>,
    config: &DimseConfig,
    peer: SocketAddr,
    calling_ae: &str,
    metrics: &Arc<AppMetrics>,
    audit: &Arc<AuditSink>,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let resolved_batches =
        match resolve_qr_instances(store, &cmd.affected_sop_class_uid, ts_uid, ds_bytes).await? {
            Ok(list) => list,
            Err(status) => {
                metrics.record_dimse_command("c_get", "failure");
                audit_dimse_command(peer, calling_ae, "c_get", "failure", 0, false);
                audit.record(
                    "dimse_command",
                    "failure",
                    None,
                    serde_json::json!({
                        "peer": peer.to_string(),
                        "calling_ae": calling_ae,
                        "command": "c_get",
                        "count": 0,
                    }),
                );
                return send_c_get_rsp(
                    stream,
                    pc_id,
                    &cmd.affected_sop_class_uid,
                    cmd.message_id,
                    status,
                    0,
                    0,
                    0,
                    0,
                    peer_max_pdu,
                )
                .await;
            }
        };

    let total = resolved_batches.len();
    if total == 0 {
        metrics.record_dimse_command("c_get", "success");
        audit_dimse_command(peer, calling_ae, "c_get", "success", 0, false);
        return send_c_get_rsp(
            stream,
            pc_id,
            &cmd.affected_sop_class_uid,
            cmd.message_id,
            DIMSE_STATUS_SUCCESS,
            0,
            0,
            0,
            0,
            peer_max_pdu,
        )
        .await;
    }

    let mut completed: u16 = 0;
    let mut failed: u16 = 0;
    let mut warning: u16 = 0;
    let mut cancelled = false;

    for (idx, (dataset, handle)) in resolved_batches.iter().enumerate() {
        if cancelled {
            break;
        }
        let Some((store_pc_id, syntax)) =
            select_storage_pc_for_instance(pc_contexts, &handle.sop_class_uid)
        else {
            tracing::warn!(
                sop_class = %handle.sop_class_uid,
                sop_instance = %handle.sop_instance_uid,
                "no accepted storage presentation context for C-GET sub-operation"
            );
            failed = failed.saturating_add(1);
            let remaining = total.saturating_sub(idx + 1).min(u16::MAX as usize) as u16;
            if remaining > 0 {
                send_c_get_rsp(
                    stream,
                    pc_id,
                    &cmd.affected_sop_class_uid,
                    cmd.message_id,
                    DIMSE_STATUS_PENDING,
                    remaining,
                    completed,
                    failed,
                    warning,
                    peer_max_pdu,
                )
                .await?;
            }
            continue;
        };

        let encoded = match DicomLanceStore::read_resolved_instance(dataset, handle).await {
            Ok(input) => tokio::task::spawn_blocking(move || {
                encode_reconstructed_dimse_dataset(&input, syntax)
            })
            .await
            .map_err(|e| DimseError::Protocol(e.to_string()))?
            .map_err(DimseError::Protocol),
            Err(err) => Err(DimseError::Protocol(err.to_string())),
        };

        match encoded {
            Ok(ds_payload) => {
                let sub_msg_id = ((idx % (u16::MAX as usize)) + 1) as u16;
                let sub_cmd = DimseCommand {
                    affected_sop_class_uid: handle.sop_class_uid.clone(),
                    command_field: CMD_C_STORE_RQ,
                    message_id: Some(sub_msg_id),
                    message_id_being_responded_to: None,
                    move_destination: None,
                    priority: Some(0),
                    data_set_type: DIMSE_DATASET_PRESENT,
                    status: None,
                    affected_sop_instance_uid: Some(handle.sop_instance_uid.clone()),
                    number_of_remaining_subops: None,
                    number_of_completed_subops: None,
                    number_of_failed_subops: None,
                    number_of_warning_subops: None,
                    ..DimseCommand::default()
                };
                write_pdata_message(
                    stream,
                    store_pc_id,
                    true,
                    &encode_dimse_command(&sub_cmd),
                    peer_max_pdu,
                )
                .await?;
                write_pdata_message(stream, store_pc_id, false, &ds_payload, peer_max_pdu).await?;

                loop {
                    let Some((_rsp_pc, sub_msg, _)) = read_dimse_message(stream, config).await?
                    else {
                        return Ok(());
                    };
                    if sub_msg.command_field == CMD_C_CANCEL_RQ {
                        cancelled = true;
                        continue;
                    }
                    if sub_msg.command_field == CMD_C_STORE_RSP {
                        let st = sub_msg.status.unwrap_or(DIMSE_STATUS_PROCESSING_FAILURE);
                        if st == DIMSE_STATUS_SUCCESS {
                            completed = completed.saturating_add(1);
                            metrics.record_dimse_c_get_instance_sent();
                        } else if (st & 0xF000) == 0xB000 {
                            warning = warning.saturating_add(1);
                        } else {
                            failed = failed.saturating_add(1);
                        }
                        break;
                    }
                }
            }
            Err(err) => {
                tracing::warn!(%err, sop_instance = %handle.sop_instance_uid, "failed preparing C-GET instance");
                failed = failed.saturating_add(1);
            }
        }

        let remaining = total.saturating_sub(idx + 1).min(u16::MAX as usize) as u16;
        if remaining > 0 && !cancelled {
            send_c_get_rsp(
                stream,
                pc_id,
                &cmd.affected_sop_class_uid,
                cmd.message_id,
                DIMSE_STATUS_PENDING,
                remaining,
                completed,
                failed,
                warning,
                peer_max_pdu,
            )
            .await?;
        }
    }

    let (final_status, outcome) = if cancelled {
        (DIMSE_STATUS_CANCEL, "warning")
    } else if failed > 0 && completed == 0 && warning == 0 {
        (DIMSE_STATUS_PROCESSING_FAILURE, "failure")
    } else if failed > 0 || warning > 0 {
        (DIMSE_STATUS_WARNING_SUBOPS_FAILURES, "warning")
    } else {
        (DIMSE_STATUS_SUCCESS, "success")
    };

    metrics.record_dimse_command("c_get", outcome);
    audit_dimse_command(
        peer,
        calling_ae,
        "c_get",
        outcome,
        completed as usize,
        false,
    );
    audit.record(
        "dimse_command",
        outcome,
        None,
        serde_json::json!({
            "peer": peer.to_string(),
            "calling_ae": calling_ae,
            "command": "c_get",
            "completed": completed,
            "failed": failed,
        }),
    );
    send_c_get_rsp(
        stream,
        pc_id,
        &cmd.affected_sop_class_uid,
        cmd.message_id,
        final_status,
        0,
        completed,
        failed,
        warning,
        peer_max_pdu,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_c_move<W: AsyncWrite + Unpin>(
    stream: &mut W,
    pc_id: u8,
    cmd: &DimseCommand,
    ts_uid: &str,
    ds_bytes: &[u8],
    local_ae: &str,
    store: &Arc<DicomLanceStore>,
    config: &DimseConfig,
    peer: SocketAddr,
    calling_ae: &str,
    metrics: &Arc<AppMetrics>,
    audit: &Arc<AuditSink>,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let dest_ae = cmd
        .move_destination
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let Some(dest_ae) = dest_ae else {
        metrics.record_dimse_command("c_move", "refused");
        audit_dimse_command(peer, calling_ae, "c_move", "refused", 0, false);
        audit.record(
            "dimse_command",
            "refused",
            None,
            serde_json::json!({
                "peer": peer.to_string(),
                "calling_ae": calling_ae,
                "command": "c_move",
                "reason": "missing move_destination",
            }),
        );
        return send_c_move_rsp(
            stream,
            pc_id,
            &cmd.affected_sop_class_uid,
            cmd.message_id,
            DIMSE_STATUS_REFUSED_MOVE_DEST_UNKNOWN,
            0,
            0,
            0,
            0,
            peer_max_pdu,
        )
        .await;
    };

    let Some(target_host_port) = config
        .peer_registry
        .as_ref()
        .and_then(|reg| reg.get(&dest_ae))
        .or_else(|| config.move_destinations.get(&dest_ae).cloned())
    else {
        metrics.record_dimse_command("c_move", "refused");
        audit_dimse_command(peer, calling_ae, "c_move", "refused", 0, false);
        audit.record(
            "dimse_command",
            "refused",
            None,
            serde_json::json!({
                "peer": peer.to_string(),
                "calling_ae": calling_ae,
                "command": "c_move",
                "move_destination": dest_ae,
                "reason": "unknown move destination AE",
            }),
        );
        return send_c_move_rsp(
            stream,
            pc_id,
            &cmd.affected_sop_class_uid,
            cmd.message_id,
            DIMSE_STATUS_REFUSED_MOVE_DEST_UNKNOWN,
            0,
            0,
            0,
            0,
            peer_max_pdu,
        )
        .await;
    };

    let resolved_batches =
        match resolve_qr_instances(store, &cmd.affected_sop_class_uid, ts_uid, ds_bytes).await? {
            Ok(list) => list,
            Err(status) => {
                metrics.record_dimse_command("c_move", "failure");
                audit_dimse_command(peer, calling_ae, "c_move", "failure", 0, false);
                audit.record(
                    "dimse_command",
                    "failure",
                    None,
                    serde_json::json!({
                        "peer": peer.to_string(),
                        "calling_ae": calling_ae,
                        "command": "c_move",
                        "move_destination": dest_ae,
                    }),
                );
                return send_c_move_rsp(
                    stream,
                    pc_id,
                    &cmd.affected_sop_class_uid,
                    cmd.message_id,
                    status,
                    0,
                    0,
                    0,
                    0,
                    peer_max_pdu,
                )
                .await;
            }
        };

    if resolved_batches.is_empty() {
        metrics.record_dimse_command("c_move", "success");
        audit_dimse_command(peer, calling_ae, "c_move", "success", 0, false);
        audit.record(
            "dimse_command",
            "success",
            None,
            serde_json::json!({
                "peer": peer.to_string(),
                "calling_ae": calling_ae,
                "command": "c_move",
                "move_destination": dest_ae,
                "completed": 0,
                "failed": 0,
            }),
        );
        return send_c_move_rsp(
            stream,
            pc_id,
            &cmd.affected_sop_class_uid,
            cmd.message_id,
            DIMSE_STATUS_SUCCESS,
            0,
            0,
            0,
            0,
            peer_max_pdu,
        )
        .await;
    }

    let parsed_dest = match parse_move_destination_uri(&target_host_port) {
        Ok(target) => target,
        Err(err) => {
            tracing::warn!(%err, %dest_ae, "invalid C-MOVE destination specification");
            metrics.record_dimse_command("c_move", "failure");
            audit_dimse_command(peer, calling_ae, "c_move", "failure", 0, false);
            return send_c_move_rsp(
                stream,
                pc_id,
                &cmd.affected_sop_class_uid,
                cmd.message_id,
                DIMSE_STATUS_PROCESSING_FAILURE,
                0,
                0,
                resolved_batches.len().min(u16::MAX as usize) as u16,
                0,
                peer_max_pdu,
            )
            .await;
        }
    };

    let mut dest_addr: Option<SocketAddr> = None;
    if let Ok(mut addrs) = tokio::net::lookup_host(&parsed_dest.address).await {
        dest_addr = addrs.next();
    }
    let Some(dest_addr) = dest_addr else {
        metrics.record_dimse_command("c_move", "failure");
        audit_dimse_command(peer, calling_ae, "c_move", "failure", 0, false);
        audit.record(
            "dimse_command",
            "failure",
            None,
            serde_json::json!({
                "peer": peer.to_string(),
                "calling_ae": calling_ae,
                "command": "c_move",
                "move_destination": dest_ae,
                "reason": "destination address resolution failed",
            }),
        );
        return send_c_move_rsp(
            stream,
            pc_id,
            &cmd.affected_sop_class_uid,
            cmd.message_id,
            DIMSE_STATUS_PROCESSING_FAILURE,
            0,
            0,
            resolved_batches.len().min(u16::MAX as usize) as u16,
            0,
            peer_max_pdu,
        )
        .await;
    };

    let mut part10_files: Vec<Vec<u8>> = Vec::with_capacity(resolved_batches.len());
    let mut prep_failed: u16 = 0;

    for (dataset, handle) in &resolved_batches {
        match DicomLanceStore::read_resolved_instance(dataset, handle).await {
            Ok(input) => {
                let encoded = tokio::task::spawn_blocking(move || {
                    encode_reconstructed_part10(
                        &input,
                        Part10TransferSyntax::ExplicitVrLittleEndian,
                    )
                })
                .await
                .map_err(|e| DimseError::Protocol(e.to_string()))?;
                match encoded {
                    Ok(bytes) => part10_files.push(bytes),
                    Err(err) => {
                        tracing::warn!(%err, sop_instance = %handle.sop_instance_uid, "failed encoding Part-10 for C-MOVE");
                        prep_failed = prep_failed.saturating_add(1);
                    }
                }
            }
            Err(err) => {
                tracing::warn!(%err, sop_instance = %handle.sop_instance_uid, "failed reading instance for C-MOVE");
                prep_failed = prep_failed.saturating_add(1);
            }
        }
    }

    let mut completed: u16 = 0;
    let mut failed: u16 = prep_failed;
    let mut warning: u16 = 0;

    if !part10_files.is_empty() {
        let total_ready = part10_files.len();
        let mut processed = 0usize;
        for chunk in part10_files.chunks(8) {
            let slices: Vec<&[u8]> = chunk.iter().map(Vec::as_slice).collect();
            let send_res = send_c_store_part10_batch_to_resolved_target(
                dest_addr,
                &parsed_dest,
                local_ae,
                &dest_ae,
                &slices,
                config.outbound_tls.as_ref(),
            )
            .await;
            match send_res {
                Ok(statuses) => {
                    for st in statuses {
                        if st == DIMSE_STATUS_SUCCESS {
                            completed = completed.saturating_add(1);
                            metrics.record_dimse_c_move_instance_sent();
                        } else if (st & 0xF000) == 0xB000 {
                            warning = warning.saturating_add(1);
                        } else {
                            failed = failed.saturating_add(1);
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, %dest_ae, %dest_addr, "C-MOVE forwarding C-STORE association failed");
                    failed = failed.saturating_add(slices.len().min(u16::MAX as usize) as u16);
                }
            }
            processed += chunk.len();
            let remaining = total_ready.saturating_sub(processed).min(u16::MAX as usize) as u16;
            if remaining > 0 {
                send_c_move_rsp(
                    stream,
                    pc_id,
                    &cmd.affected_sop_class_uid,
                    cmd.message_id,
                    DIMSE_STATUS_PENDING,
                    remaining,
                    completed,
                    failed,
                    warning,
                    peer_max_pdu,
                )
                .await?;
            }
        }
    }

    let (final_status, outcome) = if failed > 0 && completed == 0 && warning == 0 {
        (DIMSE_STATUS_PROCESSING_FAILURE, "failure")
    } else if failed > 0 || warning > 0 {
        (DIMSE_STATUS_WARNING_SUBOPS_FAILURES, "warning")
    } else {
        (DIMSE_STATUS_SUCCESS, "success")
    };

    metrics.record_dimse_command("c_move", outcome);
    audit_dimse_command(
        peer,
        calling_ae,
        "c_move",
        outcome,
        completed as usize,
        false,
    );
    audit.record(
        "dimse_command",
        outcome,
        None,
        serde_json::json!({
            "peer": peer.to_string(),
            "calling_ae": calling_ae,
            "command": "c_move",
            "move_destination": dest_ae,
            "completed": completed,
            "failed": failed,
        }),
    );

    send_c_move_rsp(
        stream,
        pc_id,
        &cmd.affected_sop_class_uid,
        cmd.message_id,
        final_status,
        0,
        completed,
        failed,
        warning,
        peer_max_pdu,
    )
    .await
}
