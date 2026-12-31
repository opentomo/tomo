use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use dicom_core::header::Header;
use dicom_core::value::DataSetSequence;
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

/// Pixel rectangle (`x, y, width, height` in pixels, origin top-left) for opt-in burned-in PHI redaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelMaskRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl PixelMaskRect {
    pub fn parse(raw: &str) -> Result<Self, String> {
        parse_pixel_mask_rect(raw)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err(format!(
                "invalid pixel mask rect ({},{},{},{}): width and height must be > 0",
                self.x, self.y, self.width, self.height
            ));
        }
        Ok(())
    }
}

/// Parses `"x,y,width,height"` into a validated [`PixelMaskRect`].
pub fn parse_pixel_mask_rect(raw: &str) -> Result<PixelMaskRect, String> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(format!(
            "invalid pixel mask rect {raw:?}; expected \"x,y,width,height\""
        ));
    }
    let parse_u32 = |s: &str, label: &str| {
        s.parse::<u32>()
            .map_err(|e| format!("invalid {label} in pixel mask rect {raw:?}: {e}"))
    };
    let rect = PixelMaskRect {
        x: parse_u32(parts[0], "x")?,
        y: parse_u32(parts[1], "y")?,
        width: parse_u32(parts[2], "width")?,
        height: parse_u32(parts[3], "height")?,
    };
    rect.validate()?;
    Ok(rect)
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
    #[serde(default)]
    pub scrub_overlays_and_curves: Option<bool>,
    #[serde(default)]
    pub mask_pixel_rects: Vec<PixelMaskRect>,
    #[serde(default)]
    pub auto_mask_burned_in_banner_pct: Option<u8>,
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
        if let Some(scrub) = self.scrub_overlays_and_curves {
            cfg.scrub_overlays_and_curves = scrub;
        }
        for rect in self.mask_pixel_rects {
            rect.validate()?;
            if !cfg.mask_pixel_rects.contains(&rect) {
                cfg.mask_pixel_rects.push(rect);
            }
        }
        if let Some(pct) = self.auto_mask_burned_in_banner_pct {
            if !(1..=50).contains(&pct) {
                return Err(format!(
                    "invalid auto_mask_burned_in_banner_pct {pct}; expected 1..=50"
                ));
            }
            cfg.auto_mask_burned_in_banner_pct = Some(pct);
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
    (Tag(0x0070, 0x0084), VR::PN), // ContentCreatorName
];

/// PS3.15 Table E.1-1 Basic Profile direct PHI & observer tags removed during de-identification.
/// Deliberately excludes Type 1/2 mandatory IOD attributes (`StudyDescription`, `SeriesDescription`,
/// `ProtocolName`, `ReferencedPerformedProcedureStepSequence`, `BurnedInAnnotation`, etc.).
const PHI_REMOVE_TAGS: &[Tag] = &[
    // Patient identifiers & demographics
    Tag(0x0010, 0x0032), // PatientBirthTime
    Tag(0x0010, 0x0050), // PatientInsurancePlanCodeSequence
    Tag(0x0010, 0x0101), // PatientPrimaryLanguageCodeSequence
    Tag(0x0010, 0x1010), // PatientAge
    Tag(0x0010, 0x1020), // PatientSize
    Tag(0x0010, 0x1030), // PatientWeight
    Tag(0x0010, 0x1040), // PatientAddress
    Tag(0x0010, 0x1005), // PatientBirthName
    Tag(0x0010, 0x1060), // PatientMothersBirthName
    Tag(0x0010, 0x1080), // MilitaryRank
    Tag(0x0010, 0x1081), // BranchOfService
    Tag(0x0010, 0x1090), // MedicalRecordLocator
    Tag(0x0010, 0x2000), // MedicalAlerts
    Tag(0x0010, 0x2110), // Allergies
    Tag(0x0010, 0x2150), // CountryOfResidence
    Tag(0x0010, 0x2152), // RegionOfResidence
    Tag(0x0010, 0x2154), // PatientTelephoneNumbers
    Tag(0x0010, 0x2155), // PatientTelecomInformation
    Tag(0x0010, 0x2180), // Occupation
    Tag(0x0010, 0x21A0), // SmokingStatus
    Tag(0x0010, 0x21B0), // AdditionalPatientHistory
    Tag(0x0010, 0x21C0), // PregnancyStatus
    Tag(0x0010, 0x21D0), // LastMenstrualDate
    Tag(0x0010, 0x21F0), // PatientReligiousPreference
    Tag(0x0010, 0x2203), // PatientSexNeutered
    Tag(0x0010, 0x2297), // ResponsiblePerson
    Tag(0x0010, 0x2299), // ResponsibleOrganization
    Tag(0x0010, 0x1000), // OtherPatientIDs
    Tag(0x0010, 0x1001), // OtherPatientNames
    Tag(0x0010, 0x1002), // OtherPatientIDsSequence
    Tag(0x0010, 0x0021), // IssuerOfPatientID
    Tag(0x0010, 0x2160), // EthnicGroup
    Tag(0x0010, 0x4000), // PatientComments
    // Institution, staff, order, admission, visit & comments
    Tag(0x0008, 0x0051), // IssuerOfAccessionNumberSequence
    Tag(0x0008, 0x0080), // InstitutionName
    Tag(0x0008, 0x0081), // InstitutionAddress
    Tag(0x0008, 0x0082), // InstitutionCodeSequence
    Tag(0x0008, 0x1040), // InstitutionalDepartmentName
    Tag(0x0008, 0x1010), // StationName
    Tag(0x0008, 0x0092), // ReferringPhysicianAddress
    Tag(0x0008, 0x0094), // ReferringPhysicianTelephoneNumbers
    Tag(0x0008, 0x0096), // ReferringPhysicianIdentificationSequence
    Tag(0x0008, 0x1048), // PhysiciansOfRecord
    Tag(0x0008, 0x1049), // PhysiciansOfRecordIdentificationSequence
    Tag(0x0008, 0x1050), // PerformingPhysicianName
    Tag(0x0008, 0x1052), // PerformingPhysicianIdentificationSequence
    Tag(0x0008, 0x1060), // NameOfPhysiciansReadingStudy
    Tag(0x0008, 0x1062), // PhysiciansReadingStudyIdentificationSequence
    Tag(0x0008, 0x1070), // OperatorsName
    Tag(0x0008, 0x1072), // OperatorIdentificationSequence
    Tag(0x0008, 0x1080), // AdmittingDiagnosesDescription
    Tag(0x0008, 0x1084), // AdmittingDiagnosesCodeSequence
    Tag(0x0008, 0x4000), // IdentifyingComments
    Tag(0x0020, 0x4000), // ImageComments
    Tag(0x0032, 0x1032), // RequestingPhysician
    Tag(0x0032, 0x1033), // RequestingService
    Tag(0x0032, 0x1070), // RequestedContrastAgent
    Tag(0x0032, 0x4000), // StudyComments
    Tag(0x0038, 0x0010), // AdmissionID
    Tag(0x0038, 0x0011), // IssuerOfAdmissionID
    Tag(0x0038, 0x0014), // IssuerOfAdmissionIDSequence
    Tag(0x0038, 0x0020), // AdmittingDate
    Tag(0x0038, 0x0021), // AdmittingTime
    Tag(0x0038, 0x0300), // CurrentPatientLocation
    Tag(0x0038, 0x0400), // PatientsInstitutionResidence
    Tag(0x0038, 0x0500), // PatientState
    Tag(0x0038, 0x4000), // VisitComments
    // Device & procedure step identifiers
    Tag(0x0018, 0x1000), // DeviceSerialNumber
    Tag(0x0018, 0x1004), // PlateID
    Tag(0x0018, 0x1007), // CassetteID
    Tag(0x0018, 0x1008), // GantryID
    Tag(0x0018, 0x1009), // UniqueDeviceIdentifier
    Tag(0x0018, 0x1400), // AcquisitionDeviceProcessingDescription
    Tag(0x0040, 0x0001), // ScheduledStationAETitle
    Tag(0x0040, 0x0002), // ScheduledProcedureStepStartDate
    Tag(0x0040, 0x0003), // ScheduledProcedureStepStartTime
    Tag(0x0040, 0x0006), // ScheduledPerformingPhysicianName
    Tag(0x0040, 0x0007), // ScheduledProcedureStepDescription
    Tag(0x0040, 0x0009), // ScheduledProcedureStepID
    Tag(0x0040, 0x000B), // ScheduledPerformingPhysicianIdentificationSequence
    Tag(0x0040, 0x0010), // ScheduledStationName
    Tag(0x0040, 0x0011), // ScheduledProcedureStepLocation
    Tag(0x0040, 0x0241), // PerformedStationAETitle
    Tag(0x0040, 0x0242), // PerformedStationName
    Tag(0x0040, 0x0243), // PerformedLocation
    Tag(0x0040, 0x0244), // PerformedProcedureStepStartDate
    Tag(0x0040, 0x0245), // PerformedProcedureStepStartTime
    Tag(0x0040, 0x0250), // PerformedProcedureStepEndDate
    Tag(0x0040, 0x0251), // PerformedProcedureStepEndTime
    Tag(0x0040, 0x0253), // PerformedProcedureStepID
    Tag(0x0040, 0x0254), // PerformedProcedureStepDescription
    Tag(0x0040, 0x0275), // RequestAttributesSequence
    Tag(0x0040, 0x0280), // CommentsOnThePerformedProcedureStep
    Tag(0x0040, 0x1001), // RequestedProcedureID
    Tag(0x0040, 0x1004), // PatientTransportArrangements
    Tag(0x0040, 0x1010), // NamesOfIntendedRecipientsOfResults
    Tag(0x0040, 0x1101), // PersonIdentificationCodeSequence
    Tag(0x0040, 0x1102), // PersonsAddress
    Tag(0x0040, 0x1103), // PersonsTelephoneNumbers
    Tag(0x0040, 0x1400), // RequestedProcedureComments
    Tag(0x0040, 0x2008), // OrderEnteredBy
    Tag(0x0040, 0x2009), // OrderEntererLocation
    Tag(0x0040, 0x2010), // OrderCallbackPhoneNumber
    Tag(0x0040, 0x2016), // PlacerOrderNumberImagingServiceRequest
    Tag(0x0040, 0x2017), // FillerOrderNumberImagingServiceRequest
    Tag(0x0040, 0x2400), // ImagingServiceRequestComments
    Tag(0x0040, 0x3001), // ConfidentialityConstraintOnPatientDataDescription
    Tag(0x0040, 0x4025), // ScheduledStationNameCodeSequence
    Tag(0x0040, 0x4027), // ScheduledStationGeographicLocationCodeSequence
    Tag(0x0040, 0x4028), // PerformedStationNameCodeSequence
    Tag(0x0040, 0x4030), // PerformedStationGeographicLocationCodeSequence
    Tag(0x0040, 0x4035), // ScheduledHumanPerformersSequence
    Tag(0x0040, 0x4036), // HumanPerformerOrganization
    Tag(0x0040, 0x4037), // HumanPerformerName
    Tag(0x0070, 0x0086), // ContentCreatorIdentificationCodeSequence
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

/// UID tags remapped deterministically so multi-series CT/SR/SEG/RT references remain consistent.
/// Deliberately excludes SOPClassUID (0008,0016), ReferencedSOPClassUID (0008,1150),
/// and TransferSyntaxUID (0002,0010).
const UID_REMAP_TAGS: &[Tag] = &[
    Tag(0x0020, 0x000D), // StudyInstanceUID
    Tag(0x0020, 0x000E), // SeriesInstanceUID
    Tag(0x0008, 0x0018), // SOPInstanceUID
    Tag(0x0020, 0x0052), // FrameOfReferenceUID
    Tag(0x0008, 0x1155), // ReferencedSOPInstanceUID
    Tag(0x0008, 0x1195), // TransactionUID
    Tag(0x0020, 0x9164), // DimensionOrganizationUID
    Tag(0x0020, 0x9161), // ConcatenationUID
    Tag(0x0008, 0x3010), // IrradiationEventUID
    Tag(0x0020, 0x0200), // SynchronizationFrameOfReferenceUID
    Tag(0x0040, 0xDB0D), // TemplateExtensionOrganizationUID
    Tag(0x0062, 0x0021), // TrackingUID
    Tag(0x0040, 0xA124), // UID (SR reference)
    Tag(0x0070, 0x031A), // FiducialUID
    Tag(0x0088, 0x0140), // StorageMediaFileSetUID
    Tag(0x3006, 0x0024), // ReferencedFrameOfReferenceUID
    Tag(0x3006, 0x00C2), // RelatedFrameOfReferenceUID
    Tag(0x300A, 0x0013), // DoseReferenceUID
];

/// Returns `true` for even repeating DICOM Curve (`50xx,xxxx`) or Overlay (`60xx,xxxx`) tags.
fn is_overlay_or_curve_tag(tag: Tag) -> bool {
    (tag.0 & 1 == 0) && matches!(tag.0 & 0xFF00, 0x5000 | 0x6000)
}

/// Builds a single CID 7050 Code Sequence item for `DeidentificationMethodCodeSequence (0012,0064)`.
fn cid7050_item(code_value: &str, code_meaning: &str) -> InMemDicomObject {
    let mut item = InMemDicomObject::new_empty();
    item.put_element(DataElement::new(
        Tag(0x0008, 0x0100),
        VR::SH,
        PrimitiveValue::from(code_value),
    ));
    item.put_element(DataElement::new(
        Tag(0x0008, 0x0102),
        VR::SH,
        PrimitiveValue::from("DCM"),
    ));
    item.put_element(DataElement::new(
        Tag(0x0008, 0x0104),
        VR::LO,
        PrimitiveValue::from(code_meaning),
    ));
    item
}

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
///
/// Every de-identification and pixel-redaction behavior is strictly optional:
/// - `enabled` defaults to `false` (no tags, overlays, or pixels are modified unless opted in).
/// - `mask_pixel_rects` defaults to empty and `auto_mask_burned_in_banner_pct` defaults to `None`
///   (no pixel data is ever altered unless explicitly configured).
/// - `scrub_overlays_and_curves` defaults to `true` (active only when `enabled == true`) and can
///   be disabled via policy or config.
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
    pub scrub_overlays_and_curves: bool,
    pub mask_pixel_rects: Vec<PixelMaskRect>,
    pub auto_mask_burned_in_banner_pct: Option<u8>,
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
            scrub_overlays_and_curves: true,
            mask_pixel_rects: Vec::new(),
            auto_mask_burned_in_banner_pct: None,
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
    pub burned_in_annotation_warning: bool,
    pub pixel_redaction_configured: bool,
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

            // 2. Scrub repeating Curve (50xx,xxxx) & Overlay (60xx,xxxx) groups when enabled
            if self.scrub_overlays_and_curves && is_overlay_or_curve_tag(tag) {
                ds.remove_element(tag);
                continue;
            }

            // 3. Replace PS3.15 Table E.1-1 Action Z (Type 2) tags with zero-length values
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
            let pixels_were_masked = if !self.mask_pixel_rects.is_empty()
                || self.auto_mask_burned_in_banner_pct.is_some()
            {
                self.mask_pixel_data_in_dataset(ds)
            } else {
                false
            };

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
            if pixels_were_masked {
                ds.put_element(DataElement::new(
                    Tag(0x0028, 0x0301), // BurnedInAnnotation
                    VR::CS,
                    PrimitiveValue::from("NO"),
                ));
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
            let mut method_codes = vec![cid7050_item(
                "113100",
                "Basic Application Confidentiality Profile",
            )];
            if pixels_were_masked {
                method_codes.push(cid7050_item("113101", "Clean Pixel Data Option"));
            }
            match self.effective_date_strategy() {
                DeidDateStrategy::Retain => {
                    method_codes.push(cid7050_item(
                        "113106",
                        "Retain Longitudinal Temporal Information Full Dates Option",
                    ));
                }
                DeidDateStrategy::ShiftLongitudinal => {
                    method_codes.push(cid7050_item(
                        "113107",
                        "Retain Longitudinal Temporal Information Modified Dates Option",
                    ));
                }
                DeidDateStrategy::GeneralizeYear | DeidDateStrategy::Strip => {}
            }
            if self.should_retain_safe_private() {
                method_codes.push(cid7050_item("113111", "Retain Safe Private Option"));
            }
            ds.put_element(DataElement::new(
                Tag(0x0012, 0x0064), // DeidentificationMethodCodeSequence
                VR::SQ,
                DataSetSequence::from(method_codes),
            ));
        }
    }

    /// Opt-in redaction of uncompressed native `PixelData (7FE0,0010)` across all frames.
    ///
    /// Returns `true` only when uncompressed pixel data was actually modified.
    /// Encapsulated pixel data (`PixelSequence`) is never re-encoded here; a warning is logged
    /// and `false` is returned.
    fn mask_pixel_data_in_dataset(&self, ds: &mut InMemDicomObject) -> bool {
        let rows = opt_u32(ds, tags::ROWS).unwrap_or(0);
        let cols = opt_u32(ds, tags::COLUMNS).unwrap_or(0);
        if rows == 0 || cols == 0 {
            return false;
        }
        let samples_per_pixel = opt_u32(ds, tags::SAMPLES_PER_PIXEL).unwrap_or(1);
        let bits_allocated = opt_u32(ds, tags::BITS_ALLOCATED).unwrap_or(8);
        let planar_cfg = opt_u32(ds, tags::PLANAR_CONFIGURATION).unwrap_or(0);
        if !matches!(bits_allocated, 8 | 16) || !matches!(samples_per_pixel, 1 | 3) {
            tracing::warn!(
                bits_allocated,
                samples_per_pixel,
                "skipping opt-in pixel PHI masking for unsupported pixel format"
            );
            return false;
        }

        let mut rects: Vec<PixelMaskRect> = self.mask_pixel_rects.clone();
        if let Some(pct) = self.auto_mask_burned_in_banner_pct {
            let burned_in_explicit_no = opt_clean_str(ds, Tag(0x0028, 0x0301))
                .is_some_and(|v| v.eq_ignore_ascii_case("NO"));
            if !burned_in_explicit_no && (1..=50).contains(&pct) {
                let banner_h = ((u64::from(rows) * u64::from(pct)) / 100).max(1) as u32;
                let banner_h = banner_h.min(rows);
                rects.push(PixelMaskRect {
                    x: 0,
                    y: 0,
                    width: cols,
                    height: banner_h,
                });
                rects.push(PixelMaskRect {
                    x: 0,
                    y: rows.saturating_sub(banner_h),
                    width: cols,
                    height: banner_h,
                });
            }
        }
        if rects.is_empty() {
            return false;
        }

        let clipped_rects: Vec<(u32, u32, u32, u32)> = rects
            .iter()
            .filter_map(|r| {
                let x0 = r.x.min(cols);
                let y0 = r.y.min(rows);
                let x1 = r.x.saturating_add(r.width).min(cols);
                let y1 = r.y.saturating_add(r.height).min(rows);
                if x1 > x0 && y1 > y0 {
                    Some((x0, y0, x1, y1))
                } else {
                    None
                }
            })
            .collect();
        if clipped_rects.is_empty() {
            return false;
        }

        let declared_frames = opt_u32(ds, tags::NUMBER_OF_FRAMES).unwrap_or(1).max(1) as usize;
        let Some(orig_vr) = ds.element_opt(tags::PIXEL_DATA).ok().flatten().map(|e| e.vr()) else {
            return false;
        };
        let is_encapsulated = ds
            .element_opt(tags::PIXEL_DATA)
            .ok()
            .flatten()
            .is_some_and(|e| matches!(e.value(), DicomValue::PixelSequence(_)));
        if is_encapsulated {
            tracing::warn!(
                "skipping opt-in pixel PHI masking on encapsulated PixelData; transcode to uncompressed Explicit VR LE first"
            );
            return false;
        }

        let Ok(elem) = ds.element(tags::PIXEL_DATA) else {
            return false;
        };
        let DicomValue::Primitive(prim) = elem.value() else {
            return false;
        };

        let plane_pixels = (rows as usize).saturating_mul(cols as usize);
        let spp = samples_per_pixel as usize;
        let cols_usize = cols as usize;
        let frame_samples = plane_pixels.saturating_mul(spp);
        if frame_samples == 0 {
            return false;
        }

        let updated_prim = match (bits_allocated, prim) {
            (8, PrimitiveValue::U8(src)) => {
                let actual_frames = (src.len() / frame_samples).min(declared_frames);
                if actual_frames == 0 {
                    return false;
                }
                let mut buf = src.to_vec();
                for f in 0..actual_frames {
                    let frame_off = f * frame_samples;
                    for &(x0, y0, x1, y1) in &clipped_rects {
                        for y in (y0 as usize)..(y1 as usize) {
                            for x in (x0 as usize)..(x1 as usize) {
                                let p_idx = y * cols_usize + x;
                                if spp == 1 || planar_cfg == 0 {
                                    let base = frame_off + p_idx * spp;
                                    for c in 0..spp {
                                        buf[base + c] = 0;
                                    }
                                } else {
                                    for c in 0..spp {
                                        buf[frame_off + c * plane_pixels + p_idx] = 0;
                                    }
                                }
                            }
                        }
                    }
                }
                PrimitiveValue::U8(buf.into())
            }
            (16, PrimitiveValue::U16(src)) => {
                let actual_frames = (src.len() / frame_samples).min(declared_frames);
                if actual_frames == 0 {
                    return false;
                }
                let mut buf = src.to_vec();
                for f in 0..actual_frames {
                    let frame_off = f * frame_samples;
                    for &(x0, y0, x1, y1) in &clipped_rects {
                        for y in (y0 as usize)..(y1 as usize) {
                            for x in (x0 as usize)..(x1 as usize) {
                                let p_idx = y * cols_usize + x;
                                if spp == 1 || planar_cfg == 0 {
                                    let base = frame_off + p_idx * spp;
                                    for c in 0..spp {
                                        buf[base + c] = 0;
                                    }
                                } else {
                                    for c in 0..spp {
                                        buf[frame_off + c * plane_pixels + p_idx] = 0;
                                    }
                                }
                            }
                        }
                    }
                }
                PrimitiveValue::U16(buf.into())
            }
            (16, PrimitiveValue::U8(src)) => {
                let frame_bytes = frame_samples.saturating_mul(2);
                let actual_frames = (src.len() / frame_bytes).min(declared_frames);
                if actual_frames == 0 {
                    return false;
                }
                let mut buf = src.to_vec();
                for f in 0..actual_frames {
                    let frame_off = f * frame_bytes;
                    for &(x0, y0, x1, y1) in &clipped_rects {
                        for y in (y0 as usize)..(y1 as usize) {
                            for x in (x0 as usize)..(x1 as usize) {
                                let p_idx = y * cols_usize + x;
                                if spp == 1 || planar_cfg == 0 {
                                    let base = frame_off + p_idx * spp * 2;
                                    for b in 0..(spp * 2) {
                                        buf[base + b] = 0;
                                    }
                                } else {
                                    for c in 0..spp {
                                        let base = frame_off + (c * plane_pixels + p_idx) * 2;
                                        buf[base] = 0;
                                        buf[base + 1] = 0;
                                    }
                                }
                            }
                        }
                    }
                }
                PrimitiveValue::U8(buf.into())
            }
            _ => {
                tracing::warn!(
                    bits_allocated,
                    "skipping opt-in pixel PHI masking for unexpected PixelData value representation"
                );
                return false;
            }
        };

        ds.put_element(DataElement::new(tags::PIXEL_DATA, orig_vr, updated_prim));
        true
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

        let burned_in_annotation_warning = before_map
            .get("00280301")
            .is_some_and(|v| v.eq_ignore_ascii_case("YES"));
        let pixel_redaction_configured =
            !self.mask_pixel_rects.is_empty() || self.auto_mask_burned_in_banner_pct.is_some();

        Ok(DeidPreviewReport {
            profile: self.profile,
            date_strategy: self.effective_date_strategy(),
            deidentification_method: self.profile.method_label().to_string(),
            total_input_tags: before_map.len(),
            removed_count,
            modified_count,
            retained_count,
            burned_in_annotation_warning,
            pixel_redaction_configured,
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

fn opt_u32(obj: &InMemDicomObject, tag: Tag) -> Option<u32> {
    let elem = obj.element_opt(tag).ok().flatten()?;
    elem.to_int::<u32>()
        .ok()
        .or_else(|| elem.to_str().ok()?.trim().parse::<u32>().ok())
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

    #[test]
    fn deid_disabled_by_default_leaves_all_tags_overlays_and_pixels_untouched() {
        let cfg = DeidConfig::default();
        assert!(!cfg.enabled);
        assert!(cfg.mask_pixel_rects.is_empty());
        assert!(cfg.auto_mask_burned_in_banner_pct.is_none());

        let mut ds = InMemDicomObject::new_empty();
        ds.put_element(DataElement::new(
            tags::PATIENT_NAME,
            VR::PN,
            PrimitiveValue::from("DOE^JANE"),
        ));
        ds.put_element(DataElement::new(
            Tag(0x0010, 0x2000),
            VR::LO,
            PrimitiveValue::from("Latex allergy"),
        ));
        ds.put_element(DataElement::new(
            Tag(0x6000, 0x3000),
            VR::OB,
            PrimitiveValue::U8(vec![0xFFu8; 4].into()),
        ));
        ds.put_element(DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(2u16)));
        ds.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(2u16),
        ));
        ds.put_element(DataElement::new(
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(1u16),
        ));
        ds.put_element(DataElement::new(
            tags::BITS_ALLOCATED,
            VR::US,
            PrimitiveValue::from(8u16),
        ));
        ds.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OB,
            PrimitiveValue::U8(vec![10, 20, 30, 40].into()),
        ));

        cfg.deidentify_dataset(&mut ds, true);

        assert_eq!(
            opt_clean_str(&ds, tags::PATIENT_NAME).as_deref(),
            Some("DOE^JANE")
        );
        assert_eq!(
            opt_clean_str(&ds, Tag(0x0010, 0x2000)).as_deref(),
            Some("Latex allergy")
        );
        assert!(ds.element_opt(Tag(0x6000, 0x3000)).unwrap().is_some());
        assert!(ds.element_opt(Tag(0x0012, 0x0064)).unwrap().is_none());
        let px = ds.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
        assert_eq!(&*px, &[10, 20, 30, 40]);
    }

    #[test]
    fn ps315_extended_tags_overlays_curves_and_cid7050_code_sequence() {
        let mut ds = InMemDicomObject::new_empty();
        ds.put_element(DataElement::new(
            tags::PATIENT_ID,
            VR::LO,
            PrimitiveValue::from("PAT-99"),
        ));
        ds.put_element(DataElement::new(
            tags::STUDY_DATE,
            VR::DA,
            PrimitiveValue::from("20250615"),
        ));
        ds.put_element(DataElement::new(
            Tag(0x0070, 0x0084), // ContentCreatorName (Action Z)
            VR::PN,
            PrimitiveValue::from("DR^CREATOR"),
        ));
        // Expanded PHI_REMOVE_TAGS
        for (tag, vr, val) in [
            (Tag(0x0010, 0x2150), VR::LO, "USA"),
            (Tag(0x0010, 0x2180), VR::SH, "Engineer"),
            (Tag(0x0038, 0x0010), VR::LO, "ADM-123"),
            (Tag(0x0040, 0x0241), VR::AE, "CT_SCANNER_1"),
            (Tag(0x0040, 0x2016), VR::LO, "PLACER-77"),
            (Tag(0x0018, 0x1009), VR::UT, "UDI-9999"),
        ] {
            ds.put_element(DataElement::new(tag, vr, PrimitiveValue::from(val)));
        }
        // Expanded UID_REMAP_TAGS
        let orig_tx_uid = "1.2.3.4.5.999";
        let orig_ref_for_uid = "1.2.3.4.5.888";
        ds.put_element(DataElement::new(
            Tag(0x0008, 0x1195),
            VR::UI,
            PrimitiveValue::from(orig_tx_uid),
        ));
        ds.put_element(DataElement::new(
            Tag(0x3006, 0x0024),
            VR::UI,
            PrimitiveValue::from(orig_ref_for_uid),
        ));
        // Curve (5000,3000) & Overlay (6002,3000)
        ds.put_element(DataElement::new(
            Tag(0x5000, 0x3000),
            VR::OW,
            PrimitiveValue::U8(vec![1, 2, 3, 4].into()),
        ));
        ds.put_element(DataElement::new(
            Tag(0x6002, 0x3000),
            VR::OB,
            PrimitiveValue::U8(vec![0xAA; 4].into()),
        ));
        // Mandatory Type 1/2 attributes must be retained
        ds.put_element(DataElement::new(
            tags::STUDY_DESCRIPTION,
            VR::LO,
            PrimitiveValue::from("CT CHEST"),
        ));

        let cfg = DeidConfig::enabled_with_salt("test-salt")
            .with_profile(DeidProfile::RetainLongitudinalDates);
        let mut scrubbed = ds.clone();
        cfg.deidentify_dataset(&mut scrubbed, true);

        // Action Z replaced with empty string, not removed
        let creator = scrubbed.element(Tag(0x0070, 0x0084)).unwrap();
        assert_eq!(creator.to_str().unwrap().trim(), "");
        // Removed tags gone
        for tag in [
            Tag(0x0010, 0x2150),
            Tag(0x0010, 0x2180),
            Tag(0x0038, 0x0010),
            Tag(0x0040, 0x0241),
            Tag(0x0040, 0x2016),
            Tag(0x0018, 0x1009),
            Tag(0x5000, 0x3000),
            Tag(0x6002, 0x3000),
        ] {
            assert!(
                scrubbed.element_opt(tag).unwrap().is_none(),
                "expected tag {tag:?} to be removed"
            );
        }
        // Remapped UIDs changed deterministically
        assert_ne!(
            opt_clean_str(&scrubbed, Tag(0x0008, 0x1195)).as_deref(),
            Some(orig_tx_uid)
        );
        assert_ne!(
            opt_clean_str(&scrubbed, Tag(0x3006, 0x0024)).as_deref(),
            Some(orig_ref_for_uid)
        );
        assert_eq!(
            opt_clean_str(&scrubbed, tags::STUDY_DESCRIPTION).as_deref(),
            Some("CT CHEST")
        );
        // CID 7050 sequence contains 113100 and 113107 (and NOT 113101 since no pixels were masked)
        let DicomValue::Sequence(seq) = scrubbed.element(Tag(0x0012, 0x0064)).unwrap().value()
        else {
            panic!("expected DeidentificationMethodCodeSequence");
        };
        let codes: Vec<String> = seq
            .items()
            .iter()
            .filter_map(|it| opt_clean_str(it, Tag(0x0008, 0x0100)))
            .collect();
        assert!(codes.contains(&"113100".to_string()));
        assert!(codes.contains(&"113107".to_string()));
        assert!(!codes.contains(&"113101".to_string()));

        // Disabling scrub_overlays_and_curves retains 50xx/60xx groups
        let mut keep_overlays_cfg = DeidConfig::enabled_with_salt("test-salt");
        keep_overlays_cfg.scrub_overlays_and_curves = false;
        let mut kept = ds;
        keep_overlays_cfg.deidentify_dataset(&mut kept, true);
        assert!(kept.element_opt(Tag(0x5000, 0x3000)).unwrap().is_some());
        assert!(kept.element_opt(Tag(0x6002, 0x3000)).unwrap().is_some());
    }

    #[test]
    fn opt_in_pixel_redaction_masks_explicit_rects_and_burned_in_banners_and_skips_when_disabled() {
        let build_rgb_ds = |burned_in: &str| {
            let mut ds = InMemDicomObject::new_empty();
            ds.put_element(DataElement::new(
                tags::PATIENT_ID,
                VR::LO,
                PrimitiveValue::from("PAT-PX"),
            ));
            ds.put_element(DataElement::new(
                tags::ROWS,
                VR::US,
                PrimitiveValue::from(10u16),
            ));
            ds.put_element(DataElement::new(
                tags::COLUMNS,
                VR::US,
                PrimitiveValue::from(10u16),
            ));
            ds.put_element(DataElement::new(
                tags::SAMPLES_PER_PIXEL,
                VR::US,
                PrimitiveValue::from(3u16),
            ));
            ds.put_element(DataElement::new(
                tags::BITS_ALLOCATED,
                VR::US,
                PrimitiveValue::from(8u16),
            ));
            ds.put_element(DataElement::new(
                tags::PLANAR_CONFIGURATION,
                VR::US,
                PrimitiveValue::from(0u16),
            ));
            ds.put_element(DataElement::new(
                Tag(0x0028, 0x0301),
                VR::CS,
                PrimitiveValue::from(burned_in),
            ));
            ds.put_element(DataElement::new(
                tags::PIXEL_DATA,
                VR::OB,
                PrimitiveValue::U8(vec![200u8; 10 * 10 * 3].into()),
            ));
            ds
        };

        // Default deid leaves pixels untouched even with BurnedInAnnotation=YES
        let mut ds_no_mask = build_rgb_ds("YES");
        DeidConfig::enabled_with_salt("px-salt").deidentify_dataset(&mut ds_no_mask, true);
        let bytes = ds_no_mask.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
        assert!(bytes.iter().all(|&b| b == 200));
        assert_eq!(
            opt_clean_str(&ds_no_mask, Tag(0x0028, 0x0301)).as_deref(),
            Some("YES")
        );

        // Explicit rect + banner pct masks only target regions and emits 113101 + BurnedInAnnotation=NO
        let mut cfg = DeidConfig::enabled_with_salt("px-salt");
        cfg.mask_pixel_rects.push(PixelMaskRect {
            x: 4,
            y: 4,
            width: 2,
            height: 2,
        });
        cfg.auto_mask_burned_in_banner_pct = Some(10); // top row 0 & bottom row 9
        let mut ds_masked = build_rgb_ds("YES");
        cfg.deidentify_dataset(&mut ds_masked, true);
        let out = ds_masked.element(tags::PIXEL_DATA).unwrap().to_bytes().unwrap();
        // Top banner row 0 zeroed
        assert_eq!(&out[0..30], &[0u8; 30]);
        // Center rect (4,4) zeroed
        let idx_4_4 = (4 * 10 + 4) * 3;
        assert_eq!(&out[idx_4_4..idx_4_4 + 3], &[0u8; 3]);
        // Unmasked pixel (2,2) untouched
        let idx_2_2 = (2 * 10 + 2) * 3;
        assert_eq!(&out[idx_2_2..idx_2_2 + 3], &[200u8; 3]);
        // Bottom banner row 9 zeroed
        let row_9 = 9 * 10 * 3;
        assert_eq!(&out[row_9..row_9 + 30], &[0u8; 30]);
        assert_eq!(
            opt_clean_str(&ds_masked, Tag(0x0028, 0x0301)).as_deref(),
            Some("NO")
        );
        let DicomValue::Sequence(seq) = ds_masked.element(Tag(0x0012, 0x0064)).unwrap().value()
        else {
            panic!("expected CID 7050 sequence");
        };
        let codes: Vec<String> = seq
            .items()
            .iter()
            .filter_map(|it| opt_clean_str(it, Tag(0x0008, 0x0100)))
            .collect();
        assert!(codes.contains(&"113101".to_string()));

        // U8-backed 16-bit multi-frame dataset also masks across frames
        let mut ds_u16_bytes = InMemDicomObject::new_empty();
        ds_u16_bytes.put_element(DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(4u16)));
        ds_u16_bytes.put_element(DataElement::new(
            tags::COLUMNS,
            VR::US,
            PrimitiveValue::from(4u16),
        ));
        ds_u16_bytes.put_element(DataElement::new(
            tags::SAMPLES_PER_PIXEL,
            VR::US,
            PrimitiveValue::from(1u16),
        ));
        ds_u16_bytes.put_element(DataElement::new(
            tags::BITS_ALLOCATED,
            VR::US,
            PrimitiveValue::from(16u16),
        ));
        ds_u16_bytes.put_element(DataElement::new(
            tags::NUMBER_OF_FRAMES,
            VR::IS,
            PrimitiveValue::from("2"),
        ));
        ds_u16_bytes.put_element(DataElement::new(
            tags::PIXEL_DATA,
            VR::OW,
            PrimitiveValue::U8(vec![0xABu8; 2 * 4 * 4 * 2].into()),
        ));
        let mut rect_cfg = DeidConfig::enabled_with_salt("px-salt");
        rect_cfg.mask_pixel_rects.push(PixelMaskRect {
            x: 0,
            y: 0,
            width: 2,
            height: 1,
        });
        rect_cfg.deidentify_dataset(&mut ds_u16_bytes, true);
        let u16_out = ds_u16_bytes
            .element(tags::PIXEL_DATA)
            .unwrap()
            .to_bytes()
            .unwrap();
        assert_eq!(&u16_out[0..4], &[0u8; 4]);
        assert_eq!(&u16_out[4..6], &[0xAB, 0xAB]);
        let frame2_off = 4 * 4 * 2;
        assert_eq!(&u16_out[frame2_off..frame2_off + 4], &[0u8; 4]);
        assert_eq!(&u16_out[frame2_off + 4..frame2_off + 6], &[0xAB, 0xAB]);

        // Policy validation rejects zero width/height and out-of-range banner pct
        assert!(parse_pixel_mask_rect("0,0,0,10").is_err());
        assert!(parse_pixel_mask_rect("1,2,3").is_err());
        let bad_pct = DeidPolicyFile::from_json_str(r#"{"auto_mask_burned_in_banner_pct": 80}"#).unwrap();
        assert!(bad_pct.apply_to_config(&mut DeidConfig::default()).is_err());
    }
}
