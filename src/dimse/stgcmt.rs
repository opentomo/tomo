use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, Length, PrimitiveValue, VR};
use dicom_object::InMemDicomObject;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::audit::AuditSink;
use crate::metrics::{audit_dimse_command, AppMetrics};
use crate::store::DicomLanceStore;

use super::pdu::*;
use super::scu::{
    build_outbound_client_tls, resolve_destination_target_addr, scu_open_association,
    scu_open_association_tls,
};
use super::*;

/// Builds a DICOM Storage Commitment Push Model `N-ACTION-RQ` dataset containing
/// `TransactionUID (0008,1195)` and `ReferencedSOPSequence (0008,1199)`.
pub fn build_storage_commitment_action_dataset(
    transaction_uid: &str,
    refs: &[StorageCommitmentSopRef],
) -> InMemDicomObject {
    let mut ds = InMemDicomObject::new_empty();
    put_dimse_str(&mut ds, TAG_TRANSACTION_UID, VR::UI, transaction_uid);
    let items: Vec<InMemDicomObject> = refs
        .iter()
        .map(|r| {
            let mut item = InMemDicomObject::new_empty();
            put_dimse_str(
                &mut item,
                TAG_REFERENCED_SOP_CLASS_UID,
                VR::UI,
                &r.sop_class_uid,
            );
            put_dimse_str(
                &mut item,
                TAG_REFERENCED_SOP_INSTANCE_UID,
                VR::UI,
                &r.sop_instance_uid,
            );
            item
        })
        .collect();
    ds.put_element(DataElement::new(
        TAG_REFERENCED_SOP_SEQUENCE,
        VR::SQ,
        DataSetSequence::new(items, Length::UNDEFINED),
    ));
    ds
}

/// Parses a Storage Commitment Push Model `N-ACTION-RQ` dataset into
/// `(transaction_uid, referenced_sops)`.
pub fn parse_storage_commitment_action_dataset(
    ds: &InMemDicomObject,
) -> Result<(String, Vec<StorageCommitmentSopRef>), DimseError> {
    let transaction_uid = dimse_tag_str(ds, TAG_TRANSACTION_UID)
        .ok_or_else(|| DimseError::Protocol("missing (0008,1195) TransactionUID".to_string()))?;
    let seq_elem = ds
        .element_opt(TAG_REFERENCED_SOP_SEQUENCE)
        .map_err(|e| DimseError::Protocol(format!("invalid (0008,1199) sequence: {e}")))?
        .ok_or_else(|| {
            DimseError::Protocol("missing (0008,1199) ReferencedSOPSequence".to_string())
        })?;
    let items = seq_elem.items().ok_or_else(|| {
        DimseError::Protocol("(0008,1199) ReferencedSOPSequence is not a sequence".to_string())
    })?;
    let mut refs = Vec::with_capacity(items.len());
    for item in items {
        let sop_class_uid = dimse_tag_str(item, TAG_REFERENCED_SOP_CLASS_UID).ok_or_else(|| {
            DimseError::Protocol("missing (0008,1150) ReferencedSOPClassUID".to_string())
        })?;
        let sop_instance_uid =
            dimse_tag_str(item, TAG_REFERENCED_SOP_INSTANCE_UID).ok_or_else(|| {
                DimseError::Protocol("missing (0008,1155) ReferencedSOPInstanceUID".to_string())
            })?;
        refs.push(StorageCommitmentSopRef {
            sop_class_uid,
            sop_instance_uid,
        });
    }
    if refs.is_empty() {
        return Err(DimseError::Protocol(
            "(0008,1199) ReferencedSOPSequence must contain at least one item".to_string(),
        ));
    }
    Ok((transaction_uid, refs))
}

/// Builds a DICOM Storage Commitment Push Model `N-EVENT-REPORT-RQ` dataset.
pub fn build_storage_commitment_event_dataset(
    result: &StorageCommitmentResult,
) -> InMemDicomObject {
    let mut ds = InMemDicomObject::new_empty();
    put_dimse_str(
        &mut ds,
        TAG_TRANSACTION_UID,
        VR::UI,
        &result.transaction_uid,
    );
    if !result.committed.is_empty() {
        let items: Vec<InMemDicomObject> = result
            .committed
            .iter()
            .map(|r| {
                let mut item = InMemDicomObject::new_empty();
                put_dimse_str(
                    &mut item,
                    TAG_REFERENCED_SOP_CLASS_UID,
                    VR::UI,
                    &r.sop_class_uid,
                );
                put_dimse_str(
                    &mut item,
                    TAG_REFERENCED_SOP_INSTANCE_UID,
                    VR::UI,
                    &r.sop_instance_uid,
                );
                item
            })
            .collect();
        ds.put_element(DataElement::new(
            TAG_REFERENCED_SOP_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(items, Length::UNDEFINED),
        ));
    }
    if !result.failed.is_empty() {
        let items: Vec<InMemDicomObject> = result
            .failed
            .iter()
            .map(|f| {
                let mut item = InMemDicomObject::new_empty();
                put_dimse_str(
                    &mut item,
                    TAG_REFERENCED_SOP_CLASS_UID,
                    VR::UI,
                    &f.sop_class_uid,
                );
                put_dimse_str(
                    &mut item,
                    TAG_REFERENCED_SOP_INSTANCE_UID,
                    VR::UI,
                    &f.sop_instance_uid,
                );
                item.put_element(DataElement::new(
                    TAG_FAILURE_REASON,
                    VR::US,
                    PrimitiveValue::from(f.failure_reason),
                ));
                item
            })
            .collect();
        ds.put_element(DataElement::new(
            TAG_FAILED_SOP_SEQUENCE,
            VR::SQ,
            DataSetSequence::new(items, Length::UNDEFINED),
        ));
    }
    ds
}

/// Parses a DICOM Storage Commitment Push Model `N-EVENT-REPORT-RQ` dataset.
pub fn parse_storage_commitment_event_dataset(
    ds: &InMemDicomObject,
    event_type_id: u16,
) -> Result<StorageCommitmentResult, DimseError> {
    let transaction_uid = dimse_tag_str(ds, TAG_TRANSACTION_UID)
        .ok_or_else(|| DimseError::Protocol("missing (0008,1195) TransactionUID".to_string()))?;

    let mut committed = Vec::new();
    if let Some(seq_elem) = ds
        .element_opt(TAG_REFERENCED_SOP_SEQUENCE)
        .map_err(|e| DimseError::Protocol(format!("invalid (0008,1199) sequence: {e}")))?
    {
        if let Some(items) = seq_elem.items() {
            for item in items {
                let sop_class_uid =
                    dimse_tag_str(item, TAG_REFERENCED_SOP_CLASS_UID).unwrap_or_default();
                let sop_instance_uid =
                    dimse_tag_str(item, TAG_REFERENCED_SOP_INSTANCE_UID).unwrap_or_default();
                if !sop_instance_uid.is_empty() {
                    committed.push(StorageCommitmentSopRef {
                        sop_class_uid,
                        sop_instance_uid,
                    });
                }
            }
        }
    }

    let mut failed = Vec::new();
    if let Some(seq_elem) = ds
        .element_opt(TAG_FAILED_SOP_SEQUENCE)
        .map_err(|e| DimseError::Protocol(format!("invalid (0008,1198) sequence: {e}")))?
    {
        if let Some(items) = seq_elem.items() {
            for item in items {
                let sop_class_uid =
                    dimse_tag_str(item, TAG_REFERENCED_SOP_CLASS_UID).unwrap_or_default();
                let sop_instance_uid =
                    dimse_tag_str(item, TAG_REFERENCED_SOP_INSTANCE_UID).unwrap_or_default();
                let failure_reason = item
                    .element_opt(TAG_FAILURE_REASON)
                    .ok()
                    .flatten()
                    .and_then(|e| e.to_int::<u16>().ok())
                    .unwrap_or(STGCMT_FAILURE_PROCESSING);
                if !sop_instance_uid.is_empty() {
                    failed.push(StorageCommitmentFailedSop {
                        sop_class_uid,
                        sop_instance_uid,
                        failure_reason,
                    });
                }
            }
        }
    }

    Ok(StorageCommitmentResult {
        transaction_uid,
        event_type_id,
        committed,
        failed,
    })
}

#[allow(clippy::too_many_arguments)]
async fn send_n_action_rsp<W: AsyncWrite + Unpin>(
    stream: &mut W,
    pc_id: u8,
    sop_class_uid: &str,
    sop_instance_uid: Option<&str>,
    msg_id: Option<u16>,
    action_type_id: Option<u16>,
    status: u16,
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let rsp = DimseCommand {
        affected_sop_class_uid: sop_class_uid.to_string(),
        command_field: CMD_N_ACTION_RSP,
        message_id_being_responded_to: msg_id,
        data_set_type: DIMSE_NO_DATASET,
        status: Some(status),
        affected_sop_instance_uid: sop_instance_uid.map(str::to_string),
        action_type_id,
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

fn emit_storage_committed_webhook(
    webhooks: Option<&Arc<crate::webhooks::WebhookDispatcher>>,
    calling_ae: &str,
    result: &StorageCommitmentResult,
    delivery_mode: &'static str,
) {
    if let Some(wh) = webhooks {
        // Zero-PHI payload: omit raw TransactionUID, StudyInstanceUID, and SOPInstanceUIDs.
        wh.dispatch_event(
            "storage.committed",
            serde_json::json!({
                "calling_ae": calling_ae,
                "delivery_mode": delivery_mode,
                "all_committed": result.failed.is_empty(),
                "event_type_id": result.event_type_id,
                "committed_count": result.committed.len(),
                "failed_count": result.failed.len(),
            }),
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_stgcmt_event_report_reverse(
    dest_spec: String,
    local_ae: String,
    calling_ae: String,
    outbound_tls: Option<DimseOutboundTlsConfig>,
    result: StorageCommitmentResult,
    metrics: Arc<AppMetrics>,
    audit: Arc<AuditSink>,
    webhooks: Option<Arc<crate::webhooks::WebhookDispatcher>>,
    peer: SocketAddr,
) {
    let res: Result<(), DimseError> = async {
        let (addr, target) = resolve_destination_target_addr(&dest_spec, &calling_ae).await?;
        let rq = build_stgcmt_rq(&local_ae, &calling_ae, 0, 1)?;
        if !target.use_tls {
            let (mut stream, ac) = scu_open_association(addr, &rq).await?;
            send_stgcmt_event_report_on_stream(&mut stream, &ac, &result).await
        } else {
            let client_cfg =
                build_outbound_client_tls(&target, &calling_ae, outbound_tls.as_ref())?;
            let (mut stream, ac) = scu_open_association_tls(addr, &client_cfg, &rq).await?;
            send_stgcmt_event_report_on_stream(&mut stream, &ac, &result).await
        }
    }
    .await;

    match res {
        Ok(()) => {
            metrics.record_dimse_command("n_event_report", "success");
            audit_dimse_command(
                peer,
                &calling_ae,
                "n_event_report",
                "success",
                result.committed.len(),
                false,
            );
            audit.record(
                "dimse_command",
                "success",
                None,
                serde_json::json!({
                    "peer": peer.to_string(),
                    "calling_ae": calling_ae,
                    "command": "n_event_report",
                    "delivery_mode": "reverse_association",
                    "committed_count": result.committed.len(),
                    "failed_count": result.failed.len(),
                    "all_committed": result.failed.is_empty(),
                }),
            );
            emit_storage_committed_webhook(
                webhooks.as_ref(),
                &calling_ae,
                &result,
                "reverse_association",
            );
        }
        Err(err) => {
            tracing::warn!(
                %peer,
                calling_ae = %calling_ae,
                error = %err,
                "reverse-association Storage Commitment N-EVENT-REPORT failed"
            );
            metrics.record_dimse_command("n_event_report", "failure");
            audit_dimse_command(peer, &calling_ae, "n_event_report", "failure", 0, false);
            audit.record(
                "dimse_command",
                "failure",
                None,
                serde_json::json!({
                    "peer": peer.to_string(),
                    "calling_ae": calling_ae,
                    "command": "n_event_report",
                    "delivery_mode": "reverse_association",
                    "error": err.to_string(),
                }),
            );
        }
    }
}

async fn send_stgcmt_event_report_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    ac: &AssociateAc,
    result: &StorageCommitmentResult,
) -> Result<(), DimseError> {
    let accepted = ac
        .presentation_contexts
        .iter()
        .find(|pc| pc.result == 0)
        .ok_or_else(|| {
            DimseError::Protocol("Storage Commitment presentation context rejected".to_string())
        })?;
    let ts_uid = accepted
        .transfer_syntax
        .as_deref()
        .unwrap_or("1.2.840.10008.1.2.1");
    let ds = build_storage_commitment_event_dataset(result);
    let ds_bytes =
        encode_dimse_object_bytes(ds, STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID, ts_uid)?;
    let cmd = DimseCommand {
        affected_sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
        command_field: CMD_N_EVENT_REPORT_RQ,
        message_id: Some(1),
        data_set_type: DIMSE_DATASET_PRESENT,
        affected_sop_instance_uid: Some(STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string()),
        event_type_id: Some(result.event_type_id),
        ..DimseCommand::default()
    };
    write_pdata_message(
        stream,
        accepted.id,
        true,
        &encode_dimse_command(&cmd),
        ac.max_pdu_length,
    )
    .await?;
    write_pdata_message(stream, accepted.id, false, &ds_bytes, ac.max_pdu_length).await?;

    let read_cfg = DimseConfig::default();
    if let Some((_, rsp, _)) = read_dimse_message(stream, &read_cfg).await? {
        if rsp.command_field != CMD_N_EVENT_REPORT_RSP {
            return Err(DimseError::Protocol(format!(
                "expected N-EVENT-REPORT-RSP, got 0x{:04X}",
                rsp.command_field
            )));
        }
        let status = rsp.status.unwrap_or(DIMSE_STATUS_PROCESSING_FAILURE);
        if status != DIMSE_STATUS_SUCCESS {
            return Err(DimseError::Protocol(format!(
                "N-EVENT-REPORT-RSP failed with status 0x{status:04X}"
            )));
        }
    }
    write_pdu(stream, PDU_RELEASE_RQ, &[0u8; 4]).await?;
    let _ = read_pdu(stream, 1024).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_n_action<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    pc_id: u8,
    cmd: &DimseCommand,
    ts_uid: &str,
    ds_bytes: Option<&[u8]>,
    local_ae: &str,
    store: &Arc<DicomLanceStore>,
    config: &DimseConfig,
    peer: SocketAddr,
    calling_ae: &str,
    metrics: &Arc<AppMetrics>,
    audit: &Arc<AuditSink>,
    peer_max_pdu: u32,
) -> Result<bool, DimseError> {
    let sop_class = cmd.sop_class_uid();
    if sop_class != STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID {
        metrics.record_dimse_command("n_action", "failure");
        audit_dimse_command(peer, calling_ae, "n_action", "failure", 0, false);
        send_n_action_rsp(
            stream,
            pc_id,
            sop_class,
            cmd.requested_sop_instance_uid.as_deref(),
            cmd.message_id,
            cmd.action_type_id,
            DIMSE_STATUS_REFUSED_UNSUPPORTED,
            peer_max_pdu,
        )
        .await?;
        return Ok(false);
    }
    if cmd.action_type_id != Some(STGCMT_ACTION_REQUEST) {
        metrics.record_dimse_command("n_action", "failure");
        audit_dimse_command(peer, calling_ae, "n_action", "failure", 0, false);
        send_n_action_rsp(
            stream,
            pc_id,
            STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
            Some(STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID),
            cmd.message_id,
            cmd.action_type_id,
            DIMSE_STATUS_NO_SUCH_ACTION_TYPE,
            peer_max_pdu,
        )
        .await?;
        return Ok(false);
    }
    let parsed_action = ds_bytes
        .ok_or_else(|| DimseError::Protocol("missing N-ACTION-RQ dataset".to_string()))
        .and_then(|bytes| {
            let ds = decode_dimse_object_bytes(
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
                ts_uid,
                bytes,
            )?;
            parse_storage_commitment_action_dataset(&ds)
        });
    let (transaction_uid, refs) = match parsed_action {
        Ok(val) => val,
        Err(err) => {
            tracing::warn!(%peer, calling_ae, error = %err, "invalid Storage Commitment N-ACTION-RQ");
            metrics.record_dimse_command("n_action", "failure");
            audit_dimse_command(peer, calling_ae, "n_action", "failure", 0, false);
            send_n_action_rsp(
                stream,
                pc_id,
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
                Some(STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID),
                cmd.message_id,
                Some(STGCMT_ACTION_REQUEST),
                DIMSE_STATUS_MISSING_ATTRIBUTE,
                peer_max_pdu,
            )
            .await?;
            return Ok(false);
        }
    };

    send_n_action_rsp(
        stream,
        pc_id,
        STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
        Some(STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID),
        cmd.message_id,
        Some(STGCMT_ACTION_REQUEST),
        DIMSE_STATUS_SUCCESS,
        peer_max_pdu,
    )
    .await?;
    metrics.record_dimse_command("n_action", "success");
    audit_dimse_command(peer, calling_ae, "n_action", "success", refs.len(), false);
    audit.record(
        "dimse_command",
        "success",
        None,
        serde_json::json!({
            "peer": peer.to_string(),
            "calling_ae": calling_ae,
            "command": "n_action",
            "requested_count": refs.len(),
        }),
    );

    let uid_list: Vec<String> = refs.iter().map(|r| r.sop_instance_uid.clone()).collect();
    let mut found = match store.find_committed_sops(&uid_list).await {
        Ok(map) => map,
        Err(err) => {
            tracing::warn!(%peer, calling_ae, error = %err, "storage commitment Lance lookup failed");
            HashMap::new()
        }
    };
    if let Some(ref spooler) = config.spooler {
        let missing_uids: Vec<String> = uid_list
            .iter()
            .filter(|uid| !found.contains_key(uid.as_str()))
            .cloned()
            .collect();
        if !missing_uids.is_empty() {
            let durable = spooler.find_durable_sops(&missing_uids).await;
            for (k, v) in durable {
                found.entry(k).or_insert(v);
            }
        }
    }

    let mut committed = Vec::new();
    let mut failed = Vec::new();
    for req in refs {
        match found.get(&req.sop_instance_uid) {
            Some(stored_class) if stored_class == &req.sop_class_uid => {
                committed.push(req);
            }
            Some(_) => {
                failed.push(StorageCommitmentFailedSop {
                    sop_class_uid: req.sop_class_uid,
                    sop_instance_uid: req.sop_instance_uid,
                    failure_reason: STGCMT_FAILURE_CLASS_INSTANCE_CONFLICT,
                });
            }
            None => {
                failed.push(StorageCommitmentFailedSop {
                    sop_class_uid: req.sop_class_uid,
                    sop_instance_uid: req.sop_instance_uid,
                    failure_reason: STGCMT_FAILURE_NO_SUCH_OBJECT,
                });
            }
        }
    }
    let event_type_id = if failed.is_empty() {
        STGCMT_EVENT_SUCCESS
    } else {
        STGCMT_EVENT_FAILURES
    };
    let result = StorageCommitmentResult {
        transaction_uid,
        event_type_id,
        committed,
        failed,
    };

    let reverse_dest = config
        .peer_registry
        .as_ref()
        .and_then(|reg| reg.get(calling_ae))
        .or_else(|| config.move_destinations.get(calling_ae).cloned());

    if let Some(dest_spec) = reverse_dest {
        tokio::spawn(send_stgcmt_event_report_reverse(
            dest_spec,
            local_ae.to_string(),
            calling_ae.to_string(),
            config.outbound_tls.clone(),
            result,
            Arc::clone(metrics),
            Arc::clone(audit),
            config.webhooks.clone(),
            peer,
        ));
        return Ok(false);
    }

    // Same-association delivery (DICOM PS3.4 J.3.3.1.2).
    let ds = build_storage_commitment_event_dataset(&result);
    let ds_out =
        encode_dimse_object_bytes(ds, STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID, ts_uid)?;
    let ev_cmd = DimseCommand {
        affected_sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
        command_field: CMD_N_EVENT_REPORT_RQ,
        message_id: Some(cmd.message_id.unwrap_or(1).wrapping_add(1).max(1)),
        data_set_type: DIMSE_DATASET_PRESENT,
        affected_sop_instance_uid: Some(STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string()),
        event_type_id: Some(result.event_type_id),
        ..DimseCommand::default()
    };
    write_pdata_message(
        stream,
        pc_id,
        true,
        &encode_dimse_command(&ev_cmd),
        peer_max_pdu,
    )
    .await?;
    write_pdata_message(stream, pc_id, false, &ds_out, peer_max_pdu).await?;

    let mut released = false;
    match read_dimse_message(stream, config).await {
        Ok(Some((_, rsp, _)))
            if rsp.command_field == CMD_N_EVENT_REPORT_RSP
                && rsp.status == Some(DIMSE_STATUS_SUCCESS) =>
        {
            metrics.record_dimse_command("n_event_report", "success");
            audit_dimse_command(
                peer,
                calling_ae,
                "n_event_report",
                "success",
                result.committed.len(),
                false,
            );
            audit.record(
                "dimse_command",
                "success",
                None,
                serde_json::json!({
                    "peer": peer.to_string(),
                    "calling_ae": calling_ae,
                    "command": "n_event_report",
                    "delivery_mode": "same_association",
                    "committed_count": result.committed.len(),
                    "failed_count": result.failed.len(),
                    "all_committed": result.failed.is_empty(),
                }),
            );
            emit_storage_committed_webhook(
                config.webhooks.as_ref(),
                calling_ae,
                &result,
                "same_association",
            );
        }
        Ok(None) => {
            released = true;
            metrics.record_dimse_command("n_event_report", "success");
            emit_storage_committed_webhook(
                config.webhooks.as_ref(),
                calling_ae,
                &result,
                "same_association",
            );
        }
        Ok(Some((_, rsp, _))) => {
            tracing::warn!(
                %peer,
                calling_ae,
                command_field = rsp.command_field,
                status = ?rsp.status,
                "unexpected response to same-association N-EVENT-REPORT-RQ"
            );
            metrics.record_dimse_command("n_event_report", "failure");
        }
        Err(err) => {
            tracing::warn!(
                %peer,
                calling_ae,
                error = %err,
                "failed reading same-association N-EVENT-REPORT-RSP"
            );
            metrics.record_dimse_command("n_event_report", "failure");
        }
    }
    Ok(released)
}

fn build_stgcmt_rq(
    calling_ae: &str,
    called_ae: &str,
    scu_role: u8,
    scp_role: u8,
) -> Result<AssociateRq, DimseError> {
    let calling = validate_ae_title(calling_ae)?;
    let called = validate_ae_title(called_ae)?;
    Ok(AssociateRq {
        protocol_version: 1,
        called_ae: called,
        calling_ae: calling,
        application_context: APPLICATION_CONTEXT_UID.to_string(),
        presentation_contexts: vec![ProposedContext {
            id: 1,
            abstract_syntax: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
            transfer_syntaxes: vec![
                "1.2.840.10008.1.2.1".to_string(),
                "1.2.840.10008.1.2".to_string(),
            ],
        }],
        max_pdu_length: 65_536,
        impl_class_uid: Some(IMPL_CLASS_UID.to_string()),
        impl_version_name: Some(IMPL_VERSION_NAME.to_string()),
        role_selections: vec![RoleSelection {
            sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
            scu_role,
            scp_role,
        }],
    })
}

async fn send_storage_commitment_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    ac: &AssociateAc,
    transaction_uid: &str,
    refs: &[StorageCommitmentSopRef],
) -> Result<StorageCommitmentResult, DimseError> {
    let accepted = ac
        .presentation_contexts
        .iter()
        .find(|pc| pc.result == 0)
        .ok_or_else(|| {
            DimseError::Protocol("Storage Commitment presentation context rejected".to_string())
        })?;
    let ts_uid = accepted
        .transfer_syntax
        .as_deref()
        .unwrap_or("1.2.840.10008.1.2.1");

    let action_ds = build_storage_commitment_action_dataset(transaction_uid, refs);
    let action_bytes = encode_dimse_object_bytes(
        action_ds,
        STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
        ts_uid,
    )?;
    let cmd = DimseCommand {
        affected_sop_class_uid: String::new(),
        requested_sop_class_uid: Some(STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string()),
        command_field: CMD_N_ACTION_RQ,
        message_id: Some(1),
        data_set_type: DIMSE_DATASET_PRESENT,
        requested_sop_instance_uid: Some(
            STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
        ),
        action_type_id: Some(STGCMT_ACTION_REQUEST),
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
        &action_bytes,
        ac.max_pdu_length,
    )
    .await?;

    let read_cfg = DimseConfig::default();
    let (_, action_rsp, _) = read_dimse_message(&mut stream, &read_cfg)
        .await?
        .ok_or_else(|| {
            DimseError::Protocol("association closed before N-ACTION-RSP".to_string())
        })?;
    if action_rsp.command_field != CMD_N_ACTION_RSP {
        return Err(DimseError::Protocol(format!(
            "expected N-ACTION-RSP, got 0x{:04X}",
            action_rsp.command_field
        )));
    }
    let action_status = action_rsp.status.unwrap_or(DIMSE_STATUS_PROCESSING_FAILURE);
    if action_status != DIMSE_STATUS_SUCCESS {
        return Err(DimseError::Protocol(format!(
            "N-ACTION-RSP failed with status 0x{action_status:04X}"
        )));
    }

    let (ev_pc_id, ev_cmd, ev_bytes_opt) = read_dimse_message(&mut stream, &read_cfg)
        .await?
        .ok_or_else(|| {
            DimseError::Protocol("association closed before N-EVENT-REPORT-RQ".to_string())
        })?;
    if ev_cmd.command_field != CMD_N_EVENT_REPORT_RQ {
        return Err(DimseError::Protocol(format!(
            "expected N-EVENT-REPORT-RQ, got 0x{:04X}",
            ev_cmd.command_field
        )));
    }
    let ev_bytes = ev_bytes_opt
        .ok_or_else(|| DimseError::Protocol("missing N-EVENT-REPORT-RQ dataset".to_string()))?;
    let ev_ds = decode_dimse_object_bytes(
        STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
        ts_uid,
        &ev_bytes,
    )?;
    let event_type_id = ev_cmd.event_type_id.unwrap_or(STGCMT_EVENT_FAILURES);
    let result = parse_storage_commitment_event_dataset(&ev_ds, event_type_id)?;

    let ev_rsp = DimseCommand {
        affected_sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
        command_field: CMD_N_EVENT_REPORT_RSP,
        message_id_being_responded_to: ev_cmd.message_id,
        data_set_type: DIMSE_NO_DATASET,
        status: Some(DIMSE_STATUS_SUCCESS),
        affected_sop_instance_uid: Some(STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string()),
        event_type_id: Some(event_type_id),
        ..DimseCommand::default()
    };
    write_pdata_message(
        &mut stream,
        ev_pc_id,
        true,
        &encode_dimse_command(&ev_rsp),
        ac.max_pdu_length,
    )
    .await?;
    write_pdu(&mut stream, PDU_RELEASE_RQ, &[0u8; 4]).await?;
    let _ = read_pdu(&mut stream, 1024).await;
    Ok(result)
}

/// Requests Storage Commitment Push Model (`N-ACTION` / `N-EVENT-REPORT`) over plain TCP,
/// expecting same-association `N-EVENT-REPORT-RQ` delivery (PS3.4 J.3.3.1.2).
pub async fn send_storage_commitment(
    addr: SocketAddr,
    calling_ae: &str,
    called_ae: &str,
    transaction_uid: &str,
    refs: &[StorageCommitmentSopRef],
) -> Result<StorageCommitmentResult, DimseError> {
    let rq = build_stgcmt_rq(calling_ae, called_ae, 1, 0)?;
    let (stream, ac) = scu_open_association(addr, &rq).await?;
    send_storage_commitment_on_stream(stream, &ac, transaction_uid, refs).await
}

/// Requests Storage Commitment Push Model (`N-ACTION` / `N-EVENT-REPORT`) to a destination
/// (`host:port` or `tls://host:port[?sni=host]`), expecting same-association event delivery.
pub async fn send_storage_commitment_to_destination(
    dest_spec: &str,
    calling_ae: &str,
    called_ae: &str,
    transaction_uid: &str,
    refs: &[StorageCommitmentSopRef],
    outbound_tls: Option<&DimseOutboundTlsConfig>,
) -> Result<StorageCommitmentResult, DimseError> {
    let (addr, target) = resolve_destination_target_addr(dest_spec, called_ae).await?;
    let rq = build_stgcmt_rq(calling_ae, called_ae, 1, 0)?;
    if !target.use_tls {
        let (stream, ac) = scu_open_association(addr, &rq).await?;
        send_storage_commitment_on_stream(stream, &ac, transaction_uid, refs).await
    } else {
        let client_cfg = build_outbound_client_tls(&target, called_ae, outbound_tls)?;
        let (stream, ac) = scu_open_association_tls(addr, &client_cfg, &rq).await?;
        send_storage_commitment_on_stream(stream, &ac, transaction_uid, refs).await
    }
}
