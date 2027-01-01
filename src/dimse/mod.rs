mod mwl_mpps;
mod pdu;
mod qr_scp;
mod scp;
mod scu;
mod stgcmt;
mod tls;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use dicom_core::Tag;

use crate::deid::DeidConfig;
use crate::spool::{IngestMode, StudySpooler};

pub use mwl_mpps::{
    build_mpps_create_dataset, build_mpps_set_dataset, send_mpps_n_create, send_mpps_n_set,
};
pub use pdu::{
    build_part10_from_dimse_dataset, build_part10_prefix, decode_p_data_pdvs, encode_associate_ac,
    encode_associate_rj, encode_associate_rq, encode_dimse_command, encode_p_data_pdv,
    extract_dimse_dataset_from_part10, is_supported_abstract_syntax,
    negotiate_presentation_contexts, parse_associate_ac, parse_associate_rq, parse_dimse_command,
    read_pdu, validate_ae_title, write_pdu,
};
pub use scp::{
    serve_dimse_scp, serve_dimse_scp_with_audit_and_shutdown, serve_dimse_scp_with_metrics,
    serve_dimse_scp_with_shutdown,
};
pub use scu::{
    send_c_echo, send_c_echo_tls, send_c_echo_to_resolved_target, send_c_find,
    send_c_find_to_destination, send_c_get, send_c_get_to_destination, send_c_move,
    send_c_move_to_destination, send_c_store_part10_batch, send_c_store_part10_batch_tls,
    send_c_store_part10_batch_to_destination, send_c_store_part10_batch_to_resolved_target,
    send_mwl_find_to_destination, CGetResult, CMoveResult, DEFAULT_C_GET_STORAGE_SOP_CLASSES,
    DEFAULT_C_GET_TRANSFER_SYNTAXES,
};
pub use stgcmt::{
    build_storage_commitment_action_dataset, build_storage_commitment_event_dataset,
    parse_storage_commitment_action_dataset, parse_storage_commitment_event_dataset,
    send_storage_commitment, send_storage_commitment_to_destination,
};
pub use tls::{
    build_dimse_tls_acceptor, build_dimse_tls_connector, build_tls_acceptor_with_alpn,
    ReloadableTlsAcceptor,
};

pub const APPLICATION_CONTEXT_UID: &str = "1.2.840.10008.3.1.1.1";
pub const VERIFICATION_SOP_CLASS_UID: &str = "1.2.840.10008.1.1";
pub const PATIENT_ROOT_QR_FIND_UID: &str = "1.2.840.10008.5.1.4.1.2.1.1";
pub const STUDY_ROOT_QR_FIND_UID: &str = "1.2.840.10008.5.1.4.1.2.2.1";
pub const PATIENT_ROOT_QR_GET_UID: &str = "1.2.840.10008.5.1.4.1.2.1.3";
pub const STUDY_ROOT_QR_GET_UID: &str = "1.2.840.10008.5.1.4.1.2.2.3";
pub const PATIENT_ROOT_QR_MOVE_UID: &str = "1.2.840.10008.5.1.4.1.2.1.2";
pub const STUDY_ROOT_QR_MOVE_UID: &str = "1.2.840.10008.5.1.4.1.2.2.2";
pub const MODALITY_WORKLIST_FIND_UID: &str = "1.2.840.10008.5.1.4.31";
pub const STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID: &str = "1.2.840.10008.1.20.1";
pub const STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID: &str = "1.2.840.10008.1.20.1.1";
pub const IMPL_CLASS_UID: &str = "1.2.826.0.1.3680043.10.5432.0.5";
pub const IMPL_VERSION_NAME: &str = "TOMO050";

pub const PDU_ASSOCIATE_RQ: u8 = 0x01;
pub const PDU_ASSOCIATE_AC: u8 = 0x02;
pub const PDU_ASSOCIATE_RJ: u8 = 0x03;
pub const PDU_P_DATA_TF: u8 = 0x04;
pub const PDU_RELEASE_RQ: u8 = 0x05;
pub const PDU_RELEASE_RP: u8 = 0x06;
pub const PDU_ABORT: u8 = 0x07;

pub const CMD_C_STORE_RQ: u16 = 0x0001;
pub const CMD_C_STORE_RSP: u16 = 0x8001;
pub const CMD_C_GET_RQ: u16 = 0x0010;
pub const CMD_C_GET_RSP: u16 = 0x8010;
pub const CMD_C_FIND_RQ: u16 = 0x0020;
pub const CMD_C_FIND_RSP: u16 = 0x8020;
pub const CMD_C_MOVE_RQ: u16 = 0x0021;
pub const CMD_C_MOVE_RSP: u16 = 0x8021;
pub const CMD_C_ECHO_RQ: u16 = 0x0030;
pub const CMD_C_ECHO_RSP: u16 = 0x8030;
pub const CMD_C_CANCEL_RQ: u16 = 0x0FFF;
pub const CMD_N_EVENT_REPORT_RQ: u16 = 0x0100;
pub const CMD_N_EVENT_REPORT_RSP: u16 = 0x8100;
pub const CMD_N_SET_RQ: u16 = 0x0120;
pub const CMD_N_SET_RSP: u16 = 0x8120;
pub const CMD_N_ACTION_RQ: u16 = 0x0130;
pub const CMD_N_ACTION_RSP: u16 = 0x8130;
pub const CMD_N_CREATE_RQ: u16 = 0x0140;
pub const CMD_N_CREATE_RSP: u16 = 0x8140;
pub const MPPS_SOP_CLASS_UID: &str = "1.2.840.10008.3.1.2.3.3";

pub const STGCMT_ACTION_REQUEST: u16 = 1;
pub const STGCMT_EVENT_SUCCESS: u16 = 1;
pub const STGCMT_EVENT_FAILURES: u16 = 2;
pub const STGCMT_FAILURE_PROCESSING: u16 = 0x0110;
pub const STGCMT_FAILURE_NO_SUCH_OBJECT: u16 = 0x0112;
pub const STGCMT_FAILURE_CLASS_INSTANCE_CONFLICT: u16 = 0x0119;

pub const DIMSE_NO_DATASET: u16 = 0x0101;
pub const DIMSE_DATASET_PRESENT: u16 = 0x0000;
pub const DIMSE_STATUS_SUCCESS: u16 = 0x0000;
pub const DIMSE_STATUS_PENDING: u16 = 0xFF00;
pub const DIMSE_STATUS_CANCEL: u16 = 0xFE00;
pub const DIMSE_STATUS_WARNING_SUBOPS_FAILURES: u16 = 0xB000;
pub const DIMSE_STATUS_INVALID_ATTRIBUTE: u16 = 0xA900;
pub const DIMSE_STATUS_PROCESSING_FAILURE: u16 = 0xC000;
pub const DIMSE_STATUS_REFUSED_MOVE_DEST_UNKNOWN: u16 = 0xA801;
pub const DIMSE_STATUS_INVALID_ATTRIBUTE_VALUE: u16 = 0x0106;
pub const DIMSE_STATUS_PROCESSING_FAILURE_N: u16 = 0x0110;
pub const DIMSE_STATUS_DUPLICATE_SOP_INSTANCE: u16 = 0x0111;
pub const DIMSE_STATUS_NO_SUCH_OBJECT_INSTANCE: u16 = 0x0112;
pub const DIMSE_STATUS_MISSING_ATTRIBUTE: u16 = 0x0120;
pub const DIMSE_STATUS_REFUSED_UNSUPPORTED: u16 = 0x0122;
pub const DIMSE_STATUS_NO_SUCH_ACTION_TYPE: u16 = 0x0123;

const TAG_TRANSACTION_UID: Tag = Tag(0x0008, 0x1195);
const TAG_FAILURE_REASON: Tag = Tag(0x0008, 0x1197);
const TAG_FAILED_SOP_SEQUENCE: Tag = Tag(0x0008, 0x1198);
const TAG_REFERENCED_SOP_SEQUENCE: Tag = Tag(0x0008, 0x1199);
const TAG_REFERENCED_SOP_CLASS_UID: Tag = Tag(0x0008, 0x1150);
const TAG_REFERENCED_SOP_INSTANCE_UID: Tag = Tag(0x0008, 0x1155);
const TAG_REFERENCED_IMAGE_SEQ: Tag = Tag(0x0008, 0x1140);
const TAG_PERFORMING_PHYSICIAN: Tag = Tag(0x0008, 0x1050);
const TAG_PROTOCOL_NAME: Tag = Tag(0x0018, 0x1030);
const TAG_REQUESTED_PROC_DESC: Tag = Tag(0x0032, 0x1060);
const TAG_SPS_STATION_AE: Tag = Tag(0x0040, 0x0001);
const TAG_SPS_START_DATE: Tag = Tag(0x0040, 0x0002);
const TAG_SPS_START_TIME: Tag = Tag(0x0040, 0x0003);
const TAG_SPS_DESCRIPTION: Tag = Tag(0x0040, 0x0007);
const TAG_SPS_ID: Tag = Tag(0x0040, 0x0009);
const TAG_SPS_SEQUENCE: Tag = Tag(0x0040, 0x0100);
const TAG_PPS_STATION_AE: Tag = Tag(0x0040, 0x0241);
const TAG_PPS_START_DATE: Tag = Tag(0x0040, 0x0244);
const TAG_PPS_START_TIME: Tag = Tag(0x0040, 0x0245);
const TAG_PPS_END_DATE: Tag = Tag(0x0040, 0x0250);
const TAG_PPS_END_TIME: Tag = Tag(0x0040, 0x0251);
const TAG_PPS_STATUS: Tag = Tag(0x0040, 0x0252);
const TAG_PPS_ID: Tag = Tag(0x0040, 0x0253);
const TAG_PPS_DESCRIPTION: Tag = Tag(0x0040, 0x0254);
const TAG_SCHEDULED_STEP_ATTRS_SEQ: Tag = Tag(0x0040, 0x0270);
const TAG_PERFORMED_SERIES_SEQ: Tag = Tag(0x0040, 0x0340);
const TAG_REQUESTED_PROC_ID: Tag = Tag(0x0040, 0x1001);

pub const SUPPORTED_DIMSE_TRANSFER_SYNTAXES: &[&str] = &[
    "1.2.840.10008.1.2.1",     // Explicit VR Little Endian
    "1.2.840.10008.1.2",       // Implicit VR Little Endian
    "1.2.840.10008.1.2.5",     // RLE Lossless
    "1.2.840.10008.1.2.4.50",  // JPEG Baseline
    "1.2.840.10008.1.2.4.51",  // JPEG Extended
    "1.2.840.10008.1.2.4.57",  // JPEG Lossless
    "1.2.840.10008.1.2.4.70",  // JPEG Lossless First-Order
    "1.2.840.10008.1.2.4.90",  // JPEG 2000 Lossless
    "1.2.840.10008.1.2.4.91",  // JPEG 2000
    "1.2.840.10008.1.2.4.92",  // JPEG 2000 Part 2 Multi-Component Lossless
    "1.2.840.10008.1.2.4.93",  // JPEG 2000 Part 2 Multi-Component
    "1.2.840.10008.1.2.4.201", // HTJ2K Lossless
    "1.2.840.10008.1.2.4.202", // HTJ2K Lossless RPCL
    "1.2.840.10008.1.2.4.203", // HTJ2K
    "1.2.840.10008.1.2.1.99",  // Deflated Explicit VR Little Endian
    "1.2.840.10008.1.2.4.110", // JPEG XL Lossless
    "1.2.840.10008.1.2.4.111", // JPEG XL JPEG Recompression
    "1.2.840.10008.1.2.4.112", // JPEG XL
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DimseTlsConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub client_ca_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DimseTlsClientConfig {
    pub server_name: String,
    pub ca_cert_path: PathBuf,
    pub client_cert_path: Option<PathBuf>,
    pub client_key_path: Option<PathBuf>,
}

/// Reusable TLS client credentials for outbound DIMSE-TLS SCU connections (`tls://` move destinations).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DimseOutboundTlsConfig {
    pub ca_cert_path: PathBuf,
    pub client_cert_path: Option<PathBuf>,
    pub client_key_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct DimseConfig {
    pub ae_title: String,
    pub additional_called_aes: BTreeSet<String>,
    pub strict_ae_title: bool,
    pub allowed_calling_aes: Option<BTreeSet<String>>,
    pub calling_ae_registry: Option<Arc<crate::peers::CallingAeRegistry>>,
    pub max_pdu_length: u32,
    pub max_dataset_bytes: usize,
    pub max_concurrent_associations: usize,
    pub io_timeout: Duration,
    pub deid: DeidConfig,
    pub move_destinations: BTreeMap<String, String>,
    pub tls: Option<DimseTlsConfig>,
    pub outbound_tls: Option<DimseOutboundTlsConfig>,
    pub webhooks: Option<Arc<crate::webhooks::WebhookDispatcher>>,
    pub ingest_mode: IngestMode,
    pub spooler: Option<Arc<StudySpooler>>,
    pub peer_registry: Option<Arc<crate::peers::GatewayPeerRegistry>>,
    pub worklist: Option<Arc<crate::ups::UpsWorklist>>,
}

impl Default for DimseConfig {
    fn default() -> Self {
        Self {
            ae_title: "TOMO".to_string(),
            additional_called_aes: BTreeSet::new(),
            strict_ae_title: false,
            allowed_calling_aes: None,
            calling_ae_registry: None,
            max_pdu_length: 65_536,
            max_dataset_bytes: 256 * 1024 * 1024,
            max_concurrent_associations: 16,
            io_timeout: Duration::from_secs(60),
            deid: DeidConfig::default(),
            move_destinations: BTreeMap::new(),
            tls: None,
            outbound_tls: None,
            webhooks: None,
            ingest_mode: IngestMode::Lance,
            spooler: None,
            peer_registry: None,
            worklist: None,
        }
    }
}

static NEXT_ASSOC_ID: AtomicU64 = AtomicU64::new(1);

/// Parsed DIMSE outbound routing target from `DIMSE_MOVE_DESTINATIONS` (`host:port` or `tls://host:port[?sni=host]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveDestinationTarget {
    pub address: String,
    pub use_tls: bool,
    pub tls_server_name: Option<String>,
}

fn extract_host_from_host_port(addr: &str) -> Result<&str, DimseError> {
    if addr.is_empty() || addr.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(DimseError::Protocol(format!(
            "invalid DIMSE destination address {addr:?}: expected host:port"
        )));
    }
    let (host, port_str) = if let Some(rest) = addr.strip_prefix('[') {
        let Some((ipv6_host, suffix)) = rest.split_once(']') else {
            return Err(DimseError::Protocol(format!(
                "invalid IPv6 DIMSE destination address {addr:?}: missing closing ']'"
            )));
        };
        let Some(port) = suffix.strip_prefix(':') else {
            return Err(DimseError::Protocol(format!(
                "invalid IPv6 DIMSE destination address {addr:?}: expected [ipv6]:port"
            )));
        };
        (ipv6_host, port)
    } else {
        let Some((h, port)) = addr.rsplit_once(':') else {
            return Err(DimseError::Protocol(format!(
                "invalid DIMSE destination address {addr:?}: expected host:port"
            )));
        };
        if h.contains(':') {
            return Err(DimseError::Protocol(format!(
                "invalid DIMSE destination address {addr:?}: wrap IPv6 hosts in brackets ([::1]:port)"
            )));
        }
        (h, port)
    };

    if host.is_empty() {
        return Err(DimseError::Protocol(format!(
            "invalid DIMSE destination address {addr:?}: host is empty"
        )));
    }
    let port: u16 = port_str.parse().map_err(|_| {
        DimseError::Protocol(format!(
            "invalid DIMSE destination address {addr:?}: invalid port {port_str:?}"
        ))
    })?;
    if port == 0 {
        return Err(DimseError::Protocol(format!(
            "invalid DIMSE destination address {addr:?}: port must be 1..=65535"
        )));
    }
    Ok(host)
}

/// Parses a single move destination target string (`host:port` or `tls://host:port[?sni=name]`).
pub fn parse_move_destination_uri(raw: &str) -> Result<MoveDestinationTarget, DimseError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(DimseError::Protocol(format!(
            "invalid DIMSE move destination address {raw:?}: expected host:port or tls://host:port"
        )));
    }
    if let Some(rest) = trimmed.strip_prefix("tls://") {
        let (addr_part, query_part) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        let default_host = extract_host_from_host_port(addr_part)?;
        let mut sni_override: Option<String> = None;
        if let Some(q) = query_part {
            for kv in q.split('&').filter(|s| !s.is_empty()) {
                let (k, v) = kv.split_once('=').ok_or_else(|| {
                    DimseError::Protocol(format!(
                        "invalid DIMSE TLS query parameter {kv:?} in {raw:?}: expected sni=hostname"
                    ))
                })?;
                if k != "sni" {
                    return Err(DimseError::Protocol(format!(
                        "unsupported DIMSE TLS query parameter {k:?} in {raw:?}"
                    )));
                }
                let clean_v = v.trim();
                if clean_v.is_empty() {
                    return Err(DimseError::Protocol(format!(
                        "empty sni parameter in DIMSE TLS destination {raw:?}"
                    )));
                }
                sni_override = Some(clean_v.to_string());
            }
        }
        return Ok(MoveDestinationTarget {
            address: addr_part.to_string(),
            use_tls: true,
            tls_server_name: Some(sni_override.unwrap_or_else(|| default_host.to_string())),
        });
    }
    if trimmed.contains("://") || trimmed.contains('?') {
        return Err(DimseError::Protocol(format!(
            "invalid DIMSE move destination {raw:?}: only host:port or tls://host:port[?sni=host] are supported"
        )));
    }
    let _ = extract_host_from_host_port(trimmed)?;
    Ok(MoveDestinationTarget {
        address: trimmed.to_string(),
        use_tls: false,
        tls_server_name: None,
    })
}

/// Parses comma-separated `AE=host:port` or `AE=tls://host:port[?sni=host]` mappings for DIMSE `C-MOVE` destinations.
pub fn parse_move_destinations(raw: &str) -> Result<BTreeMap<String, String>, DimseError> {
    let mut map = BTreeMap::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (ae_raw, addr_raw) = trimmed.split_once('=').ok_or_else(|| {
            DimseError::Protocol(format!(
                "invalid DIMSE move destination {trimmed:?}: expected AE=host:port"
            ))
        })?;
        let ae = validate_ae_title(ae_raw)?;
        let addr = addr_raw.trim();
        let _ = parse_move_destination_uri(addr).map_err(|e| {
            DimseError::Protocol(format!(
                "invalid DIMSE move destination address {addr:?} for AE {ae}: {e}"
            ))
        })?;
        map.insert(ae, addr.to_string());
    }
    Ok(map)
}

#[derive(Debug, thiserror::Error)]
pub enum DimseError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("association rejected (result={result}, source={diag_source}, reason={reason})")]
    Rejected {
        result: u8,
        diag_source: u8,
        reason: u8,
    },
    #[error("association aborted by peer")]
    Aborted,
    #[error("dataset exceeds max size limit ({0} bytes)")]
    DatasetTooLarge(usize),
    #[error("association operation timed out")]
    Timeout,
    #[error("tls error: {0}")]
    Tls(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawPdu {
    pub pdu_type: u8,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedContext {
    pub id: u8,
    pub abstract_syntax: String,
    pub transfer_syntaxes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedContext {
    pub id: u8,
    pub result: u8,
    pub transfer_syntax: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSelection {
    pub sop_class_uid: String,
    pub scu_role: u8,
    pub scp_role: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssociateRq {
    pub protocol_version: u16,
    pub called_ae: String,
    pub calling_ae: String,
    pub application_context: String,
    pub presentation_contexts: Vec<ProposedContext>,
    pub max_pdu_length: u32,
    pub impl_class_uid: Option<String>,
    pub impl_version_name: Option<String>,
    pub role_selections: Vec<RoleSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssociateAc {
    pub protocol_version: u16,
    pub called_ae: String,
    pub calling_ae: String,
    pub application_context: String,
    pub presentation_contexts: Vec<AcceptedContext>,
    pub max_pdu_length: u32,
    pub impl_class_uid: Option<String>,
    pub impl_version_name: Option<String>,
    pub role_selections: Vec<RoleSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdvItem {
    pub pc_id: u8,
    pub is_command: bool,
    pub is_last: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DimseCommand {
    pub affected_sop_class_uid: String,
    pub requested_sop_class_uid: Option<String>,
    pub command_field: u16,
    pub message_id: Option<u16>,
    pub message_id_being_responded_to: Option<u16>,
    pub move_destination: Option<String>,
    pub priority: Option<u16>,
    pub data_set_type: u16,
    pub status: Option<u16>,
    pub affected_sop_instance_uid: Option<String>,
    pub requested_sop_instance_uid: Option<String>,
    pub event_type_id: Option<u16>,
    pub action_type_id: Option<u16>,
    pub number_of_remaining_subops: Option<u16>,
    pub number_of_completed_subops: Option<u16>,
    pub number_of_failed_subops: Option<u16>,
    pub number_of_warning_subops: Option<u16>,
}

impl DimseCommand {
    /// Returns `AffectedSOPClassUID (0000,0002)` when non-empty, otherwise
    /// `RequestedSOPClassUID (0000,0003)` (used by DIMSE-N `N-ACTION-RQ`).
    pub fn sop_class_uid(&self) -> &str {
        if !self.affected_sop_class_uid.is_empty() {
            &self.affected_sop_class_uid
        } else {
            self.requested_sop_class_uid.as_deref().unwrap_or("")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageCommitmentSopRef {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageCommitmentFailedSop {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    pub failure_reason: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageCommitmentResult {
    pub transaction_uid: String,
    pub event_type_id: u16,
    pub committed: Vec<StorageCommitmentSopRef>,
    pub failed: Vec<StorageCommitmentFailedSop>,
}

#[cfg(test)]
mod tests;
