use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use dicom_core::header::Header;
use dicom_core::{DataElement, DicomValue, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::tags;
use dicom_object::{DefaultDicomObject, InMemDicomObject};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const DEFAULT_DEID_SALT: &str = "tomo-default-salt";
const DEFAULT_UID_ROOT: &str = "2.25";
const MIN_SHIFT_YEAR: i32 = 1900;
const MAX_SHIFT_YEAR: i32 = 2100;

/// Built-in default vendor/research safe private creator prefixes retained under `RetainSafePrivate`.
const DEFAULT_SAFE_PRIVATE_CREATORS: &[&str] = &[
    "SIEMENS CSA",
    "GEMS_ACQU_01",
    "GEMS_PARM_01",
    "PHILIPS IMAGING DD",
    "TOMO_RESEARCH",
    "TOMO SAFE",
];

/// Supported DICOM PS3.15 de-identification profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeidProfile {
    #[default]
    Basic,
    RetainLongitudinalDates,
    RetainSafePrivate,
    ResearchCustom,
}

impl DeidProfile {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "basic" => Ok(Self::Basic),
            "retain_longitudinal_dates" | "longitudinal" => Ok(Self::RetainLongitudinalDates),
            "retain_safe_private" | "safe_private" => Ok(Self::RetainSafePrivate),
            "research_custom" | "custom" => Ok(Self::ResearchCustom),
            other => Err(format!(
                "unsupported de-identification profile {other:?}; expected basic, retain_longitudinal_dates, retain_safe_private, or research_custom"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::RetainLongitudinalDates => "retain_longitudinal_dates",
            Self::RetainSafePrivate => "retain_safe_private",
            Self::ResearchCustom => "research_custom",
        }
    }

    pub fn method_label(self) -> &'static str {
        match self {
            Self::Basic => "DICOM PS3.15 Basic Profile (Tomo)",
            Self::RetainLongitudinalDates => {
                "DICOM PS3.15 Retain Longitudinal Temporal Offsets (Tomo)"
            }
            Self::RetainSafePrivate => "DICOM PS3.15 Retain Safe Private Option (Tomo)",
            Self::ResearchCustom => "DICOM PS3.15 Research Custom Policy (Tomo)",
        }
    }

    pub fn default_date_strategy(self, keep_study_date_year: bool) -> DeidDateStrategy {
        match self {
            Self::RetainLongitudinalDates => DeidDateStrategy::ShiftLongitudinal,
            Self::Basic | Self::RetainSafePrivate | Self::ResearchCustom => {
                if keep_study_date_year {
                    DeidDateStrategy::GeneralizeYear
                } else {
                    DeidDateStrategy::Strip
                }
            }
        }
    }
}

/// Strategy applied to DICOM date attributes (`StudyDate`, `SeriesDate`, `AcquisitionDate`, `ContentDate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeidDateStrategy {
    #[default]
    GeneralizeYear,
    Strip,
    ShiftLongitudinal,
    Retain,
}

impl DeidDateStrategy {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "generalize_year" | "generalize" | "year" => Ok(Self::GeneralizeYear),
            "strip" | "remove" => Ok(Self::Strip),
            "shift_longitudinal" | "shift" | "longitudinal" => Ok(Self::ShiftLongitudinal),
            "retain" | "keep" => Ok(Self::Retain),
            other => Err(format!(
                "unsupported deid date strategy {other:?}; expected generalize_year, strip, shift_longitudinal, or retain"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::GeneralizeYear => "generalize_year",
            Self::Strip => "strip",
            Self::ShiftLongitudinal => "shift_longitudinal",
            Self::Retain => "retain",
        }
    }
}

/// JSON policy file schema loaded via `--deid-policy` / `DEID_POLICY`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeidPolicyFile {
    #[serde(default)]
    pub profile: Option<DeidProfile>,
    #[serde(default)]
    pub date_strategy: Option<DeidDateStrategy>,
    #[serde(default)]
    pub keep_study_date_year: Option<bool>,
    #[serde(default)]
    pub keep_tags: Vec<String>,
    #[serde(default)]
    pub remove_tags: Vec<String>,
    #[serde(default)]
    pub retain_safe_private_creators: Vec<String>,
}

impl DeidPolicyFile {
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        serde_json::from_str::<Self>(raw).map_err(|e| format!("invalid deid policy JSON: {e}"))
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed reading deid policy file {}: {e}", path.display()))?;
        Self::from_json_str(&raw)
    }

    pub fn apply_to_config(self, cfg: &mut DeidConfig) -> Result<(), String> {
        if let Some(p) = self.profile {
            cfg.profile = p;
        }
        if let Some(keep_yr) = self.keep_study_date_year {
            cfg.keep_study_date_year = keep_yr;
        }
        cfg.date_strategy = self
            .date_strategy
            .unwrap_or_else(|| cfg.profile.default_date_strategy(cfg.keep_study_date_year));
        for raw_tag in &self.keep_tags {
            let tag = parse_dicom_tag_hex(raw_tag)?;
            if !cfg.keep_tags.contains(&tag) {
                cfg.keep_tags.push(tag);
            }
        }
        for raw_tag in &self.remove_tags {
            let tag = parse_dicom_tag_hex(raw_tag)?;
            if !cfg.remove_tags.contains(&tag) {
                cfg.remove_tags.push(tag);
            }
        }
        for creator in self.retain_safe_private_creators {
            let trimmed = creator.trim().to_string();
            if !trimmed.is_empty() && !cfg.retain_safe_private_creators.contains(&trimmed) {
                cfg.retain_safe_private_creators.push(trimmed);
            }
        }
        Ok(())
    }
}

/// Parses `"00100040"`, `"(0010,0040)"`, or `"0010,0040"` into a `dicom_core::Tag`.
pub fn parse_dicom_tag_hex(raw: &str) -> Result<Tag, String> {
    let cleaned: String = raw
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .chars()
        .filter(|c| !matches!(c, ',' | ' ' | '_'))
        .collect();
    if cleaned.len() != 8 || !cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid DICOM tag {raw:?}; expected 8 hex chars such as 00100040 or (0010,0040)"
        ));
    }
    let group = u16::from_str_radix(&cleaned[..4], 16)
        .map_err(|e| format!("invalid tag group in {raw:?}: {e}"))?;
    let elem = u16::from_str_radix(&cleaned[4..8], 16)
        .map_err(|e| format!("invalid tag element in {raw:?}: {e}"))?;
    Ok(Tag(group, elem))
}

fn format_dicom_tag(tag: Tag) -> String {
    format!("{:04X}{:04X}", tag.0, tag.1)
}

/// PS3.15 Table E.1-1 Action `Z` tags: mandatory Type 2 attributes replaced with zero-length value.
const PHI_ZERO_LENGTH_TAGS: &[(Tag, VR)] = &[
    (Tag(0x0010, 0x0030), VR::DA), // PatientBirthDate
    (Tag(0x0010, 0x0040), VR::CS), // PatientSex
    (Tag(0x0008, 0x0030), VR::TM), // StudyTime
    (Tag(0x0008, 0x0090), VR::PN), // ReferringPhysicianName
    (Tag(0x0020, 0x0010), VR::SH), // StudyID
];

/// PS3.15 Basic Profile direct PHI & observer tags removed during de-identification.
const PHI_REMOVE_TAGS: &[Tag] = &[
    // Patient identifiers & demographics
    Tag(0x0010, 0x0032), // PatientBirthTime
    Tag(0x0010, 0x1010), // PatientAge
    Tag(0x0010, 0x1020), // PatientSize
    Tag(0x0010, 0x1030), // PatientWeight
    Tag(0x0010, 0x1040), // PatientAddress
    Tag(0x0010, 0x2154), // PatientTelephoneNumbers
    Tag(0x0010, 0x1000), // OtherPatientIDs
    Tag(0x0010, 0x1001), // OtherPatientNames
    Tag(0x0010, 0x1002), // OtherPatientIDsSequence
    Tag(0x0010, 0x0021), // IssuerOfPatientID
    Tag(0x0010, 0x2160), // EthnicGroup
    Tag(0x0010, 0x4000), // PatientComments
    // Institution, staff & device identifiers
    Tag(0x0008, 0x0080), // InstitutionName
    Tag(0x0008, 0x0081), // InstitutionAddress
    Tag(0x0008, 0x1040), // InstitutionalDepartmentName
    Tag(0x0008, 0x1010), // StationName
    Tag(0x0008, 0x0092), // ReferringPhysicianAddress
    Tag(0x0008, 0x0094), // ReferringPhysicianTelephoneNumbers
    Tag(0x0008, 0x1050), // PerformingPhysicianName
    Tag(0x0008, 0x1060), // NameOfPhysiciansReadingStudy
    Tag(0x0008, 0x1070), // OperatorsName
    Tag(0x0032, 0x1032), // RequestingPhysician
    Tag(0x0018, 0x1000), // DeviceSerialNumber
    // Exact times & study/acquisition timestamps
    Tag(0x0008, 0x0031), // SeriesTime
    Tag(0x0008, 0x0032), // AcquisitionTime
    Tag(0x0008, 0x0033), // ContentTime
    Tag(0x0008, 0x0012), // InstanceCreationDate
    Tag(0x0008, 0x0013), // InstanceCreationTime
    Tag(0x0008, 0x002A), // AcquisitionDateTime
    // SR observer / participant sequences
    Tag(0x0040, 0xA073), // VerifyingObserverSequence
    Tag(0x0040, 0xA078), // AuthorObserverSequence
    Tag(0x0040, 0xA07A), // ParticipantSequence
    Tag(0x0040, 0xA07C), // CustodialOrganizationSequence
];

const DATE_GENERALIZE_TAGS: &[Tag] = &[
    Tag(0x0008, 0x0021), // SeriesDate
    Tag(0x0008, 0x0022), // AcquisitionDate
    Tag(0x0008, 0x0023), // ContentDate
];

/// UID tags remapped deterministically so multi-series CT/SR/SEG references remain consistent.
/// Deliberately excludes SOPClassUID (0008,0016), ReferencedSOPClassUID (0008,1150),
/// and TransferSyntaxUID (0002,0010).
const UID_REMAP_TAGS: &[Tag] = &[
    Tag(0x0020, 0x000D), // StudyInstanceUID
    Tag(0x0020, 0x000E), // SeriesInstanceUID
    Tag(0x0008, 0x0018), // SOPInstanceUID
    Tag(0x0020, 0x0052), // FrameOfReferenceUID
    Tag(0x0008, 0x1155), // ReferencedSOPInstanceUID
    Tag(0x0020, 0x9164), // DimensionOrganizationUID
    Tag(0x0020, 0x9161), // ConcatenationUID
    Tag(0x0008, 0x3010), // IrradiationEventUID
    Tag(0x0020, 0x0200), // SynchronizationFrameOfReferenceUID
    Tag(0x0062, 0x0021), // TrackingUID
    Tag(0x0040, 0xA124), // UID (SR reference)
];

/// Converts proleptic Gregorian `(year, month, day)` to days since `1970-01-01` (Howard Hinnant algorithm).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Converts days since `1970-01-01` back to proleptic Gregorian `(year, month, day)`.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Shifts a valid DICOM `DA` (`YYYYMMDD`) date string by `delta_days` using exact calendar arithmetic.
pub fn shift_dicom_date(raw: &str, delta_days: i32) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 8 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y: i32 = trimmed[0..4].parse().ok()?;
    let m: u32 = trimmed[4..6].parse().ok()?;
    let d: u32 = trimmed[6..8].parse().ok()?;
    if !(MIN_SHIFT_YEAR..=MAX_SHIFT_YEAR).contains(&y)
        || !(1..=12).contains(&m)
        || !(1..=days_in_month(y, m)).contains(&d)
    {
        return None;
    }
    let shifted_days = days_from_civil(y, m, d) + i64::from(delta_days);
    let (ny, nm, nd) = civil_from_days(shifted_days);
    let clamped_y = ny.clamp(MIN_SHIFT_YEAR, MAX_SHIFT_YEAR);
    Some(format!("{clamped_y:04}{nm:02}{nd:02}"))
}

/// Configuration for deterministic DICOM PS3.15 de-identification on ingest, export, and preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeidConfig {
    pub enabled: bool,
    pub salt: String,
    pub uid_root: String,
    pub keep_study_date_year: bool,
    pub profile: DeidProfile,
    pub date_strategy: DeidDateStrategy,
    pub keep_tags: Vec<Tag>,
    pub remove_tags: Vec<Tag>,
    pub retain_safe_private_creators: Vec<String>,
}

impl Default for DeidConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            salt: DEFAULT_DEID_SALT.to_string(),
            uid_root: DEFAULT_UID_ROOT.to_string(),
            keep_study_date_year: true,
            profile: DeidProfile::Basic,
            date_strategy: DeidDateStrategy::GeneralizeYear,
            keep_tags: Vec::new(),
            remove_tags: Vec::new(),
            retain_safe_private_creators: Vec::new(),
        }
    }
}

impl DeidConfig {
    /// Returns `true` when de-identification still uses the built-in default salt or an empty salt.
    pub fn uses_default_salt(&self) -> bool {
        let trimmed = self.salt.trim();
        trimmed.is_empty() || trimmed == DEFAULT_DEID_SALT
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeidPreviewTagEntry {
    pub tag: String,
    pub action: String,
    pub before: String,
    pub after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeidPreviewReport {
    pub profile: DeidProfile,
    pub date_strategy: DeidDateStrategy,
    pub deidentification_method: String,
    pub total_input_tags: usize,
    pub removed_count: usize,
    pub modified_count: usize,
    pub retained_count: usize,
    pub entries: Vec<DeidPreviewTagEntry>,
}

impl DeidConfig {
    pub fn enabled_with_salt(salt: impl Into<String>) -> Self {
        Self {
            enabled: true,
            salt: salt.into(),
            ..Self::default()
        }
    }

    pub fn with_profile(mut self, profile: DeidProfile) -> Self {
        self.profile = profile;
        self.date_strategy = profile.default_date_strategy(self.keep_study_date_year);
        self
    }

    fn salted_digest(&self, domain: &str, value: &str) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(domain.as_bytes());
        hasher.update(b":");
        hasher.update(self.salt.as_bytes());
        hasher.update(b"\0");
        hasher.update(value.trim().as_bytes());
        hasher.finalize().into()
    }

    /// Computes a deterministic non-zero per-patient shift in `(-365..=-1)` or `(1..=365)` days.
    pub fn patient_date_shift_days(&self, patient_key: &str) -> i32 {
        let digest = self.salted_digest("date-shift", patient_key);
        let raw = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        let mag = ((raw % 365) + 1) as i32;
        if (digest[4] & 1) == 0 {
            mag
        } else {
            -mag
        }
    }

    /// Deterministically maps an original DICOM UID to a valid UID (`<= 64` chars).
    pub fn remap_uid(&self, original_uid: &str) -> String {
        let normalized = original_uid.trim().trim_end_matches('\0').trim();
        let digest = self.salted_digest("uid", normalized);
        let mut raw16 = [0u8; 16];
        raw16.copy_from_slice(&digest[..16]);
        let val = u128::from_be_bytes(raw16);
        let root = self.uid_root.trim().trim_end_matches('.');
        let root = if root.is_empty() {
            DEFAULT_UID_ROOT
        } else {
            root
        };
        format!("{root}.{val}")
    }

    pub fn pseudonymize_patient_id(&self, original: &str) -> String {
        let digest = self.salted_digest("pid", original);
        format!("ANON-{}", hex_upper(&digest[..6]))
    }

    pub fn pseudonymize_patient_name(&self, patient_key: &str) -> String {
        let digest = self.salted_digest("pname", patient_key);
        format!("ANON^{}", hex_upper(&digest[..4]))
    }

    pub fn pseudonymize_accession(&self, original: &str) -> String {
        let trimmed = original.trim();
        if trimmed.is_empty() {
            return String::new();
        }
        let digest = self.salted_digest("acc", trimmed);
        format!("ACC-{}", hex_upper(&digest[..5]))
    }

    pub fn generalize_date(&self, raw: &str) -> String {
        if !self.keep_study_date_year {
            return String::new();
        }
        let trimmed = raw.trim();
        if trimmed.len() == 8 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
            format!("{}0101", &trimmed[..4])
        } else {
            String::new()
        }
    }

    fn effective_date_strategy(&self) -> DeidDateStrategy {
        if !self.keep_study_date_year && self.date_strategy == DeidDateStrategy::GeneralizeYear {
            DeidDateStrategy::Strip
        } else {
            self.date_strategy
        }
    }

    fn transform_date(&self, raw: &str, patient_shift_days: i32) -> String {
        match self.effective_date_strategy() {
            DeidDateStrategy::GeneralizeYear => self.generalize_date(raw),
            DeidDateStrategy::Strip => String::new(),
            DeidDateStrategy::ShiftLongitudinal => {
                shift_dicom_date(raw, patient_shift_days).unwrap_or_default()
            }
            DeidDateStrategy::Retain => raw.trim().to_string(),
        }
    }

    fn should_retain_safe_private(&self) -> bool {
        self.profile == DeidProfile::RetainSafePrivate
            || !self.retain_safe_private_creators.is_empty()
    }

    fn is_safe_private_creator(&self, creator: &str) -> bool {
        if !self.should_retain_safe_private() {
            return false;
        }
        let clean = creator.trim();
        if clean.is_empty() {
            return false;
        }
        let custom_match = self
            .retain_safe_private_creators
            .iter()
            .any(|allowed| clean.eq_ignore_ascii_case(allowed.trim()));
        if !self.retain_safe_private_creators.is_empty() {
            return custom_match;
        }
        DEFAULT_SAFE_PRIVATE_CREATORS
            .iter()
            .any(|prefix| clean.to_ascii_uppercase().starts_with(prefix))
    }

    /// Applies configured PS3.15 de-identification across file meta and nested sequences.
    pub fn deidentify_file_object(&self, file_obj: &mut DefaultDicomObject) {
        if !self.enabled {
            return;
        }

        let remapped_media_sop = {
            let orig = file_obj.meta().media_storage_sop_instance_uid().trim();
            if orig.is_empty() {
                None
            } else {
                Some(self.remap_uid(orig))
            }
        };
        file_obj.update_meta(|meta| {
            if let Some(new_sop) = remapped_media_sop {
                meta.media_storage_sop_instance_uid = new_sop;
            }
            meta.source_application_entity_title = None;
            meta.sending_application_entity_title = None;
            meta.receiving_application_entity_title = None;
        });

        self.deidentify_dataset(&mut *file_obj, true);
    }

    /// Recursively scrubs PHI tags and deterministically remaps UIDs in a DICOM dataset.
    pub fn deidentify_dataset(&self, ds: &mut InMemDicomObject, is_root: bool) {
        self.deidentify_dataset_with_shift(ds, is_root, None);
    }

    fn deidentify_dataset_with_shift(
        &self,
        ds: &mut InMemDicomObject,
        is_root: bool,
        inherited_shift_days: Option<i32>,
    ) {
        if !self.enabled {
            return;
        }

        let (orig_pid, orig_name, orig_acc, orig_study_date) = if is_root {
            (
                opt_clean_str(ds, tags::PATIENT_ID),
                opt_clean_str(ds, tags::PATIENT_NAME),
                opt_clean_str(ds, tags::ACCESSION_NUMBER),
                opt_clean_str(ds, tags::STUDY_DATE),
            )
        } else {
            (None, None, None, None)
        };

        let patient_key = orig_pid
            .as_deref()
            .or(orig_name.as_deref())
            .unwrap_or("UNKNOWN");
        let shift_days = inherited_shift_days.unwrap_or_else(|| self.patient_date_shift_days(patient_key));

        // Build safe-private creator allowlist map: (odd_group, creator_block_u8) -> creator_str
        let mut safe_private_blocks: HashMap<(u16, u8), bool> = HashMap::new();
        if self.should_retain_safe_private() {
            for elem in ds.iter() {
                let tag = elem.tag();
                if (tag.0 & 1 == 1) && (0x0010..=0x00FF).contains(&tag.1) {
                    if let Ok(creator) = elem.to_str() {
                        let safe = self.is_safe_private_creator(&creator);
                        safe_private_blocks.insert((tag.0, tag.1 as u8), safe);
                    }
                }
            }
        }

        let existing_tags: Vec<(Tag, bool)> = ds
            .iter()
            .map(|e| (e.tag(), matches!(e.value(), DicomValue::Sequence(_))))
            .collect();

        for (tag, is_seq) in existing_tags {
            // Explicit policy keep override takes precedence (unless also explicitly in remove_tags)
            let force_keep = self.keep_tags.contains(&tag);
            let force_remove = self.remove_tags.contains(&tag);

            if force_remove {
                ds.remove_element(tag);
                continue;
            }

            if force_keep {
                if is_seq {
                    ds.update_value(tag, |val| {
                        if let Some(items) = val.items_mut() {
                            for item in items.iter_mut() {
                                self.deidentify_dataset_with_shift(item, false, Some(shift_days));
                            }
                        }
                    });
                }
                continue;
            }

            // 1. Handle private tags (odd group numbers per DICOM PS3.5)
            if tag.0 & 1 == 1 {
                let is_safe = if (0x0010..=0x00FF).contains(&tag.1) {
                    safe_private_blocks
                        .get(&(tag.0, tag.1 as u8))
                        .copied()
                        .unwrap_or(false)
                } else if tag.1 >= 0x0100 {
                    safe_private_blocks
                        .get(&(tag.0, (tag.1 >> 8) as u8))
                        .copied()
                        .unwrap_or(false)
                } else {
                    false
                };
                if !is_safe {
                    ds.remove_element(tag);
                }
                continue;
            }

            // 2. Replace PS3.15 Table E.1-1 Action Z (Type 2) tags with zero-length values
            if let Some(&(_, vr)) = PHI_ZERO_LENGTH_TAGS.iter().find(|(t, _)| *t == tag) {
                ds.put_element(DataElement::new(tag, vr, PrimitiveValue::from("")));
                continue;
            }

            // 3. Strip PS3.15 direct PHI / observer tags
            if PHI_REMOVE_TAGS.contains(&tag) {
                ds.remove_element(tag);
                continue;
            }

            // 3. Transform sub-study dates according to active DeidDateStrategy
            if DATE_GENERALIZE_TAGS.contains(&tag) {
                let transformed = opt_clean_str(ds, tag)
                    .map(|raw| self.transform_date(&raw, shift_days))
                    .unwrap_or_default();
                if transformed.is_empty() {
                    ds.remove_element(tag);
                } else {
                    ds.put_element(DataElement::new(
                        tag,
                        VR::DA,
                        PrimitiveValue::from(transformed.as_str()),
                    ));
                }
                continue;
            }

            // 4. Remap instance & reference UIDs deterministically
            if UID_REMAP_TAGS.contains(&tag) {
                if let Some(orig_uid) = opt_clean_str(ds, tag) {
                    let remapped = self.remap_uid(&orig_uid);
                    ds.put_element(DataElement::new(
                        tag,
                        VR::UI,
                        PrimitiveValue::from(remapped.as_str()),
                    ));
                }
                continue;
            }

            // 5. Anonymize SR PersonName (0040,A123) leaves
            if tag == Tag(0x0040, 0xA123) {
                ds.put_element(DataElement::new(tag, VR::PN, PrimitiveValue::from("ANON")));
                continue;
            }

            // 6. Recurse into remaining sequences (SR ContentSequence, SEG references, Functional Groups)
            if is_seq {
                ds.update_value(tag, |val| {
                    if let Some(items) = val.items_mut() {
                        for item in items.iter_mut() {
                            self.deidentify_dataset_with_shift(item, false, Some(shift_days));
                        }
                    }
                });
            }
        }

        if is_root {
            let anon_pid = self.pseudonymize_patient_id(patient_key);
            let anon_name = self.pseudonymize_patient_name(patient_key);
            let anon_acc = orig_acc
                .as_deref()
                .map(|a| self.pseudonymize_accession(a))
                .unwrap_or_default();
            let transformed_study_date = orig_study_date
                .as_deref()
                .map(|d| self.transform_date(d, shift_days))
                .unwrap_or_default();

            if !self.keep_tags.contains(&tags::PATIENT_ID) {
                ds.put_element(DataElement::new(
                    tags::PATIENT_ID,
                    VR::LO,
                    PrimitiveValue::from(anon_pid.as_str()),
                ));
            }
            if !self.keep_tags.contains(&tags::PATIENT_NAME) {
                ds.put_element(DataElement::new(
                    tags::PATIENT_NAME,
                    VR::PN,
                    PrimitiveValue::from(anon_name.as_str()),
                ));
            }
            if !self.keep_tags.contains(&tags::ACCESSION_NUMBER) {
                ds.put_element(DataElement::new(
                    tags::ACCESSION_NUMBER,
                    VR::SH,
                    PrimitiveValue::from(anon_acc.as_str()),
                ));
            }
            if !self.keep_tags.contains(&tags::STUDY_DATE) {
                if transformed_study_date.is_empty()
                    && self.effective_date_strategy() == DeidDateStrategy::Strip
                {
                    ds.remove_element(tags::STUDY_DATE);
                } else {
                    ds.put_element(DataElement::new(
                        tags::STUDY_DATE,
                        VR::DA,
                        PrimitiveValue::from(transformed_study_date.as_str()),
                    ));
                }
            }
            ds.put_element(DataElement::new(
                tags::PATIENT_IDENTITY_REMOVED,
                VR::CS,
                PrimitiveValue::from("YES"),
            ));
            ds.put_element(DataElement::new(
                tags::DEIDENTIFICATION_METHOD,
                VR::LO,
                PrimitiveValue::from(self.profile.method_label()),
            ));
        }
    }

    /// Simulates de-identification over a PS3.18 DICOM+JSON object and returns a per-tag dry-run diff.
    pub fn preview_dicom_json(&self, dicom_json: &serde_json::Value) -> Result<DeidPreviewReport, String> {
        let obj = dicom_json
            .as_object()
            .ok_or_else(|| "dicom_json must be a JSON object mapping 8-hex DICOM tags".to_string())?;

        let mut ds = InMemDicomObject::new_empty();
        let mut before_map: BTreeMap<String, String> = BTreeMap::new();

        for (raw_tag, entry) in obj {
            let tag = parse_dicom_tag_hex(raw_tag)?;
            let vr_str = entry
                .get("vr")
                .and_then(|v| v.as_str())
                .unwrap_or("LO");
            let vr = parse_vr_hint(vr_str);
            let formatted_val = extract_dicom_json_display_value(entry);
            let tag_key = format_dicom_tag(tag);
            before_map.insert(tag_key, formatted_val.clone());
            ds.put_element(DataElement::new(
                tag,
                vr,
                PrimitiveValue::from(formatted_val.as_str()),
            ));
        }

        let mut sim = self.clone();
        sim.enabled = true;
        sim.deidentify_dataset(&mut ds, true);

        let mut after_map: BTreeMap<String, String> = BTreeMap::new();
        for elem in ds.iter() {
            let tag_key = format_dicom_tag(elem.tag());
            let val = elem
                .to_str()
                .map(|c| c.trim().trim_end_matches('\0').trim().to_string())
                .unwrap_or_default();
            after_map.insert(tag_key, val);
        }

        let mut all_keys = BTreeSet::new();
        all_keys.extend(before_map.keys().cloned());
        all_keys.extend(after_map.keys().cloned());

        let mut removed_count = 0usize;
        let mut modified_count = 0usize;
        let mut retained_count = 0usize;
        let mut entries = Vec::with_capacity(all_keys.len());

        for tag in all_keys {
            let before = before_map.get(&tag).cloned();
            let after = after_map.get(&tag).cloned();
            let action = match (&before, &after) {
                (Some(_), None) => {
                    removed_count += 1;
                    "removed".to_string()
                }
                (None, Some(_)) => {
                    modified_count += 1;
                    "added".to_string()
                }
                (Some(b), Some(a)) if b != a => {
                    modified_count += 1;
                    "modified".to_string()
                }
                _ => {
                    retained_count += 1;
                    "retained".to_string()
                }
            };
            entries.push(DeidPreviewTagEntry {
                tag,
                action,
                before: before.unwrap_or_default(),
                after,
            });
        }

        Ok(DeidPreviewReport {
            profile: self.profile,
            date_strategy: self.effective_date_strategy(),
            deidentification_method: self.profile.method_label().to_string(),
            total_input_tags: before_map.len(),
            removed_count,
            modified_count,
            retained_count,
            entries,
        })
    }
}

fn parse_vr_hint(raw: &str) -> VR {
    match raw.trim().to_ascii_uppercase().as_str() {
        "CS" => VR::CS,
        "DA" => VR::DA,
        "DT" => VR::DT,
        "DS" => VR::DS,
        "IS" => VR::IS,
        "PN" => VR::PN,
        "SH" => VR::SH,
        "TM" => VR::TM,
        "UI" => VR::UI,
        "LT" => VR::LT,
        "ST" => VR::ST,
        "UT" => VR::UT,
        _ => VR::LO,
    }
}

fn extract_dicom_json_display_value(entry: &serde_json::Value) -> String {
    let Some(vals) = entry.get("Value").and_then(|v| v.as_array()) else {
        return String::new();
    };
    let parts: Vec<String> = vals
        .iter()
        .filter_map(|item| {
            if let Some(s) = item.as_str() {
                Some(s.to_string())
            } else if let Some(obj) = item.as_object() {
                obj.get("Alphabetic")
                    .and_then(|a| a.as_str())
                    .map(ToString::to_string)
                    .or_else(|| serde_json::to_string(obj).ok())
            } else if item.is_number() || item.is_boolean() {
                Some(item.to_string())
            } else {
                None
            }
        })
        .collect();
    parts.join("\\")
}

fn opt_clean_str(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    let s = elem.to_str().ok()?;
    let trimmed = s.trim().trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_dicom_date_preserves_longitudinal_day_deltas_across_leap_years() {
        let baseline = "20240228";
        let followup = "20240305"; // 6 days later in leap year 2024
        let shifted_a = shift_dicom_date(baseline, -45).unwrap();
        let shifted_b = shift_dicom_date(followup, -45).unwrap();
        assert_eq!(shifted_a, "20240114");
        assert_eq!(shifted_b, "20240120");
    }

    #[test]
    fn parse_dicom_tag_hex_accepts_multiple_notations() {
        assert_eq!(parse_dicom_tag_hex("00100040").unwrap(), Tag(0x0010, 0x0040));
        assert_eq!(
            parse_dicom_tag_hex("(0010,0040)").unwrap(),
            Tag(0x0010, 0x0040)
        );
        assert_eq!(parse_dicom_tag_hex("0010,0040").unwrap(), Tag(0x0010, 0x0040));
        assert!(parse_dicom_tag_hex("0010").is_err());
    }
}
