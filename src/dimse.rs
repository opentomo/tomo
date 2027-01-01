use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::tags;
use dicom_object::{from_reader, FileMetaTableBuilder, InMemDicomObject, OpenFileOptions};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_rustls::rustls::crypto::ring::default_provider;
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::audit::AuditSink;
use crate::deid::DeidConfig;
use crate::dicom_ingest::parse_dicom_instances_with_deid;
use crate::metrics::{audit_dimse_association, audit_dimse_command, AppMetrics};
use crate::part10::{
    encode_reconstructed_dimse_dataset, encode_reconstructed_part10, Part10TransferSyntax,
};
use crate::qido::{filter_instances, filter_series, filter_studies, IncludeFields, QidoQuery};
use crate::spool::{
    is_non_pixel_result_sop_class, serialize_header_only_obj, IngestMode, SopEnvelope,
    SpoolPayload, StudySpooler,
};
use crate::store::{DicomLanceStore, ResolvedInstanceHandle};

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

fn encode_ae_padded(ae: &str) -> [u8; 16] {
    let mut buf = [b' '; 16];
    let trimmed = ae.trim();
    let bytes = trimmed.as_bytes();
    let n = bytes.len().min(16);
    buf[..n].copy_from_slice(&bytes[..n]);
    buf
}

fn decode_ae_padded(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn decode_uid_trimmed(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace())
        .to_string()
}

fn pad_even_uid(uid: &str) -> Vec<u8> {
    let mut b = uid.as_bytes().to_vec();
    if b.len() % 2 == 1 {
        b.push(0x00);
    }
    b
}

fn pad_even_sh(val: &str) -> Vec<u8> {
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

async fn write_pdata_message<W: AsyncWrite + Unpin>(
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

enum StreamedDataset {
    None,
    Buffer(Vec<u8>),
    HeaderOnlyPart10(Bytes),
    StagedFile(PathBuf),
}

async fn read_dimse_message_streaming<S: AsyncRead + AsyncWrite + Unpin>(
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
                    let entry = pending_by_pc.entry(pdv.pc_id).or_insert_with(|| {
                        PendingStreamingMessage {
                            command_bytes: Vec::new(),
                            command_done: false,
                            parsed_command: None,
                            sink: DatasetSink::Unset,
                            dataset_done: false,
                        }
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
                            let sop_inst =
                                cmd.affected_sop_instance_uid.as_deref().unwrap_or("");
                            let ts_uid = pc_contexts
                                .get(&pdv.pc_id)
                                .map(|(_, ts)| ts.as_str())
                                .unwrap_or("1.2.840.10008.1.2.1");

                            if cmd.command_field == CMD_C_STORE_RQ
                                && config.ingest_mode.strips_pixel_data_for_images()
                                && !is_non_pixel_result_sop_class(sop_class)
                            {
                                let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(16);
                                let prefix =
                                    build_part10_prefix(sop_class, sop_inst, ts_uid);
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
                                    let prefix =
                                        build_part10_prefix(sop_class, sop_inst, ts_uid);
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
                                    if sender.send(Bytes::copy_from_slice(&pdv.data)).await.is_err()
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
                                mut tx,
                                mut task,
                                ..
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

async fn read_dimse_message<S: AsyncRead + AsyncWrite + Unpin>(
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

fn dimse_tag_str(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    let raw = elem.to_str().ok()?;
    let trimmed = raw.trim().trim_end_matches('\0').trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn dimse_tag_i32(obj: &InMemDicomObject, tag: Tag) -> Option<i32> {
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

fn put_dimse_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, value: &str) {
    if !value.is_empty() {
        obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(value)));
    }
}

fn put_dimse_is(obj: &mut InMemDicomObject, tag: Tag, value: i32) {
    obj.put_element(DataElement::new(
        tag,
        VR::IS,
        PrimitiveValue::from(value.to_string()),
    ));
}

fn encode_dimse_object_bytes(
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

fn decode_dimse_object_bytes(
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

fn qido_query_from_dimse_dataset(ds: &InMemDicomObject) -> Result<QidoQuery, DimseError> {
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

fn select_storage_pc_for_instance(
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

async fn send_c_find_rsp<W: AsyncWrite + Unpin>(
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
async fn send_c_get_rsp<W: AsyncWrite + Unpin>(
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
async fn send_c_move_rsp<W: AsyncWrite + Unpin>(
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
async fn handle_c_find<W: AsyncWrite + Unpin>(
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
async fn handle_c_get<S: AsyncRead + AsyncWrite + Unpin>(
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
async fn handle_c_move<W: AsyncWrite + Unpin>(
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

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, DimseError> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(path)
        .map_err(|e| {
            DimseError::Tls(format!(
                "failed reading certificate {}: {e}",
                path.display()
            ))
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            DimseError::Tls(format!(
                "failed parsing certificate {}: {e}",
                path.display()
            ))
        })?;
    if certs.is_empty() {
        return Err(DimseError::Tls(format!(
            "no certificates found in PEM file {}",
            path.display()
        )));
    }
    Ok(certs)
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, DimseError> {
    PrivateKeyDer::from_pem_file(path).map_err(|e| {
        DimseError::Tls(format!(
            "failed loading private key {}: {e}",
            path.display()
        ))
    })
}

/// Builds a rustls `TlsAcceptor` from a `DimseTlsConfig`, optionally enforcing client-certificate mTLS
/// and configuring TLS ALPN protocols (e.g., `b"h2"` for gRPC HTTP/2).
pub fn build_tls_acceptor_with_alpn(
    tls: &DimseTlsConfig,
    alpn_protocols: Vec<Vec<u8>>,
) -> Result<TlsAcceptor, DimseError> {
    let certs = load_certs(&tls.cert_path)?;
    let key = load_private_key(&tls.key_path)?;
    let provider = Arc::new(default_provider());
    let builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| DimseError::Tls(format!("failed configuring TLS protocol versions: {e}")))?;

    let builder = if let Some(ca_path) = &tls.client_ca_path {
        let mut roots = RootCertStore::empty();
        for ca in load_certs(ca_path)? {
            roots
                .add(ca)
                .map_err(|e| DimseError::Tls(format!("invalid client CA cert: {e}")))?;
        }
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .map_err(|e| DimseError::Tls(format!("failed building mTLS client verifier: {e}")))?;
        builder.with_client_cert_verifier(verifier)
    } else {
        builder.with_no_client_auth()
    };

    let mut server_config = builder
        .with_single_cert(certs, key)
        .map_err(|e| DimseError::Tls(format!("invalid server TLS cert/key pair: {e}")))?;
    if !alpn_protocols.is_empty() {
        server_config.alpn_protocols = alpn_protocols;
    }
    Ok(TlsAcceptor::from(Arc::new(server_config)))
}

/// Builds a rustls `TlsAcceptor` from a `DimseTlsConfig`, optionally enforcing client-certificate mTLS.
pub fn build_dimse_tls_acceptor(tls: &DimseTlsConfig) -> Result<TlsAcceptor, DimseError> {
    build_tls_acceptor_with_alpn(tls, Vec::new())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TlsFilesFingerprint {
    cert: Option<(Option<SystemTime>, u64)>,
    key: Option<(Option<SystemTime>, u64)>,
    client_ca: Option<(Option<SystemTime>, u64)>,
}

fn file_fingerprint(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

impl TlsFilesFingerprint {
    fn from_config(cfg: &DimseTlsConfig) -> Self {
        Self {
            cert: file_fingerprint(&cfg.cert_path),
            key: file_fingerprint(&cfg.key_path),
            client_ca: cfg.client_ca_path.as_deref().and_then(file_fingerprint),
        }
    }
}

struct CachedTlsAcceptor {
    acceptor: TlsAcceptor,
    last_checked: Instant,
    fingerprint: TlsFilesFingerprint,
}

/// Thread-safe hot-reloading TLS acceptor shared by DIMSE SCP and gRPC TLS listeners.
///
/// Periodically inspects certificate/key/CA file metadata (mtime + size) and atomically swaps
/// in a rebuilt `TlsAcceptor` on change. If a reload fails (e.g., partial atomic secret rotation),
/// the previous valid acceptor is retained and a warning is logged.
pub struct ReloadableTlsAcceptor {
    config: DimseTlsConfig,
    alpn_protocols: Vec<Vec<u8>>,
    check_interval: Duration,
    cached: RwLock<CachedTlsAcceptor>,
}

impl ReloadableTlsAcceptor {
    pub fn new(config: DimseTlsConfig, alpn_protocols: Vec<Vec<u8>>) -> Result<Self, DimseError> {
        let acceptor = build_tls_acceptor_with_alpn(&config, alpn_protocols.clone())?;
        let fingerprint = TlsFilesFingerprint::from_config(&config);
        Ok(Self {
            config,
            alpn_protocols,
            check_interval: Duration::from_secs(5),
            cached: RwLock::new(CachedTlsAcceptor {
                acceptor,
                last_checked: Instant::now(),
                fingerprint,
            }),
        })
    }

    pub fn with_check_interval(mut self, interval: Duration) -> Self {
        self.check_interval = interval;
        self
    }

    pub fn current(&self) -> TlsAcceptor {
        if let Ok(guard) = self.cached.read() {
            if guard.last_checked.elapsed() < self.check_interval {
                return guard.acceptor.clone();
            }
        }
        let Ok(mut guard) = self.cached.write() else {
            panic!("reloadable TLS acceptor lock poisoned");
        };
        if guard.last_checked.elapsed() < self.check_interval {
            return guard.acceptor.clone();
        }
        guard.last_checked = Instant::now();
        let next_fp = TlsFilesFingerprint::from_config(&self.config);
        if next_fp == guard.fingerprint {
            return guard.acceptor.clone();
        }
        match build_tls_acceptor_with_alpn(&self.config, self.alpn_protocols.clone()) {
            Ok(next_acceptor) => {
                tracing::info!(
                    cert = %self.config.cert_path.display(),
                    "reloaded TLS certificate/key bundle from disk"
                );
                guard.acceptor = next_acceptor.clone();
                guard.fingerprint = next_fp;
                next_acceptor
            }
            Err(err) => {
                tracing::warn!(
                    cert = %self.config.cert_path.display(),
                    %err,
                    "TLS certificate reload failed; retaining previous valid acceptor"
                );
                guard.acceptor.clone()
            }
        }
    }
}

/// Builds a rustls `TlsConnector` for outbound DIMSE-TLS SCU connections (including integration tests).
pub fn build_dimse_tls_connector(tls: &DimseTlsClientConfig) -> Result<TlsConnector, DimseError> {
    let mut roots = RootCertStore::empty();
    for ca in load_certs(&tls.ca_cert_path)? {
        roots
            .add(ca)
            .map_err(|e| DimseError::Tls(format!("invalid server CA cert: {e}")))?;
    }
    let provider = Arc::new(default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| DimseError::Tls(format!("failed configuring client TLS versions: {e}")))?
        .with_root_certificates(roots);

    let client_config = match (&tls.client_cert_path, &tls.client_key_path) {
        (Some(cert_path), Some(key_path)) => {
            let certs = load_certs(cert_path)?;
            let key = load_private_key(key_path)?;
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| DimseError::Tls(format!("invalid mTLS client cert/key: {e}")))?
        }
        (None, None) => builder.with_no_client_auth(),
        _ => {
            return Err(DimseError::Tls(
                "client_cert_path and client_key_path must be specified together".to_string(),
            ));
        }
    };
    Ok(TlsConnector::from(Arc::new(client_config)))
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

async fn scu_open_association_on_stream<S: AsyncRead + AsyncWrite + Unpin>(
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

async fn scu_open_association(
    addr: SocketAddr,
    rq: &AssociateRq,
) -> Result<(TcpStream, AssociateAc), DimseError> {
    let stream = TcpStream::connect(addr).await?;
    scu_open_association_on_stream(stream, rq).await
}

async fn scu_open_association_tls(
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

fn build_single_sop_rq(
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

async fn resolve_destination_target_addr(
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

fn build_outbound_client_tls(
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
    "1.2.840.10008.5.1.4.1.1.2",     // CT Image Storage
    "1.2.840.10008.5.1.4.1.1.2.1",   // Enhanced CT Image Storage
    "1.2.840.10008.5.1.4.1.1.4",     // MR Image Storage
    "1.2.840.10008.5.1.4.1.1.4.1",   // Enhanced MR Image Storage
    "1.2.840.10008.5.1.4.1.1.1",     // Computed Radiography Image Storage
    "1.2.840.10008.5.1.4.1.1.1.1",   // Digital X-Ray Image Storage - For Presentation
    "1.2.840.10008.5.1.4.1.1.1.1.1", // Digital X-Ray Image Storage - For Processing
    "1.2.840.10008.5.1.4.1.1.1.2",   // Digital Mammography X-Ray - For Presentation
    "1.2.840.10008.5.1.4.1.1.1.2.1", // Digital Mammography X-Ray - For Processing
    "1.2.840.10008.5.1.4.1.1.6.1",   // Ultrasound Image Storage
    "1.2.840.10008.5.1.4.1.1.3.1",   // Ultrasound Multi-Frame Image Storage
    "1.2.840.10008.5.1.4.1.1.7",     // Secondary Capture Image Storage
    "1.2.840.10008.5.1.4.1.1.7.4",   // Multi-Frame True Color Secondary Capture
    "1.2.840.10008.5.1.4.1.1.12.1",  // X-Ray Angiographic Image Storage
    "1.2.840.10008.5.1.4.1.1.12.2",  // X-Ray Radiofluoroscopic Image Storage
    "1.2.840.10008.5.1.4.1.1.13.1.3", // Breast Tomosynthesis Image Storage
    "1.2.840.10008.5.1.4.1.1.20",    // Nuclear Medicine Image Storage
    "1.2.840.10008.5.1.4.1.1.128",   // Positron Emission Tomography Image Storage
    "1.2.840.10008.5.1.4.1.1.66.4",  // Segmentation Storage
    "1.2.840.10008.5.1.4.1.1.11.1",  // Grayscale Softcopy Presentation State Storage
    "1.2.840.10008.5.1.4.1.1.88.11", // Basic Text SR Storage
    "1.2.840.10008.5.1.4.1.1.88.22", // Enhanced SR Storage
    "1.2.840.10008.5.1.4.1.1.88.33", // Comprehensive SR Storage
    "1.2.840.10008.5.1.4.1.1.88.34", // Comprehensive 3D SR Storage
    "1.2.840.10008.5.1.4.1.1.104.1", // Encapsulated PDF Storage
    "1.2.840.10008.5.1.4.1.1.481.3", // RT Structure Set Storage
    "1.2.840.10008.5.1.4.1.1.481.2", // RT Dose Storage
    "1.2.840.10008.5.1.4.1.1.481.5", // RT Plan Storage
    "1.2.840.10008.5.1.4.1.1.77.1.6", // VL Whole Slide Microscopy Image Storage
];

/// Transfer syntaxes proposed per storage SOP class during `tomo get` (`C-GET`).
pub const DEFAULT_C_GET_TRANSFER_SYNTAXES: &[&str] = &[
    "1.2.840.10008.1.2.1",   // Explicit VR Little Endian
    "1.2.840.10008.1.2",     // Implicit VR Little Endian
    "1.2.840.10008.1.2.4.90", // JPEG 2000 Lossless Only
    "1.2.840.10008.1.2.4.91", // JPEG 2000
    "1.2.840.10008.1.2.4.70", // JPEG Lossless SV1
    "1.2.840.10008.1.2.4.50", // JPEG Baseline
    "1.2.840.10008.1.2.5",    // RLE Lossless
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
            put_dimse_str(&mut item, TAG_REFERENCED_SOP_CLASS_UID, VR::UI, &r.sop_class_uid);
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
    put_dimse_str(&mut ds, TAG_TRANSACTION_UID, VR::UI, &result.transaction_uid);
    if !result.committed.is_empty() {
        let items: Vec<InMemDicomObject> = result
            .committed
            .iter()
            .map(|r| {
                let mut item = InMemDicomObject::new_empty();
                put_dimse_str(&mut item, TAG_REFERENCED_SOP_CLASS_UID, VR::UI, &r.sop_class_uid);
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
                put_dimse_str(&mut item, TAG_REFERENCED_SOP_CLASS_UID, VR::UI, &f.sop_class_uid);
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
            let client_cfg = build_outbound_client_tls(&target, &calling_ae, outbound_tls.as_ref())?;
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
async fn handle_n_action<S: AsyncRead + AsyncWrite + Unpin>(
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
    write_pdata_message(&mut stream, accepted.id, false, &action_bytes, ac.max_pdu_length).await?;

    let read_cfg = DimseConfig::default();
    let (_, action_rsp, _) = read_dimse_message(&mut stream, &read_cfg)
        .await?
        .ok_or_else(|| DimseError::Protocol("association closed before N-ACTION-RSP".to_string()))?;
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

fn dicom_wildcard_match(pattern: &str, value: &str, case_insensitive: bool) -> bool {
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

fn dicom_date_range_match(pattern: &str, date_val: &str) -> bool {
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
async fn handle_mwl_c_find<W: AsyncWrite + Unpin>(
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
        put_dimse_str(&mut rsp_ds, tags::SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 192");
        put_dimse_str(&mut rsp_ds, tags::PATIENT_ID, VR::LO, &item.patient_id);
        put_dimse_str(&mut rsp_ds, tags::PATIENT_NAME, VR::PN, &item.patient_name);
        put_dimse_str(&mut rsp_ds, tags::ACCESSION_NUMBER, VR::SH, acc);
        put_dimse_str(
            &mut rsp_ds,
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            &item.study_instance_uid,
        );
        put_dimse_str(&mut rsp_ds, TAG_REQUESTED_PROC_ID, VR::SH, &item.workitem_uid);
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
    audit_dimse_command(peer, calling_ae, "c_find_mwl", "success", match_count, false);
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
async fn handle_n_create<W: AsyncWrite + Unpin>(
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
async fn handle_n_set<W: AsyncWrite + Unpin>(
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
    put_dimse_str(&mut ssa, tags::STUDY_INSTANCE_UID, VR::UI, study_instance_uid);
    put_dimse_str(&mut ssa, tags::ACCESSION_NUMBER, VR::SH, accession_number);
    put_dimse_str(&mut ssa, TAG_REQUESTED_PROC_ID, VR::SH, requested_procedure_id);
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
    write_pdata_message(&mut stream, accepted.id, false, &ds_bytes, ac.max_pdu_length).await?;

    let read_cfg = DimseConfig::default();
    let (_, rsp, _) = read_dimse_message(&mut stream, &read_cfg)
        .await?
        .ok_or_else(|| DimseError::Protocol("association closed before N-CREATE-RSP".to_string()))?;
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
    write_pdata_message(&mut stream, accepted.id, false, &ds_bytes, ac.max_pdu_length).await?;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_dimse_tls_acceptor_rejects_missing_and_empty_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_cfg = DimseTlsConfig {
            cert_path: dir.path().join("missing.crt"),
            key_path: dir.path().join("missing.key"),
            client_ca_path: None,
        };
        let err = match build_dimse_tls_acceptor(&missing_cfg) {
            Ok(_) => panic!("missing cert should fail"),
            Err(e) => e,
        };
        assert!(matches!(err, DimseError::Tls(_)), "unexpected error: {err}");

        let empty_crt = dir.path().join("empty.crt");
        let empty_key = dir.path().join("empty.key");
        std::fs::write(&empty_crt, b"not a pem cert").expect("write empty cert");
        std::fs::write(&empty_key, b"not a pem key").expect("write empty key");
        let empty_cfg = DimseTlsConfig {
            cert_path: empty_crt,
            key_path: empty_key,
            client_ca_path: None,
        };
        let err = match build_dimse_tls_acceptor(&empty_cfg) {
            Ok(_) => panic!("empty PEM cert chain should fail"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("no certificates found"),
            "got: {err}"
        );
    }

    #[test]
    fn parse_move_destination_uri_handles_plain_tls_sni_and_ipv6() {
        assert_eq!(
            parse_move_destination_uri("pacs.example.org:11112").unwrap(),
            MoveDestinationTarget {
                address: "pacs.example.org:11112".to_string(),
                use_tls: false,
                tls_server_name: None,
            }
        );
        assert_eq!(
            parse_move_destination_uri("tls://pacs.example.org:2762").unwrap(),
            MoveDestinationTarget {
                address: "pacs.example.org:2762".to_string(),
                use_tls: true,
                tls_server_name: Some("pacs.example.org".to_string()),
            }
        );
        assert_eq!(
            parse_move_destination_uri("tls://[::1]:11112?sni=pacs.internal").unwrap(),
            MoveDestinationTarget {
                address: "[::1]:11112".to_string(),
                use_tls: true,
                tls_server_name: Some("pacs.internal".to_string()),
            }
        );
        for bad in [
            "",
            "http://pacs:80",
            "tls://pacs",
            "tls://pacs:0",
            "tls://pacs:11112?foo=bar",
            "tls://pacs:11112?sni=",
            "pacs.example.org:11112?sni=x",
        ] {
            assert!(
                parse_move_destination_uri(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn mwl_c_find_scu_round_trip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let scp_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let rq_pdu = read_pdu(&mut stream, 65_536).await.unwrap();
            assert_eq!(rq_pdu.pdu_type, PDU_ASSOCIATE_RQ);
            let rq = parse_associate_rq(&rq_pdu.payload).unwrap();
            assert_eq!(rq.called_ae, "RIS_MWL");
            assert_eq!(rq.calling_ae, "TOMO_GW");
            let pc = &rq.presentation_contexts[0];
            assert_eq!(pc.abstract_syntax, MODALITY_WORKLIST_FIND_UID);
            let ac = AssociateAc {
                protocol_version: 1,
                called_ae: rq.called_ae,
                calling_ae: rq.calling_ae,
                application_context: APPLICATION_CONTEXT_UID.to_string(),
                presentation_contexts: vec![AcceptedContext {
                    id: pc.id,
                    result: 0,
                    transfer_syntax: Some("1.2.840.10008.1.2.1".to_string()),
                }],
                max_pdu_length: 65_536,
                impl_class_uid: Some(IMPL_CLASS_UID.to_string()),
                impl_version_name: Some(IMPL_VERSION_NAME.to_string()),
                role_selections: Vec::new(),
            };
            let ac_bytes = encode_associate_ac(&ac).unwrap();
            write_pdu(&mut stream, PDU_ASSOCIATE_AC, &ac_bytes)
                .await
                .unwrap();

            let cfg = DimseConfig::default();
            let (pc_id, cmd, ds_opt) = read_dimse_message(&mut stream, &cfg)
                .await
                .unwrap()
                .expect("C-FIND-RQ");
            assert_eq!(cmd.command_field, CMD_C_FIND_RQ);
            assert_eq!(cmd.affected_sop_class_uid, MODALITY_WORKLIST_FIND_UID);
            let q_bytes = ds_opt.expect("MWL query dataset");
            let q_obj = decode_dimse_object_bytes(
                MODALITY_WORKLIST_FIND_UID,
                "1.2.840.10008.1.2.1",
                &q_bytes,
            )
            .unwrap();
            assert!(
                q_obj.element_opt(tags::QUERY_RETRIEVE_LEVEL).unwrap().is_none(),
                "MWL C-FIND identifier must not include QueryRetrieveLevel"
            );

            // Build one matching MWL response item.
            let mut sps_item = InMemDicomObject::new_empty();
            sps_item.put_element(DataElement::new(
                tags::MODALITY,
                VR::CS,
                PrimitiveValue::from("CT"),
            ));
            sps_item.put_element(DataElement::new(
                tags::SCHEDULED_STATION_AE_TITLE,
                VR::AE,
                PrimitiveValue::from("CT_01"),
            ));
            sps_item.put_element(DataElement::new(
                tags::SCHEDULED_PROCEDURE_STEP_START_DATE,
                VR::DA,
                PrimitiveValue::from("20261222"),
            ));
            sps_item.put_element(DataElement::new(
                tags::SCHEDULED_PROCEDURE_STEP_START_TIME,
                VR::TM,
                PrimitiveValue::from("093000"),
            ));
            sps_item.put_element(DataElement::new(
                tags::SCHEDULED_PROCEDURE_STEP_ID,
                VR::SH,
                PrimitiveValue::from("SPS-1"),
            ));
            sps_item.put_element(DataElement::new(
                tags::SCHEDULED_PROCEDURE_STEP_DESCRIPTION,
                VR::LO,
                PrimitiveValue::from("CT HEAD WO"),
            ));

            let mut match_obj = InMemDicomObject::new_empty();
            match_obj.put_element(DataElement::new(
                tags::PATIENT_ID,
                VR::LO,
                PrimitiveValue::from("PAT-001"),
            ));
            match_obj.put_element(DataElement::new(
                tags::PATIENT_NAME,
                VR::PN,
                PrimitiveValue::from("DOE^JANE"),
            ));
            match_obj.put_element(DataElement::new(
                tags::ACCESSION_NUMBER,
                VR::SH,
                PrimitiveValue::from("ACC-1001"),
            ));
            match_obj.put_element(DataElement::new(
                tags::STUDY_INSTANCE_UID,
                VR::UI,
                PrimitiveValue::from("1.2.3.4.9999"),
            ));
            match_obj.put_element(DataElement::new(
                tags::SCHEDULED_PROCEDURE_STEP_SEQUENCE,
                VR::SQ,
                dicom_core::value::DataSetSequence::from(vec![sps_item]),
            ));

            let match_bytes = encode_dimse_object_bytes(
                match_obj,
                MODALITY_WORKLIST_FIND_UID,
                "1.2.840.10008.1.2.1",
            )
            .unwrap();
            send_c_find_rsp(
                &mut stream,
                pc_id,
                MODALITY_WORKLIST_FIND_UID,
                cmd.message_id,
                DIMSE_STATUS_PENDING,
                Some(&match_bytes),
                65_536,
            )
            .await
            .unwrap();
            send_c_find_rsp(
                &mut stream,
                pc_id,
                MODALITY_WORKLIST_FIND_UID,
                cmd.message_id,
                DIMSE_STATUS_SUCCESS,
                None,
                65_536,
            )
            .await
            .unwrap();

            let rel = read_pdu(&mut stream, 1024).await.unwrap();
            assert_eq!(rel.pdu_type, PDU_RELEASE_RQ);
            write_pdu(&mut stream, PDU_RELEASE_RP, &[0u8; 4])
                .await
                .unwrap();
        });

        let req = crate::mwl::MwlQueryRequest {
            source_ae: "RIS_MWL".to_string(),
            scheduled_station_ae: Some("CT_01".to_string()),
            modality: Some("CT".to_string()),
            scheduled_date: Some("20261222".to_string()),
            accession_number: Some("ACC-1001".to_string()),
            ..crate::mwl::MwlQueryRequest::default()
        };
        let resp = crate::mwl::query_mwl_peer(&addr.to_string(), "TOMO_GW", &req, None)
            .await
            .unwrap();
        assert_eq!(resp.source_ae, "RIS_MWL");
        assert_eq!(resp.count, 1);
        let item = &resp.items[0];
        assert_eq!(item.patient_id.as_deref(), Some("PAT-001"));
        assert_eq!(item.patient_name.as_deref(), Some("DOE^JANE"));
        assert_eq!(item.accession_number.as_deref(), Some("ACC-1001"));
        assert_eq!(item.modality.as_deref(), Some("CT"));
        assert_eq!(item.scheduled_station_ae.as_deref(), Some("CT_01"));
        assert_eq!(item.scheduled_start_date.as_deref(), Some("20261222"));
        assert_eq!(
            item.study_uid_sha256.as_deref(),
            Some(crate::spool::sha256_hex("1.2.3.4.9999").as_str())
        );

        scp_task.await.unwrap();
    }

    #[tokio::test]
    async fn reloadable_tls_acceptor_swaps_cert_and_retains_on_corrupt_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let openssl = |args: &[&str]| {
            let out = std::process::Command::new("openssl")
                .current_dir(dir.path())
                .args(args)
                .output()
                .expect("openssl CLI available");
            assert!(
                out.status.success(),
                "openssl {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        openssl(&[
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
            "-subj", "/CN=cert-v1",
            "-keyout", "v1.key", "-out", "v1.crt",
        ]);
        openssl(&[
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
            "-subj", "/CN=cert-v2",
            "-keyout", "v2.key", "-out", "v2.crt",
        ]);

        let active_cert = dir.path().join("tls.crt");
        let active_key = dir.path().join("tls.key");
        let v1_cert_bytes = std::fs::read(dir.path().join("v1.crt")).unwrap();
        let v2_cert_bytes = std::fs::read(dir.path().join("v2.crt")).unwrap();
        std::fs::copy(dir.path().join("v1.crt"), &active_cert).unwrap();
        std::fs::copy(dir.path().join("v1.key"), &active_key).unwrap();

        let reloader = ReloadableTlsAcceptor::new(
            DimseTlsConfig {
                cert_path: active_cert.clone(),
                key_path: active_key.clone(),
                client_ca_path: None,
            },
            Vec::new(),
        )
        .unwrap()
        .with_check_interval(Duration::ZERO);

        let a1 = reloader.current();
        assert!(std::sync::Arc::ptr_eq(a1.config(), reloader.current().config()));

        // Replace cert/key with v2 (ensure mtime or size differs) and verify reload swaps acceptor.
        std::thread::sleep(Duration::from_millis(20));
        assert_ne!(v1_cert_bytes, v2_cert_bytes);
        std::fs::copy(dir.path().join("v2.crt"), &active_cert).unwrap();
        std::fs::copy(dir.path().join("v2.key"), &active_key).unwrap();

        let a2 = reloader.current();
        assert!(
            !std::sync::Arc::ptr_eq(a1.config(), a2.config()),
            "expected acceptor config Arc to swap after cert/key rotation"
        );

        // Corrupt cert file on disk -> reload must retain last valid acceptor (a2).
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&active_cert, "not-a-valid-pem").unwrap();
        let a3 = reloader.current();
        assert!(
            std::sync::Arc::ptr_eq(a2.config(), a3.config()),
            "expected previous valid acceptor to be retained on corrupt PEM"
        );
    }

    #[test]
    fn dimse_n_command_round_trip_encodes_requested_sop_action_and_event_tags_in_order() {
        let commands = vec![
            DimseCommand {
                affected_sop_class_uid: String::new(),
                requested_sop_class_uid: Some(STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string()),
                command_field: CMD_N_ACTION_RQ,
                message_id: Some(7),
                data_set_type: DIMSE_DATASET_PRESENT,
                requested_sop_instance_uid: Some(
                    STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
                ),
                action_type_id: Some(STGCMT_ACTION_REQUEST),
                ..DimseCommand::default()
            },
            DimseCommand {
                affected_sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
                command_field: CMD_N_ACTION_RSP,
                message_id_being_responded_to: Some(7),
                data_set_type: DIMSE_NO_DATASET,
                status: Some(DIMSE_STATUS_SUCCESS),
                affected_sop_instance_uid: Some(
                    STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
                ),
                action_type_id: Some(STGCMT_ACTION_REQUEST),
                ..DimseCommand::default()
            },
            DimseCommand {
                affected_sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
                command_field: CMD_N_EVENT_REPORT_RQ,
                message_id: Some(8),
                data_set_type: DIMSE_DATASET_PRESENT,
                affected_sop_instance_uid: Some(
                    STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
                ),
                event_type_id: Some(STGCMT_EVENT_FAILURES),
                ..DimseCommand::default()
            },
            DimseCommand {
                affected_sop_class_uid: STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID.to_string(),
                command_field: CMD_N_EVENT_REPORT_RSP,
                message_id_being_responded_to: Some(8),
                data_set_type: DIMSE_NO_DATASET,
                status: Some(DIMSE_STATUS_SUCCESS),
                affected_sop_instance_uid: Some(
                    STORAGE_COMMITMENT_PUSH_MODEL_SOP_INSTANCE_UID.to_string(),
                ),
                event_type_id: Some(STGCMT_EVENT_FAILURES),
                ..DimseCommand::default()
            },
        ];

        for cmd in commands {
            let wire = encode_dimse_command(&cmd);
            // Verify Group 0000 tags are emitted in strictly ascending element number.
            let mut pos = 0usize;
            let mut prev_elem: Option<u16> = None;
            while pos + 8 <= wire.len() {
                let group = u16::from_le_bytes([wire[pos], wire[pos + 1]]);
                let elem = u16::from_le_bytes([wire[pos + 2], wire[pos + 3]]);
                let len = u32::from_le_bytes([
                    wire[pos + 4],
                    wire[pos + 5],
                    wire[pos + 6],
                    wire[pos + 7],
                ]) as usize;
                assert_eq!(group, 0x0000);
                if let Some(prev) = prev_elem {
                    assert!(
                        elem > prev,
                        "expected ascending Group 0000 tags, got 0x{elem:04X} after 0x{prev:04X}"
                    );
                }
                prev_elem = Some(elem);
                pos += 8 + len;
            }
            assert_eq!(pos, wire.len());
            assert_eq!(parse_dimse_command(&wire).unwrap(), cmd);
        }
    }

    #[test]
    fn storage_commitment_datasets_round_trip_with_committed_and_failed_sequences() {
        let tx_uid = "2.25.12345678901234567890";
        let refs = vec![
            StorageCommitmentSopRef {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.4.1".to_string(),
            },
            StorageCommitmentSopRef {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.4".to_string(),
                sop_instance_uid: "1.2.3.4.2".to_string(),
            },
        ];
        let result = StorageCommitmentResult {
            transaction_uid: tx_uid.to_string(),
            event_type_id: STGCMT_EVENT_FAILURES,
            committed: vec![refs[0].clone()],
            failed: vec![
                StorageCommitmentFailedSop {
                    sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                    sop_instance_uid: "1.2.3.4.99".to_string(),
                    failure_reason: STGCMT_FAILURE_NO_SUCH_OBJECT,
                },
                StorageCommitmentFailedSop {
                    sop_class_uid: "1.2.840.10008.5.1.4.1.1.4".to_string(),
                    sop_instance_uid: "1.2.3.4.2".to_string(),
                    failure_reason: STGCMT_FAILURE_CLASS_INSTANCE_CONFLICT,
                },
            ],
        };

        for ts_uid in ["1.2.840.10008.1.2.1", "1.2.840.10008.1.2"] {
            let action_ds = build_storage_commitment_action_dataset(tx_uid, &refs);
            let action_wire = encode_dimse_object_bytes(
                action_ds,
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
                ts_uid,
            )
            .expect("encode action dataset");
            let decoded_action = decode_dimse_object_bytes(
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
                ts_uid,
                &action_wire,
            )
            .expect("decode action dataset");
            let (got_tx, got_refs) =
                parse_storage_commitment_action_dataset(&decoded_action).expect("parse action");
            assert_eq!(got_tx, tx_uid);
            assert_eq!(got_refs, refs);

            let ev_ds = build_storage_commitment_event_dataset(&result);
            let ev_wire = encode_dimse_object_bytes(
                ev_ds,
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
                ts_uid,
            )
            .expect("encode event dataset");
            let decoded_ev = decode_dimse_object_bytes(
                STORAGE_COMMITMENT_PUSH_MODEL_SOP_CLASS_UID,
                ts_uid,
                &ev_wire,
            )
            .expect("decode event dataset");
            let got_res =
                parse_storage_commitment_event_dataset(&decoded_ev, STGCMT_EVENT_FAILURES)
                    .expect("parse event");
            assert_eq!(got_res, result);
        }
    }

    #[test]
    fn dimse_n_create_and_n_set_commands_round_trip() {
        let cmds = vec![
            DimseCommand {
                affected_sop_class_uid: MPPS_SOP_CLASS_UID.to_string(),
                command_field: CMD_N_CREATE_RQ,
                message_id: Some(1),
                data_set_type: DIMSE_DATASET_PRESENT,
                affected_sop_instance_uid: Some("2.25.12345".to_string()),
                ..DimseCommand::default()
            },
            DimseCommand {
                affected_sop_class_uid: MPPS_SOP_CLASS_UID.to_string(),
                command_field: CMD_N_CREATE_RSP,
                message_id_being_responded_to: Some(1),
                data_set_type: DIMSE_NO_DATASET,
                status: Some(DIMSE_STATUS_SUCCESS),
                affected_sop_instance_uid: Some("2.25.12345".to_string()),
                ..DimseCommand::default()
            },
            DimseCommand {
                affected_sop_class_uid: String::new(),
                requested_sop_class_uid: Some(MPPS_SOP_CLASS_UID.to_string()),
                command_field: CMD_N_SET_RQ,
                message_id: Some(2),
                data_set_type: DIMSE_DATASET_PRESENT,
                requested_sop_instance_uid: Some("2.25.12345".to_string()),
                ..DimseCommand::default()
            },
            DimseCommand {
                affected_sop_class_uid: MPPS_SOP_CLASS_UID.to_string(),
                command_field: CMD_N_SET_RSP,
                message_id_being_responded_to: Some(2),
                data_set_type: DIMSE_NO_DATASET,
                status: Some(DIMSE_STATUS_SUCCESS),
                affected_sop_instance_uid: Some("2.25.12345".to_string()),
                ..DimseCommand::default()
            },
        ];
        for cmd in cmds {
            let wire = encode_dimse_command(&cmd);
            assert_eq!(parse_dimse_command(&wire).unwrap(), cmd);
        }
        assert!(is_supported_abstract_syntax(MODALITY_WORKLIST_FIND_UID));
        assert!(is_supported_abstract_syntax(MPPS_SOP_CLASS_UID));
        assert!(dicom_wildcard_match("CT_*", "CT_SCANNER_1", true));
        assert!(dicom_date_range_match("20261201-20261231", "20261230"));
        assert!(!dicom_date_range_match("20261201-20261215", "20261230"));
    }
}
