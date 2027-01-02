use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::tags;
use dicom_object::InMemDicomObject;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use super::pdu::*;
use super::*;

pub(super) async fn scu_open_association_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    rq: &AssociateRq,
) -> Result<(S, AssociateAc), DimseError> {
    write_pdu(&mut stream, PDU_ASSOCIATE_RQ, &encode_associate_rq(rq)?).await?;

    let ac_pdu = read_pdu(&mut stream, 65_536).await?;
    match ac_pdu.pdu_type {
        PDU_ASSOCIATE_RJ if ac_pdu.payload.len() >= 4 => {
            return Err(DimseError::Rejected {
                result: ac_pdu.payload[1],
                diag_source: ac_pdu.payload[2],
                reason: ac_pdu.payload[3],
            });
        }
        PDU_ASSOCIATE_AC => {}
        other => {
            return Err(DimseError::Protocol(format!(
                "expected A-ASSOCIATE-AC, got 0x{other:02X}"
            )));
        }
    }
    let ac = parse_associate_ac(&ac_pdu.payload)?;
    Ok((stream, ac))
}

pub(super) async fn scu_open_association(
    addr: SocketAddr,
    rq: &AssociateRq,
) -> Result<(TcpStream, AssociateAc), DimseError> {
    let stream = TcpStream::connect(addr).await?;
    scu_open_association_on_stream(stream, rq).await
}

pub(super) async fn scu_open_association_tls(
    addr: SocketAddr,
    tls: &DimseTlsClientConfig,
    rq: &AssociateRq,
) -> Result<(tokio_rustls::client::TlsStream<TcpStream>, AssociateAc), DimseError> {
    let connector = build_dimse_tls_connector(tls)?;
    let server_name = ServerName::try_from(tls.server_name.clone()).map_err(|e| {
        DimseError::Tls(format!(
            "invalid TLS server name {:?}: {e}",
            tls.server_name
        ))
    })?;
    let tcp = TcpStream::connect(addr).await?;
    let tls_stream = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| DimseError::Tls(format!("TLS handshake failed: {e}")))?;
    scu_open_association_on_stream(tls_stream, rq).await
}

fn build_c_echo_rq(calling_ae: &str, called_ae: &str) -> Result<AssociateRq, DimseError> {
    let calling = validate_ae_title(calling_ae)?;
    let called = validate_ae_title(called_ae)?;
    Ok(AssociateRq {
        protocol_version: 1,
        called_ae: called,
        calling_ae: calling,
        application_context: APPLICATION_CONTEXT_UID.to_string(),
        presentation_contexts: vec![ProposedContext {
            id: 1,
            abstract_syntax: VERIFICATION_SOP_CLASS_UID.to_string(),
            transfer_syntaxes: vec![
                "1.2.840.10008.1.2.1".to_string(),
                "1.2.840.10008.1.2".to_string(),
            ],
        }],
        max_pdu_length: 65_536,
        impl_class_uid: Some(IMPL_CLASS_UID.to_string()),
        impl_version_name: Some(IMPL_VERSION_NAME.to_string()),
        role_selections: Vec::new(),
    })
}

async fn send_c_echo_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    ac: &AssociateAc,
) -> Result<u16, DimseError> {
    let accepted = ac
        .presentation_contexts
        .iter()
        .find(|pc| pc.id == 1 && pc.result == 0)
        .ok_or_else(|| DimseError::Protocol("Verification SOP Class rejected".to_string()))?;

    let cmd = DimseCommand {
        affected_sop_class_uid: VERIFICATION_SOP_CLASS_UID.to_string(),
        command_field: CMD_C_ECHO_RQ,
        message_id: Some(1),
        message_id_being_responded_to: None,
        move_destination: None,
        priority: None,
        data_set_type: DIMSE_NO_DATASET,
        status: None,
        affected_sop_instance_uid: None,
        number_of_remaining_subops: None,
        number_of_completed_subops: None,
        number_of_failed_subops: None,
        number_of_warning_subops: None,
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

    let status = loop {
        let pdu = read_pdu(&mut stream, 65_536).await?;
        if pdu.pdu_type == PDU_P_DATA_TF {
            let pdvs = decode_p_data_pdvs(&pdu.payload)?;
            if let Some(pdv) = pdvs.into_iter().find(|p| p.is_command) {
                let rsp = parse_dimse_command(&pdv.data)?;
                break rsp.status.unwrap_or(DIMSE_STATUS_PROCESSING_FAILURE);
            }
        }
    };

    write_pdu(&mut stream, PDU_RELEASE_RQ, &[0u8; 4]).await?;
    let _ = read_pdu(&mut stream, 1024).await?;
    Ok(status)
}

/// Opens a DIMSE association, issues a `C-ECHO-RQ`, releases cleanly, and returns the DIMSE status code.
pub async fn send_c_echo(
    addr: SocketAddr,
    calling_ae: &str,
    called_ae: &str,
) -> Result<u16, DimseError> {
    let rq = build_c_echo_rq(calling_ae, called_ae)?;
    let (stream, ac) = scu_open_association(addr, &rq).await?;
    send_c_echo_on_stream(stream, &ac).await
}

/// Opens a TLS-wrapped DIMSE association, issues a `C-ECHO-RQ`, releases cleanly, and returns the DIMSE status code.
pub async fn send_c_echo_tls(
    addr: SocketAddr,
    calling_ae: &str,
    called_ae: &str,
    tls: &DimseTlsClientConfig,
) -> Result<u16, DimseError> {
    let rq = build_c_echo_rq(calling_ae, called_ae)?;
    let (stream, ac) = scu_open_association_tls(addr, tls, &rq).await?;
    send_c_echo_on_stream(stream, &ac).await
}

type PreparedStoreBatch = (AssociateRq, Vec<(u8, String, String, Vec<u8>)>);

fn prepare_c_store_part10_batch(
    calling_ae: &str,
    called_ae: &str,
    part10_files: &[&[u8]],
) -> Result<PreparedStoreBatch, DimseError> {
    let calling = validate_ae_title(calling_ae)?;
    let called = validate_ae_title(called_ae)?;

    let mut extracted = Vec::with_capacity(part10_files.len());
    let mut pc_key_to_id: HashMap<(String, String), u8> = HashMap::new();
    let mut proposed = Vec::new();
    let mut next_pc_id = 1u8;

    for raw in part10_files {
        let (sop_class, sop_inst, ts_uid, ds_bytes) = extract_dimse_dataset_from_part10(raw)?;
        let key = (sop_class.clone(), ts_uid.clone());
        let pc_id = if let Some(&id) = pc_key_to_id.get(&key) {
            id
        } else {
            let id = next_pc_id;
            next_pc_id = next_pc_id.checked_add(2).ok_or_else(|| {
                DimseError::Protocol(
                    "exceeded max presentation contexts per association".to_string(),
                )
            })?;
            pc_key_to_id.insert(key, id);
            proposed.push(ProposedContext {
                id,
                abstract_syntax: sop_class.clone(),
                transfer_syntaxes: vec![ts_uid.clone()],
            });
            id
        };
        extracted.push((pc_id, sop_class, sop_inst, ds_bytes));
    }

    let rq = AssociateRq {
        protocol_version: 1,
        called_ae: called,
        calling_ae: calling,
        application_context: APPLICATION_CONTEXT_UID.to_string(),
        presentation_contexts: proposed,
        max_pdu_length: 65_536,
        impl_class_uid: Some(IMPL_CLASS_UID.to_string()),
        impl_version_name: Some(IMPL_VERSION_NAME.to_string()),
        role_selections: Vec::new(),
    };
    Ok((rq, extracted))
}

async fn send_c_store_part10_batch_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    ac: &AssociateAc,
    extracted: Vec<(u8, String, String, Vec<u8>)>,
) -> Result<Vec<u16>, DimseError> {
    let accepted_ids: HashMap<u8, u8> = ac
        .presentation_contexts
        .iter()
        .map(|pc| (pc.id, pc.result))
        .collect();

    let mut statuses = Vec::with_capacity(extracted.len());
    for (idx, (pc_id, sop_class, sop_inst, ds_bytes)) in extracted.into_iter().enumerate() {
        if accepted_ids.get(&pc_id).copied() != Some(0) {
            return Err(DimseError::Protocol(format!(
                "presentation context {pc_id} ({sop_class}) rejected"
            )));
        }
        let msg_id = (idx + 1) as u16;
        let cmd = DimseCommand {
            affected_sop_class_uid: sop_class,
            command_field: CMD_C_STORE_RQ,
            message_id: Some(msg_id),
            message_id_being_responded_to: None,
            move_destination: None,
            priority: Some(0),
            data_set_type: DIMSE_DATASET_PRESENT,
            status: None,
            affected_sop_instance_uid: Some(sop_inst),
            number_of_remaining_subops: None,
            number_of_completed_subops: None,
            number_of_failed_subops: None,
            number_of_warning_subops: None,
            ..DimseCommand::default()
        };
        write_pdata_message(
            &mut stream,
            pc_id,
            true,
            &encode_dimse_command(&cmd),
            ac.max_pdu_length,
        )
        .await?;
        write_pdata_message(&mut stream, pc_id, false, &ds_bytes, ac.max_pdu_length).await?;

        let mut cmd_buf = Vec::new();
        let mut got_last = false;
        let status = loop {
            let pdu = read_pdu(&mut stream, 65_536).await?;
            if pdu.pdu_type == PDU_ABORT {
                return Err(DimseError::Aborted);
            }
            if pdu.pdu_type == PDU_P_DATA_TF {
                for pdv in decode_p_data_pdvs(&pdu.payload)? {
                    if pdv.is_command {
                        cmd_buf.extend_from_slice(&pdv.data);
                        if pdv.is_last {
                            got_last = true;
                        }
                    }
                }
                if got_last {
                    let rsp = parse_dimse_command(&cmd_buf)?;
                    break rsp.status.unwrap_or(DIMSE_STATUS_PROCESSING_FAILURE);
                }
            }
        };
        statuses.push(status);
    }

    write_pdu(&mut stream, PDU_RELEASE_RQ, &[0u8; 4]).await?;
    let _ = read_pdu(&mut stream, 1024).await?;
    Ok(statuses)
}

/// Pushes a batch of DICOM Part-10 objects over DIMSE `C-STORE` and returns each instance's DIMSE status code.
pub async fn send_c_store_part10_batch(
    addr: SocketAddr,
    calling_ae: &str,
    called_ae: &str,
    part10_files: &[&[u8]],
) -> Result<Vec<u16>, DimseError> {
    if part10_files.is_empty() {
        return Ok(Vec::new());
    }
    let (rq, extracted) = prepare_c_store_part10_batch(calling_ae, called_ae, part10_files)?;
    let (stream, ac) = scu_open_association(addr, &rq).await?;
    send_c_store_part10_batch_on_stream(stream, &ac, extracted).await
}

/// Pushes a batch of DICOM Part-10 objects over TLS-wrapped DIMSE `C-STORE` and returns each instance's DIMSE status code.
pub async fn send_c_store_part10_batch_tls(
    addr: SocketAddr,
    calling_ae: &str,
    called_ae: &str,
    part10_files: &[&[u8]],
    tls: &DimseTlsClientConfig,
) -> Result<Vec<u16>, DimseError> {
    if part10_files.is_empty() {
        return Ok(Vec::new());
    }
    let (rq, extracted) = prepare_c_store_part10_batch(calling_ae, called_ae, part10_files)?;
    let (stream, ac) = scu_open_association_tls(addr, tls, &rq).await?;
    send_c_store_part10_batch_on_stream(stream, &ac, extracted).await
}

/// Sends a batch of Part-10 objects to an already-resolved `MoveDestinationTarget` (plain TCP or `tls://`).
pub async fn send_c_store_part10_batch_to_resolved_target(
    addr: SocketAddr,
    target: &MoveDestinationTarget,
    calling_ae: &str,
    called_ae: &str,
    part10_files: &[&[u8]],
    outbound_tls: Option<&DimseOutboundTlsConfig>,
) -> Result<Vec<u16>, DimseError> {
    if !target.use_tls {
        return send_c_store_part10_batch(addr, calling_ae, called_ae, part10_files).await;
    }
    let tls_cfg = outbound_tls.ok_or_else(|| {
        DimseError::Tls(format!(
            "destination AE {called_ae} uses tls:// but outbound DIMSE TLS CA is not configured (set DIMSE_TLS_OUTBOUND_CA / --dimse-tls-outbound-ca)"
        ))
    })?;
    let server_name = target.tls_server_name.clone().ok_or_else(|| {
        DimseError::Tls(format!(
            "missing TLS server name for DIMSE destination {called_ae}"
        ))
    })?;
    let client_cfg = DimseTlsClientConfig {
        server_name,
        ca_cert_path: tls_cfg.ca_cert_path.clone(),
        client_cert_path: tls_cfg.client_cert_path.clone(),
        client_key_path: tls_cfg.client_key_path.clone(),
    };
    send_c_store_part10_batch_tls(addr, calling_ae, called_ae, part10_files, &client_cfg).await
}

/// Sends a DICOM `C-ECHO-RQ` to a resolved `MoveDestinationTarget` (plain TCP or TLS/mTLS).
pub async fn send_c_echo_to_resolved_target(
    addr: SocketAddr,
    target: &MoveDestinationTarget,
    calling_ae: &str,
    called_ae: &str,
    outbound_tls: Option<&DimseOutboundTlsConfig>,
) -> Result<u16, DimseError> {
    if !target.use_tls {
        return send_c_echo(addr, calling_ae, called_ae).await;
    }
    let tls_cfg = outbound_tls.ok_or_else(|| {
        DimseError::Tls(format!(
            "destination AE {called_ae} uses tls:// but outbound DIMSE TLS CA is not configured (set DIMSE_TLS_OUTBOUND_CA / --dimse-tls-outbound-ca)"
        ))
    })?;
    let server_name = target.tls_server_name.clone().ok_or_else(|| {
        DimseError::Tls(format!(
            "missing TLS server name for DIMSE destination {called_ae}"
        ))
    })?;
    let client_cfg = DimseTlsClientConfig {
        server_name,
        ca_cert_path: tls_cfg.ca_cert_path.clone(),
        client_cert_path: tls_cfg.client_cert_path.clone(),
        client_key_path: tls_cfg.client_key_path.clone(),
    };
    send_c_echo_tls(addr, calling_ae, called_ae, &client_cfg).await
}

/// Resolves and forwards a batch of Part-10 objects to a destination spec (`host:port` or `tls://host:port[?sni=host]`).
pub async fn send_c_store_part10_batch_to_destination(
    dest_spec: &str,
    calling_ae: &str,
    called_ae: &str,
    part10_files: &[&[u8]],
    outbound_tls: Option<&DimseOutboundTlsConfig>,
) -> Result<Vec<u16>, DimseError> {
    let target = parse_move_destination_uri(dest_spec)?;
    let mut resolved = tokio::net::lookup_host(target.address.as_str()).await?;
    let addr = resolved.next().ok_or_else(|| {
        DimseError::Protocol(format!(
            "no socket addresses resolved for DIMSE destination {called_ae} ({})",
            target.address
        ))
    })?;
    send_c_store_part10_batch_to_resolved_target(
        addr,
        &target,
        calling_ae,
        called_ae,
        part10_files,
        outbound_tls,
    )
    .await
}

pub(super) fn build_single_sop_rq(
    calling_ae: &str,
    called_ae: &str,
    sop_class_uid: &str,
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
            abstract_syntax: sop_class_uid.to_string(),
            transfer_syntaxes: vec![
                "1.2.840.10008.1.2.1".to_string(),
                "1.2.840.10008.1.2".to_string(),
            ],
        }],
        max_pdu_length: 65_536,
        impl_class_uid: Some(IMPL_CLASS_UID.to_string()),
        impl_version_name: Some(IMPL_VERSION_NAME.to_string()),
        role_selections: Vec::new(),
    })
}

pub(super) async fn resolve_destination_target_addr(
    dest_spec: &str,
    called_ae: &str,
) -> Result<(SocketAddr, MoveDestinationTarget), DimseError> {
    let target = parse_move_destination_uri(dest_spec)?;
    let addr = tokio::net::lookup_host(target.address.clone())
        .await?
        .next()
        .ok_or_else(|| {
            DimseError::Protocol(format!(
                "no socket addresses resolved for DIMSE destination {called_ae} ({})",
                target.address
            ))
        })?;
    Ok((addr, target))
}

pub(super) fn build_outbound_client_tls(
    target: &MoveDestinationTarget,
    called_ae: &str,
    outbound_tls: Option<&DimseOutboundTlsConfig>,
) -> Result<DimseTlsClientConfig, DimseError> {
    let tls_cfg = outbound_tls.ok_or_else(|| {
        DimseError::Tls(format!(
            "destination AE {called_ae} uses tls:// but outbound DIMSE TLS CA is not configured (set DIMSE_TLS_OUTBOUND_CA / --dimse-tls-outbound-ca)"
        ))
    })?;
    let server_name = target.tls_server_name.clone().ok_or_else(|| {
        DimseError::Tls(format!(
            "missing TLS server name for DIMSE destination {called_ae}"
        ))
    })?;
    Ok(DimseTlsClientConfig {
        server_name,
        ca_cert_path: tls_cfg.ca_cert_path.clone(),
        client_cert_path: tls_cfg.client_cert_path.clone(),
        client_key_path: tls_cfg.client_key_path.clone(),
    })
}

async fn send_c_find_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    ac: &AssociateAc,
    sop_class_uid: &str,
    query: &InMemDicomObject,
) -> Result<Vec<InMemDicomObject>, DimseError> {
    let accepted = ac
        .presentation_contexts
        .iter()
        .find(|pc| pc.id == 1 && pc.result == 0)
        .ok_or_else(|| {
            DimseError::Protocol(format!("C-FIND SOP Class {sop_class_uid} rejected"))
        })?;
    let ts_uid = accepted
        .transfer_syntax
        .as_deref()
        .unwrap_or("1.2.840.10008.1.2.1");

    let query_bytes = encode_dimse_object_bytes(query.clone(), sop_class_uid, ts_uid)?;
    let cmd = DimseCommand {
        affected_sop_class_uid: sop_class_uid.to_string(),
        command_field: CMD_C_FIND_RQ,
        message_id: Some(1),
        message_id_being_responded_to: None,
        move_destination: None,
        priority: Some(0),
        data_set_type: DIMSE_DATASET_PRESENT,
        status: None,
        affected_sop_instance_uid: None,
        number_of_remaining_subops: None,
        number_of_completed_subops: None,
        number_of_failed_subops: None,
        number_of_warning_subops: None,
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
        &query_bytes,
        ac.max_pdu_length,
    )
    .await?;

    let scu_cfg = DimseConfig {
        io_timeout: Duration::from_secs(60),
        ..DimseConfig::default()
    };
    let mut matches = Vec::new();
    while let Some((_, rsp_cmd, ds_opt)) = read_dimse_message(&mut stream, &scu_cfg).await? {
        let status = rsp_cmd.status.unwrap_or(DIMSE_STATUS_PROCESSING_FAILURE);
        if status == DIMSE_STATUS_PENDING || status == 0xFF01 {
            if let Some(ds) = ds_opt {
                matches.push(decode_dimse_object_bytes(sop_class_uid, ts_uid, &ds)?);
            }
            continue;
        }
        if status == DIMSE_STATUS_SUCCESS {
            break;
        }
        return Err(DimseError::Protocol(format!(
            "C-FIND failed with status 0x{status:04X}"
        )));
    }

    write_pdu(&mut stream, PDU_RELEASE_RQ, &[0u8; 4]).await?;
    let _ = read_pdu(&mut stream, 1024).await?;
    Ok(matches)
}

/// Queries a DIMSE `C-FIND` SCP and returns the list of matched DICOM response datasets.
pub async fn send_c_find(
    addr: SocketAddr,
    calling_ae: &str,
    called_ae: &str,
    sop_class_uid: &str,
    query: &InMemDicomObject,
) -> Result<Vec<InMemDicomObject>, DimseError> {
    let rq = build_single_sop_rq(calling_ae, called_ae, sop_class_uid)?;
    let (stream, ac) = scu_open_association(addr, &rq).await?;
    send_c_find_on_stream(stream, &ac, sop_class_uid, query).await
}

/// Queries a destination (`host:port` or `tls://host:port[?sni=host]`) via DIMSE `C-FIND` and returns matched datasets.
pub async fn send_c_find_to_destination(
    dest_spec: &str,
    calling_ae: &str,
    called_ae: &str,
    sop_class_uid: &str,
    query: &InMemDicomObject,
    outbound_tls: Option<&DimseOutboundTlsConfig>,
) -> Result<Vec<InMemDicomObject>, DimseError> {
    let (addr, target) = resolve_destination_target_addr(dest_spec, called_ae).await?;
    let rq = build_single_sop_rq(calling_ae, called_ae, sop_class_uid)?;
    if !target.use_tls {
        let (stream, ac) = scu_open_association(addr, &rq).await?;
        send_c_find_on_stream(stream, &ac, sop_class_uid, query).await
    } else {
        let client_cfg = build_outbound_client_tls(&target, called_ae, outbound_tls)?;
        let (stream, ac) = scu_open_association_tls(addr, &client_cfg, &rq).await?;
        send_c_find_on_stream(stream, &ac, sop_class_uid, query).await
    }
}

/// Queries a Modality Worklist (MWL `1.2.840.10008.5.1.4.31`) SCP over DIMSE `C-FIND`.
pub async fn send_mwl_find_to_destination(
    dest_spec: &str,
    calling_ae: &str,
    called_ae: &str,
    query: &InMemDicomObject,
    outbound_tls: Option<&DimseOutboundTlsConfig>,
) -> Result<Vec<InMemDicomObject>, DimseError> {
    send_c_find_to_destination(
        dest_spec,
        calling_ae,
        called_ae,
        MODALITY_WORKLIST_FIND_UID,
        query,
        outbound_tls,
    )
    .await
}

#[derive(Debug, Clone)]
pub struct CGetResult {
    pub final_status: u16,
    pub completed: u16,
    pub failed: u16,
    pub warning: u16,
    pub instances: Vec<Vec<u8>>,
}

/// Standard clinical and AI storage SOP Class UIDs proposed by `tomo get` during `C-GET`.
pub const DEFAULT_C_GET_STORAGE_SOP_CLASSES: &[&str] = &[
    "1.2.840.10008.5.1.4.1.1.2",      // CT Image Storage
    "1.2.840.10008.5.1.4.1.1.2.1",    // Enhanced CT Image Storage
    "1.2.840.10008.5.1.4.1.1.4",      // MR Image Storage
    "1.2.840.10008.5.1.4.1.1.4.1",    // Enhanced MR Image Storage
    "1.2.840.10008.5.1.4.1.1.1",      // Computed Radiography Image Storage
    "1.2.840.10008.5.1.4.1.1.1.1",    // Digital X-Ray Image Storage - For Presentation
    "1.2.840.10008.5.1.4.1.1.1.1.1",  // Digital X-Ray Image Storage - For Processing
    "1.2.840.10008.5.1.4.1.1.1.2",    // Digital Mammography X-Ray - For Presentation
    "1.2.840.10008.5.1.4.1.1.1.2.1",  // Digital Mammography X-Ray - For Processing
    "1.2.840.10008.5.1.4.1.1.6.1",    // Ultrasound Image Storage
    "1.2.840.10008.5.1.4.1.1.3.1",    // Ultrasound Multi-Frame Image Storage
    "1.2.840.10008.5.1.4.1.1.7",      // Secondary Capture Image Storage
    "1.2.840.10008.5.1.4.1.1.7.4",    // Multi-Frame True Color Secondary Capture
    "1.2.840.10008.5.1.4.1.1.12.1",   // X-Ray Angiographic Image Storage
    "1.2.840.10008.5.1.4.1.1.12.2",   // X-Ray Radiofluoroscopic Image Storage
    "1.2.840.10008.5.1.4.1.1.13.1.3", // Breast Tomosynthesis Image Storage
    "1.2.840.10008.5.1.4.1.1.20",     // Nuclear Medicine Image Storage
    "1.2.840.10008.5.1.4.1.1.128",    // Positron Emission Tomography Image Storage
    "1.2.840.10008.5.1.4.1.1.66.4",   // Segmentation Storage
    "1.2.840.10008.5.1.4.1.1.11.1",   // Grayscale Softcopy Presentation State Storage
    "1.2.840.10008.5.1.4.1.1.88.11",  // Basic Text SR Storage
    "1.2.840.10008.5.1.4.1.1.88.22",  // Enhanced SR Storage
    "1.2.840.10008.5.1.4.1.1.88.33",  // Comprehensive SR Storage
    "1.2.840.10008.5.1.4.1.1.88.34",  // Comprehensive 3D SR Storage
    "1.2.840.10008.5.1.4.1.1.88.59",  // Key Object Selection Document Storage
    "1.2.840.10008.5.1.4.1.1.104.1",  // Encapsulated PDF Storage
    "1.2.840.10008.5.1.4.1.1.481.3",  // RT Structure Set Storage
    "1.2.840.10008.5.1.4.1.1.481.2",  // RT Dose Storage
    "1.2.840.10008.5.1.4.1.1.481.5",  // RT Plan Storage
    "1.2.840.10008.5.1.4.1.1.77.1.6", // VL Whole Slide Microscopy Image Storage
];

/// Transfer syntaxes proposed per storage SOP class during `tomo get` (`C-GET`).
pub const DEFAULT_C_GET_TRANSFER_SYNTAXES: &[&str] = &[
    "1.2.840.10008.1.2.1",     // Explicit VR Little Endian
    "1.2.840.10008.1.2",       // Implicit VR Little Endian
    "1.2.840.10008.1.2.4.90",  // JPEG 2000 Lossless Only
    "1.2.840.10008.1.2.4.91",  // JPEG 2000
    "1.2.840.10008.1.2.4.70",  // JPEG Lossless SV1
    "1.2.840.10008.1.2.4.50",  // JPEG Baseline
    "1.2.840.10008.1.2.5",     // RLE Lossless
    "1.2.840.10008.1.2.4.201", // HTJ2K Lossless
    "1.2.840.10008.1.2.4.202", // HTJ2K RPCL
    "1.2.840.10008.1.2.4.203", // HTJ2K Lossy
];

fn build_c_get_associate_rq(
    calling_ae: &str,
    called_ae: &str,
    sop_class_uid: &str,
    storage_sop_classes: &[&str],
    storage_transfer_syntaxes: &[&str],
) -> Result<AssociateRq, DimseError> {
    let calling = validate_ae_title(calling_ae)?;
    let called = validate_ae_title(called_ae)?;
    let ts_list: Vec<String> = storage_transfer_syntaxes
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    let mut proposed = vec![ProposedContext {
        id: 1,
        abstract_syntax: sop_class_uid.to_string(),
        transfer_syntaxes: vec![
            "1.2.840.10008.1.2.1".to_string(),
            "1.2.840.10008.1.2".to_string(),
        ],
    }];
    let mut role_selections = Vec::with_capacity(storage_sop_classes.len());
    let mut next_id = 3u8;
    for &st_uid in storage_sop_classes {
        let id = next_id;
        next_id = next_id
            .checked_add(2)
            .ok_or_else(|| DimseError::Protocol("exceeded presentation contexts".to_string()))?;
        proposed.push(ProposedContext {
            id,
            abstract_syntax: st_uid.to_string(),
            transfer_syntaxes: ts_list.clone(),
        });
        role_selections.push(RoleSelection {
            sop_class_uid: st_uid.to_string(),
            scu_role: 0,
            scp_role: 1,
        });
    }

    Ok(AssociateRq {
        protocol_version: 1,
        called_ae: called,
        calling_ae: calling,
        application_context: APPLICATION_CONTEXT_UID.to_string(),
        presentation_contexts: proposed,
        max_pdu_length: 65_536,
        impl_class_uid: Some(IMPL_CLASS_UID.to_string()),
        impl_version_name: Some(IMPL_VERSION_NAME.to_string()),
        role_selections,
    })
}

async fn send_c_get_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    ac: &AssociateAc,
    sop_class_uid: &str,
    query: &InMemDicomObject,
) -> Result<CGetResult, DimseError> {
    let mut accepted_ts: HashMap<u8, String> = HashMap::new();
    for pc in &ac.presentation_contexts {
        if pc.result == 0 {
            if let Some(ref ts) = pc.transfer_syntax {
                accepted_ts.insert(pc.id, ts.clone());
            }
        }
    }
    let get_ts = accepted_ts
        .get(&1)
        .cloned()
        .ok_or_else(|| DimseError::Protocol(format!("C-GET SOP Class {sop_class_uid} rejected")))?;

    let query_bytes = encode_dimse_object_bytes(query.clone(), sop_class_uid, &get_ts)?;
    let cmd = DimseCommand {
        affected_sop_class_uid: sop_class_uid.to_string(),
        command_field: CMD_C_GET_RQ,
        message_id: Some(1),
        message_id_being_responded_to: None,
        move_destination: None,
        priority: Some(0),
        data_set_type: DIMSE_DATASET_PRESENT,
        status: None,
        affected_sop_instance_uid: None,
        number_of_remaining_subops: None,
        number_of_completed_subops: None,
        number_of_failed_subops: None,
        number_of_warning_subops: None,
        ..DimseCommand::default()
    };
    write_pdata_message(
        &mut stream,
        1,
        true,
        &encode_dimse_command(&cmd),
        ac.max_pdu_length,
    )
    .await?;
    write_pdata_message(&mut stream, 1, false, &query_bytes, ac.max_pdu_length).await?;

    let scu_cfg = DimseConfig {
        io_timeout: Duration::from_secs(60),
        ..DimseConfig::default()
    };
    let mut instances = Vec::new();
    let mut result = CGetResult {
        final_status: DIMSE_STATUS_PROCESSING_FAILURE,
        completed: 0,
        failed: 0,
        warning: 0,
        instances: Vec::new(),
    };

    while let Some((pc_id, msg_cmd, ds_opt)) = read_dimse_message(&mut stream, &scu_cfg).await? {
        match msg_cmd.command_field {
            CMD_C_STORE_RQ => {
                let sop_inst = msg_cmd
                    .affected_sop_instance_uid
                    .clone()
                    .unwrap_or_default();
                let st_ts = accepted_ts
                    .get(&pc_id)
                    .map(String::as_str)
                    .unwrap_or("1.2.840.10008.1.2.1");
                if let Some(ds_bytes) = ds_opt {
                    instances.push(build_part10_from_dimse_dataset(
                        &msg_cmd.affected_sop_class_uid,
                        &sop_inst,
                        st_ts,
                        &ds_bytes,
                    ));
                }
                let store_rsp = DimseCommand {
                    affected_sop_class_uid: msg_cmd.affected_sop_class_uid,
                    command_field: CMD_C_STORE_RSP,
                    message_id: None,
                    message_id_being_responded_to: msg_cmd.message_id,
                    move_destination: None,
                    priority: None,
                    data_set_type: DIMSE_NO_DATASET,
                    status: Some(DIMSE_STATUS_SUCCESS),
                    affected_sop_instance_uid: (!sop_inst.is_empty()).then_some(sop_inst),
                    number_of_remaining_subops: None,
                    number_of_completed_subops: None,
                    number_of_failed_subops: None,
                    number_of_warning_subops: None,
                    ..DimseCommand::default()
                };
                write_pdata_message(
                    &mut stream,
                    pc_id,
                    true,
                    &encode_dimse_command(&store_rsp),
                    ac.max_pdu_length,
                )
                .await?;
            }
            CMD_C_GET_RSP => {
                let status = msg_cmd.status.unwrap_or(DIMSE_STATUS_PROCESSING_FAILURE);
                result.completed = msg_cmd
                    .number_of_completed_subops
                    .unwrap_or(result.completed);
                result.failed = msg_cmd.number_of_failed_subops.unwrap_or(result.failed);
                result.warning = msg_cmd.number_of_warning_subops.unwrap_or(result.warning);
                if status == DIMSE_STATUS_PENDING {
                    continue;
                }
                result.final_status = status;
                break;
            }
            other => {
                return Err(DimseError::Protocol(format!(
                    "unexpected command 0x{other:04X} during C-GET"
                )));
            }
        }
    }

    write_pdu(&mut stream, PDU_RELEASE_RQ, &[0u8; 4]).await?;
    let _ = read_pdu(&mut stream, 1024).await?;
    result.instances = instances;
    Ok(result)
}

/// Retrieves matching DICOM objects via DIMSE `C-GET` with PS3.8 `0x54` SCP/SCU role selection, returning Part-10 bytes.
pub async fn send_c_get(
    addr: SocketAddr,
    calling_ae: &str,
    called_ae: &str,
    sop_class_uid: &str,
    query: &InMemDicomObject,
    storage_sop_classes: &[&str],
    storage_transfer_syntax: &str,
) -> Result<CGetResult, DimseError> {
    let rq = build_c_get_associate_rq(
        calling_ae,
        called_ae,
        sop_class_uid,
        storage_sop_classes,
        &[storage_transfer_syntax],
    )?;
    let (stream, ac) = scu_open_association(addr, &rq).await?;
    send_c_get_on_stream(stream, &ac, sop_class_uid, query).await
}

/// Retrieves matching DICOM objects via DIMSE `C-GET` from a destination spec (`host:port` or `tls://host:port[?sni=host]`).
#[allow(clippy::too_many_arguments)]
pub async fn send_c_get_to_destination(
    dest_spec: &str,
    calling_ae: &str,
    called_ae: &str,
    sop_class_uid: &str,
    query: &InMemDicomObject,
    storage_sop_classes: &[&str],
    storage_transfer_syntaxes: &[&str],
    outbound_tls: Option<&DimseOutboundTlsConfig>,
) -> Result<CGetResult, DimseError> {
    let (addr, target) = resolve_destination_target_addr(dest_spec, called_ae).await?;
    let rq = build_c_get_associate_rq(
        calling_ae,
        called_ae,
        sop_class_uid,
        storage_sop_classes,
        storage_transfer_syntaxes,
    )?;
    if !target.use_tls {
        let (stream, ac) = scu_open_association(addr, &rq).await?;
        send_c_get_on_stream(stream, &ac, sop_class_uid, query).await
    } else {
        let client_cfg = build_outbound_client_tls(&target, called_ae, outbound_tls)?;
        let (stream, ac) = scu_open_association_tls(addr, &client_cfg, &rq).await?;
        send_c_get_on_stream(stream, &ac, sop_class_uid, query).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CMoveResult {
    pub status: u16,
    pub completed: u16,
    pub failed: u16,
    pub warning: u16,
}

async fn send_c_move_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    ac: &AssociateAc,
    dest: String,
    sop_class_uid: &str,
    query_pairs: &[(Tag, &str)],
) -> Result<CMoveResult, DimseError> {
    let accepted = ac
        .presentation_contexts
        .iter()
        .find(|pc| pc.id == 1 && pc.result == 0)
        .ok_or_else(|| {
            DimseError::Protocol(format!("C-MOVE SOP Class {sop_class_uid} rejected"))
        })?;
    let ts_uid = accepted
        .transfer_syntax
        .as_deref()
        .unwrap_or("1.2.840.10008.1.2.1");

    let mut query = InMemDicomObject::new_empty();
    for &(tag, value) in query_pairs {
        let vr = if tag == tags::QUERY_RETRIEVE_LEVEL {
            VR::CS
        } else if matches!(
            tag,
            tags::STUDY_INSTANCE_UID | tags::SERIES_INSTANCE_UID | tags::SOP_INSTANCE_UID
        ) {
            VR::UI
        } else {
            VR::LO
        };
        query.put_element(DataElement::new(tag, vr, PrimitiveValue::from(value)));
    }

    let query_bytes = encode_dimse_object_bytes(query, sop_class_uid, ts_uid)?;
    let cmd = DimseCommand {
        affected_sop_class_uid: sop_class_uid.to_string(),
        command_field: CMD_C_MOVE_RQ,
        message_id: Some(1),
        message_id_being_responded_to: None,
        move_destination: Some(dest),
        priority: Some(0),
        data_set_type: DIMSE_DATASET_PRESENT,
        status: None,
        affected_sop_instance_uid: None,
        number_of_remaining_subops: None,
        number_of_completed_subops: None,
        number_of_failed_subops: None,
        number_of_warning_subops: None,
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
        &query_bytes,
        ac.max_pdu_length,
    )
    .await?;

    let scu_cfg = DimseConfig {
        io_timeout: Duration::from_secs(60),
        ..DimseConfig::default()
    };
    let mut result = CMoveResult {
        status: DIMSE_STATUS_PROCESSING_FAILURE,
        completed: 0,
        failed: 0,
        warning: 0,
    };

    while let Some((_pc_id, msg_cmd, _ds)) = read_dimse_message(&mut stream, &scu_cfg).await? {
        if msg_cmd.command_field == CMD_C_MOVE_RSP {
            let status = msg_cmd.status.unwrap_or(DIMSE_STATUS_PROCESSING_FAILURE);
            result.completed = msg_cmd
                .number_of_completed_subops
                .unwrap_or(result.completed);
            result.failed = msg_cmd.number_of_failed_subops.unwrap_or(result.failed);
            result.warning = msg_cmd.number_of_warning_subops.unwrap_or(result.warning);
            if status == DIMSE_STATUS_PENDING {
                continue;
            }
            result.status = status;
            break;
        }
    }

    write_pdu(&mut stream, PDU_RELEASE_RQ, &[0u8; 4]).await?;
    let _ = read_pdu(&mut stream, 1024).await?;
    Ok(result)
}

/// Requests a DIMSE `C-MOVE` SCP to forward matching instances to `move_destination` over a separate `C-STORE` association.
pub async fn send_c_move(
    addr: SocketAddr,
    calling_ae: &str,
    called_ae: &str,
    move_destination: &str,
    sop_class_uid: &str,
    query_pairs: &[(Tag, &str)],
) -> Result<CMoveResult, DimseError> {
    let dest = validate_ae_title(move_destination)?;
    let rq = build_single_sop_rq(calling_ae, called_ae, sop_class_uid)?;
    let (stream, ac) = scu_open_association(addr, &rq).await?;
    send_c_move_on_stream(stream, &ac, dest, sop_class_uid, query_pairs).await
}

/// Requests a destination (`host:port` or `tls://host:port[?sni=host]`) via DIMSE `C-MOVE` to push matching instances to `move_destination`.
pub async fn send_c_move_to_destination(
    dest_spec: &str,
    calling_ae: &str,
    called_ae: &str,
    move_destination: &str,
    sop_class_uid: &str,
    query_pairs: &[(Tag, &str)],
    outbound_tls: Option<&DimseOutboundTlsConfig>,
) -> Result<CMoveResult, DimseError> {
    let dest = validate_ae_title(move_destination)?;
    let (addr, target) = resolve_destination_target_addr(dest_spec, called_ae).await?;
    let rq = build_single_sop_rq(calling_ae, called_ae, sop_class_uid)?;
    if !target.use_tls {
        let (stream, ac) = scu_open_association(addr, &rq).await?;
        send_c_move_on_stream(stream, &ac, dest, sop_class_uid, query_pairs).await
    } else {
        let client_cfg = build_outbound_client_tls(&target, called_ae, outbound_tls)?;
        let (stream, ac) = scu_open_association_tls(addr, &client_cfg, &rq).await?;
        send_c_move_on_stream(stream, &ac, dest, sop_class_uid, query_pairs).await
    }
}
