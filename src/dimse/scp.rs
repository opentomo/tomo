use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use crate::audit::AuditSink;
use crate::dicom_ingest::parse_dicom_instances_with_deid;
use crate::metrics::{audit_dimse_association, audit_dimse_command, AppMetrics};
use crate::spool::{SopEnvelope, SpoolPayload};
use crate::store::DicomLanceStore;

use super::mwl_mpps::{handle_n_create, handle_n_set};
use super::pdu::*;
use super::qr_scp::{
    handle_c_find, handle_c_get, handle_c_move, send_c_find_rsp, send_c_get_rsp, send_c_move_rsp,
};
use super::stgcmt::handle_n_action;
use super::*;

async fn handle_association<S: AsyncRead + AsyncWrite + Unpin + Send>(
    mut stream: S,
    peer: SocketAddr,
    store: Arc<DicomLanceStore>,
    config: DimseConfig,
    metrics: Arc<AppMetrics>,
    audit: Arc<AuditSink>,
) -> Result<(), DimseError> {
    let max_pdu = config.max_pdu_length.clamp(4096, 1_048_576);
    let rq_pdu = tokio::time::timeout(
        config.io_timeout,
        read_pdu(&mut stream, (max_pdu as usize).max(65_536)),
    )
    .await
    .map_err(|_| DimseError::Timeout)??;

    if rq_pdu.pdu_type != PDU_ASSOCIATE_RQ {
        return Err(DimseError::Protocol(format!(
            "expected A-ASSOCIATE-RQ (0x01), got 0x{:02X}",
            rq_pdu.pdu_type
        )));
    }
    let rq = parse_associate_rq(&rq_pdu.payload)?;
    let local_ae = validate_ae_title(&config.ae_title)?;
    let called_norm = rq.called_ae.trim();
    let called_ok = called_norm == local_ae
        || config
            .additional_called_aes
            .iter()
            .any(|ae| ae.trim() == called_norm);
    if config.strict_ae_title && !called_ok {
        metrics.record_dimse_rejected();
        audit_dimse_association(peer, &rq.calling_ae, &rq.called_ae, "rejected");
        audit.record(
            "dimse_association",
            "rejected",
            None,
            serde_json::json!({
                "peer": peer.to_string(),
                "calling_ae": rq.calling_ae,
                "called_ae": rq.called_ae,
            }),
        );
        let rj = encode_associate_rj(1, 1, 7);
        write_pdu(&mut stream, PDU_ASSOCIATE_RJ, &rj).await?;
        return Err(DimseError::Rejected {
            result: 1,
            diag_source: 1,
            reason: 7,
        });
    }
    let calling_allowed = if let Some(ref registry) = config.calling_ae_registry {
        registry.is_allowed(&rq.calling_ae)
    } else if let Some(ref allowed) = config.allowed_calling_aes {
        let calling_norm = rq.calling_ae.trim();
        allowed.iter().any(|ae| ae.trim() == calling_norm)
    } else {
        true
    };
    if !calling_allowed {
        metrics.record_dimse_rejected();
        audit_dimse_association(peer, &rq.calling_ae, &rq.called_ae, "rejected");
        audit.record(
            "dimse_association",
            "rejected",
            None,
            serde_json::json!({
                "peer": peer.to_string(),
                "calling_ae": rq.calling_ae,
                "called_ae": rq.called_ae,
                "reason": "calling_ae_not_recognized",
            }),
        );
        let rj = encode_associate_rj(1, 1, 3);
        write_pdu(&mut stream, PDU_ASSOCIATE_RJ, &rj).await?;
        return Err(DimseError::Rejected {
            result: 1,
            diag_source: 1,
            reason: 3,
        });
    }

    let accepted = negotiate_presentation_contexts(&rq.presentation_contexts);
    let proposed_by_id: HashMap<u8, &ProposedContext> = rq
        .presentation_contexts
        .iter()
        .map(|pc| (pc.id, pc))
        .collect();
    let mut pc_contexts: HashMap<u8, (String, String)> = HashMap::new();
    for item in &accepted {
        if item.result == 0 {
            if let (Some(ref ts), Some(prop)) =
                (&item.transfer_syntax, proposed_by_id.get(&item.id))
            {
                pc_contexts.insert(item.id, (prop.abstract_syntax.clone(), ts.clone()));
            }
        }
    }

    let accepted_roles: Vec<RoleSelection> = rq
        .role_selections
        .iter()
        .filter(|rs| is_supported_abstract_syntax(&rs.sop_class_uid))
        .cloned()
        .collect();

    let ac = AssociateAc {
        protocol_version: 1,
        called_ae: local_ae.clone(),
        calling_ae: rq.calling_ae.clone(),
        application_context: APPLICATION_CONTEXT_UID.to_string(),
        presentation_contexts: accepted,
        max_pdu_length: max_pdu,
        impl_class_uid: Some(IMPL_CLASS_UID.to_string()),
        impl_version_name: Some(IMPL_VERSION_NAME.to_string()),
        role_selections: accepted_roles,
    };
    let ac_payload = encode_associate_ac(&ac)?;
    write_pdu(&mut stream, PDU_ASSOCIATE_AC, &ac_payload).await?;
    let peer_max_pdu = rq.max_pdu_length;
    let _active_guard = metrics.enter_dimse_association();
    audit_dimse_association(peer, &rq.calling_ae, &rq.called_ae, "accepted");
    audit.record(
        "dimse_association",
        "accepted",
        None,
        serde_json::json!({
            "peer": peer.to_string(),
            "calling_ae": rq.calling_ae,
            "called_ae": rq.called_ae,
        }),
    );

    let assoc_id = NEXT_ASSOC_ID.fetch_add(1, Ordering::Relaxed);
    tracing::debug!(
        %peer,
        assoc_id,
        calling_ae = %rq.calling_ae,
        called_ae = %rq.called_ae,
        contexts = pc_contexts.len(),
        "DIMSE association accepted"
    );

    let assoc_res: Result<(), DimseError> = async {
        loop {
            let Some((pc_id, cmd, streamed_dataset)) =
                read_dimse_message_streaming(&mut stream, &config, &pc_contexts, assoc_id).await?
            else {
                return Ok(());
            };

            match cmd.command_field {
            CMD_C_ECHO_RQ => {
                metrics.record_dimse_command("c_echo", "success");
                audit_dimse_command(peer, &rq.calling_ae, "c_echo", "success", 1, false);
                audit.record(
                    "dimse_command",
                    "success",
                    None,
                    serde_json::json!({
                        "peer": peer.to_string(),
                        "calling_ae": rq.calling_ae,
                        "command": "c_echo",
                        "count": 1,
                    }),
                );
                let rsp = DimseCommand {
                    affected_sop_class_uid: cmd.affected_sop_class_uid,
                    command_field: CMD_C_ECHO_RSP,
                    message_id: None,
                    message_id_being_responded_to: cmd.message_id,
                    move_destination: None,
                    priority: None,
                    data_set_type: DIMSE_NO_DATASET,
                    status: Some(DIMSE_STATUS_SUCCESS),
                    affected_sop_instance_uid: None,
                    number_of_remaining_subops: None,
                    number_of_completed_subops: None,
                    number_of_failed_subops: None,
                    number_of_warning_subops: None,
                    ..DimseCommand::default()
                };
                let rsp_bytes = encode_dimse_command(&rsp);
                write_pdata_message(&mut stream, pc_id, true, &rsp_bytes, peer_max_pdu).await?;
            }
            CMD_C_STORE_RQ => {
                let sop_inst = cmd.affected_sop_instance_uid.clone().unwrap_or_default();
                let deid_enabled = config.deid.enabled;
                let sop_class = cmd.affected_sop_class_uid.clone();
                let status = if let Some((_, ts_uid)) = pc_contexts.get(&pc_id).cloned() {
                    if let Some(ref spooler) = config.spooler {
                        let payload_opt = match streamed_dataset {
                            StreamedDataset::Buffer(ds_bytes) => Some(SpoolPayload::Part10Bytes(
                                Bytes::from(build_part10_from_dimse_dataset(
                                    &sop_class, &sop_inst, &ts_uid, &ds_bytes,
                                )),
                            )),
                            StreamedDataset::HeaderOnlyPart10(hdr_bytes) => {
                                Some(SpoolPayload::Part10Bytes(hdr_bytes))
                            }
                            StreamedDataset::StagedFile(path) => {
                                Some(SpoolPayload::StagedFile(path))
                            }
                            StreamedDataset::None => None,
                        };
                        if let Some(payload) = payload_opt {
                            match spooler
                                .accept_sop(SopEnvelope {
                                    sop_class_uid: sop_class.clone(),
                                    sop_instance_uid: sop_inst.clone(),
                                    transfer_syntax_uid: ts_uid.clone(),
                                    study_instance_uid: None,
                                    series_instance_uid: None,
                                    calling_ae: Some(rq.calling_ae.clone()),
                                    called_ae: Some(rq.called_ae.clone()),
                                    association_id: Some(assoc_id),
                                    payload,
                                })
                                .await
                            {
                                Ok(accepted) => {
                                    metrics.record_dimse_command("c_store", "success");
                                    audit_dimse_command(
                                        peer,
                                        &rq.calling_ae,
                                        "c_store",
                                        "success",
                                        1,
                                        deid_enabled,
                                    );
                                    audit.record(
                                        "dimse_command",
                                        "success",
                                        None,
                                        serde_json::json!({
                                            "peer": peer.to_string(),
                                            "calling_ae": rq.calling_ae,
                                            "command": "c_store",
                                            "mode": config.ingest_mode.as_str(),
                                            "pending_study_sops": accepted.pending_study_sops,
                                            "deidentify": deid_enabled,
                                        }),
                                    );
                                    DIMSE_STATUS_SUCCESS
                                }
                                Err(err) => {
                                    metrics.record_dimse_command("c_store", "failure");
                                    audit_dimse_command(
                                        peer,
                                        &rq.calling_ae,
                                        "c_store",
                                        "failure",
                                        0,
                                        deid_enabled,
                                    );
                                    tracing::warn!(%peer, %err, "DIMSE C-STORE spool accept failed");
                                    DIMSE_STATUS_PROCESSING_FAILURE
                                }
                            }
                        } else {
                            metrics.record_dimse_command("c_store", "failure");
                            audit_dimse_command(
                                peer,
                                &rq.calling_ae,
                                "c_store",
                                "failure",
                                0,
                                deid_enabled,
                            );
                            DIMSE_STATUS_REFUSED_UNSUPPORTED
                        }
                    } else {
                        let part10_opt = match streamed_dataset {
                            StreamedDataset::Buffer(ds_bytes) => Some(Bytes::from(
                                build_part10_from_dimse_dataset(
                                    &sop_class, &sop_inst, &ts_uid, &ds_bytes,
                                ),
                            )),
                            StreamedDataset::HeaderOnlyPart10(hdr_bytes) => Some(hdr_bytes),
                            StreamedDataset::StagedFile(path) => match tokio::fs::read(&path).await
                            {
                                Ok(b) => {
                                    let _ = tokio::fs::remove_file(&path).await;
                                    Some(Bytes::from(b))
                                }
                                Err(_) => None,
                            },
                            StreamedDataset::None => None,
                        };
                        if let Some(part10) = part10_opt {
                            let deid_opt = deid_enabled.then(|| config.deid.clone());
                            let parse_res = tokio::task::spawn_blocking(move || {
                                parse_dicom_instances_with_deid(&[part10], deid_opt.as_ref())
                            })
                            .await;

                            match parse_res {
                                Ok(Ok(series)) if !series.is_empty() => match store.ingest(&series).await {
                                    Ok(report) => {
                                        metrics
                                            .record_ingest(report.series_ingested, report.frames_ingested);
                                        metrics.record_dimse_command("c_store", "success");
                                        audit_dimse_command(
                                            peer,
                                            &rq.calling_ae,
                                            "c_store",
                                            "success",
                                            report.frames_ingested,
                                            deid_enabled,
                                        );
                                        audit.record(
                                            "dimse_command",
                                            "success",
                                            None,
                                            serde_json::json!({
                                                "peer": peer.to_string(),
                                                "calling_ae": rq.calling_ae,
                                                "command": "c_store",
                                                "count": report.frames_ingested,
                                                "deidentify": deid_enabled,
                                            }),
                                        );
                                        if let Some(ref dispatcher) = config.webhooks {
                                            dispatcher.dispatch_event(
                                                "study.ingested",
                                                serde_json::json!({
                                                    "source": "dimse_c_store",
                                                    "deidentify": deid_enabled,
                                                    "study_uids": report.study_uids,
                                                    "series_ingested": report.series_ingested,
                                                    "frames_ingested": report.frames_ingested,
                                                }),
                                            );
                                        }
                                        tracing::info!(
                                            %peer,
                                            calling_ae = %rq.calling_ae,
                                            sop_instance_uid = %sop_inst,
                                            frames = report.frames_ingested,
                                            "DIMSE C-STORE ingested into Lance"
                                        );
                                        DIMSE_STATUS_SUCCESS
                                    }
                                    Err(err) => {
                                        metrics.record_dimse_command("c_store", "failure");
                                        audit_dimse_command(
                                            peer,
                                            &rq.calling_ae,
                                            "c_store",
                                            "failure",
                                            0,
                                            deid_enabled,
                                        );
                                        tracing::warn!(%peer, %err, "DIMSE C-STORE ingest failed");
                                        DIMSE_STATUS_PROCESSING_FAILURE
                                    }
                                },
                                Ok(Ok(_)) => {
                                    metrics.record_dimse_command("c_store", "failure");
                                    audit_dimse_command(
                                        peer,
                                        &rq.calling_ae,
                                        "c_store",
                                        "failure",
                                        0,
                                        deid_enabled,
                                    );
                                    DIMSE_STATUS_PROCESSING_FAILURE
                                }
                                Ok(Err(err)) => {
                                    metrics.record_dimse_command("c_store", "failure");
                                    audit_dimse_command(
                                        peer,
                                        &rq.calling_ae,
                                        "c_store",
                                        "failure",
                                        0,
                                        deid_enabled,
                                    );
                                    tracing::warn!(%peer, %err, "DIMSE C-STORE parse/decode failed");
                                    DIMSE_STATUS_PROCESSING_FAILURE
                                }
                                Err(err) => {
                                    metrics.record_dimse_command("c_store", "failure");
                                    audit_dimse_command(
                                        peer,
                                        &rq.calling_ae,
                                        "c_store",
                                        "failure",
                                        0,
                                        deid_enabled,
                                    );
                                    tracing::warn!(%peer, %err, "DIMSE C-STORE blocking worker panicked");
                                    DIMSE_STATUS_PROCESSING_FAILURE
                                }
                            }
                        } else {
                            metrics.record_dimse_command("c_store", "failure");
                            audit_dimse_command(
                                peer,
                                &rq.calling_ae,
                                "c_store",
                                "failure",
                                0,
                                deid_enabled,
                            );
                            DIMSE_STATUS_REFUSED_UNSUPPORTED
                        }
                    }
                } else {
                    metrics.record_dimse_command("c_store", "failure");
                    audit_dimse_command(
                        peer,
                        &rq.calling_ae,
                        "c_store",
                        "failure",
                        0,
                        deid_enabled,
                    );
                    DIMSE_STATUS_REFUSED_UNSUPPORTED
                };

                let rsp = DimseCommand {
                    affected_sop_class_uid: cmd.affected_sop_class_uid,
                    command_field: CMD_C_STORE_RSP,
                    message_id: None,
                    message_id_being_responded_to: cmd.message_id,
                    move_destination: None,
                    priority: None,
                    data_set_type: DIMSE_NO_DATASET,
                    status: Some(status),
                    affected_sop_instance_uid: (!sop_inst.is_empty()).then_some(sop_inst),
                    number_of_remaining_subops: None,
                    number_of_completed_subops: None,
                    number_of_failed_subops: None,
                    number_of_warning_subops: None,
                    ..DimseCommand::default()
                };
                let rsp_bytes = encode_dimse_command(&rsp);
                write_pdata_message(&mut stream, pc_id, true, &rsp_bytes, peer_max_pdu).await?;
            }
            CMD_C_FIND_RQ => {
                let dataset_opt = match streamed_dataset {
                    StreamedDataset::Buffer(b) => Some(b),
                    _ => None,
                };
                if let (Some((_, ts_uid)), Some(ds_bytes)) =
                    (pc_contexts.get(&pc_id).cloned(), dataset_opt)
                {
                    handle_c_find(
                        &mut stream,
                        pc_id,
                        &cmd,
                        &ts_uid,
                        &ds_bytes,
                        &local_ae,
                        &store,
                        config.worklist.as_ref(),
                        peer,
                        &rq.calling_ae,
                        &metrics,
                        &audit,
                        peer_max_pdu,
                    )
                    .await?;
                } else {
                    metrics.record_dimse_command("c_find", "failure");
                    send_c_find_rsp(
                        &mut stream,
                        pc_id,
                        &cmd.affected_sop_class_uid,
                        cmd.message_id,
                        DIMSE_STATUS_REFUSED_UNSUPPORTED,
                        None,
                        peer_max_pdu,
                    )
                    .await?;
                }
            }
            CMD_C_GET_RQ => {
                let dataset_opt = match streamed_dataset {
                    StreamedDataset::Buffer(b) => Some(b),
                    _ => None,
                };
                if let (Some((_, ts_uid)), Some(ds_bytes)) =
                    (pc_contexts.get(&pc_id).cloned(), dataset_opt)
                {
                    handle_c_get(
                        &mut stream,
                        pc_id,
                        &cmd,
                        &ts_uid,
                        &ds_bytes,
                        &pc_contexts,
                        &store,
                        &config,
                        peer,
                        &rq.calling_ae,
                        &metrics,
                        &audit,
                        peer_max_pdu,
                    )
                    .await?;
                } else {
                    metrics.record_dimse_command("c_get", "failure");
                    send_c_get_rsp(
                        &mut stream,
                        pc_id,
                        &cmd.affected_sop_class_uid,
                        cmd.message_id,
                        DIMSE_STATUS_REFUSED_UNSUPPORTED,
                        0,
                        0,
                        0,
                        0,
                        peer_max_pdu,
                    )
                    .await?;
                }
            }
            CMD_C_MOVE_RQ => {
                let dataset_opt = match streamed_dataset {
                    StreamedDataset::Buffer(b) => Some(b),
                    _ => None,
                };
                if let (Some((_, ts_uid)), Some(ds_bytes)) =
                    (pc_contexts.get(&pc_id).cloned(), dataset_opt)
                {
                    handle_c_move(
                        &mut stream,
                        pc_id,
                        &cmd,
                        &ts_uid,
                        &ds_bytes,
                        &local_ae,
                        &store,
                        &config,
                        peer,
                        &rq.calling_ae,
                        &metrics,
                        &audit,
                        peer_max_pdu,
                    )
                    .await?;
                } else {
                    metrics.record_dimse_command("c_move", "failure");
                    send_c_move_rsp(
                        &mut stream,
                        pc_id,
                        &cmd.affected_sop_class_uid,
                        cmd.message_id,
                        DIMSE_STATUS_REFUSED_UNSUPPORTED,
                        0,
                        0,
                        0,
                        0,
                        peer_max_pdu,
                    )
                    .await?;
                }
            }
            CMD_N_ACTION_RQ => {
                let dataset_opt = match streamed_dataset {
                    StreamedDataset::Buffer(b) => Some(b),
                    _ => None,
                };
                let ts_uid = pc_contexts
                    .get(&pc_id)
                    .map(|(_, ts)| ts.clone())
                    .unwrap_or_else(|| "1.2.840.10008.1.2.1".to_string());
                let released = handle_n_action(
                    &mut stream,
                    pc_id,
                    &cmd,
                    &ts_uid,
                    dataset_opt.as_deref(),
                    &local_ae,
                    &store,
                    &config,
                    peer,
                    &rq.calling_ae,
                    &metrics,
                    &audit,
                    peer_max_pdu,
                )
                .await?;
                if released {
                    return Ok(());
                }
            }
            CMD_N_CREATE_RQ => {
                let dataset_opt = match streamed_dataset {
                    StreamedDataset::Buffer(b) => Some(b),
                    _ => None,
                };
                let ts_uid = pc_contexts
                    .get(&pc_id)
                    .map(|(_, ts)| ts.clone())
                    .unwrap_or_else(|| "1.2.840.10008.1.2.1".to_string());
                handle_n_create(
                    &mut stream,
                    pc_id,
                    &cmd,
                    &ts_uid,
                    dataset_opt.as_deref(),
                    &config,
                    peer,
                    &rq.calling_ae,
                    &metrics,
                    &audit,
                    peer_max_pdu,
                )
                .await?;
            }
            CMD_N_SET_RQ => {
                let dataset_opt = match streamed_dataset {
                    StreamedDataset::Buffer(b) => Some(b),
                    _ => None,
                };
                let ts_uid = pc_contexts
                    .get(&pc_id)
                    .map(|(_, ts)| ts.clone())
                    .unwrap_or_else(|| "1.2.840.10008.1.2.1".to_string());
                handle_n_set(
                    &mut stream,
                    pc_id,
                    &cmd,
                    &ts_uid,
                    dataset_opt.as_deref(),
                    &config,
                    peer,
                    &rq.calling_ae,
                    &metrics,
                    &audit,
                    peer_max_pdu,
                )
                .await?;
            }
            other => {
                tracing::warn!(%peer, command_field = other, "unsupported DIMSE command");
                let _ = write_pdu(&mut stream, PDU_ABORT, &[0x00, 0x00, 0x02, 0x00]).await;
                return Err(DimseError::Protocol(format!(
                    "unsupported DIMSE command 0x{other:04X}"
                )));
            }
        }
    }
    }
    .await;

    if let Some(ref spooler) = config.spooler {
        spooler.notify_association_released(assoc_id).await;
    }
    assoc_res
}

async fn wait_for_shutdown(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Starts an asynchronous DICOM DIMSE-C (`C-ECHO` / `C-STORE` / `C-FIND` / `C-GET`) SCP listener writing to/reading from `DicomLanceStore`.
pub async fn serve_dimse_scp(
    listener: TcpListener,
    store: Arc<DicomLanceStore>,
    config: DimseConfig,
) -> Result<(), DimseError> {
    serve_dimse_scp_with_metrics(listener, store, config, Arc::new(AppMetrics::new())).await
}

/// Starts an asynchronous DIMSE SCP listener recording metrics into a shared `AppMetrics` registry.
pub async fn serve_dimse_scp_with_metrics(
    listener: TcpListener,
    store: Arc<DicomLanceStore>,
    config: DimseConfig,
    metrics: Arc<AppMetrics>,
) -> Result<(), DimseError> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    serve_dimse_scp_with_shutdown(listener, store, config, metrics, rx).await
}

/// Starts an asynchronous DIMSE SCP listener that drains in-flight associations on shutdown signal.
pub async fn serve_dimse_scp_with_shutdown(
    listener: TcpListener,
    store: Arc<DicomLanceStore>,
    config: DimseConfig,
    metrics: Arc<AppMetrics>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), DimseError> {
    serve_dimse_scp_with_audit_and_shutdown(
        listener,
        store,
        config,
        metrics,
        Arc::new(AuditSink::noop()),
        shutdown,
    )
    .await
}

/// Starts an asynchronous DIMSE SCP listener recording durable audit entries into a shared `AuditSink`.
pub async fn serve_dimse_scp_with_audit_and_shutdown(
    listener: TcpListener,
    store: Arc<DicomLanceStore>,
    mut config: DimseConfig,
    metrics: Arc<AppMetrics>,
    audit: Arc<AuditSink>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), DimseError> {
    let _ = validate_ae_title(&config.ae_title)?;
    if config.worklist.is_none() {
        config.worklist = Some(Arc::new(crate::ups::UpsWorklist::noop()));
    }
    let tls_reloader = config
        .tls
        .as_ref()
        .map(|tls| ReloadableTlsAcceptor::new(tls.clone(), Vec::new()))
        .transpose()?
        .map(Arc::new);
    let max_permits = config.max_concurrent_associations.max(1);
    let semaphore = Arc::new(Semaphore::new(max_permits));
    let config_arc = Arc::new(config);

    loop {
        tokio::select! {
            biased;
            () = wait_for_shutdown(&mut shutdown) => {
                break;
            }
            accept_res = listener.accept() => {
                let (stream, peer) = accept_res?;
                let permit = Arc::clone(&semaphore).acquire_owned().await;
                let Ok(permit) = permit else {
                    break;
                };
                let store_cloned = Arc::clone(&store);
                let cfg_cloned = (*config_arc).clone();
                let metrics_cloned = Arc::clone(&metrics);
                let audit_cloned = Arc::clone(&audit);
                let tls_cloned = tls_reloader.as_ref().map(|r| r.current());

                tokio::spawn(async move {
                    let _permit = permit;
                    if let Some(acceptor) = tls_cloned {
                        let tls_stream = match tokio::time::timeout(
                            cfg_cloned.io_timeout,
                            acceptor.accept(stream),
                        )
                        .await
                        {
                            Ok(Ok(s)) => s,
                            Ok(Err(err)) => {
                                metrics_cloned.record_dimse_rejected();
                                tracing::debug!(%peer, %err, "DIMSE TLS handshake failed");
                                audit_cloned.record(
                                    "dimse_tls_handshake",
                                    "failed",
                                    None,
                                    serde_json::json!({
                                        "peer": peer.to_string(),
                                        "error": err.to_string(),
                                    }),
                                );
                                return;
                            }
                            Err(_) => {
                                metrics_cloned.record_dimse_rejected();
                                tracing::debug!(%peer, "DIMSE TLS handshake timed out");
                                audit_cloned.record(
                                    "dimse_tls_handshake",
                                    "timeout",
                                    None,
                                    serde_json::json!({
                                        "peer": peer.to_string(),
                                    }),
                                );
                                return;
                            }
                        };
                        if let Err(err) = handle_association(
                            tls_stream,
                            peer,
                            store_cloned,
                            cfg_cloned,
                            metrics_cloned,
                            audit_cloned,
                        )
                        .await
                        {
                            tracing::debug!(%peer, %err, "DIMSE TLS association ended");
                        }
                    } else if let Err(err) = handle_association(
                        stream,
                        peer,
                        store_cloned,
                        cfg_cloned,
                        metrics_cloned,
                        audit_cloned,
                    )
                    .await
                    {
                        tracing::debug!(%peer, %err, "DIMSE association ended");
                    }
                });
            }
        }
    }

    tracing::info!("DIMSE SCP shutdown requested; draining active associations");
    match tokio::time::timeout(
        Duration::from_secs(10),
        semaphore.acquire_many(max_permits as u32),
    )
    .await
    {
        Ok(_) => tracing::info!("DIMSE SCP drained cleanly"),
        Err(_) => tracing::warn!("DIMSE SCP association drain timed out"),
    }
    Ok(())
}
