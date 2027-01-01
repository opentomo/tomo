use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;

use bytes::Bytes;
use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::tags;
use dicom_object::{from_reader, FileMetaTableBuilder, InMemDicomObject, OpenFileOptions};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::part10::Part10TransferSyntax;
use crate::qido::{IncludeFields, QidoQuery};
use crate::spool::{is_non_pixel_result_sop_class, serialize_header_only_obj};

use super::*;

/// Validates a DICOM AE Title (`1..=16` printable ASCII characters, trimmed).
pub fn validate_ae_title(raw: &str) -> Result<String, DimseError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 16 {
        return Err(DimseError::Protocol(format!(
            "AE title {raw:?} must be 1..=16 non-empty ASCII characters"
        )));
    }
    if !trimmed
        .bytes()
        .all(|b| (0x20..=0x7E).contains(&b) && b != b'\\')
    {
        return Err(DimseError::Protocol(format!(
            "AE title {raw:?} contains invalid characters"
        )));
    }
    Ok(trimmed.to_string())
}

pub(super) fn encode_ae_padded(ae: &str) -> [u8; 16] {
    let mut buf = [b' '; 16];
    let trimmed = ae.trim();
    let bytes = trimmed.as_bytes();
    let n = bytes.len().min(16);
    buf[..n].copy_from_slice(&bytes[..n]);
    buf
}

pub(super) fn decode_ae_padded(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

pub(super) fn decode_uid_trimmed(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace())
        .to_string()
}

pub(super) fn pad_even_uid(uid: &str) -> Vec<u8> {
    let mut b = uid.as_bytes().to_vec();
    if b.len() % 2 == 1 {
        b.push(0x00);
    }
    b
}

pub(super) fn pad_even_sh(val: &str) -> Vec<u8> {
    let mut b = val.as_bytes().to_vec();
    if b.len() % 2 == 1 {
        b.push(b' ');
    }
    b
}

fn write_be_item(out: &mut Vec<u8>, item_type: u8, payload: &[u8]) -> Result<(), DimseError> {
    let len = u16::try_from(payload.len())
        .map_err(|_| DimseError::Protocol("item payload exceeds u16 length".to_string()))?;
    out.push(item_type);
    out.push(0x00);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// Returns true for Verification (`C-ECHO`), Storage (`C-STORE`/`C-GET`), and Q/R (`C-FIND`/`C-GET`) SOP classes.
pub fn is_supported_abstract_syntax(uid: &str) -> bool {
    uid == VERIFICATION_SOP_CLASS_UID
        || uid.starts_with("1.2.840.10008.5.1.4.1.1.")
        || matches!(
            uid,
            PATIENT_ROOT_QR_FIND_UID
                | STUDY_ROOT_QR_FIND_UID
                | PATIENT_ROOT_QR_GET_UID
                | STUDY_ROOT_QR_GET_UID
                | PATIENT_ROOT_QR_MOVE_UID
                | STUDY_ROOT_QR_MOVE_UID
                | MODALITY_WORKLIST_FIND_UID
                | MPPS_SOP_CLASS_UID
                | STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID
        )
}

/// Selects accepted abstract and transfer syntaxes from an `A-ASSOCIATE-RQ` presentation context list.
pub fn negotiate_presentation_contexts(proposed: &[ProposedContext]) -> Vec<AcceptedContext> {
    proposed
        .iter()
        .map(|pc| {
            if !is_supported_abstract_syntax(&pc.abstract_syntax) {
                return AcceptedContext {
                    id: pc.id,
                    result: 3, // abstract-syntax-not-supported
                    transfer_syntax: None,
                };
            }
            for &pref in SUPPORTED_DIMSE_TRANSFER_SYNTAXES {
                if pc.transfer_syntaxes.iter().any(|ts| ts == pref) {
                    return AcceptedContext {
                        id: pc.id,
                        result: 0, // acceptance
                        transfer_syntax: Some(pref.to_string()),
                    };
                }
            }
            AcceptedContext {
                id: pc.id,
                result: 4, // transfer-syntaxes-not-supported
                transfer_syntax: None,
            }
        })
        .collect()
}

pub async fn read_pdu<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_payload_bytes: usize,
) -> Result<RawPdu, DimseError> {
    let mut hdr = [0u8; 6];
    reader.read_exact(&mut hdr).await?;
    let pdu_type = hdr[0];
    let len = u32::from_be_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]) as usize;
    if len > max_payload_bytes {
        return Err(DimseError::DatasetTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(RawPdu { pdu_type, payload })
}

pub async fn write_pdu<W: AsyncWrite + Unpin>(
    writer: &mut W,
    pdu_type: u8,
    payload: &[u8],
) -> Result<(), DimseError> {
    let len = u32::try_from(payload.len())
        .map_err(|_| DimseError::Protocol("PDU exceeds u32 length".to_string()))?;
    let mut hdr = [0u8; 6];
    hdr[0] = pdu_type;
    hdr[2..6].copy_from_slice(&len.to_be_bytes());
    writer.write_all(&hdr).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

fn parse_role_selection_subitem(body: &[u8]) -> Result<RoleSelection, DimseError> {
    if body.len() < 4 {
        return Err(DimseError::Protocol(
            "truncated SCP/SCU role selection sub-item".to_string(),
        ));
    }
    let uid_len = u16::from_be_bytes([body[0], body[1]]) as usize;
    if 2 + uid_len + 2 > body.len() {
        return Err(DimseError::Protocol(
            "invalid UID length in SCP/SCU role selection sub-item".to_string(),
        ));
    }
    let sop_class_uid = decode_uid_trimmed(&body[2..2 + uid_len]);
    let scu_role = body[2 + uid_len];
    let scp_role = body[2 + uid_len + 1];
    Ok(RoleSelection {
        sop_class_uid,
        scu_role,
        scp_role,
    })
}

fn encode_role_selection_subitem(
    ui_buf: &mut Vec<u8>,
    rs: &RoleSelection,
) -> Result<(), DimseError> {
    let uid_bytes = rs.sop_class_uid.as_bytes();
    let uid_len = u16::try_from(uid_bytes.len())
        .map_err(|_| DimseError::Protocol("role selection UID exceeds u16 length".to_string()))?;
    let mut body = Vec::with_capacity(4 + uid_bytes.len());
    body.extend_from_slice(&uid_len.to_be_bytes());
    body.extend_from_slice(uid_bytes);
    body.push(rs.scu_role);
    body.push(rs.scp_role);
    write_be_item(ui_buf, 0x54, &body)
}

pub fn parse_associate_rq(payload: &[u8]) -> Result<AssociateRq, DimseError> {
    if payload.len() < 68 {
        return Err(DimseError::Protocol(format!(
            "A-ASSOCIATE-RQ too short ({} < 68 bytes)",
            payload.len()
        )));
    }
    let protocol_version = u16::from_be_bytes([payload[0], payload[1]]);
    let called_ae = decode_ae_padded(&payload[4..20]);
    let calling_ae = decode_ae_padded(&payload[20..36]);

    let mut application_context = String::new();
    let mut presentation_contexts = Vec::new();
    let mut max_pdu_length = 16_384u32;
    let mut impl_class_uid = None;
    let mut impl_version_name = None;
    let mut role_selections = Vec::new();

    let mut pos = 68usize;
    while pos + 4 <= payload.len() {
        let item_type = payload[pos];
        let item_len = u16::from_be_bytes([payload[pos + 2], payload[pos + 3]]) as usize;
        pos += 4;
        if pos + item_len > payload.len() {
            return Err(DimseError::Protocol(
                "truncated variable item in A-ASSOCIATE-RQ".to_string(),
            ));
        }
        let body = &payload[pos..pos + item_len];
        pos += item_len;

        match item_type {
            0x10 => {
                application_context = decode_uid_trimmed(body);
            }
            0x20 => {
                if body.len() < 4 {
                    return Err(DimseError::Protocol(
                        "truncated presentation context item in A-ASSOCIATE-RQ".to_string(),
                    ));
                }
                let id = body[0];
                let mut abstract_syntax = String::new();
                let mut transfer_syntaxes = Vec::new();
                let mut sub = 4usize;
                while sub + 4 <= body.len() {
                    let sub_type = body[sub];
                    let sub_len = u16::from_be_bytes([body[sub + 2], body[sub + 3]]) as usize;
                    sub += 4;
                    if sub + sub_len > body.len() {
                        return Err(DimseError::Protocol(
                            "truncated sub-item in presentation context".to_string(),
                        ));
                    }
                    let sub_val = &body[sub..sub + sub_len];
                    sub += sub_len;
                    match sub_type {
                        0x30 => abstract_syntax = decode_uid_trimmed(sub_val),
                        0x40 => transfer_syntaxes.push(decode_uid_trimmed(sub_val)),
                        _ => {}
                    }
                }
                presentation_contexts.push(ProposedContext {
                    id,
                    abstract_syntax,
                    transfer_syntaxes,
                });
            }
            0x50 => {
                let mut sub = 0usize;
                while sub + 4 <= body.len() {
                    let sub_type = body[sub];
                    let sub_len = u16::from_be_bytes([body[sub + 2], body[sub + 3]]) as usize;
                    sub += 4;
                    if sub + sub_len > body.len() {
                        return Err(DimseError::Protocol(
                            "truncated user-info sub-item in A-ASSOCIATE-RQ".to_string(),
                        ));
                    }
                    let sub_val = &body[sub..sub + sub_len];
                    sub += sub_len;
                    match sub_type {
                        0x51 if sub_val.len() >= 4 => {
                            max_pdu_length = u32::from_be_bytes([
                                sub_val[0], sub_val[1], sub_val[2], sub_val[3],
                            ]);
                        }
                        0x52 => impl_class_uid = Some(decode_uid_trimmed(sub_val)),
                        0x54 => role_selections.push(parse_role_selection_subitem(sub_val)?),
                        0x55 => impl_version_name = Some(decode_uid_trimmed(sub_val)),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    Ok(AssociateRq {
        protocol_version,
        called_ae,
        calling_ae,
        application_context,
        presentation_contexts,
        max_pdu_length,
        impl_class_uid,
        impl_version_name,
        role_selections,
    })
}

pub fn encode_associate_rq(rq: &AssociateRq) -> Result<Vec<u8>, DimseError> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&rq.protocol_version.to_be_bytes());
    out.extend_from_slice(&[0x00, 0x00]);
    out.extend_from_slice(&encode_ae_padded(&rq.called_ae));
    out.extend_from_slice(&encode_ae_padded(&rq.calling_ae));
    out.extend_from_slice(&[0u8; 32]);

    let app_ctx = if rq.application_context.is_empty() {
        APPLICATION_CONTEXT_UID
    } else {
        rq.application_context.as_str()
    };
    write_be_item(&mut out, 0x10, app_ctx.as_bytes())?;

    for pc in &rq.presentation_contexts {
        let mut pc_buf = Vec::new();
        pc_buf.extend_from_slice(&[pc.id, 0x00, 0x00, 0x00]);
        write_be_item(&mut pc_buf, 0x30, pc.abstract_syntax.as_bytes())?;
        for ts in &pc.transfer_syntaxes {
            write_be_item(&mut pc_buf, 0x40, ts.as_bytes())?;
        }
        write_be_item(&mut out, 0x20, &pc_buf)?;
    }

    let mut ui_buf = Vec::new();
    write_be_item(&mut ui_buf, 0x51, &rq.max_pdu_length.to_be_bytes())?;
    if let Some(uid) = &rq.impl_class_uid {
        write_be_item(&mut ui_buf, 0x52, uid.as_bytes())?;
    }
    for rs in &rq.role_selections {
        encode_role_selection_subitem(&mut ui_buf, rs)?;
    }
    if let Some(ver) = &rq.impl_version_name {
        write_be_item(&mut ui_buf, 0x55, ver.as_bytes())?;
    }
    write_be_item(&mut out, 0x50, &ui_buf)?;
    Ok(out)
}

pub fn encode_associate_ac(ac: &AssociateAc) -> Result<Vec<u8>, DimseError> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&ac.protocol_version.to_be_bytes());
    out.extend_from_slice(&[0x00, 0x00]);
    out.extend_from_slice(&encode_ae_padded(&ac.called_ae));
    out.extend_from_slice(&encode_ae_padded(&ac.calling_ae));
    out.extend_from_slice(&[0u8; 32]);

    let app_ctx = if ac.application_context.is_empty() {
        APPLICATION_CONTEXT_UID
    } else {
        ac.application_context.as_str()
    };
    write_be_item(&mut out, 0x10, app_ctx.as_bytes())?;

    for pc in &ac.presentation_contexts {
        let mut pc_buf = Vec::new();
        pc_buf.extend_from_slice(&[pc.id, 0x00, pc.result, 0x00]);
        if let Some(ts) = &pc.transfer_syntax {
            write_be_item(&mut pc_buf, 0x40, ts.as_bytes())?;
        }
        write_be_item(&mut out, 0x21, &pc_buf)?;
    }

    let mut ui_buf = Vec::new();
    write_be_item(&mut ui_buf, 0x51, &ac.max_pdu_length.to_be_bytes())?;
    if let Some(uid) = &ac.impl_class_uid {
        write_be_item(&mut ui_buf, 0x52, uid.as_bytes())?;
    }
    for rs in &ac.role_selections {
        encode_role_selection_subitem(&mut ui_buf, rs)?;
    }
    if let Some(ver) = &ac.impl_version_name {
        write_be_item(&mut ui_buf, 0x55, ver.as_bytes())?;
    }
    write_be_item(&mut out, 0x50, &ui_buf)?;
    Ok(out)
}

pub fn parse_associate_ac(payload: &[u8]) -> Result<AssociateAc, DimseError> {
    if payload.len() < 68 {
        return Err(DimseError::Protocol(format!(
            "A-ASSOCIATE-AC too short ({} < 68 bytes)",
            payload.len()
        )));
    }
    let protocol_version = u16::from_be_bytes([payload[0], payload[1]]);
    let called_ae = decode_ae_padded(&payload[4..20]);
    let calling_ae = decode_ae_padded(&payload[20..36]);

    let mut application_context = String::new();
    let mut presentation_contexts = Vec::new();
    let mut max_pdu_length = 16_384u32;
    let mut impl_class_uid = None;
    let mut impl_version_name = None;
    let mut role_selections = Vec::new();

    let mut pos = 68usize;
    while pos + 4 <= payload.len() {
        let item_type = payload[pos];
        let item_len = u16::from_be_bytes([payload[pos + 2], payload[pos + 3]]) as usize;
        pos += 4;
        if pos + item_len > payload.len() {
            return Err(DimseError::Protocol(
                "truncated variable item in A-ASSOCIATE-AC".to_string(),
            ));
        }
        let body = &payload[pos..pos + item_len];
        pos += item_len;

        match item_type {
            0x10 => application_context = decode_uid_trimmed(body),
            0x21 => {
                if body.len() < 4 {
                    return Err(DimseError::Protocol(
                        "truncated presentation context in A-ASSOCIATE-AC".to_string(),
                    ));
                }
                let id = body[0];
                let result = body[2];
                let mut transfer_syntax = None;
                let mut sub = 4usize;
                while sub + 4 <= body.len() {
                    let sub_type = body[sub];
                    let sub_len = u16::from_be_bytes([body[sub + 2], body[sub + 3]]) as usize;
                    sub += 4;
                    if sub + sub_len > body.len() {
                        return Err(DimseError::Protocol(
                            "truncated sub-item in A-ASSOCIATE-AC".to_string(),
                        ));
                    }
                    let sub_val = &body[sub..sub + sub_len];
                    sub += sub_len;
                    if sub_type == 0x40 {
                        transfer_syntax = Some(decode_uid_trimmed(sub_val));
                    }
                }
                presentation_contexts.push(AcceptedContext {
                    id,
                    result,
                    transfer_syntax,
                });
            }
            0x50 => {
                let mut sub = 0usize;
                while sub + 4 <= body.len() {
                    let sub_type = body[sub];
                    let sub_len = u16::from_be_bytes([body[sub + 2], body[sub + 3]]) as usize;
                    sub += 4;
                    if sub + sub_len > body.len() {
                        return Err(DimseError::Protocol(
                            "truncated user-info sub-item in A-ASSOCIATE-AC".to_string(),
                        ));
                    }
                    let sub_val = &body[sub..sub + sub_len];
                    sub += sub_len;
                    match sub_type {
                        0x51 if sub_val.len() >= 4 => {
                            max_pdu_length = u32::from_be_bytes([
                                sub_val[0], sub_val[1], sub_val[2], sub_val[3],
                            ]);
                        }
                        0x52 => impl_class_uid = Some(decode_uid_trimmed(sub_val)),
                        0x54 => role_selections.push(parse_role_selection_subitem(sub_val)?),
                        0x55 => impl_version_name = Some(decode_uid_trimmed(sub_val)),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    Ok(AssociateAc {
        protocol_version,
        called_ae,
        calling_ae,
        application_context,
        presentation_contexts,
        max_pdu_length,
        impl_class_uid,
        impl_version_name,
        role_selections,
    })
}

pub fn encode_associate_rj(result: u8, source: u8, reason: u8) -> [u8; 4] {
    [0x00, result, source, reason]
}

pub fn decode_p_data_pdvs(payload: &[u8]) -> Result<Vec<PdvItem>, DimseError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < payload.len() {
        if pos + 4 > payload.len() {
            return Err(DimseError::Protocol("truncated PDV length".to_string()));
        }
        let pdv_len = u32::from_be_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ]) as usize;
        pos += 4;
        if pdv_len < 2 || pos + pdv_len > payload.len() {
            return Err(DimseError::Protocol(format!(
                "invalid PDV length {pdv_len}"
            )));
        }
        let pc_id = payload[pos];
        let hdr = payload[pos + 1];
        let data = payload[pos + 2..pos + pdv_len].to_vec();
        pos += pdv_len;
        out.push(PdvItem {
            pc_id,
            is_command: (hdr & 0x01) != 0,
            is_last: (hdr & 0x02) != 0,
            data,
        });
    }
    Ok(out)
}

pub fn encode_p_data_pdv(
    pc_id: u8,
    is_command: bool,
    is_last: bool,
    data: &[u8],
) -> Result<Vec<u8>, DimseError> {
    let pdv_len = u32::try_from(data.len().saturating_add(2))
        .map_err(|_| DimseError::Protocol("PDV exceeds u32 length".to_string()))?;
    let mut hdr: u8 = 0;
    if is_command {
        hdr |= 0x01;
    }
    if is_last {
        hdr |= 0x02;
    }
    let mut out = Vec::with_capacity(6 + data.len());
    out.extend_from_slice(&pdv_len.to_be_bytes());
    out.push(pc_id);
    out.push(hdr);
    out.extend_from_slice(data);
    Ok(out)
}

pub(super) async fn write_pdata_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    pc_id: u8,
    is_command: bool,
    data: &[u8],
    peer_max_pdu: u32,
) -> Result<(), DimseError> {
    let max_pdu = if peer_max_pdu == 0 {
        65_536usize
    } else {
        (peer_max_pdu as usize).max(1024)
    };
    let max_chunk = max_pdu.saturating_sub(6).max(256);
    if data.is_empty() {
        let pdv = encode_p_data_pdv(pc_id, is_command, true, &[])?;
        return write_pdu(writer, PDU_P_DATA_TF, &pdv).await;
    }
    let mut offset = 0usize;
    while offset < data.len() {
        let end = (offset + max_chunk).min(data.len());
        let is_last = end == data.len();
        let pdv = encode_p_data_pdv(pc_id, is_command, is_last, &data[offset..end])?;
        write_pdu(writer, PDU_P_DATA_TF, &pdv).await?;
        offset = end;
    }
    Ok(())
}

/// Parses an Implicit VR Little Endian Group `0000` DIMSE-C command dataset.
pub fn parse_dimse_command(bytes: &[u8]) -> Result<DimseCommand, DimseError> {
    let mut affected_sop_class_uid = None;
    let mut requested_sop_class_uid = None;
    let mut command_field = None;
    let mut message_id = None;
    let mut message_id_being_responded_to = None;
    let mut move_destination = None;
    let mut priority = None;
    let mut data_set_type = DIMSE_NO_DATASET;
    let mut status = None;
    let mut affected_sop_instance_uid = None;
    let mut requested_sop_instance_uid = None;
    let mut event_type_id = None;
    let mut action_type_id = None;
    let mut number_of_remaining_subops = None;
    let mut number_of_completed_subops = None;
    let mut number_of_failed_subops = None;
    let mut number_of_warning_subops = None;

    let mut pos = 0usize;
    while pos + 8 <= bytes.len() {
        let group = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
        let elem = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]);
        let len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        if len == 0xffff_ffff || pos + len > bytes.len() {
            return Err(DimseError::Protocol(format!(
                "invalid DIMSE command element ({group:04X},{elem:04X}) len={len}"
            )));
        }
        let val = &bytes[pos..pos + len];
        pos += len;
        if group != 0x0000 {
            continue;
        }
        let read_u16 =
            || -> Option<u16> { (val.len() >= 2).then(|| u16::from_le_bytes([val[0], val[1]])) };
        match elem {
            0x0002 => affected_sop_class_uid = Some(decode_uid_trimmed(val)),
            0x0003 => requested_sop_class_uid = Some(decode_uid_trimmed(val)),
            0x0100 => command_field = read_u16(),
            0x0110 => message_id = read_u16(),
            0x0120 => message_id_being_responded_to = read_u16(),
            0x0600 => {
                let s = String::from_utf8_lossy(val)
                    .trim_matches([' ', '\0'])
                    .to_string();
                if !s.is_empty() {
                    move_destination = Some(s);
                }
            }
            0x0700 => priority = read_u16(),
            0x0800 => {
                if let Some(v) = read_u16() {
                    data_set_type = v;
                }
            }
            0x0900 => status = read_u16(),
            0x1000 => affected_sop_instance_uid = Some(decode_uid_trimmed(val)),
            0x1001 => requested_sop_instance_uid = Some(decode_uid_trimmed(val)),
            0x1002 => event_type_id = read_u16(),
            0x1008 => action_type_id = read_u16(),
            0x1020 => number_of_remaining_subops = read_u16(),
            0x1021 => number_of_completed_subops = read_u16(),
            0x1022 => number_of_failed_subops = read_u16(),
            0x1023 => number_of_warning_subops = read_u16(),
            _ => {}
        }
    }

    if affected_sop_class_uid.is_none() && requested_sop_class_uid.is_none() {
        return Err(DimseError::Protocol(
            "missing (0000,0002) AffectedSOPClassUID or (0000,0003) RequestedSOPClassUID"
                .to_string(),
        ));
    }
    let command_field = command_field
        .ok_or_else(|| DimseError::Protocol("missing (0000,0100) CommandField".to_string()))?;

    Ok(DimseCommand {
        affected_sop_class_uid: affected_sop_class_uid.unwrap_or_default(),
        requested_sop_class_uid,
        command_field,
        message_id,
        message_id_being_responded_to,
        move_destination,
        priority,
        data_set_type,
        status,
        affected_sop_instance_uid,
        requested_sop_instance_uid,
        event_type_id,
        action_type_id,
        number_of_remaining_subops,
        number_of_completed_subops,
        number_of_failed_subops,
        number_of_warning_subops,
    })
}

fn push_cmd_elem(out: &mut Vec<u8>, elem: u16, val: &[u8]) {
    out.extend_from_slice(&0x0000u16.to_le_bytes());
    out.extend_from_slice(&elem.to_le_bytes());
    out.extend_from_slice(&(val.len() as u32).to_le_bytes());
    out.extend_from_slice(val);
}

/// Encodes a Group `0000` DIMSE command dataset in Implicit VR Little Endian with exact CommandGroupLength.
pub fn encode_dimse_command(cmd: &DimseCommand) -> Vec<u8> {
    let mut body = Vec::with_capacity(128);
    if !cmd.affected_sop_class_uid.is_empty() {
        push_cmd_elem(
            &mut body,
            0x0002,
            &pad_even_uid(&cmd.affected_sop_class_uid),
        );
    }
    if let Some(ref req_cls) = cmd.requested_sop_class_uid {
        push_cmd_elem(&mut body, 0x0003, &pad_even_uid(req_cls));
    }
    push_cmd_elem(&mut body, 0x0100, &cmd.command_field.to_le_bytes());
    if let Some(id) = cmd.message_id {
        push_cmd_elem(&mut body, 0x0110, &id.to_le_bytes());
    }
    if let Some(resp_id) = cmd.message_id_being_responded_to {
        push_cmd_elem(&mut body, 0x0120, &resp_id.to_le_bytes());
    }
    if let Some(ref dest) = cmd.move_destination {
        let mut ae_bytes = dest.as_bytes().to_vec();
        if !ae_bytes.len().is_multiple_of(2) {
            ae_bytes.push(b' ');
        }
        push_cmd_elem(&mut body, 0x0600, &ae_bytes);
    }
    if let Some(prio) = cmd.priority {
        push_cmd_elem(&mut body, 0x0700, &prio.to_le_bytes());
    }
    push_cmd_elem(&mut body, 0x0800, &cmd.data_set_type.to_le_bytes());
    if let Some(st) = cmd.status {
        push_cmd_elem(&mut body, 0x0900, &st.to_le_bytes());
    }
    if let Some(ref sop_inst) = cmd.affected_sop_instance_uid {
        push_cmd_elem(&mut body, 0x1000, &pad_even_uid(sop_inst));
    }
    if let Some(ref req_inst) = cmd.requested_sop_instance_uid {
        push_cmd_elem(&mut body, 0x1001, &pad_even_uid(req_inst));
    }
    if let Some(ev_id) = cmd.event_type_id {
        push_cmd_elem(&mut body, 0x1002, &ev_id.to_le_bytes());
    }
    if let Some(act_id) = cmd.action_type_id {
        push_cmd_elem(&mut body, 0x1008, &act_id.to_le_bytes());
    }
    if let Some(rem) = cmd.number_of_remaining_subops {
        push_cmd_elem(&mut body, 0x1020, &rem.to_le_bytes());
    }
    if let Some(comp) = cmd.number_of_completed_subops {
        push_cmd_elem(&mut body, 0x1021, &comp.to_le_bytes());
    }
    if let Some(fail) = cmd.number_of_failed_subops {
        push_cmd_elem(&mut body, 0x1022, &fail.to_le_bytes());
    }
    if let Some(warn) = cmd.number_of_warning_subops {
        push_cmd_elem(&mut body, 0x1023, &warn.to_le_bytes());
    }

    let mut out = Vec::with_capacity(12 + body.len());
    push_cmd_elem(&mut out, 0x0000, &(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn push_meta_short(out: &mut Vec<u8>, elem: u16, vr: &[u8; 2], val: &[u8]) {
    out.extend_from_slice(&0x0002u16.to_le_bytes());
    out.extend_from_slice(&elem.to_le_bytes());
    out.extend_from_slice(vr);
    out.extend_from_slice(&(val.len() as u16).to_le_bytes());
    out.extend_from_slice(val);
}

fn push_meta_ob(out: &mut Vec<u8>, elem: u16, val: &[u8]) {
    out.extend_from_slice(&0x0002u16.to_le_bytes());
    out.extend_from_slice(&elem.to_le_bytes());
    out.extend_from_slice(b"OB\x00\x00");
    out.extend_from_slice(&(val.len() as u32).to_le_bytes());
    out.extend_from_slice(val);
}

/// Builds the 128-byte preamble + `DICM` + Group `0002` file meta header prefix for a Part 10 object.
pub fn build_part10_prefix(
    sop_class_uid: &str,
    sop_instance_uid: &str,
    transfer_syntax_uid: &str,
) -> Vec<u8> {
    let mut meta_body = Vec::with_capacity(192);
    push_meta_ob(&mut meta_body, 0x0001, &[0x00, 0x01]);
    push_meta_short(&mut meta_body, 0x0002, b"UI", &pad_even_uid(sop_class_uid));
    push_meta_short(
        &mut meta_body,
        0x0003,
        b"UI",
        &pad_even_uid(sop_instance_uid),
    );
    push_meta_short(
        &mut meta_body,
        0x0010,
        b"UI",
        &pad_even_uid(transfer_syntax_uid),
    );
    push_meta_short(&mut meta_body, 0x0012, b"UI", &pad_even_uid(IMPL_CLASS_UID));
    push_meta_short(
        &mut meta_body,
        0x0013,
        b"SH",
        &pad_even_sh(IMPL_VERSION_NAME),
    );

    let mut out = Vec::with_capacity(132 + 12 + meta_body.len());
    out.resize(128, 0);
    out.extend_from_slice(b"DICM");
    push_meta_short(
        &mut out,
        0x0000,
        b"UL",
        &(meta_body.len() as u32).to_le_bytes(),
    );
    out.extend_from_slice(&meta_body);
    out
}

/// Wraps a raw DIMSE dataset payload in a valid DICOM PS3.10 header (`128` zero preamble + `DICM` + Group `0002`).
pub fn build_part10_from_dimse_dataset(
    sop_class_uid: &str,
    sop_instance_uid: &str,
    transfer_syntax_uid: &str,
    dataset_bytes: &[u8],
) -> Vec<u8> {
    let mut out = build_part10_prefix(sop_class_uid, sop_instance_uid, transfer_syntax_uid);
    out.reserve(dataset_bytes.len());
    out.extend_from_slice(dataset_bytes);
    out
}

fn is_explicit_4byte_vr(vr: &[u8]) -> bool {
    matches!(
        vr,
        b"OB"
            | b"OW"
            | b"OD"
            | b"OF"
            | b"OL"
            | b"OV"
            | b"SQ"
            | b"SV"
            | b"UC"
            | b"UN"
            | b"UR"
            | b"UT"
            | b"UV"
    )
}

/// Extracts `(sop_class_uid, sop_instance_uid, transfer_syntax_uid, raw_dataset_bytes)` from DICOM Part-10 bytes.
pub fn extract_dimse_dataset_from_part10(
    part10_bytes: &[u8],
) -> Result<(String, String, String, Vec<u8>), DimseError> {
    if part10_bytes.len() < 132 || &part10_bytes[128..132] != b"DICM" {
        return Err(DimseError::Protocol(
            "input is not a DICOM Part-10 object (missing DICM preamble)".to_string(),
        ));
    }

    let mut pos = 132usize;
    let mut sop_class = None;
    let mut sop_inst = None;
    let mut ts_uid = None;

    while pos + 8 <= part10_bytes.len() {
        let group = u16::from_le_bytes([part10_bytes[pos], part10_bytes[pos + 1]]);
        if group != 0x0002 {
            break;
        }
        let elem = u16::from_le_bytes([part10_bytes[pos + 2], part10_bytes[pos + 3]]);
        let vr = &part10_bytes[pos + 4..pos + 6];
        let (hdr_len, val_len) = if is_explicit_4byte_vr(vr) {
            if pos + 12 > part10_bytes.len() {
                return Err(DimseError::Protocol(
                    "truncated Group 0002 header".to_string(),
                ));
            }
            let l = u32::from_le_bytes([
                part10_bytes[pos + 8],
                part10_bytes[pos + 9],
                part10_bytes[pos + 10],
                part10_bytes[pos + 11],
            ]) as usize;
            (12usize, l)
        } else {
            let l = u16::from_le_bytes([part10_bytes[pos + 6], part10_bytes[pos + 7]]) as usize;
            (8usize, l)
        };
        let val_start = pos + hdr_len;
        if val_start + val_len > part10_bytes.len() {
            return Err(DimseError::Protocol(
                "truncated Group 0002 value".to_string(),
            ));
        }
        let val = &part10_bytes[val_start..val_start + val_len];
        match elem {
            0x0002 => sop_class = Some(decode_uid_trimmed(val)),
            0x0003 => sop_inst = Some(decode_uid_trimmed(val)),
            0x0010 => ts_uid = Some(decode_uid_trimmed(val)),
            _ => {}
        }
        pos = val_start + val_len;
    }

    if sop_class.is_none() || sop_inst.is_none() {
        if let Ok(obj) = from_reader(Cursor::new(part10_bytes)) {
            if sop_class.is_none() {
                sop_class = obj
                    .element_opt(tags::SOP_CLASS_UID)
                    .ok()
                    .flatten()
                    .and_then(|e| e.to_str().ok())
                    .map(|s| decode_uid_trimmed(s.as_bytes()));
            }
            if sop_inst.is_none() {
                sop_inst = obj
                    .element_opt(tags::SOP_INSTANCE_UID)
                    .ok()
                    .flatten()
                    .and_then(|e| e.to_str().ok())
                    .map(|s| decode_uid_trimmed(s.as_bytes()));
            }
        }
    }

    let sop_class = sop_class
        .ok_or_else(|| DimseError::Protocol("missing SOPClassUID in Part-10 object".to_string()))?;
    let sop_inst = sop_inst.ok_or_else(|| {
        DimseError::Protocol("missing SOPInstanceUID in Part-10 object".to_string())
    })?;
    let ts_uid = ts_uid.unwrap_or_else(|| "1.2.840.10008.1.2.1".to_string());

    Ok((sop_class, sop_inst, ts_uid, part10_bytes[pos..].to_vec()))
}

struct TokioChanReader {
    rx: tokio::sync::mpsc::Receiver<Bytes>,
    current: Bytes,
    offset: usize,
}

impl TokioChanReader {
    fn new(rx: tokio::sync::mpsc::Receiver<Bytes>) -> Self {
        Self {
            rx,
            current: Bytes::new(),
            offset: 0,
        }
    }
}

impl std::io::Read for TokioChanReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.offset >= self.current.len() {
            match self.rx.blocking_recv() {
                Some(chunk) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    self.current = chunk;
                    self.offset = 0;
                }
                None => return Ok(0),
            }
        }
        let avail = self.current.len() - self.offset;
        let to_copy = avail.min(buf.len());
        buf[..to_copy].copy_from_slice(&self.current[self.offset..self.offset + to_copy]);
        self.offset += to_copy;
        Ok(to_copy)
    }
}

struct TempPartCleanup {
    path: Option<PathBuf>,
}

impl TempPartCleanup {
    fn disarm(&mut self) -> Option<PathBuf> {
        self.path.take()
    }
}

impl Drop for TempPartCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

enum DatasetSink {
    Unset,
    Buffer(Vec<u8>),
    File {
        writer: tokio::io::BufWriter<tokio::fs::File>,
        cleanup: TempPartCleanup,
        bytes_written: usize,
    },
    HeaderOnlyPipe {
        tx: Option<tokio::sync::mpsc::Sender<Bytes>>,
        task: Option<tokio::task::JoinHandle<Result<Bytes, String>>>,
        drained: bool,
        bytes_seen: usize,
    },
}

struct PendingStreamingMessage {
    command_bytes: Vec<u8>,
    command_done: bool,
    parsed_command: Option<DimseCommand>,
    sink: DatasetSink,
    dataset_done: bool,
}

pub(super) enum StreamedDataset {
    None,
    Buffer(Vec<u8>),
    HeaderOnlyPart10(Bytes),
    StagedFile(PathBuf),
}

pub(super) async fn read_dimse_message_streaming<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    config: &DimseConfig,
    pc_contexts: &HashMap<u8, (String, String)>,
    assoc_id: u64,
) -> Result<Option<(u8, DimseCommand, StreamedDataset)>, DimseError> {
    let mut pending_by_pc: HashMap<u8, PendingStreamingMessage> = HashMap::new();
    let max_pdu_read = (config.max_pdu_length as usize).max(65_536) + 128;

    loop {
        let pdu = tokio::time::timeout(config.io_timeout, read_pdu(stream, max_pdu_read))
            .await
            .map_err(|_| DimseError::Timeout)??;

        match pdu.pdu_type {
            PDU_RELEASE_RQ => {
                write_pdu(stream, PDU_RELEASE_RP, &[0u8; 4]).await?;
                return Ok(None);
            }
            PDU_ABORT => {
                return Err(DimseError::Aborted);
            }
            PDU_P_DATA_TF => {
                let pdvs = decode_p_data_pdvs(&pdu.payload)?;
                for pdv in pdvs {
                    let entry =
                        pending_by_pc
                            .entry(pdv.pc_id)
                            .or_insert_with(|| PendingStreamingMessage {
                                command_bytes: Vec::new(),
                                command_done: false,
                                parsed_command: None,
                                sink: DatasetSink::Unset,
                                dataset_done: false,
                            });

                    if pdv.is_command {
                        entry.command_bytes.extend_from_slice(&pdv.data);
                        if pdv.is_last {
                            entry.command_done = true;
                            let cmd = parse_dimse_command(&entry.command_bytes)?;
                            if cmd.data_set_type == DIMSE_NO_DATASET {
                                pending_by_pc.remove(&pdv.pc_id);
                                return Ok(Some((pdv.pc_id, cmd, StreamedDataset::None)));
                            }
                            entry.parsed_command = Some(cmd);
                        }
                        continue;
                    }

                    // Initialize dataset sink on first dataset PDV once command is known.
                    if matches!(entry.sink, DatasetSink::Unset) {
                        if let Some(ref cmd) = entry.parsed_command {
                            let sop_class = cmd.sop_class_uid();
                            let sop_inst = cmd.affected_sop_instance_uid.as_deref().unwrap_or("");
                            let ts_uid = pc_contexts
                                .get(&pdv.pc_id)
                                .map(|(_, ts)| ts.as_str())
                                .unwrap_or("1.2.840.10008.1.2.1");

                            if cmd.command_field == CMD_C_STORE_RQ
                                && config.ingest_mode.strips_pixel_data_for_images()
                                && !is_non_pixel_result_sop_class(sop_class)
                            {
                                let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(16);
                                let prefix = build_part10_prefix(sop_class, sop_inst, ts_uid);
                                let _ = tx.send(Bytes::from(prefix)).await;
                                let sc = sop_class.to_string();
                                let si = sop_inst.to_string();
                                let task = tokio::task::spawn_blocking(move || {
                                    let reader = TokioChanReader::new(rx);
                                    let obj = OpenFileOptions::new()
                                        .read_until(tags::PIXEL_DATA)
                                        .from_reader(reader)
                                        .map_err(|e| e.to_string())?;
                                    serialize_header_only_obj(obj, &sc, &si)
                                        .map_err(|e| e.to_string())
                                });
                                entry.sink = DatasetSink::HeaderOnlyPipe {
                                    tx: Some(tx),
                                    task: Some(task),
                                    drained: false,
                                    bytes_seen: 0,
                                };
                            } else if cmd.command_field == CMD_C_STORE_RQ
                                && config.ingest_mode.stages_part10()
                            {
                                if let Some(spooler) = &config.spooler {
                                    let part_path = spooler.next_incoming_part_path(assoc_id);
                                    if let Some(parent) = part_path.parent() {
                                        tokio::fs::create_dir_all(parent).await?;
                                    }
                                    let file = tokio::fs::File::create(&part_path).await?;
                                    let mut writer = tokio::io::BufWriter::new(file);
                                    let prefix = build_part10_prefix(sop_class, sop_inst, ts_uid);
                                    writer.write_all(&prefix).await?;
                                    entry.sink = DatasetSink::File {
                                        writer,
                                        cleanup: TempPartCleanup {
                                            path: Some(part_path),
                                        },
                                        bytes_written: 0,
                                    };
                                } else {
                                    entry.sink = DatasetSink::Buffer(Vec::new());
                                }
                            } else {
                                entry.sink = DatasetSink::Buffer(Vec::new());
                            }
                        } else {
                            entry.sink = DatasetSink::Buffer(Vec::new());
                        }
                    }

                    match &mut entry.sink {
                        DatasetSink::Unset => {}
                        DatasetSink::Buffer(buf) => {
                            if buf.len() + pdv.data.len() > config.max_dataset_bytes {
                                return Err(DimseError::DatasetTooLarge(
                                    buf.len() + pdv.data.len(),
                                ));
                            }
                            buf.extend_from_slice(&pdv.data);
                        }
                        DatasetSink::File {
                            writer,
                            bytes_written,
                            ..
                        } => {
                            if *bytes_written + pdv.data.len() > config.max_dataset_bytes {
                                return Err(DimseError::DatasetTooLarge(
                                    *bytes_written + pdv.data.len(),
                                ));
                            }
                            writer.write_all(&pdv.data).await?;
                            *bytes_written += pdv.data.len();
                        }
                        DatasetSink::HeaderOnlyPipe {
                            tx,
                            drained,
                            bytes_seen,
                            ..
                        } => {
                            if *bytes_seen + pdv.data.len() > config.max_dataset_bytes {
                                return Err(DimseError::DatasetTooLarge(
                                    *bytes_seen + pdv.data.len(),
                                ));
                            }
                            *bytes_seen += pdv.data.len();
                            if !*drained {
                                if let Some(sender) = tx.as_ref() {
                                    if sender
                                        .send(Bytes::copy_from_slice(&pdv.data))
                                        .await
                                        .is_err()
                                    {
                                        // Blocking parser hit PixelData and dropped receiver; drain rest at wire speed.
                                        *drained = true;
                                        *tx = None;
                                    }
                                } else {
                                    *drained = true;
                                }
                            }
                        }
                    }

                    if pdv.is_last {
                        entry.dataset_done = true;
                    }

                    if entry.command_done && entry.dataset_done {
                        let mut done = pending_by_pc.remove(&pdv.pc_id).expect("entry present");
                        let cmd = match done.parsed_command.take() {
                            Some(c) => c,
                            None => parse_dimse_command(&done.command_bytes)?,
                        };
                        let dataset = match done.sink {
                            DatasetSink::Unset => StreamedDataset::None,
                            DatasetSink::Buffer(buf) => StreamedDataset::Buffer(buf),
                            DatasetSink::File {
                                mut writer,
                                mut cleanup,
                                ..
                            } => {
                                writer.flush().await?;
                                let file = writer.into_inner();
                                file.sync_data().await?;
                                let path = cleanup.disarm().expect("temp file path present");
                                StreamedDataset::StagedFile(path)
                            }
                            DatasetSink::HeaderOnlyPipe {
                                mut tx, mut task, ..
                            } => {
                                tx.take();
                                let handle = task.take().expect("header pipe task present");
                                let res = handle
                                    .await
                                    .map_err(|e| DimseError::Protocol(e.to_string()))?;
                                let bytes = res.map_err(DimseError::Protocol)?;
                                StreamedDataset::HeaderOnlyPart10(bytes)
                            }
                        };
                        return Ok(Some((pdv.pc_id, cmd, dataset)));
                    }
                }
            }
            other => {
                return Err(DimseError::Protocol(format!(
                    "unexpected PDU type 0x{other:02X} on active association"
                )));
            }
        }
    }
}

struct PendingMessage {
    command_bytes: Vec<u8>,
    command_done: bool,
    dataset_bytes: Vec<u8>,
    dataset_done: bool,
}

pub(super) async fn read_dimse_message<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    config: &DimseConfig,
) -> Result<Option<(u8, DimseCommand, Option<Vec<u8>>)>, DimseError> {
    let mut pending_by_pc: HashMap<u8, PendingMessage> = HashMap::new();
    let max_pdu_read = (config.max_pdu_length as usize).max(65_536) + 128;

    loop {
        let pdu = tokio::time::timeout(config.io_timeout, read_pdu(stream, max_pdu_read))
            .await
            .map_err(|_| DimseError::Timeout)??;

        match pdu.pdu_type {
            PDU_RELEASE_RQ => {
                write_pdu(stream, PDU_RELEASE_RP, &[0u8; 4]).await?;
                return Ok(None);
            }
            PDU_ABORT => {
                return Err(DimseError::Aborted);
            }
            PDU_P_DATA_TF => {
                let pdvs = decode_p_data_pdvs(&pdu.payload)?;
                for pdv in pdvs {
                    let entry = pending_by_pc
                        .entry(pdv.pc_id)
                        .or_insert_with(|| PendingMessage {
                            command_bytes: Vec::new(),
                            command_done: false,
                            dataset_bytes: Vec::new(),
                            dataset_done: false,
                        });
                    if pdv.is_command {
                        entry.command_bytes.extend_from_slice(&pdv.data);
                        if pdv.is_last {
                            entry.command_done = true;
                        }
                    } else {
                        if entry.dataset_bytes.len() + pdv.data.len() > config.max_dataset_bytes {
                            return Err(DimseError::DatasetTooLarge(
                                entry.dataset_bytes.len() + pdv.data.len(),
                            ));
                        }
                        entry.dataset_bytes.extend_from_slice(&pdv.data);
                        if pdv.is_last {
                            entry.dataset_done = true;
                        }
                    }

                    if entry.command_done {
                        let cmd = parse_dimse_command(&entry.command_bytes)?;
                        if cmd.data_set_type == DIMSE_NO_DATASET {
                            pending_by_pc.remove(&pdv.pc_id);
                            return Ok(Some((pdv.pc_id, cmd, None)));
                        } else if entry.dataset_done {
                            let done = pending_by_pc.remove(&pdv.pc_id).expect("entry present");
                            return Ok(Some((pdv.pc_id, cmd, Some(done.dataset_bytes))));
                        }
                    }
                }
            }
            other => {
                return Err(DimseError::Protocol(format!(
                    "unexpected PDU type 0x{other:02X} on active association"
                )));
            }
        }
    }
}

pub(super) fn dimse_tag_str(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    let raw = elem.to_str().ok()?;
    let trimmed = raw.trim().trim_end_matches('\0').trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub(super) fn dimse_tag_i32(obj: &InMemDicomObject, tag: Tag) -> Option<i32> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    if let Ok(v) = elem.to_int::<i32>() {
        return Some(v);
    }
    elem.to_str().ok().and_then(|s| {
        s.split('\\')
            .next()
            .and_then(|p| p.trim().parse::<i32>().ok())
    })
}

pub(super) fn put_dimse_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, value: &str) {
    if !value.is_empty() {
        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(value)));
    }
}

pub(super) fn put_dimse_is(obj: &mut InMemDicomObject, tag: Tag, value: i32) {
    obj.put_element(DataElement::new(
        tag,
        VR::IS,
        PrimitiveValue::from(value.to_string()),
    ));
}

pub(super) fn encode_dimse_object_bytes(
    obj: InMemDicomObject,
    sop_class_uid: &str,
    ts_uid: &str,
) -> Result<Vec<u8>, DimseError> {
    let file_obj = obj
        .with_meta(
            FileMetaTableBuilder::new()
                .transfer_syntax(ts_uid)
                .media_storage_sop_class_uid(sop_class_uid)
                .media_storage_sop_instance_uid("1.2.826.0.1.3680043.10.5432.0.2"),
        )
        .map_err(|e| DimseError::Protocol(format!("failed attaching DIMSE meta: {e}")))?;
    let mut out = Vec::new();
    file_obj
        .write_dataset(&mut out)
        .map_err(|e| DimseError::Protocol(format!("failed serializing DIMSE dataset: {e}")))?;
    Ok(out)
}

pub(super) fn decode_dimse_object_bytes(
    sop_class_uid: &str,
    ts_uid: &str,
    ds_bytes: &[u8],
) -> Result<InMemDicomObject, DimseError> {
    let part10 = build_part10_from_dimse_dataset(
        sop_class_uid,
        "1.2.826.0.1.3680043.10.5432.0.1",
        ts_uid,
        ds_bytes,
    );
    let obj = from_reader(Cursor::new(part10))
        .map_err(|e| DimseError::Protocol(format!("failed decoding DIMSE dataset: {e}")))?;
    Ok(obj.into_inner())
}

pub(super) fn qido_query_from_dimse_dataset(
    ds: &InMemDicomObject,
) -> Result<QidoQuery, DimseError> {
    let mut pairs = Vec::new();
    let mappings: [(Tag, &str); 15] = [
        (tags::STUDY_INSTANCE_UID, "0020000D"),
        (tags::SERIES_INSTANCE_UID, "0020000E"),
        (tags::SOP_INSTANCE_UID, "00080018"),
        (tags::SOP_CLASS_UID, "00080016"),
        (tags::PATIENT_ID, "00100020"),
        (tags::PATIENT_NAME, "00100010"),
        (tags::ACCESSION_NUMBER, "00080050"),
        (tags::STUDY_DATE, "00080020"),
        (tags::STUDY_DESCRIPTION, "00081030"),
        (tags::MODALITIES_IN_STUDY, "00080061"),
        (tags::MODALITY, "00080060"),
        (tags::SERIES_NUMBER, "00200011"),
        (tags::SERIES_DESCRIPTION, "0008103E"),
        (tags::BODY_PART_EXAMINED, "00180015"),
        (tags::INSTANCE_NUMBER, "00200013"),
    ];
    for (tag, key) in mappings {
        if let Some(val) = dimse_tag_str(ds, tag) {
            if val != "*" {
                pairs.push((key.to_string(), val));
            }
        }
    }
    if let Some(series_num) = dimse_tag_i32(ds, tags::SERIES_NUMBER) {
        pairs.push(("00200011".to_string(), series_num.to_string()));
    }
    if let Some(inst_num) = dimse_tag_i32(ds, tags::INSTANCE_NUMBER) {
        pairs.push(("00200013".to_string(), inst_num.to_string()));
    }
    let mut q = QidoQuery::from_pairs(pairs).map_err(DimseError::Protocol)?;
    q.limit = 10_000;
    q.include_fields = IncludeFields {
        all: true,
        tags: Default::default(),
    };
    Ok(q)
}

pub(super) fn select_storage_pc_for_instance(
    pc_contexts: &HashMap<u8, (String, String)>,
    sop_class_uid: &str,
) -> Option<(u8, Part10TransferSyntax)> {
    let pref_rank = |syntax: Part10TransferSyntax| -> u8 {
        match syntax {
            Part10TransferSyntax::ExplicitVrLittleEndian => 0,
            Part10TransferSyntax::ImplicitVrLittleEndian => 1,
            Part10TransferSyntax::DeflatedExplicitVrLittleEndian => 2,
            Part10TransferSyntax::RleLossless => 3,
        }
    };
    pc_contexts
        .iter()
        .filter_map(|(&pc_id, (abs_uid, ts_uid))| {
            if abs_uid != sop_class_uid {
                return None;
            }
            let syntax = Part10TransferSyntax::from_uid(ts_uid)?;
            Some((pref_rank(syntax), pc_id, syntax))
        })
        .min_by_key(|&(rank, pc_id, _)| (rank, pc_id))
        .map(|(_, pc_id, syntax)| (pc_id, syntax))
}
