export interface DicomTagRow {
  /** Formatted `(GGGG,EEEE)` group/element tag string. */
  tag: string;
  /** Raw 8-hex uppercase DICOM JSON key, e.g. `00100010`. */
  rawTag: string;
  /** Value Representation code, e.g. `PN`, `CS`, `DS`, `SQ`. */
  vr: string;
  /** Human-readable PS3.6 keyword when known, or `Unknown`. */
  keyword: string;
  /** Display-formatted tag value summary. */
  value: string;
}

export const DICOM_TAG_KEYWORDS: Record<string, string> = {
  '00020002': 'MediaStorageSOPClassUID',
  '00020003': 'MediaStorageSOPInstanceUID',
  '00020010': 'TransferSyntaxUID',
  '00080005': 'SpecificCharacterSet',
  '00080008': 'ImageType',
  '00080016': 'SOPClassUID',
  '00080018': 'SOPInstanceUID',
  '00080020': 'StudyDate',
  '00080021': 'SeriesDate',
  '00080023': 'ContentDate',
  '00080030': 'StudyTime',
  '00080031': 'SeriesTime',
  '00080050': 'AccessionNumber',
  '00080060': 'Modality',
  '00080070': 'Manufacturer',
  '00080080': 'InstitutionName',
  '00080090': 'ReferringPhysicianName',
  '00081030': 'StudyDescription',
  '0008103E': 'SeriesDescription',
  '00081090': 'ManufacturerModelName',
  '00100010': 'PatientName',
  '00100020': 'PatientID',
  '00100030': 'PatientBirthDate',
  '00100040': 'PatientSex',
  '00101010': 'PatientAge',
  '00180015': 'BodyPartExamined',
  '00180050': 'SliceThickness',
  '00180060': 'KVP',
  '00180080': 'RepetitionTime',
  '00180081': 'EchoTime',
  '00180087': 'MagneticFieldStrength',
  '00180088': 'SpacingBetweenSlices',
  '00181030': 'ProtocolName',
  '00181100': 'ReconstructionDiameter',
  '00181120': 'GantryDetectorTilt',
  '00181151': 'XRayTubeCurrent',
  '00185100': 'PatientPosition',
  '0020000D': 'StudyInstanceUID',
  '0020000E': 'SeriesInstanceUID',
  '00200010': 'StudyID',
  '00200011': 'SeriesNumber',
  '00200012': 'AcquisitionNumber',
  '00200013': 'InstanceNumber',
  '00200032': 'ImagePositionPatient',
  '00200037': 'ImageOrientationPatient',
  '00200052': 'FrameOfReferenceUID',
  '00201041': 'SliceLocation',
  '00280002': 'SamplesPerPixel',
  '00280004': 'PhotometricInterpretation',
  '00280008': 'NumberOfFrames',
  '00280010': 'Rows',
  '00280011': 'Columns',
  '00280030': 'PixelSpacing',
  '00280100': 'BitsAllocated',
  '00280101': 'BitsStored',
  '00280102': 'HighBit',
  '00280103': 'PixelRepresentation',
  '00281050': 'WindowCenter',
  '00281051': 'WindowWidth',
  '00281052': 'RescaleIntercept',
  '00281053': 'RescaleSlope',
  '0040A491': 'CompletionFlag',
  '0040A493': 'VerificationFlag',
  '00620001': 'SegmentationType',
  '00620002': 'SegmentSequence',
  '7FE00010': 'PixelData',
};

/** Formats an 8-character DICOM JSON tag key into `(GGGG,EEEE)`. */
export function formatDicomTagId(rawTag: string): string {
  const clean = rawTag.trim().toUpperCase();
  if (/^[0-9A-F]{8}$/.test(clean)) {
    return `(${clean.slice(0, 4)},${clean.slice(4, 8)})`;
  }
  return clean;
}

function formatSingleDicomItem(item: unknown): string {
  if (item === null || item === undefined) {
    return '';
  }
  if (typeof item === 'string' || typeof item === 'number' || typeof item === 'boolean') {
    return String(item);
  }
  if (typeof item === 'object') {
    const obj = item as Record<string, unknown>;
    if (typeof obj.Alphabetic === 'string') {
      return obj.Alphabetic;
    }
    if (typeof obj.Ideographic === 'string') {
      return obj.Ideographic;
    }
    if (typeof obj.Phonetic === 'string') {
      return obj.Phonetic;
    }
    try {
      return JSON.stringify(obj);
    } catch {
      return '[Object]';
    }
  }
  return String(item);
}

/** Formats a PS3.18 DICOM JSON attribute entry (`{ vr, Value, ... }`) into display text. */
export function formatDicomJsonValue(entry: unknown): string {
  if (!entry || typeof entry !== 'object') {
    return '(empty)';
  }
  const obj = entry as Record<string, unknown>;
  const vr = typeof obj.vr === 'string' ? obj.vr.toUpperCase() : '';
  if (Array.isArray(obj.Value)) {
    if (obj.Value.length === 0) {
      return '(empty)';
    }
    if (vr === 'SQ') {
      return `[${obj.Value.length} sequence item${obj.Value.length === 1 ? '' : 's'}]`;
    }
    const formatted = obj.Value.map(formatSingleDicomItem).filter((s) => s.length > 0);
    return formatted.length > 0 ? formatted.join(' \\ ') : '(empty)';
  }
  if (typeof obj.InlineBinary === 'string') {
    return `[InlineBinary (${obj.InlineBinary.length} chars b64)]`;
  }
  if (typeof obj.BulkDataURI === 'string') {
    return `[BulkDataURI: ${obj.BulkDataURI}]`;
  }
  return '(empty)';
}

/** Extracts sorted display rows from a single PS3.18 DICOM JSON object. */
export function extractDicomTagRows(doc: Record<string, unknown>): DicomTagRow[] {
  const rows: DicomTagRow[] = [];
  for (const [rawKey, rawEntry] of Object.entries(doc)) {
    const rawTag = rawKey.trim().toUpperCase();
    const entryObj =
      rawEntry && typeof rawEntry === 'object'
        ? (rawEntry as Record<string, unknown>)
        : undefined;
    const vr = entryObj && typeof entryObj.vr === 'string' ? entryObj.vr : '--';
    rows.push({
      tag: formatDicomTagId(rawTag),
      rawTag,
      vr,
      keyword: DICOM_TAG_KEYWORDS[rawTag] ?? 'Private / Unmapped',
      value: formatDicomJsonValue(rawEntry),
    });
  }
  rows.sort((a, b) => a.rawTag.localeCompare(b.rawTag));
  return rows;
}

/** Filters extracted DICOM tag rows case-insensitively by tag, keyword, VR, or value. */
export function filterDicomTagRows(rows: DicomTagRow[], query: string): DicomTagRow[] {
  const trimmed = query.trim().toLowerCase();
  if (!trimmed) {
    return rows;
  }
  return rows.filter(
    (row) =>
      row.tag.toLowerCase().includes(trimmed) ||
      row.rawTag.toLowerCase().includes(trimmed) ||
      row.vr.toLowerCase().includes(trimmed) ||
      row.keyword.toLowerCase().includes(trimmed) ||
      row.value.toLowerCase().includes(trimmed),
  );
}
