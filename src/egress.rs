use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::RwLock;

use dicom_core::dictionary::DataDictionary;
use dicom_core::header::Header;
use dicom_core::value::PixelFragmentSequence;
use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, StandardDataDictionary};
use dicom_object::{from_reader, FileMetaTableBuilder};
use dicom_pixeldata::PixelDecoder;
use serde::{Deserialize, Serialize};

use crate::codecs::encode_rle_lossless_frame;
use crate::deid::parse_dicom_tag_hex;
use crate::dimse::{validate_ae_title, IMPL_CLASS_UID, IMPL_VERSION_NAME};
use crate::part10::Part10TransferSyntax;
use crate::peers::GatewayPeerError;

pub const MAX_PEER_EGRESS_POLICIES: usize = 128;
pub const MAX_POLICY_TAG_RULES: usize = 64;

/// Per-peer outbound egress transformation policy applied before STOW-RS or DIMSE C-STORE delivery.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerEgressPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_transfer_syntax: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tag_overrides: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub strip_tags: BTreeSet<String>,
    #[serde(default)]
    pub strip_private_tags: bool,
}

impl PeerEgressPolicy {
    pub fn is_empty(&self) -> bool {
        self.target_transfer_syntax
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
            && self.tag_overrides.is_empty()
            && self.strip_tags.is_empty()
            && !self.strip_private_tags
    }
}

fn format_tag_hex(tag: Tag) -> String {
    format!("{:04X}{:04X}", tag.0, tag.1)
}

fn is_protected_tag(tag: Tag) -> bool {
    tag.0 == 0x0002
        || tag == tags::PIXEL_DATA
        || tag == tags::SOP_CLASS_UID
        || tag == tags::SOP_INSTANCE_UID
        || tag == tags::STUDY_INSTANCE_UID
        || tag == tags::SERIES_INSTANCE_UID
}

/// Validates and normalizes a [`PeerEgressPolicy`].
pub fn validate_and_normalize_policy(policy: &PeerEgressPolicy) -> Result<PeerEgressPolicy, String> {
    let target_transfer_syntax = match policy
        .target_transfer_syntax
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(ts) => {
            let parsed = Part10TransferSyntax::from_uid(ts).ok_or_else(|| {
                format!(
                    "unsupported target_transfer_syntax {ts:?}; supported UIDs are Explicit VR LE (1.2.840.10008.1.2.1), Implicit VR LE (1.2.840.10008.1.2), Deflated Explicit VR LE (1.2.840.10008.1.2.1.99), and RLE Lossless (1.2.840.10008.1.2.5)"
                )
            })?;
            Some(parsed.uid().to_string())
        }
        None => None,
    };

    if policy.tag_overrides.len() > MAX_POLICY_TAG_RULES {
        return Err(format!(
            "tag_overrides exceeds maximum of {MAX_POLICY_TAG_RULES} rules"
        ));
    }
    if policy.strip_tags.len() > MAX_POLICY_TAG_RULES {
        return Err(format!(
            "strip_tags exceeds maximum of {MAX_POLICY_TAG_RULES} rules"
        ));
    }

    let mut tag_overrides = BTreeMap::new();
    for (raw_tag, val) in &policy.tag_overrides {
        let tag = parse_dicom_tag_hex(raw_tag)?;
        if is_protected_tag(tag) {
            return Err(format!(
                "tag {} is protected and cannot be overridden",
                format_tag_hex(tag)
            ));
        }
        tag_overrides.insert(format_tag_hex(tag), val.clone());
    }

    let mut strip_tags = BTreeSet::new();
    for raw_tag in &policy.strip_tags {
        let tag = parse_dicom_tag_hex(raw_tag)?;
        if is_protected_tag(tag) {
            return Err(format!(
                "tag {} is protected and cannot be stripped",
                format_tag_hex(tag)
            ));
        }
        strip_tags.insert(format_tag_hex(tag));
    }

    Ok(PeerEgressPolicy {
        target_transfer_syntax,
        tag_overrides,
        strip_tags,
        strip_private_tags: policy.strip_private_tags,
    })
}

/// Durable registry of per-peer outbound egress policies persisted to `<data_dir>/peer_policies.json`.
#[derive(Debug)]
pub struct PeerEgressPolicyRegistry {
    policies: RwLock<BTreeMap<String, PeerEgressPolicy>>,
    persist_path: Option<PathBuf>,
}

impl PeerEgressPolicyRegistry {
    pub fn new(persist_path: Option<PathBuf>) -> Result<Self, GatewayPeerError> {
        let mut initial = BTreeMap::new();
        if let Some(path) = persist_path.as_deref() {
            if path.exists() {
                let raw = std::fs::read_to_string(path).map_err(|e| {
                    GatewayPeerError::Invalid(format!(
                        "failed reading persisted peer egress policies {}: {e}",
                        path.display()
                    ))
                })?;
                if !raw.trim().is_empty() {
                    let loaded: BTreeMap<String, PeerEgressPolicy> = serde_json::from_str(&raw)
                        .map_err(|e| {
                            GatewayPeerError::Invalid(format!(
                                "invalid JSON in peer egress policies {}: {e}",
                                path.display()
                            ))
                        })?;
                    for (ae, policy) in loaded {
                        let clean_ae = validate_ae_title(&ae).map_err(|e| {
                            GatewayPeerError::Invalid(format!(
                                "invalid persisted policy AE title {ae:?}: {e}"
                            ))
                        })?;
                        let normalized =
                            validate_and_normalize_policy(&policy).map_err(GatewayPeerError::Invalid)?;
                        initial.insert(clean_ae, normalized);
                    }
                }
            }
        }
        Ok(Self {
            policies: RwLock::new(initial),
            persist_path,
        })
    }

    pub fn get(&self, ae_title: &str) -> Option<PeerEgressPolicy> {
        let key = ae_title.trim();
        self.policies
            .read()
            .ok()
            .and_then(|map| map.get(key).cloned())
    }

    pub fn list_all(&self) -> BTreeMap<String, PeerEgressPolicy> {
        self.policies
            .read()
            .map(|map| map.clone())
            .unwrap_or_default()
    }

    pub fn upsert(
        &self,
        ae_title: &str,
        policy: PeerEgressPolicy,
    ) -> Result<(String, PeerEgressPolicy), GatewayPeerError> {
        let clean_ae = validate_ae_title(ae_title)
            .map_err(|e| GatewayPeerError::Invalid(format!("invalid AE title: {e}")))?;
        let normalized =
            validate_and_normalize_policy(&policy).map_err(GatewayPeerError::Invalid)?;

        let mut map = self
            .policies
            .write()
            .map_err(|_| GatewayPeerError::Invalid("peer policy registry lock poisoned".to_string()))?;
        if !map.contains_key(&clean_ae) && map.len() >= MAX_PEER_EGRESS_POLICIES {
            return Err(GatewayPeerError::Invalid(format!(
                "maximum number of peer egress policies ({MAX_PEER_EGRESS_POLICIES}) reached"
            )));
        }
        let mut next = map.clone();
        next.insert(clean_ae.clone(), normalized.clone());
        self.persist_locked(&next)?;
        *map = next;
        Ok((clean_ae, normalized))
    }

    pub fn remove(&self, ae_title: &str) -> Result<String, GatewayPeerError> {
        let clean_ae = ae_title.trim();
        let mut map = self
            .policies
            .write()
            .map_err(|_| GatewayPeerError::Invalid("peer policy registry lock poisoned".to_string()))?;
        if !map.contains_key(clean_ae) {
            return Err(GatewayPeerError::NotFound(format!(
                "no egress policy configured for peer AE: {clean_ae}"
            )));
        }
        let mut next = map.clone();
        next.remove(clean_ae);
        self.persist_locked(&next)?;
        *map = next;
        Ok(clean_ae.to_string())
    }

    fn persist_locked(&self, map: &BTreeMap<String, PeerEgressPolicy>) -> Result<(), GatewayPeerError> {
        let Some(path) = self.persist_path.as_deref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    GatewayPeerError::Invalid(format!(
                        "failed creating peer policies directory {}: {e}",
                        parent.display()
                    ))
                })?;
            }
        }
        let tmp_path = path.with_extension("json.tmp");
        let serialized = serde_json::to_vec_pretty(map).map_err(|e| {
            GatewayPeerError::Invalid(format!("failed serializing peer egress policies: {e}"))
        })?;
        std::fs::write(&tmp_path, serialized).map_err(|e| {
            GatewayPeerError::Invalid(format!(
                "failed writing temporary peer policies file {}: {e}",
                tmp_path.display()
            ))
        })?;
        std::fs::rename(&tmp_path, path).map_err(|e| {
            GatewayPeerError::Invalid(format!(
                "failed replacing peer policies file {}: {e}",
                path.display()
            ))
        })?;
        Ok(())
    }
}

fn opt_uid(obj: &dicom_object::InMemDicomObject, tag: Tag) -> Option<String> {
    obj.element_opt(tag)
        .ok()
        .flatten()
        .and_then(|e| e.to_str().ok())
        .map(|s| s.trim().trim_end_matches('\0').to_string())
        .filter(|s| !s.is_empty())
}

/// Applies tag coercion, stripping, and optional transfer-syntax transcoding to a DICOM Part-10 buffer.
pub fn apply_egress_policy_to_part10(
    part10_bytes: &[u8],
    policy: &PeerEgressPolicy,
) -> Result<Vec<u8>, String> {
    if policy.is_empty() {
        return Ok(part10_bytes.to_vec());
    }

    let mut file_obj = from_reader(Cursor::new(part10_bytes))
        .map_err(|e| format!("failed reading DICOM Part-10 object for egress policy: {e}"))?;

    if policy.strip_private_tags {
        file_obj.retain(|elem| elem.tag().0 % 2 == 0);
    }

    for raw_tag in &policy.strip_tags {
        let tag = parse_dicom_tag_hex(raw_tag)?;
        if is_protected_tag(tag) {
            return Err(format!("refusing to strip protected tag {}", format_tag_hex(tag)));
        }
        file_obj.remove_element(tag);
    }

    for (raw_tag, value) in &policy.tag_overrides {
        let tag = parse_dicom_tag_hex(raw_tag)?;
        if is_protected_tag(tag) {
            return Err(format!(
                "refusing to override protected tag {}",
                format_tag_hex(tag)
            ));
        }
        let vr = file_obj
            .element_opt(tag)
            .ok()
            .flatten()
            .map(|e| e.vr())
            .or_else(|| StandardDataDictionary.by_tag(tag).and_then(|entry| entry.vr.exact()))
            .unwrap_or(VR::LO);
        file_obj.put_element(DataElement::new(tag, vr, PrimitiveValue::from(value.as_str())));
    }

    let current_ts = file_obj.meta().transfer_syntax().trim().to_string();
    let target_syntax = policy
        .target_transfer_syntax
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|ts| {
            Part10TransferSyntax::from_uid(ts)
                .ok_or_else(|| format!("unsupported target_transfer_syntax {ts:?}"))
        })
        .transpose()?;

    if let Some(syntax) = target_syntax.filter(|s| s.uid() != current_ts) {
        let has_pixel_data = file_obj
            .element_opt(tags::PIXEL_DATA)
            .ok()
            .flatten()
            .is_some();

        let sop_class = {
            let meta_val = file_obj.meta().media_storage_sop_class_uid.trim();
            if !meta_val.is_empty() {
                meta_val.to_string()
            } else {
                opt_uid(&file_obj, tags::SOP_CLASS_UID)
                    .ok_or_else(|| "missing SOPClassUID for egress transcoding".to_string())?
            }
        };
        let sop_inst = {
            let meta_val = file_obj.meta().media_storage_sop_instance_uid.trim();
            if !meta_val.is_empty() {
                meta_val.to_string()
            } else {
                opt_uid(&file_obj, tags::SOP_INSTANCE_UID)
                    .ok_or_else(|| "missing SOPInstanceUID for egress transcoding".to_string())?
            }
        };

        let decoded_opt = if has_pixel_data {
            let decoded = file_obj
                .decode_pixel_data()
                .map_err(|e| format!("failed decoding pixel data for egress transcoding: {e}"))?;
            let n_frames = decoded.number_of_frames().max(1);
            let mut frames = Vec::with_capacity(n_frames as usize);
            for idx in 0..n_frames {
                frames.push(
                    decoded
                        .frame_data(idx)
                        .map_err(|e| format!("failed extracting frame {idx}: {e}"))?
                        .to_vec(),
                );
            }
            let photometric = decoded.photometric_interpretation().as_str().to_string();
            Some((
                decoded.rows() as usize,
                decoded.columns() as usize,
                decoded.samples_per_pixel() as usize,
                decoded.bits_allocated() as usize,
                photometric,
                frames,
            ))
        } else {
            None
        };

        let mut inner = file_obj.into_inner();
        inner.retain(|elem| elem.tag().0 != 0x0002);

        if let Some((rows, cols, spp, bits, photometric, frames)) = decoded_opt {
            if !photometric.is_empty() {
                inner.put_element(DataElement::new(
                    tags::PHOTOMETRIC_INTERPRETATION,
                    VR::CS,
                    PrimitiveValue::from(photometric.as_str()),
                ));
            }
            if spp > 1 {
                inner.put_element(DataElement::new(
                    tags::PLANAR_CONFIGURATION,
                    VR::US,
                    PrimitiveValue::from(0u16),
                ));
            }
            inner.remove_element(tags::PIXEL_DATA);
            match syntax {
                Part10TransferSyntax::RleLossless => {
                    let mut fragments = Vec::with_capacity(frames.len());
                    for frame in &frames {
                        let mut encoded = encode_rle_lossless_frame(frame, rows, cols, spp, bits)?;
                        if encoded.len() % 2 == 1 {
                            encoded.push(0x00);
                        }
                        fragments.push(encoded);
                    }
                    let mut offset_table = Vec::new();
                    if fragments.len() > 1 {
                        offset_table.reserve(fragments.len());
                        let mut offset: u32 = 0;
                        for frag in &fragments {
                            offset_table.push(offset);
                            let item_bytes = u32::try_from(frag.len().saturating_add(8))
                                .map_err(|_| "RLE fragment exceeds u32 offset table".to_string())?;
                            offset = offset
                                .checked_add(item_bytes)
                                .ok_or_else(|| "RLE offset table overflow".to_string())?;
                        }
                    }
                    inner.put_element(DataElement::new_with_len(
                        tags::PIXEL_DATA,
                        VR::OB,
                        Length::UNDEFINED,
                        PixelFragmentSequence::new(offset_table, fragments),
                    ));
                }
                Part10TransferSyntax::ExplicitVrLittleEndian
                | Part10TransferSyntax::ImplicitVrLittleEndian
                | Part10TransferSyntax::DeflatedExplicitVrLittleEndian => {
                    let total_bytes: usize = frames.iter().map(Vec::len).sum();
                    let mut raw_pixels = Vec::with_capacity(total_bytes + 1);
                    for frame in &frames {
                        raw_pixels.extend_from_slice(frame);
                    }
                    if raw_pixels.len() % 2 == 1 {
                        raw_pixels.push(0x00);
                    }
                    if bits > 8 {
                        let word_count = raw_pixels.len() / 2;
                        let mut words = Vec::with_capacity(word_count);
                        for i in 0..word_count {
                            words.push(u16::from_le_bytes([
                                raw_pixels[2 * i],
                                raw_pixels[2 * i + 1],
                            ]));
                        }
                        inner.put_element(DataElement::new(
                            tags::PIXEL_DATA,
                            VR::OW,
                            PrimitiveValue::U16(words.into()),
                        ));
                    } else {
                        inner.put_element(DataElement::new(
                            tags::PIXEL_DATA,
                            VR::OB,
                            PrimitiveValue::U8(raw_pixels.into()),
                        ));
                    }
                }
            }
        }

        let transcoded = inner
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(syntax.uid())
                    .media_storage_sop_class_uid(&sop_class)
                    .media_storage_sop_instance_uid(&sop_inst)
                    .implementation_class_uid(IMPL_CLASS_UID)
                    .implementation_version_name(IMPL_VERSION_NAME),
            )
            .map_err(|e| format!("failed attaching transcoded file meta table: {e}"))?;
        let mut out = Vec::new();
        transcoded
            .write_all(&mut out)
            .map_err(|e| format!("failed encoding transcoded Part-10 object: {e}"))?;
        return Ok(out);
    }

    let mut out = Vec::new();
    file_obj
        .write_all(&mut out)
        .map_err(|e| format!("failed encoding coerced Part-10 object: {e}"))?;
    Ok(out)
}

/// Applies a [`PeerEgressPolicy`] to every Part-10 object in a batch.
pub fn apply_egress_policy_batch(
    files: Vec<Vec<u8>>,
    policy: &PeerEgressPolicy,
) -> Result<Vec<Vec<u8>>, String> {
    if policy.is_empty() {
        return Ok(files);
    }
    let mut out = Vec::with_capacity(files.len());
    for file in files {
        out.push(apply_egress_policy_to_part10(&file, policy)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_object::InMemDicomObject;

    fn make_sample_ct_part10() -> Vec<u8> {
        let mut obj = InMemDicomObject::new_empty();
        obj.put_element(DataElement::new(
            tags::SOP_CLASS_UID,
            VR::UI,
            PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.2"),
        ));
        obj.put_element(DataElement::new(
            tags::SOP_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from("1.2.3.4.100.1"),
        ));
        obj.put_element(DataElement::new(
            tags::STUDY_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from("1.2.3.4.100"),
        ));
        obj.put_element(DataElement::new(
            tags::SERIES_INSTANCE_UID,
            VR::UI,
            PrimitiveValue::from("1.2.3.4.100.10"),
        ));
        obj.put_element(DataElement::new(
            tags::MODALITY,
            VR::CS,
            PrimitiveValue::from("CT"),
        ));
        obj.put_element(DataElement::new(
            tags::STATION_NAME,
            VR::SH,
            PrimitiveValue::from("CT_SCANNER_01"),
        ));
        obj.put_element(DataElement::new(
            tags::INSTITUTION_NAME,
            VR::LO,
            PrimitiveValue::from("ORIGINAL HOSPITAL"),
        ));
        // Private creator + private data element.
        obj.put_element(DataElement::new(
            Tag(0x0011, 0x0010),
            VR::LO,
            PrimitiveValue::from("EXAMPLE_VENDOR"),
        ));
        obj.put_element(DataElement::new(
            Tag(0x0011, 0x1001),
            VR::LO,
            PrimitiveValue::from("VENDOR_SECRET"),
        ));
        obj.put_element(DataElement::new(
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(1u16),
        ));
        obj.put_element(DataElement::new(
            tags::PHOTOMETRIC_INTERPRETATION,
            VR::CS,
            PrimitiveValue::from("MONOCHROME2"),
        ));
        obj.put_element(DataElement::new(
            tags::ROWS,
            VR::US,
            PrimitiveValue::from(4u16),
        ));
        obj.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(4u16),
        ));
        obj.put_element(DataElement::new(
            tags::BITS_ALLOCATED,
            VR::US,
            PrimitiveValue::from(16u16),
        ));
        obj.put_element(DataElement::new(
            tags::BITS_STORED,
            VR::US,
            PrimitiveValue::from(16u16),
        ));
        obj.put_element(DataElement::new(
            tags::HIGH_BIT,
            VR::US,
            PrimitiveValue::from(15u16),
        ));
        obj.put_element(DataElement::new(
            tags::PIXEL_REPRESENTATION,
            VR::US,
            PrimitiveValue::from(0u16),
        ));
        let pixels: Vec<u16> = (0..16u16).map(|v| v * 100).collect();
        obj.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U16(pixels.into()),
        ));

        let file_obj = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax("1.2.840.10008.1.2.1")
                    .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.2")
                    .media_storage_sop_instance_uid("1.2.3.4.100.1")
                    .implementation_class_uid(IMPL_CLASS_UID)
                    .implementation_version_name(IMPL_VERSION_NAME),
            )
            .unwrap();
        let mut out = Vec::new();
        file_obj.write_all(&mut out).unwrap();
        out
    }

    #[test]
    fn validates_policy_and_rejects_protected_tags_and_bad_ts() {
        let bad_ts = PeerEgressPolicy {
            target_transfer_syntax: Some("1.2.3.4.999".to_string()),
            ..PeerEgressPolicy::default()
        };
        assert!(validate_and_normalize_policy(&bad_ts).is_err());

        for protected in ["00020010", "7FE00010", "00080016", "00080018", "0020000D", "0020000E"] {
            let mut overrides = BTreeMap::new();
            overrides.insert(protected.to_string(), "X".to_string());
            let p_ov = PeerEgressPolicy {
                tag_overrides: overrides,
                ..PeerEgressPolicy::default()
            };
            assert!(validate_and_normalize_policy(&p_ov).is_err(), "override {protected}");

            let mut strip = BTreeSet::new();
            strip.insert(protected.to_string());
            let p_st = PeerEgressPolicy {
                strip_tags: strip,
                ..PeerEgressPolicy::default()
            };
            assert!(validate_and_normalize_policy(&p_st).is_err(), "strip {protected}");
        }
    }

    #[test]
    fn registry_persists_and_reloads_policies() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("peer_policies.json");

        let reg = PeerEgressPolicyRegistry::new(Some(path.clone())).unwrap();
        let mut overrides = BTreeMap::new();
        overrides.insert("(0008,0080)".to_string(), "TARGET HOSPITAL".to_string());
        let (_, saved) = reg
            .upsert(
                "LEGACY_PACS",
                PeerEgressPolicy {
                    target_transfer_syntax: Some("1.2.840.10008.1.2".to_string()),
                    tag_overrides: overrides,
                    strip_tags: BTreeSet::from(["(0008,1010)".to_string()]),
                    strip_private_tags: true,
                },
            )
            .unwrap();
        assert!(saved.tag_overrides.contains_key("00080080"));
        assert!(saved.strip_tags.contains("00081010"));

        let reloaded = PeerEgressPolicyRegistry::new(Some(path)).unwrap();
        assert_eq!(reloaded.get("LEGACY_PACS").as_ref(), Some(&saved));
        assert_eq!(reloaded.remove("LEGACY_PACS").unwrap(), "LEGACY_PACS");
        assert!(reloaded.get("LEGACY_PACS").is_none());
    }

    #[test]
    fn coerces_tags_strips_private_and_transcodes_implicit_and_rle() {
        let input = make_sample_ct_part10();

        for target_ts in ["1.2.840.10008.1.2", "1.2.840.10008.1.2.5"] {
            let policy = PeerEgressPolicy {
                target_transfer_syntax: Some(target_ts.to_string()),
                tag_overrides: BTreeMap::from([("00080080".to_string(), "COERCED HOSPITAL".to_string())]),
                strip_tags: BTreeSet::from(["00081010".to_string()]),
                strip_private_tags: true,
            };
            let out = apply_egress_policy_to_part10(&input, &policy).unwrap();
            let parsed = from_reader(Cursor::new(&out)).unwrap();

            assert_eq!(parsed.meta().transfer_syntax().trim(), target_ts);
            assert_eq!(
                parsed.element(tags::INSTITUTION_NAME).unwrap().to_str().unwrap().trim(),
                "COERCED HOSPITAL"
            );
            assert!(parsed.element_opt(tags::STATION_NAME).unwrap().is_none());
            assert!(parsed.iter().all(|e| e.tag().0 % 2 == 0));

            let decoded = parsed.decode_pixel_data().unwrap();
            assert_eq!(decoded.rows(), 4);
            assert_eq!(decoded.columns(), 4);
            let frame = decoded.frame_data(0).unwrap();
            assert_eq!(frame.len(), 32);
            assert_eq!(u16::from_le_bytes([frame[2], frame[3]]), 100);
        }
    }
}
