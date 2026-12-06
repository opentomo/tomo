export interface SrFindingEntry {
  label: string;
  value: string;
  sliceZMm: number | null;
  badges: string[];
}

export interface StudySrReportSummary {
  totalReports: number;
  totalFindings: number;
  totalBadges: number;
  reports: Array<{
    seriesUid: string;
    seriesDescription: string;
    srText: string;
    entries: SrFindingEntry[];
  }>;
}

const Z_COORD_RE = /z\s*=\s*(-?\d+(?:\.\d+)?)\s*mm/i;
const RADS_BADGE_RE = /\b(?:Lung-RADS|BI-RADS|PI-RADS|LI-RADS|TI-RADS)\s+[0-9A-Za-z+-]+\b/gi;
const UNIT_BADGE_RE =
  /(?:^|[^0-9A-Za-z.-])(\d+(?:\.\d+)?\s*(?:mm\^?2|cm\^?2|cm²|mm|cm|mL|ml)|-?\d+(?:\.\d+)?\s*HU)\b/gi;

export function extractMeasurementBadges(text: string): string[] {
  const badges: string[] = [];
  const seen = new Set<string>();
  const pushBadge = (raw: string) => {
    const clean = raw.replace(/\s+/g, ' ').trim();
    if (!clean) return;
    const key = clean.toLowerCase();
    if (!seen.has(key)) {
      seen.add(key);
      badges.push(clean);
    }
  };

  for (const m of text.matchAll(RADS_BADGE_RE)) {
    pushBadge(m[0]);
  }
  for (const m of text.matchAll(UNIT_BADGE_RE)) {
    if (m[1]) {
      pushBadge(m[1]);
    }
  }
  return badges;
}

export function parseSrReportSections(srText: string): SrFindingEntry[] {
  const normalized = srText.trim();
  if (!normalized) return [];

  const rawSegments: string[] = [];
  for (const line of normalized.split(/\r?\n/)) {
    for (const part of line.split(/;\s+/)) {
      const cleaned = part.trim();
      if (cleaned) {
        rawSegments.push(cleaned);
      }
    }
  }

  return rawSegments.map((segment) => {
    const zMatch = Z_COORD_RE.exec(segment);
    const parsedZ = zMatch ? Number(zMatch[1]) : Number.NaN;
    const sliceZMm = Number.isFinite(parsedZ) ? parsedZ : null;

    const colonIdx = segment.indexOf(': ');
    if (colonIdx > 0 && colonIdx < segment.length - 2) {
      const label = segment.slice(0, colonIdx).trim() || 'Finding';
      const value = segment.slice(colonIdx + 2).trim();
      return {
        label,
        value,
        sliceZMm,
        badges: extractMeasurementBadges(value),
      };
    }

    return {
      label: 'Finding',
      value: segment,
      sliceZMm,
      badges: extractMeasurementBadges(segment),
    };
  });
}

export function collectStudySrSummary(
  srSeriesList: ReadonlyArray<{
    series_instance_uid: string;
    series_description: string;
    sr_text: string;
  }>,
): StudySrReportSummary {
  let totalFindings = 0;
  let totalBadges = 0;
  const reports = srSeriesList.map((sr) => {
    const entries = parseSrReportSections(sr.sr_text);
    totalFindings += entries.length;
    for (const entry of entries) {
      totalBadges += entry.badges.length;
    }
    return {
      seriesUid: sr.series_instance_uid,
      seriesDescription: sr.series_description,
      srText: sr.sr_text,
      entries,
    };
  });
  return {
    totalReports: reports.length,
    totalFindings,
    totalBadges,
    reports,
  };
}

export function findNearestSliceIndexForZ(
  frames: ReadonlyArray<{ ipp_z: number }>,
  targetZMm: number,
): number | null {
  if (!Number.isFinite(targetZMm) || frames.length === 0) {
    return null;
  }

  let bestIdx: number | null = null;
  let bestDist = Number.POSITIVE_INFINITY;
  for (let i = 0; i < frames.length; i += 1) {
    const z = frames[i]?.ipp_z;
    if (!Number.isFinite(z)) continue;
    const dist = Math.abs(z - targetZMm);
    if (dist < bestDist) {
      bestDist = dist;
      bestIdx = i;
    }
  }
  return bestIdx;
}
