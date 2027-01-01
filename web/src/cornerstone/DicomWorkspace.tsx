import { type FormEvent, useCallback, useEffect, useId, useMemo, useRef, useState } from 'react';
import {
  Enums,
  eventTarget,
  RenderingEngine,
  setVolumesForViewports,
  type Types,
  volumeLoader,
} from '@cornerstonejs/core';
import {
  annotation,
  BidirectionalTool,
  CrosshairsTool,
  EllipticalROITool,
  Enums as ToolEnums,
  LengthTool,
  PanTool,
  StackScrollTool,
  ToolGroupManager,
  TrackballRotateTool,
  WindowLevelTool,
  ZoomTool,
} from '@cornerstonejs/tools';
import {
  apiFetch,
  buildWadoRsSeriesMetadataUrl,
  buildWadoUriInstanceUrl,
  computeVoiRange,
  createMeasurementSrDicom,
  createMeasurementSrDirect,
  createSeriesPresentationState,
  type EncapsulatedPdfSummary,
  fetchEncapsulatedPdfBlob,
  fetchFramesManifest,
  fetchInstanceWadoMetadata,
  fetchSeriesMetadata,
  fetchSeriesPresentationStates,
  fetchSeriesRtStructs,
  fetchSeriesSegmentations,
  fetchSimilarFrames,
  fetchStudyDocuments,
  type FrameDescriptor,
  getPresetsForModality,
  type GspsSummary,
  type GspsTextAnnotation,
  projectRtPointToPixel,
  type RtStructSummary,
  type SegmentationMetadata,
  type SeriesSummary,
  type SimilarFrameHit,
  stowDicomParts,
  updateSeriesTags,
  uploadSeriesEncapsulatedPdf,
} from '../api/client';
import { getCompareSyncBasis, resolveCompareSliceIndex } from './compareSync';
import {
  findPriorSeriesMatches,
  formatDicomDateIso,
  formatPriorDeltaLabel,
} from './priorPairing';
import {
  CINE_FPS_OPTIONS,
  clampCineFps,
  type CinePlayMode,
  nextCineSliceIndex,
} from './cine';
import { extractDicomTagRows, filterDicomTagRows } from './dicomTags';
import { WsiViewerPanel } from './WsiViewerPanel';
import {
  computeIntensityHistogram,
  type IntensityHistogramResult,
  windowRangeFraction,
} from './histogram';
import { initCornerstoneOnce, prepareSeriesImageIds, type ToolMode } from './init';
import {
  collectMeasurementsForSeries,
  formatMeasurementSummary,
  type SerializedMeasurement,
} from './measurements';
import {
  clampSlabThicknessMm,
  DEFAULT_MPR_SLAB_THICKNESS_MM,
  getMprProjectionLabel,
  isSlabProjectionMode,
  MAX_MPR_SLAB_THICKNESS_MM,
  MIN_MPR_SLAB_THICKNESS_MM,
  MPR_PROJECTION_MODES,
  type MprProjectionMode,
} from './mprProjection';
import {
  buildSegVolumeLayers,
  compositeSegMasksRgba,
  extractMultipartFirstPart,
  findMatchingSegFrames,
  resliceSegVolumesToCanvasRgba,
  type SegSegmentVolume,
} from './segOverlay';
import { collectStudySrSummary, findNearestSliceIndexForZ } from './srReport';
import {
  getApplicableProtocols,
  matchHangingProtocol,
} from './hangingProtocols';
import {
  getDefaultVolume3dPreset,
  getVolume3dPresetLabel,
  getVolume3dPresetsForModality,
  type Volume3dPresetId,
} from './volume3d';
import { isEditableEventTarget, resolveWorkstationShortcut } from './workstationShortcuts';

function resolveCornerstoneBlendMode(mode: MprProjectionMode): Enums.BlendModes {
  switch (mode) {
    case 'composite':
      return Enums.BlendModes.COMPOSITE;
    case 'mip':
      return Enums.BlendModes.MAXIMUM_INTENSITY_BLEND;
    case 'minip':
      return Enums.BlendModes.MINIMUM_INTENSITY_BLEND;
    case 'average':
      return Enums.BlendModes.AVERAGE_INTENSITY_BLEND;
  }
}

interface DicomWorkspaceProps {
  series: SeriesSummary | null;
  siblingSeries: SeriesSummary[];
  allImagingSeries?: SeriesSummary[];
  availableTags?: string[];
  onSelectSeries: (series: SeriesSummary) => void;
  onNavigateToSlice?: (seriesUid: string, sliceSortIndex: number) => void;
  requestedSliceIndex?: number | null;
  onConsumedRequestedSlice?: () => void;
  requestedCompareSeriesUid?: string | null;
  onConsumedRequestedCompare?: () => void;
  deidentifyEnabled?: boolean;
  canAnnotate?: boolean;
  onCatalogUpdated?: () => Promise<void> | void;
}

type ViewMode = 'stack' | 'mpr' | 'vr' | 'compare';

const COHORT_TAG_PATTERN = /^[a-z0-9][a-z0-9._-]{0,47}$/;

const TOOL_NAME_BY_MODE: Record<ToolMode, string> = {
  WindowLevel: WindowLevelTool.toolName,
  Pan: PanTool.toolName,
  Zoom: ZoomTool.toolName,
  Length: LengthTool.toolName,
  Bidirectional: BidirectionalTool.toolName,
  EllipticalROI: EllipticalROITool.toolName,
  Crosshairs: CrosshairsTool.toolName,
};

const ALL_PRIMARY_TOOLS: ToolMode[] = [
  'WindowLevel',
  'Pan',
  'Zoom',
  'Length',
  'Bidirectional',
  'EllipticalROI',
  'Crosshairs',
];

function applyActiveTool(toolGroupId: string, active: ToolMode, mode: ViewMode): void {
  const tg = ToolGroupManager.getToolGroup(toolGroupId);
  if (!tg || mode === 'vr') return;

  for (const key of ALL_PRIMARY_TOOLS) {
    if (key === 'Crosshairs' && mode !== 'mpr') continue;
    const name = TOOL_NAME_BY_MODE[key];
    if (key === active) {
      tg.setToolActive(name, {
        bindings: [{ mouseButton: ToolEnums.MouseBindings.Primary }],
      });
    } else if (key === 'Zoom') {
      tg.setToolActive(name, {
        bindings: [{ mouseButton: ToolEnums.MouseBindings.Secondary }],
      });
    } else if (key === 'Pan') {
      tg.setToolActive(name, {
        bindings: [{ mouseButton: ToolEnums.MouseBindings.Auxiliary }],
      });
    } else {
      tg.setToolPassive(name);
    }
  }
}

const EMPTY_FRAMES: FrameDescriptor[] = [];
const EMPTY_SEGMENTATIONS: SegmentationMetadata[] = [];
const EMPTY_PRESENTATION_STATES: GspsSummary[] = [];
const EMPTY_RTSTRUCTS: RtStructSummary[] = [];
const EMPTY_DOCUMENTS: EncapsulatedPdfSummary[] = [];

interface SliceGeometry {
  ipp: [number, number, number];
  iop: [number, number, number, number, number, number];
  rowSpacingMm: number;
  colSpacingMm: number;
  rows: number;
  cols: number;
}

function readNumArray(meta: Record<string, unknown>, tag: string): number[] | null {
  const entry = meta[tag] as { Value?: unknown[] } | undefined;
  if (!Array.isArray(entry?.Value)) return null;
  const nums = entry.Value.map((v) => Number(v)).filter((n) => Number.isFinite(n));
  return nums.length > 0 ? nums : null;
}

function readStrFirst(meta: Record<string, unknown>, tag: string): string | null {
  const entry = meta[tag] as { Value?: unknown[] } | undefined;
  if (!Array.isArray(entry?.Value) || entry.Value.length === 0) return null;
  const val = entry.Value[0];
  return typeof val === 'string' && val.trim() ? val.trim() : null;
}

function extractFrameGeometries(
  metaList: Record<string, unknown>[],
  fallbackRows: number,
  fallbackCols: number,
  fallbackRowSpacing: number,
  fallbackColSpacing: number,
): Record<string, SliceGeometry> {
  const map: Record<string, SliceGeometry> = {};
  for (const meta of metaList) {
    const sop = readStrFirst(meta, '00080018');
    if (!sop) continue;
    const ippArr = readNumArray(meta, '00200032');
    const iopArr = readNumArray(meta, '00200037');
    const psArr = readNumArray(meta, '00280030');
    const rowsArr = readNumArray(meta, '00280010');
    const colsArr = readNumArray(meta, '00280011');
    const ipp: [number, number, number] =
      ippArr && ippArr.length >= 3 ? [ippArr[0], ippArr[1], ippArr[2]] : [0, 0, 0];
    const iop: [number, number, number, number, number, number] =
      iopArr && iopArr.length >= 6
        ? [iopArr[0], iopArr[1], iopArr[2], iopArr[3], iopArr[4], iopArr[5]]
        : [1, 0, 0, 0, 1, 0];
    const rowSpacingMm = psArr && psArr[0] > 0 ? psArr[0] : Math.max(fallbackRowSpacing, 1e-3);
    const colSpacingMm =
      psArr && psArr.length >= 2 && psArr[1] > 0
        ? psArr[1]
        : psArr && psArr[0] > 0
          ? psArr[0]
          : Math.max(fallbackColSpacing, 1e-3);
    map[sop] = {
      ipp,
      iop,
      rowSpacingMm,
      colSpacingMm,
      rows: rowsArr && rowsArr[0] > 0 ? rowsArr[0] : Math.max(fallbackRows, 1),
      cols: colsArr && colsArr[0] > 0 ? colsArr[0] : Math.max(fallbackCols, 1),
    };
  }
  return map;
}

export function DicomWorkspace({
  series,
  siblingSeries,
  allImagingSeries = [],
  availableTags = [],
  onSelectSeries,
  onNavigateToSlice,
  requestedSliceIndex,
  onConsumedRequestedSlice,
  requestedCompareSeriesUid,
  onConsumedRequestedCompare,
  deidentifyEnabled = false,
  canAnnotate = true,
  onCatalogUpdated,
}: DicomWorkspaceProps) {
  const rawUid = useId().replace(/:/g, '_');
  const headerTitleId = useId();
  const headerFilterId = useId();
  const engineId = `lance_engine_${rawUid}`;
  const toolGroupId = `lance_tg_${rawUid}`;

  const [viewMode, setViewMode] = useState<ViewMode>('stack');
  const [toolMode, setToolMode] = useState<ToolMode>('WindowLevel');
  const [presetId, setPresetId] = useState<string>('auto');
  const [mprProjectionMode, setMprProjectionMode] = useState<MprProjectionMode>('composite');
  const [mprSlabThicknessMm, setMprSlabThicknessMm] = useState<number>(
    DEFAULT_MPR_SLAB_THICKNESS_MM,
  );
  const [vrPreset, setVrPreset] = useState<Volume3dPresetId>(() =>
    getDefaultVolume3dPreset(series?.modality, series?.body_part_examined),
  );
  const [selectedProtocolId, setSelectedProtocolId] = useState<string>(() =>
    series ? matchHangingProtocol(series).id : 'default-stack',
  );
  const [protocolStatus, setProtocolStatus] = useState<string | null>(null);
  const [wadoCopyStatus, setWadoCopyStatus] = useState<string>('');
  const wadoCopyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [compareSeriesUid, setCompareSeriesUid] = useState<string>('');
  const [syncScroll, setSyncScroll] = useState<boolean>(true);
  const [syncWl, setSyncWl] = useState<boolean>(false);
  const [compareFrames, setCompareFrames] = useState<FrameDescriptor[]>(EMPTY_FRAMES);
  const [compareSliceIndex, setCompareSliceIndex] = useState<number>(0);
  const [seriesData, setSeriesData] = useState<{
    seriesUid: string | null;
    frames: FrameDescriptor[];
    segmentations: SegmentationMetadata[];
    presentationStates: GspsSummary[];
    rtstructs: RtStructSummary[];
    documents: EncapsulatedPdfSummary[];
    frameGeometries: Record<string, SliceGeometry>;
  }>({
    seriesUid: null,
    frames: EMPTY_FRAMES,
    segmentations: EMPTY_SEGMENTATIONS,
    presentationStates: EMPTY_PRESENTATION_STATES,
    rtstructs: EMPTY_RTSTRUCTS,
    documents: EMPTY_DOCUMENTS,
    frameGeometries: {},
  });
  const isSeriesDataCurrent =
    Boolean(series) && seriesData.seriesUid === series!.series_instance_uid;
  const frames = isSeriesDataCurrent ? seriesData.frames : EMPTY_FRAMES;
  const segmentations = isSeriesDataCurrent
    ? seriesData.segmentations
    : EMPTY_SEGMENTATIONS;
  const presentationStates = isSeriesDataCurrent
    ? seriesData.presentationStates
    : EMPTY_PRESENTATION_STATES;
  const rtstructs = isSeriesDataCurrent ? seriesData.rtstructs : EMPTY_RTSTRUCTS;
  const documents = isSeriesDataCurrent ? seriesData.documents : EMPTY_DOCUMENTS;
  const frameGeometries = isSeriesDataCurrent ? seriesData.frameGeometries : {};
  const [sliceIndex, setSliceIndex] = useState<number>(0);
  const [loadStatus, setLoadStatus] = useState<string>('Select a series to load');
  const [loadError, setLoadError] = useState<string | null>(null);
  const [showSimilar, setShowSimilar] = useState<boolean>(false);
  const [similarLoading, setSimilarLoading] = useState<boolean>(false);
  const [similarError, setSimilarError] = useState<string | null>(null);
  const [similarHits, setSimilarHits] = useState<SimilarFrameHit[]>([]);
  const [segOverlayEnabled, setSegOverlayEnabled] = useState<boolean>(false);
  const [hiddenSegments, setHiddenSegments] = useState<Record<number, boolean>>({});
  const [segOpacity, setSegOpacity] = useState<number>(0.65);
  const [mprSegRevision, setMprSegRevision] = useState<number>(0);

  const [showMeasurements, setShowMeasurements] = useState<boolean>(false);
  const [measurements, setMeasurements] = useState<SerializedMeasurement[]>([]);
  const [measurementLabels, setMeasurementLabels] = useState<Record<string, string>>({});
  const [findingsNote, setFindingsNote] = useState<string>('');
  const [savingSr, setSavingSr] = useState<boolean>(false);
  const [srSaveStatus, setSrSaveStatus] = useState<string | null>(null);
  const [showReports, setShowReports] = useState<boolean>(false);
  const [reportCopyStatus, setReportCopyStatus] = useState<string | null>(null);
  const [showTags, setShowTags] = useState<boolean>(false);
  const [localTags, setLocalTags] = useState<string[]>(() => series?.cohort_tags ?? []);
  const [tagInput, setTagInput] = useState<string>('');
  const [tagInteracted, setTagInteracted] = useState<boolean>(false);
  const [tagsSaving, setTagsSaving] = useState<boolean>(false);
  const [tagError, setTagError] = useState<string | null>(null);
  const [tagStatus, setTagStatus] = useState<string | null>(null);
  const [showHeaderInspector, setShowHeaderInspector] = useState<boolean>(false);
  const [headerFilter, setHeaderFilter] = useState<string>('');
  const [headerLoading, setHeaderLoading] = useState<boolean>(false);
  const [headerError, setHeaderError] = useState<string | null>(null);
  const [headerDoc, setHeaderDoc] = useState<Record<string, unknown> | null>(null);
  const [headerCopyStatus, setHeaderCopyStatus] = useState<string | null>(null);
  const [mprFocalPoint, setMprFocalPoint] = useState<[number, number, number] | null>(null);
  const [cinePlaying, setCinePlaying] = useState<boolean>(false);
  const [cineFps, setCineFps] = useState<number>(8);
  const [cineMode, setCineMode] = useState<CinePlayMode>('loop');
  const [showHistogram, setShowHistogram] = useState<boolean>(false);
  const [histogramData, setHistogramData] = useState<IntensityHistogramResult | null>(null);
  const [showGsps, setShowGsps] = useState<boolean>(false);
  const [activeGspsId, setActiveGspsId] = useState<string | null>(null);
  const [gspsInverted, setGspsInverted] = useState<boolean>(false);
  const [gspsRotationDeg, setGspsRotationDeg] = useState<number>(0);
  const [gspsFlipH, setGspsFlipH] = useState<boolean>(false);
  const [activeGspsAnnotations, setActiveGspsAnnotations] = useState<GspsTextAnnotation[]>([]);
  const [gspsLabel, setGspsLabel] = useState<string>('CLINICAL_VIEW');
  const [gspsDesc, setGspsDesc] = useState<string>('');
  const [gspsNote, setGspsNote] = useState<string>('');
  const [gspsSaving, setGspsSaving] = useState<boolean>(false);
  const [gspsError, setGspsError] = useState<string | null>(null);
  const [gspsStatus, setGspsStatus] = useState<string | null>(null);
  const [showRtStructs, setShowRtStructs] = useState<boolean>(false);
  const [hiddenRtRois, setHiddenRtRois] = useState<Record<string, boolean>>({});
  const [rtFillOpacity, setRtFillOpacity] = useState<number>(0.18);
  const [showDocuments, setShowDocuments] = useState<boolean>(false);
  const [pdfBlobUrl, setPdfBlobUrl] = useState<string | null>(null);
  const [pdfLoadError, setPdfLoadError] = useState<string | null>(null);
  const [pdfTitleInput, setPdfTitleInput] = useState<string>('Clinical Report');
  const [pdfUploading, setPdfUploading] = useState<boolean>(false);
  const [pdfUploadStatus, setPdfUploadStatus] = useState<string | null>(null);
  const [pdfUploadError, setPdfUploadError] = useState<string | null>(null);

  const toolbarRef = useRef<HTMLDivElement | null>(null);
  const stackElRef = useRef<HTMLDivElement | null>(null);
  const compareLeftElRef = useRef<HTMLDivElement | null>(null);
  const compareRightElRef = useRef<HTMLDivElement | null>(null);
  const tagInputRef = useRef<HTMLInputElement | null>(null);
  const headerCacheRef = useRef<Map<string, Record<string, unknown>>>(new Map());
  const segCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const segMaskCacheRef = useRef<Map<string, Uint8Array>>(new Map());
  const axialElRef = useRef<HTMLDivElement | null>(null);
  const sagittalElRef = useRef<HTMLDivElement | null>(null);
  const coronalElRef = useRef<HTMLDivElement | null>(null);
  const vrElRef = useRef<HTMLDivElement | null>(null);
  const mprSegAxialCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const mprSegSagittalCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const mprSegCoronalCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const mprSegVolumesRef = useRef<SegSegmentVolume[]>([]);
  const engineRef = useRef<RenderingEngine | null>(null);
  const viewportIdsRef = useRef<string[]>([]);
  const imageIdsRef = useRef<string[]>([]);
  const compareSyncingRef = useRef<boolean>(false);
  const syncScrollRef = useRef<boolean>(syncScroll);
  const syncWlRef = useRef<boolean>(syncWl);
  const cineDirRef = useRef<1 | -1>(1);
  const sliceIndexRef = useRef<number>(sliceIndex);

  useEffect(() => {
    sliceIndexRef.current = sliceIndex;
  }, [sliceIndex]);

  useEffect(() => {
    setCinePlaying(false);
    cineDirRef.current = 1;
  }, [series?.series_instance_uid]);

  useEffect(() => {
    syncScrollRef.current = syncScroll;
  }, [syncScroll]);

  useEffect(() => {
    syncWlRef.current = syncWl;
  }, [syncWl]);

  const compareCandidates = useMemo(
    () =>
      allImagingSeries.filter(
        (s) =>
          s.frame_count > 0 &&
          s.modality !== 'SEG' &&
          s.modality !== 'PR' &&
          s.series_instance_uid !== series?.series_instance_uid,
      ),
    [allImagingSeries, series?.series_instance_uid],
  );

  const priorMatches = useMemo(
    () => (series ? findPriorSeriesMatches(series, allImagingSeries) : []),
    [series, allImagingSeries],
  );
  const bestPrior = priorMatches[0] ?? null;
  const priorUidSet = useMemo(
    () => new Set(priorMatches.map((m) => m.series.series_instance_uid)),
    [priorMatches],
  );
  const otherCompareCandidates = useMemo(
    () => compareCandidates.filter((c) => !priorUidSet.has(c.series_instance_uid)),
    [compareCandidates, priorUidSet],
  );

  const compareSeries = useMemo(
    () =>
      compareCandidates.find((s) => s.series_instance_uid === compareSeriesUid) ??
      bestPrior?.series ??
      compareCandidates[0] ??
      null,
    [compareCandidates, compareSeriesUid, bestPrior],
  );

  const activePriorMatch = useMemo(
    () =>
      compareSeries
        ? (priorMatches.find(
            (m) => m.series.series_instance_uid === compareSeries.series_instance_uid,
          ) ?? null)
        : null,
    [compareSeries, priorMatches],
  );

  const activeCompareSeriesUid =
    viewMode === 'compare' ? (compareSeries?.series_instance_uid ?? '') : '';

  useEffect(() => {
    setLocalTags(series?.cohort_tags ?? []);
  }, [series?.series_instance_uid, series?.cohort_tags]);

  useEffect(() => {
    if (series && !series.is_volumetric && (viewMode === 'mpr' || viewMode === 'vr')) {
      setViewMode('stack');
      if (toolMode === 'Crosshairs') {
        setToolMode('WindowLevel');
      }
    }
    if (viewMode === 'compare' && compareCandidates.length === 0) {
      setViewMode('stack');
    }
    setPresetId('auto');
    if (series) {
      setVrPreset(getDefaultVolume3dPreset(series.modality, series.body_part_examined));
      setSelectedProtocolId(matchHangingProtocol(series).id);
    }
    setProtocolStatus(null);
    setSeriesData({
      seriesUid: null,
      frames: EMPTY_FRAMES,
      segmentations: EMPTY_SEGMENTATIONS,
      presentationStates: EMPTY_PRESENTATION_STATES,
      rtstructs: EMPTY_RTSTRUCTS,
      documents: EMPTY_DOCUMENTS,
      frameGeometries: {},
    });
    setCompareFrames(EMPTY_FRAMES);
    setCompareSliceIndex(0);
    setSliceIndex(0);
    setShowSimilar(false);
    setSimilarHits([]);
    setSimilarError(null);
    setSegOverlayEnabled(false);
    setHiddenSegments({});
    setMprSegRevision(0);
    mprSegVolumesRef.current = [];
    segMaskCacheRef.current.clear();
    setShowMeasurements(false);
    setMeasurements([]);
    setMeasurementLabels({});
    setFindingsNote('');
    setSrSaveStatus(null);
    setShowReports(false);
    setReportCopyStatus(null);
    setShowTags(false);
    setTagInput('');
    setTagInteracted(false);
    setTagError(null);
    setTagStatus(null);
    setShowHeaderInspector(false);
    setHeaderFilter('');
    setHeaderLoading(false);
    setHeaderError(null);
    setHeaderDoc(null);
    setHeaderCopyStatus(null);
    setShowHistogram(false);
    setShowGsps(false);
    setActiveGspsId(null);
    setGspsInverted(false);
    setGspsRotationDeg(0);
    setGspsFlipH(false);
    setActiveGspsAnnotations([]);
    setGspsError(null);
    setGspsStatus(null);
    setShowRtStructs(false);
    setHiddenRtRois({});
    setShowDocuments(false);
    setPdfUploadStatus(null);
    setPdfUploadError(null);
    headerCacheRef.current.clear();
    setMprFocalPoint(null);
  }, [series?.series_instance_uid]);

  useEffect(() => {
    if (!requestedCompareSeriesUid) return;
    if (
      !compareCandidates.some((c) => c.series_instance_uid === requestedCompareSeriesUid)
    ) {
      return;
    }
    setCompareSeriesUid(requestedCompareSeriesUid);
    setSyncScroll(true);
    setSyncWl(true);
    setViewMode('compare');
    onConsumedRequestedCompare?.();
  }, [requestedCompareSeriesUid, compareCandidates, onConsumedRequestedCompare]);

  useEffect(() => {
    if (viewMode !== 'mpr' && toolMode === 'Crosshairs') {
      setToolMode('WindowLevel');
    }
  }, [viewMode, toolMode]);

  useEffect(() => {
    if (!series || series.modality !== 'DOC') {
      setPdfBlobUrl((prev) => {
        if (prev) URL.revokeObjectURL(prev);
        return null;
      });
      setPdfLoadError(null);
      return;
    }
    let cancelled = false;
    let createdUrl: string | null = null;
    const activeSeries = series;

    async function loadPdf() {
      setPdfLoadError(null);
      try {
        const docs = await fetchStudyDocuments(activeSeries.study_instance_uid);
        const match = docs.find((d) => d.series_instance_uid === activeSeries.series_instance_uid);
        if (!match) {
          if (!cancelled) setPdfLoadError('Encapsulated PDF metadata not found.');
          return;
        }
        const blob = await fetchEncapsulatedPdfBlob(
          match.study_instance_uid,
          match.series_instance_uid,
          match.sop_instance_uid,
        );
        if (cancelled) return;
        createdUrl = URL.createObjectURL(blob);
        setPdfBlobUrl((prev) => {
          if (prev) URL.revokeObjectURL(prev);
          return createdUrl;
        });
      } catch (err) {
        if (!cancelled) {
          setPdfLoadError(err instanceof Error ? err.message : 'Failed loading PDF');
        }
      }
    }

    void loadPdf();
    return () => {
      cancelled = true;
      if (createdUrl) {
        URL.revokeObjectURL(createdUrl);
      }
    };
  }, [series?.series_instance_uid, series?.study_instance_uid, series?.modality]);

  useEffect(() => {
    if (
      !series ||
      series.frame_count === 0 ||
      series.modality === 'DOC' ||
      series.modality === 'SM'
    ) {
      return;
    }

    let cancelled = false;
    let detachMprFocal: (() => void) | null = null;
    const activeSeries = series;

    async function mountViewports() {
      setLoadError(null);
      setLoadStatus(`Loading ${activeSeries.modality} metadata (${activeSeries.frame_count} frames)...`);

      try {
        await initCornerstoneOnce();
        const [metaList, manifest, segList, gspsList, rtList, docList] = await Promise.all([
          fetchSeriesMetadata(
            activeSeries.study_instance_uid,
            activeSeries.series_instance_uid,
          ),
          fetchFramesManifest(
            activeSeries.study_instance_uid,
            activeSeries.series_instance_uid,
          ),
          activeSeries.modality === 'SEG' ||
          activeSeries.modality === 'PR' ||
          activeSeries.modality === 'RTSTRUCT' ||
          activeSeries.modality === 'DOC'
            ? Promise.resolve([])
            : fetchSeriesSegmentations(
                activeSeries.study_instance_uid,
                activeSeries.series_instance_uid,
              ).catch(() => []),
          activeSeries.modality === 'SEG' ||
          activeSeries.modality === 'PR' ||
          activeSeries.modality === 'RTSTRUCT' ||
          activeSeries.modality === 'DOC'
            ? Promise.resolve([])
            : fetchSeriesPresentationStates(
                activeSeries.study_instance_uid,
                activeSeries.series_instance_uid,
              ).catch(() => []),
          activeSeries.modality === 'SEG' ||
          activeSeries.modality === 'PR' ||
          activeSeries.modality === 'RTSTRUCT' ||
          activeSeries.modality === 'DOC'
            ? Promise.resolve([])
            : fetchSeriesRtStructs(
                activeSeries.study_instance_uid,
                activeSeries.series_instance_uid,
              ).catch(() => []),
          activeSeries.modality === 'SEG' ||
          activeSeries.modality === 'PR' ||
          activeSeries.modality === 'RTSTRUCT' ||
          activeSeries.modality === 'DOC'
            ? Promise.resolve([])
            : fetchStudyDocuments(activeSeries.study_instance_uid).catch(() => []),
        ]);

        if (cancelled) return;

        setSeriesData({
          seriesUid: activeSeries.series_instance_uid,
          frames: manifest,
          segmentations: segList,
          presentationStates: gspsList,
          rtstructs: rtList,
          documents: docList,
          frameGeometries: extractFrameGeometries(
            metaList,
            activeSeries.rows,
            activeSeries.columns,
            activeSeries.spacing_y_mm,
            activeSeries.spacing_x_mm,
          ),
        });
        const imageIds = prepareSeriesImageIds(
          window.location.origin,
          activeSeries.study_instance_uid,
          activeSeries.series_instance_uid,
          metaList,
          manifest,
        );
        imageIdsRef.current = imageIds;
        if (imageIds.length === 0) {
          setLoadError('Series returned zero renderable image IDs.');
          return;
        }

        const existingTg = ToolGroupManager.getToolGroup(toolGroupId);
        if (existingTg) {
          ToolGroupManager.destroyToolGroup(toolGroupId);
        }
        const tg = ToolGroupManager.createToolGroup(toolGroupId);
        if (!tg) {
          throw new Error('Failed to create Cornerstone ToolGroup');
        }

        tg.addTool(WindowLevelTool.toolName);
        tg.addTool(PanTool.toolName);
        tg.addTool(ZoomTool.toolName);
        tg.addTool(StackScrollTool.toolName);
        tg.addTool(LengthTool.toolName);
        tg.addTool(BidirectionalTool.toolName);
        tg.addTool(EllipticalROITool.toolName);
        if (viewMode === 'mpr') {
          tg.addTool(CrosshairsTool.toolName, {
            getReferenceLineColor: (viewportId: string) => {
              if (viewportId === 'MPR_AXIAL') return '#38bdf8';
              if (viewportId === 'MPR_SAGITTAL') return '#facc15';
              if (viewportId === 'MPR_CORONAL') return '#34d399';
              return '#e2e8f0';
            },
          });
        }
        tg.setToolActive(StackScrollTool.toolName, {
          bindings: [{ mouseButton: ToolEnums.MouseBindings.Wheel }],
        });

        const engine = new RenderingEngine(engineId);
        engineRef.current = engine;

        if (viewMode === 'stack') {
          const el = stackElRef.current;
          if (!el) return;
          const vpId = 'STACK_AXIAL';
          viewportIdsRef.current = [vpId];

          engine.enableElement({
            viewportId: vpId,
            type: Enums.ViewportType.STACK,
            element: el,
            defaultOptions: { background: [0, 0, 0] },
          });
          tg.addViewport(vpId, engineId);
          applyActiveTool(toolGroupId, toolMode, 'stack');

          const stackVp = engine.getViewport(vpId) as Types.IStackViewport;
          const initialSlice =
            requestedSliceIndex !== null && requestedSliceIndex !== undefined
              ? Math.min(Math.max(0, requestedSliceIndex), imageIds.length - 1)
              : Math.min(Math.floor(imageIds.length / 3), imageIds.length - 1);
          setSliceIndex(initialSlice);

          const onNewImage = (evt: Event) => {
            const detail = (evt as CustomEvent<{ imageIdIndex?: number }>).detail;
            if (typeof detail?.imageIdIndex === 'number') {
              setSliceIndex(detail.imageIdIndex);
            }
          };
          el.addEventListener(Enums.Events.STACK_NEW_IMAGE, onNewImage);

          await stackVp.setStack(imageIds, initialSlice);
          if (cancelled) {
            el.removeEventListener(Enums.Events.STACK_NEW_IMAGE, onNewImage);
            return;
          }
          stackVp.setProperties({
            voiRange: computeVoiRange(
              activeSeries.window_center_default,
              activeSeries.window_width_default,
            ),
          });
          stackVp.render();
          setLoadStatus(
            `2D Stack ready (${imageIds.length} frames from Lance Blob V2)`,
          );
        } else if (viewMode === 'compare') {
          if (!compareSeries) {
            setViewMode('stack');
            return;
          }
          const leftEl = compareLeftElRef.current;
          const rightEl = compareRightElRef.current;
          if (!leftEl || !rightEl) return;

          const [cmpMeta, cmpManifest] = await Promise.all([
            fetchSeriesMetadata(
              compareSeries.study_instance_uid,
              compareSeries.series_instance_uid,
            ),
            fetchFramesManifest(
              compareSeries.study_instance_uid,
              compareSeries.series_instance_uid,
            ),
          ]);
          if (cancelled) return;

          setCompareFrames(cmpManifest);
          const compareImageIds = prepareSeriesImageIds(
            window.location.origin,
            compareSeries.study_instance_uid,
            compareSeries.series_instance_uid,
            cmpMeta,
            cmpManifest,
          );
          if (compareImageIds.length === 0) {
            setLoadError('Comparison series returned zero renderable image IDs.');
            return;
          }

          const vpLeft = 'COMPARE_LEFT';
          const vpRight = 'COMPARE_RIGHT';
          viewportIdsRef.current = [vpLeft, vpRight];

          engine.setViewports([
            {
              viewportId: vpLeft,
              type: Enums.ViewportType.STACK,
              element: leftEl,
              defaultOptions: { background: [0, 0, 0] },
            },
            {
              viewportId: vpRight,
              type: Enums.ViewportType.STACK,
              element: rightEl,
              defaultOptions: { background: [0, 0, 0] },
            },
          ]);
          tg.addViewport(vpLeft, engineId);
          tg.addViewport(vpRight, engineId);
          applyActiveTool(toolGroupId, toolMode, 'compare');

          const leftVp = engine.getViewport(vpLeft) as Types.IStackViewport;
          const rightVp = engine.getViewport(vpRight) as Types.IStackViewport;
          const initialLeft = Math.min(Math.max(0, sliceIndex), imageIds.length - 1);
          const initialRight = syncScrollRef.current
            ? resolveCompareSliceIndex(manifest, initialLeft, cmpManifest)
            : 0;
          setSliceIndex(initialLeft);
          setCompareSliceIndex(initialRight);

          const onLeftNewImage = (evt: Event) => {
            const detail = (evt as CustomEvent<{ imageIdIndex?: number }>).detail;
            if (typeof detail?.imageIdIndex !== 'number') return;
            const nextLeft = detail.imageIdIndex;
            setSliceIndex(nextLeft);
            if (!syncScrollRef.current || compareSyncingRef.current) return;
            const syncedRight = resolveCompareSliceIndex(manifest, nextLeft, cmpManifest);
            setCompareSliceIndex(syncedRight);
            compareSyncingRef.current = true;
            void rightVp.setImageIdIndex(syncedRight).finally(() => {
              compareSyncingRef.current = false;
            });
          };

          const onRightNewImage = (evt: Event) => {
            const detail = (evt as CustomEvent<{ imageIdIndex?: number }>).detail;
            if (typeof detail?.imageIdIndex !== 'number') return;
            const nextRight = detail.imageIdIndex;
            setCompareSliceIndex(nextRight);
            if (!syncScrollRef.current || compareSyncingRef.current) return;
            const syncedLeft = resolveCompareSliceIndex(cmpManifest, nextRight, manifest);
            setSliceIndex(syncedLeft);
            compareSyncingRef.current = true;
            void leftVp.setImageIdIndex(syncedLeft).finally(() => {
              compareSyncingRef.current = false;
            });
          };

          leftEl.addEventListener(Enums.Events.STACK_NEW_IMAGE, onLeftNewImage);
          rightEl.addEventListener(Enums.Events.STACK_NEW_IMAGE, onRightNewImage);
          detachMprFocal = () => {
            leftEl.removeEventListener(Enums.Events.STACK_NEW_IMAGE, onLeftNewImage);
            rightEl.removeEventListener(Enums.Events.STACK_NEW_IMAGE, onRightNewImage);
          };

          await Promise.all([
            leftVp.setStack(imageIds, initialLeft),
            rightVp.setStack(compareImageIds, initialRight),
          ]);
          if (cancelled) return;

          leftVp.setProperties({
            voiRange: computeVoiRange(
              activeSeries.window_center_default,
              activeSeries.window_width_default,
            ),
          });
          rightVp.setProperties({
            voiRange: computeVoiRange(
              compareSeries.window_center_default,
              compareSeries.window_width_default,
            ),
          });
          engine.renderViewports([vpLeft, vpRight]);
          setLoadStatus(
            `2-Up Compare ready (${activeSeries.modality} ${imageIds.length} vs ${compareSeries.modality} ${compareImageIds.length} frames)`,
          );
        } else if (viewMode === 'mpr') {
          const axialEl = axialElRef.current;
          const sagittalEl = sagittalElRef.current;
          const coronalEl = coronalElRef.current;
          if (!axialEl || !sagittalEl || !coronalEl) return;

          const vpIds = ['MPR_AXIAL', 'MPR_SAGITTAL', 'MPR_CORONAL'];
          viewportIdsRef.current = vpIds;

          engine.setViewports([
            {
              viewportId: 'MPR_AXIAL',
              type: Enums.ViewportType.ORTHOGRAPHIC,
              element: axialEl,
              defaultOptions: {
                orientation: Enums.OrientationAxis.AXIAL,
                background: [0, 0, 0],
              },
            },
            {
              viewportId: 'MPR_SAGITTAL',
              type: Enums.ViewportType.ORTHOGRAPHIC,
              element: sagittalEl,
              defaultOptions: {
                orientation: Enums.OrientationAxis.SAGITTAL,
                background: [0, 0, 0],
              },
            },
            {
              viewportId: 'MPR_CORONAL',
              type: Enums.ViewportType.ORTHOGRAPHIC,
              element: coronalEl,
              defaultOptions: {
                orientation: Enums.OrientationAxis.CORONAL,
                background: [0, 0, 0],
              },
            },
          ]);

          for (const id of vpIds) {
            tg.addViewport(id, engineId);
          }

          const volumeId = `cornerstoneStreamingImageVolume:${activeSeries.series_instance_uid}`;
          const volume = await volumeLoader.createAndCacheVolume(volumeId, {
            imageIds,
          });
          if (cancelled) return;

          setLoadStatus(`Streaming ${imageIds.length} slices into 3D MPR WebGL volume...`);
          const loadable = volume as unknown as { load: (cb?: () => void) => void };
          loadable.load(() => {
            if (cancelled) return;
            for (const id of vpIds) {
              const vp = engine.getViewport(id) as Types.IVolumeViewport | undefined;
              vp?.setProperties({
                voiRange: computeVoiRange(
                  activeSeries.window_center_default,
                  activeSeries.window_width_default,
                ),
              });
            }
            engine.renderViewports(vpIds);
            setLoadStatus(`3D MPR ready (${imageIds.length} slices · Axial / Sagittal / Coronal)`);
          });

          await setVolumesForViewports(
            engine,
            [
              {
                volumeId,
                blendMode: resolveCornerstoneBlendMode(mprProjectionMode),
                slabThickness: isSlabProjectionMode(mprProjectionMode) ? mprSlabThicknessMm : 0.1,
              },
            ],
            vpIds,
          );
          if (cancelled) return;

          applyActiveTool(toolGroupId, toolMode, 'mpr');
          engine.renderViewports(vpIds);

          const syncFocal = () => {
            const axVp = engine.getViewport('MPR_AXIAL') as Types.IVolumeViewport | undefined;
            const fp = axVp?.getCamera()?.focalPoint;
            if (fp && fp.every((c) => Number.isFinite(c))) {
              setMprFocalPoint([fp[0], fp[1], fp[2]]);
            }
          };
          syncFocal();
          axialEl.addEventListener(Enums.Events.CAMERA_MODIFIED, syncFocal);
          detachMprFocal = () => {
            axialEl.removeEventListener(Enums.Events.CAMERA_MODIFIED, syncFocal);
          };
        } else if (viewMode === 'vr') {
          const vrEl = vrElRef.current;
          if (!vrEl) return;

          const vpId = 'VR_3D';
          viewportIdsRef.current = [vpId];

          engine.setViewports([
            {
              viewportId: vpId,
              type: Enums.ViewportType.VOLUME_3D,
              element: vrEl,
              defaultOptions: {
                orientation: Enums.OrientationAxis.CORONAL,
                background: [0, 0, 0],
              },
            },
          ]);
          tg.addViewport(vpId, engineId);
          tg.addTool(TrackballRotateTool.toolName);
          tg.setToolActive(TrackballRotateTool.toolName, {
            bindings: [{ mouseButton: ToolEnums.MouseBindings.Primary }],
          });
          tg.setToolActive(ZoomTool.toolName, {
            bindings: [{ mouseButton: ToolEnums.MouseBindings.Secondary }],
          });
          tg.setToolActive(PanTool.toolName, {
            bindings: [{ mouseButton: ToolEnums.MouseBindings.Auxiliary }],
          });

          const volumeId = `cornerstoneStreamingImageVolume:${activeSeries.series_instance_uid}`;
          const volume = await volumeLoader.createAndCacheVolume(volumeId, {
            imageIds,
          });
          if (cancelled) return;

          setLoadStatus(`Streaming ${imageIds.length} slices into 3D Volume Renderer...`);
          const loadable = volume as unknown as { load: (cb?: () => void) => void };
          loadable.load(() => {
            if (cancelled) return;
            try {
              const vp = engine.getViewport(vpId) as Types.IVolumeViewport | undefined;
              vp?.setProperties({ preset: vrPreset }, volumeId);
              vp?.resetCamera();
            } catch {
              // Ignore preset application fallback in minimal headless renders
            }
            engine.renderViewports([vpId]);
            setLoadStatus(`3D Volume Rendering ready (${imageIds.length} slices · ${vrPreset})`);
          });

          await setVolumesForViewports(engine, [{ volumeId }], [vpId]);
          if (cancelled) return;

          try {
            const vp = engine.getViewport(vpId) as Types.IVolumeViewport | undefined;
            vp?.setProperties({ preset: vrPreset }, volumeId);
            vp?.resetCamera();
          } catch {
            // Keep default transfer function if WebGL preset is unavailable
          }
          engine.renderViewports([vpId]);
        }
      } catch (err) {
        if (!cancelled) {
          setLoadError(err instanceof Error ? err.message : String(err));
          setLoadStatus('Viewport load error');
        }
      }
    }

    mountViewports();

    return () => {
      cancelled = true;
      detachMprFocal?.();
      try {
        ToolGroupManager.destroyToolGroup(toolGroupId);
      } catch {
        // ignore cleanup race
      }
      try {
        engineRef.current?.destroy();
      } catch {
        // ignore cleanup race
      }
      engineRef.current = null;
      viewportIdsRef.current = [];
    };
  }, [series?.series_instance_uid, viewMode, activeCompareSeriesUid, engineId, toolGroupId]);

  useEffect(() => {
    applyActiveTool(toolGroupId, toolMode, viewMode);
  }, [toolGroupId, toolMode, viewMode]);

  useEffect(() => {
    if (viewMode !== 'vr' || !engineRef.current || !series) return;
    const engine = engineRef.current;
    const volumeId = `cornerstoneStreamingImageVolume:${series.series_instance_uid}`;
    const vp = engine.getViewport('VR_3D') as Types.IVolumeViewport | undefined;
    if (!vp) return;
    try {
      vp.setProperties({ preset: vrPreset }, volumeId);
      vp.render();
      setLoadStatus(`3D Volume Rendering ready (${vrPreset})`);
    } catch {
      // ignore if volume is still streaming
    }
  }, [vrPreset, viewMode, series?.series_instance_uid]);

  useEffect(() => {
    if (viewMode !== 'mpr' || !engineRef.current || !series) return;
    const engine = engineRef.current;
    const vpIds = viewportIdsRef.current;
    const volumeId = `cornerstoneStreamingImageVolume:${series.series_instance_uid}`;
    const blendMode = resolveCornerstoneBlendMode(mprProjectionMode);
    const slabActive = isSlabProjectionMode(mprProjectionMode);
    for (const id of vpIds) {
      const vp = engine.getViewport(id) as Types.IVolumeViewport | undefined;
      vp?.setBlendMode?.(blendMode, [volumeId]);
      if (slabActive) {
        vp?.setSlabThickness?.(mprSlabThicknessMm, [volumeId]);
      } else {
        vp?.resetSlabThickness?.();
      }
      vp?.render();
    }
  }, [mprProjectionMode, mprSlabThicknessMm, viewMode, series?.series_instance_uid]);

  useEffect(() => {
    return () => {
      if (wadoCopyTimerRef.current !== null) {
        clearTimeout(wadoCopyTimerRef.current);
      }
    };
  }, []);

  const activeFrame = frames[sliceIndex];
  const matchedSegLayers = useMemo(
    () => findMatchingSegFrames(segmentations, activeFrame),
    [segmentations, activeFrame],
  );
  const visibleMatchedSegLayers = useMemo(
    () => matchedSegLayers.filter((layer) => !hiddenSegments[layer.segment.segment_number]),
    [matchedSegLayers, hiddenSegments],
  );
  const segLegendSegments = useMemo(() => {
    const byNum = new Map<number, (typeof segmentations)[number]['segments'][number]>();
    for (const seg of segmentations) {
      for (const desc of seg.segments) {
        if (!byNum.has(desc.segment_number)) {
          byNum.set(desc.segment_number, desc);
        }
      }
    }
    return Array.from(byNum.values()).sort((a, b) => a.segment_number - b.segment_number);
  }, [segmentations]);

  const toggleSegmentVisibility = useCallback((segmentNumber: number) => {
    setHiddenSegments((prev) => ({
      ...prev,
      [segmentNumber]: !prev[segmentNumber],
    }));
  }, []);

  const centerMprCamerasOnSeg = useCallback(() => {
    if (!engineRef.current || viewportIdsRef.current.length === 0) return;
    const volumes = mprSegVolumesRef.current;
    const targetVol =
      volumes.find((v) => !hiddenSegments[v.segmentNumber] && v.centroidIjk !== null) ??
      volumes.find((v) => v.centroidIjk !== null);
    if (!targetVol || !targetVol.centroidIjk) return;

    const firstVp = engineRef.current.getViewport(viewportIdsRef.current[0]) as
      | Types.IVolumeViewport
      | undefined;
    const imgDataObj = firstVp?.getImageData()?.imageData as
      | { indexToWorld?: (ijk: [number, number, number]) => [number, number, number] }
      | undefined;
    if (!imgDataObj?.indexToWorld) return;

    const worldCenter = imgDataObj.indexToWorld(targetVol.centroidIjk);
    if (!worldCenter.every((c) => Number.isFinite(c))) return;

    for (const vpId of viewportIdsRef.current) {
      const vp = engineRef.current.getViewport(vpId) as Types.IVolumeViewport | undefined;
      if (!vp) continue;
      const cam = vp.getCamera();
      const oldFocal = cam.focalPoint ?? [0, 0, 0];
      const oldPos = cam.position ?? [0, 0, 1];
      const dx = worldCenter[0] - oldFocal[0];
      const dy = worldCenter[1] - oldFocal[1];
      const dz = worldCenter[2] - oldFocal[2];
      vp.setCamera({
        ...cam,
        focalPoint: worldCenter,
        position: [oldPos[0] + dx, oldPos[1] + dy, oldPos[2] + dz],
      });
      vp.render();
    }
  }, [hiddenSegments]);

  useEffect(() => {
    if (!segOverlayEnabled || viewMode !== 'stack' || !series || !activeFrame) {
      return;
    }

    let cancelled = false;
    let latestComposite: {
      rgba: Uint8ClampedArray;
      rows: number;
      cols: number;
    } | null = null;

    const drawOverlay = () => {
      const segCanvas = segCanvasRef.current;
      const host = stackElRef.current;
      if (!segCanvas || !host) return;
      const w = host.clientWidth;
      const h = host.clientHeight;
      if (w <= 0 || h <= 0) return;

      if (segCanvas.width !== w || segCanvas.height !== h) {
        segCanvas.width = w;
        segCanvas.height = h;
      }
      const ctx = segCanvas.getContext('2d');
      if (!ctx) return;

      ctx.setTransform(1, 0, 0, 1, 0, 0);
      ctx.clearRect(0, 0, w, h);

      if (!latestComposite) {
        return;
      }

      const { rgba, rows: maskRows, cols: maskCols } = latestComposite;
      if (maskRows <= 0 || maskCols <= 0) return;

      const offscreen = document.createElement('canvas');
      offscreen.width = maskCols;
      offscreen.height = maskRows;
      const octx = offscreen.getContext('2d');
      if (!octx) return;
      octx.putImageData(
        new ImageData(new Uint8ClampedArray(rgba), maskCols, maskRows),
        0,
        0,
      );

      let usedAffine = false;
      const vp = engineRef.current?.getViewport('STACK_AXIAL') as
        | Types.IStackViewport
        | undefined;
      const imageData = vp?.getImageData()?.imageData as
        | { indexToWorld?: (ijk: [number, number, number]) => [number, number, number] }
        | undefined;

      if (vp && imageData?.indexToWorld) {
        const w00 = imageData.indexToWorld([-0.5, -0.5, 0]);
        const w10 = imageData.indexToWorld([maskCols - 0.5, -0.5, 0]);
        const w01 = imageData.indexToWorld([-0.5, maskRows - 0.5, 0]);
        const c00 = vp.worldToCanvas(w00);
        const c10 = vp.worldToCanvas(w10);
        const c01 = vp.worldToCanvas(w01);
        const a = (c10[0] - c00[0]) / maskCols;
        const b = (c10[1] - c00[1]) / maskCols;
        const c = (c01[0] - c00[0]) / maskRows;
        const d = (c01[1] - c00[1]) / maskRows;
        const det = a * d - b * c;
        if (
          Number.isFinite(c00[0]) &&
          Number.isFinite(c00[1]) &&
          Number.isFinite(det) &&
          Math.abs(det) > 1e-4
        ) {
          ctx.imageSmoothingEnabled = false;
          ctx.setTransform(a, b, c, d, c00[0], c00[1]);
          ctx.drawImage(offscreen, 0, 0);
          ctx.setTransform(1, 0, 0, 1, 0, 0);
          usedAffine = true;
        }
      }

      if (!usedAffine) {
        const scale = Math.min(w / maskCols, h / maskRows);
        const dw = maskCols * scale;
        const dh = maskRows * scale;
        const dx = (w - dw) * 0.5;
        const dy = (h - dh) * 0.5;
        ctx.imageSmoothingEnabled = false;
        ctx.drawImage(offscreen, dx, dy, dw, dh);
      }
    };

    const loadAndDraw = async () => {
      if (visibleMatchedSegLayers.length === 0) {
        latestComposite = null;
        drawOverlay();
        return;
      }

      const maskRows = visibleMatchedSegLayers[0].seg.rows || series.rows;
      const maskCols = visibleMatchedSegLayers[0].seg.columns || series.columns;
      const layerInputs: Array<{
        mask: Uint8Array;
        colorRgba: [number, number, number, number];
      }> = [];

      for (const layer of visibleMatchedSegLayers) {
        const cacheKey = `${layer.seg.seg_series_instance_uid}:${layer.seg.seg_sop_instance_uid}:${layer.mapping.seg_frame_number}`;
        let mask = segMaskCacheRef.current.get(cacheKey);
        if (!mask) {
          const url = `/dicomweb/studies/${series.study_instance_uid}/series/${layer.seg.seg_series_instance_uid}/instances/${layer.seg.seg_sop_instance_uid}/frames/${layer.mapping.seg_frame_number}`;
          const res = await apiFetch(url, {
            headers: {
              Accept:
                'multipart/related; type="application/octet-stream"; transfer-syntax=1.2.840.10008.1.2.1',
            },
          });
          if (!res.ok) {
            throw new Error(`Failed to load SEG frame: ${res.status}`);
          }
          const ct = res.headers.get('content-type') || '';
          const buf = new Uint8Array(await res.arrayBuffer());
          mask = extractMultipartFirstPart(ct, buf);
          segMaskCacheRef.current.set(cacheKey, mask);
        }
        if (cancelled) return;
        layerInputs.push({ mask, colorRgba: layer.segment.color_rgba });
      }

      const rgba = compositeSegMasksRgba(maskRows, maskCols, layerInputs, segOpacity);
      if (cancelled) return;
      latestComposite = { rgba, rows: maskRows, cols: maskCols };
      drawOverlay();
    };

    void loadAndDraw().catch((err) => {
      if (!cancelled) {
        setLoadError(err instanceof Error ? err.message : 'Failed to render SEG overlay');
      }
    });

    const host = stackElRef.current;
    const onViewportChange = () => drawOverlay();
    host?.addEventListener(Enums.Events.CAMERA_MODIFIED, onViewportChange);
    host?.addEventListener(Enums.Events.IMAGE_RENDERED, onViewportChange);
    host?.addEventListener(Enums.Events.STACK_NEW_IMAGE, onViewportChange);
    window.addEventListener('resize', onViewportChange);

    return () => {
      cancelled = true;
      host?.removeEventListener(Enums.Events.CAMERA_MODIFIED, onViewportChange);
      host?.removeEventListener(Enums.Events.IMAGE_RENDERED, onViewportChange);
      host?.removeEventListener(Enums.Events.STACK_NEW_IMAGE, onViewportChange);
      window.removeEventListener('resize', onViewportChange);
    };
  }, [
    segOverlayEnabled,
    viewMode,
    series?.series_instance_uid,
    series?.study_instance_uid,
    series?.rows,
    series?.columns,
    sliceIndex,
    activeFrame,
    visibleMatchedSegLayers,
    segOpacity,
  ]);

  useEffect(() => {
    if (
      !segOverlayEnabled ||
      viewMode !== 'mpr' ||
      !series ||
      frames.length === 0 ||
      segmentations.length === 0
    ) {
      return;
    }

    let cancelled = false;
    const loadMprSegVolumes = async () => {
      for (const seg of segmentations) {
        if (seg.referenced_series_uid && seg.referenced_series_uid !== series.series_instance_uid) {
          continue;
        }
        for (const mapping of seg.frames) {
          const cacheKey = `${seg.seg_series_instance_uid}:${seg.seg_sop_instance_uid}:${mapping.seg_frame_number}`;
          if (!segMaskCacheRef.current.has(cacheKey)) {
            const url = `/dicomweb/studies/${series.study_instance_uid}/series/${seg.seg_series_instance_uid}/instances/${seg.seg_sop_instance_uid}/frames/${mapping.seg_frame_number}`;
            const res = await apiFetch(url, {
              headers: {
                Accept:
                  'multipart/related; type="application/octet-stream"; transfer-syntax=1.2.840.10008.1.2.1',
              },
            });
            if (!res.ok) {
              throw new Error(`Failed to load MPR SEG frame: ${res.status}`);
            }
            const ct = res.headers.get('content-type') || '';
            const buf = new Uint8Array(await res.arrayBuffer());
            const mask = extractMultipartFirstPart(ct, buf);
            segMaskCacheRef.current.set(cacheKey, mask);
          }
          if (cancelled) return;
        }
      }

      const volumes = buildSegVolumeLayers(segmentations, frames, segMaskCacheRef.current);
      if (cancelled) return;
      mprSegVolumesRef.current = volumes;
      setMprSegRevision((prev) => prev + 1);
      centerMprCamerasOnSeg();
    };

    void loadMprSegVolumes().catch((err) => {
      if (!cancelled) {
        setLoadError(err instanceof Error ? err.message : 'Failed to build 3D MPR SEG volume');
      }
    });

    return () => {
      cancelled = true;
    };
  }, [
    segOverlayEnabled,
    viewMode,
    series?.series_instance_uid,
    series?.study_instance_uid,
    frames,
    segmentations,
    centerMprCamerasOnSeg,
  ]);

  useEffect(() => {
    if (!segOverlayEnabled || viewMode !== 'mpr' || !isSeriesDataCurrent) {
      return;
    }

    const panes: Array<{
      vpId: string;
      host: HTMLDivElement | null;
      canvas: HTMLCanvasElement | null;
    }> = [
      { vpId: 'MPR_AXIAL', host: axialElRef.current, canvas: mprSegAxialCanvasRef.current },
      { vpId: 'MPR_SAGITTAL', host: sagittalElRef.current, canvas: mprSegSagittalCanvasRef.current },
      { vpId: 'MPR_CORONAL', host: coronalElRef.current, canvas: mprSegCoronalCanvasRef.current },
    ];

    const drawPane = (
      vpId: string,
      host: HTMLDivElement | null,
      segCanvas: HTMLCanvasElement | null,
    ) => {
      if (!host || !segCanvas) return;
      const w = host.clientWidth;
      const h = host.clientHeight;
      if (w <= 0 || h <= 0) return;

      if (segCanvas.width !== w || segCanvas.height !== h) {
        segCanvas.width = w;
        segCanvas.height = h;
      }
      const ctx = segCanvas.getContext('2d');
      if (!ctx) return;
      ctx.setTransform(1, 0, 0, 1, 0, 0);
      ctx.clearRect(0, 0, w, h);

      const volumes = mprSegVolumesRef.current;
      if (volumes.length === 0) return;

      const vp = engineRef.current?.getViewport(vpId) as Types.IVolumeViewport | undefined;
      const imgDataObj = vp?.getImageData()?.imageData as
        | {
            indexToWorld?: (ijk: [number, number, number]) => [number, number, number];
            worldToIndex?: (xyz: [number, number, number]) => [number, number, number];
          }
        | undefined;
      if (!vp || !imgDataObj?.worldToIndex || !imgDataObj?.indexToWorld) return;

      const ijk00 = imgDataObj.worldToIndex(vp.canvasToWorld([0, 0]));
      const ijk10 = imgDataObj.worldToIndex(vp.canvasToWorld([w, 0]));
      const ijk01 = imgDataObj.worldToIndex(vp.canvasToWorld([0, h]));
      if (
        !ijk00.every(Number.isFinite) ||
        !ijk10.every(Number.isFinite) ||
        !ijk01.every(Number.isFinite)
      ) {
        return;
      }

      let minSx = w;
      let minSy = h;
      let maxSx = -1;
      let maxSy = -1;
      for (const vol of volumes) {
        if (hiddenSegments[vol.segmentNumber] || !vol.bbox) continue;
        const [bx0, by0, bz0, bx1, by1, bz1] = vol.bbox;
        for (const ix of [bx0 - 0.5, bx1 + 0.5]) {
          for (const iy of [by0 - 0.5, by1 + 0.5]) {
            for (const iz of [bz0 - 0.5, bz1 + 0.5]) {
              const pt = vp.worldToCanvas(imgDataObj.indexToWorld([ix, iy, iz]));
              if (Number.isFinite(pt[0]) && Number.isFinite(pt[1])) {
                if (pt[0] < minSx) minSx = pt[0];
                if (pt[0] > maxSx) maxSx = pt[0];
                if (pt[1] < minSy) minSy = pt[1];
                if (pt[1] > maxSy) maxSy = pt[1];
              }
            }
          }
        }
      }
      if (maxSx < 0 || maxSy < 0 || minSx > w || minSy > h) {
        return;
      }

      const result = resliceSegVolumesToCanvasRgba(
        w,
        h,
        volumes,
        hiddenSegments,
        segOpacity,
        ijk00,
        ijk10,
        ijk01,
        [minSx - 2, minSy - 2, maxSx + 2, maxSy + 2],
      );
      if (!result) return;

      const [dx, dy, dw, dh] = result.dirtyRect;
      const offscreen = document.createElement('canvas');
      offscreen.width = dw;
      offscreen.height = dh;
      const octx = offscreen.getContext('2d');
      if (!octx) return;
      octx.putImageData(
        new ImageData(new Uint8ClampedArray(result.rgba), dw, dh),
        0,
        0,
      );
      ctx.imageSmoothingEnabled = false;
      ctx.drawImage(offscreen, dx, dy);
    };

    const redrawAll = () => {
      for (const pane of panes) {
        drawPane(pane.vpId, pane.host, pane.canvas);
      }
    };

    redrawAll();

    const cleanups: Array<() => void> = [];
    for (const pane of panes) {
      const handler = () => drawPane(pane.vpId, pane.host, pane.canvas);
      pane.host?.addEventListener(Enums.Events.CAMERA_MODIFIED, handler);
      pane.host?.addEventListener(Enums.Events.IMAGE_RENDERED, handler);
      pane.host?.addEventListener(Enums.Events.VOLUME_NEW_IMAGE, handler);
      cleanups.push(() => {
        pane.host?.removeEventListener(Enums.Events.CAMERA_MODIFIED, handler);
        pane.host?.removeEventListener(Enums.Events.IMAGE_RENDERED, handler);
        pane.host?.removeEventListener(Enums.Events.VOLUME_NEW_IMAGE, handler);
      });
    }
    window.addEventListener('resize', redrawAll);

    return () => {
      for (const fn of cleanups) fn();
      window.removeEventListener('resize', redrawAll);
    };
  }, [segOverlayEnabled, viewMode, mprSegRevision, hiddenSegments, segOpacity, isSeriesDataCurrent]);

  const syncMeasurements = useCallback(() => {
    if (!series) {
      setMeasurements([]);
      return;
    }
    const collected = collectMeasurementsForSeries(
      annotation.state.getAllAnnotations() as Parameters<typeof collectMeasurementsForSeries>[0],
      series.series_instance_uid,
      frames,
    );
    setMeasurements(collected);
  }, [series?.series_instance_uid, frames]);

  useEffect(() => {
    syncMeasurements();
    const onAnnotationEvent = () => syncMeasurements();
    eventTarget.addEventListener(ToolEnums.Events.ANNOTATION_COMPLETED, onAnnotationEvent);
    eventTarget.addEventListener(ToolEnums.Events.ANNOTATION_MODIFIED, onAnnotationEvent);
    eventTarget.addEventListener(ToolEnums.Events.ANNOTATION_REMOVED, onAnnotationEvent);
    return () => {
      eventTarget.removeEventListener(ToolEnums.Events.ANNOTATION_COMPLETED, onAnnotationEvent);
      eventTarget.removeEventListener(ToolEnums.Events.ANNOTATION_MODIFIED, onAnnotationEvent);
      eventTarget.removeEventListener(ToolEnums.Events.ANNOTATION_REMOVED, onAnnotationEvent);
    };
  }, [syncMeasurements]);

  useEffect(() => {
    if (requestedSliceIndex === null || requestedSliceIndex === undefined) return;
    if (frames.length === 0 || viewMode !== 'stack') return;
    const clamped = Math.min(Math.max(0, requestedSliceIndex), frames.length - 1);
    setSliceIndex(clamped);
    const vp = engineRef.current?.getViewport('STACK_AXIAL') as
      | Types.IStackViewport
      | undefined;
    if (vp) {
      void vp.setImageIdIndex(clamped);
    }
    onConsumedRequestedSlice?.();
  }, [requestedSliceIndex, frames.length, viewMode, onConsumedRequestedSlice]);

  const handleToggleSimilar = async () => {
    if (showSimilar) {
      setShowSimilar(false);
      return;
    }
    if (!series || !activeFrame) return;
    setShowMeasurements(false);
    setShowReports(false);
    setShowTags(false);
    setShowHeaderInspector(false);
    setShowHistogram(false);
    setShowGsps(false);
    setShowSimilar(true);
    setSimilarLoading(true);
    setSimilarError(null);
    try {
      const hits = await fetchSimilarFrames(
        series.study_instance_uid,
        series.series_instance_uid,
        activeFrame.sop_instance_uid,
        activeFrame.frame_number,
        6,
      );
      setSimilarHits(hits);
    } catch (err) {
      setSimilarError(err instanceof Error ? err.message : 'Failed to find similar slices');
      setSimilarHits([]);
    } finally {
      setSimilarLoading(false);
    }
  };

  const handleToggleMeasurements = () => {
    setShowSimilar(false);
    setShowReports(false);
    setShowTags(false);
    setShowHeaderInspector(false);
    setShowHistogram(false);
    setShowGsps(false);
    setShowMeasurements((prev) => !prev);
    syncMeasurements();
  };

  const handleToggleReports = () => {
    setShowSimilar(false);
    setShowMeasurements(false);
    setShowTags(false);
    setShowHeaderInspector(false);
    setShowHistogram(false);
    setShowGsps(false);
    setReportCopyStatus(null);
    setShowReports((prev) => !prev);
  };

  const handleToggleTags = () => {
    setShowSimilar(false);
    setShowMeasurements(false);
    setShowReports(false);
    setShowHeaderInspector(false);
    setShowHistogram(false);
    setShowGsps(false);
    setTagError(null);
    setTagStatus(null);
    setTagInteracted(false);
    setShowTags((prev) => !prev);
  };

  const handleToggleHeaderInspector = useCallback(() => {
    setShowSimilar(false);
    setShowMeasurements(false);
    setShowReports(false);
    setShowTags(false);
    setShowHistogram(false);
    setShowGsps(false);
    setHeaderCopyStatus(null);
    setShowHeaderInspector((prev) => !prev);
  }, []);

  const handleToggleHistogram = useCallback(() => {
    setShowSimilar(false);
    setShowMeasurements(false);
    setShowReports(false);
    setShowTags(false);
    setShowHeaderInspector(false);
    setShowGsps(false);
    setShowHistogram((prev) => !prev);
  }, []);

  const handleToggleGsps = useCallback(() => {
    setShowSimilar(false);
    setShowMeasurements(false);
    setShowReports(false);
    setShowTags(false);
    setShowHeaderInspector(false);
    setShowHistogram(false);
    setShowRtStructs(false);
    setGspsError(null);
    setGspsStatus(null);
    setShowGsps((prev) => !prev);
  }, []);

  const handleToggleRtStructs = useCallback(() => {
    setShowSimilar(false);
    setShowMeasurements(false);
    setShowReports(false);
    setShowTags(false);
    setShowHeaderInspector(false);
    setShowHistogram(false);
    setShowGsps(false);
    setShowDocuments(false);
    setShowRtStructs((prev) => !prev);
  }, []);

  const handleToggleDocuments = useCallback(() => {
    setShowSimilar(false);
    setShowMeasurements(false);
    setShowReports(false);
    setShowTags(false);
    setShowHeaderInspector(false);
    setShowHistogram(false);
    setShowGsps(false);
    setShowRtStructs(false);
    setPdfUploadError(null);
    setPdfUploadStatus(null);
    setShowDocuments((prev) => !prev);
  }, []);

  useEffect(() => {
    if (!showHeaderInspector || !series || !activeFrame?.sop_instance_uid) {
      return;
    }
    const sopUid = activeFrame.sop_instance_uid;
    const cached = headerCacheRef.current.get(sopUid);
    if (cached) {
      setHeaderDoc(cached);
      setHeaderError(null);
      setHeaderLoading(false);
      return;
    }
    let cancelled = false;
    setHeaderLoading(true);
    setHeaderError(null);
    void fetchInstanceWadoMetadata(
      series.study_instance_uid,
      series.series_instance_uid,
      sopUid,
    )
      .then((docs) => {
        if (cancelled) return;
        const first = docs[0] ?? {};
        headerCacheRef.current.set(sopUid, first);
        setHeaderDoc(first);
      })
      .catch((err) => {
        if (cancelled) return;
        setHeaderError(
          err instanceof Error ? err.message : 'Failed to load instance DICOM metadata',
        );
        setHeaderDoc(null);
      })
      .finally(() => {
        if (!cancelled) setHeaderLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [showHeaderInspector, series, activeFrame?.sop_instance_uid]);

  const allHeaderRows = useMemo(
    () => (headerDoc ? extractDicomTagRows(headerDoc) : []),
    [headerDoc],
  );
  const filteredHeaderRows = useMemo(
    () => filterDicomTagRows(allHeaderRows, headerFilter),
    [allHeaderRows, headerFilter],
  );

  const handleCopyHeaderJson = async () => {
    if (!headerDoc) return;
    try {
      await navigator.clipboard.writeText(JSON.stringify(headerDoc, null, 2));
      setHeaderCopyStatus('Copied PS3.18 DICOM JSON to clipboard.');
    } catch {
      setHeaderCopyStatus('Clipboard copy unavailable in this browser.');
    }
  };

  const normalizedTagCandidate = tagInput.trim().toLowerCase();
  const isTagCandidateValid =
    normalizedTagCandidate.length > 0 && COHORT_TAG_PATTERN.test(normalizedTagCandidate);

  const handleAddTag = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!series || tagsSaving) return;
    setTagInteracted(true);
    if (!isTagCandidateValid) {
      setTagError(
        'Enter 1-48 chars starting with [a-z0-9] and using only [a-z0-9._-].',
      );
      tagInputRef.current?.focus();
      return;
    }
    if (localTags.includes(normalizedTagCandidate)) {
      setTagError(null);
      setTagStatus(`Tag "${normalizedTagCandidate}" is already assigned.`);
      setTagInput('');
      setTagInteracted(false);
      return;
    }
    setTagsSaving(true);
    setTagError(null);
    setTagStatus(null);
    try {
      const nextTags = [...localTags, normalizedTagCandidate];
      const res = await updateSeriesTags(
        series.study_instance_uid,
        series.series_instance_uid,
        nextTags,
      );
      setLocalTags(res.cohort_tags);
      setTagInput('');
      setTagInteracted(false);
      setTagStatus(`Saved ${res.cohort_tags.length} cohort tag(s) to Lance.`);
      await onCatalogUpdated?.();
    } catch (err) {
      setTagError(err instanceof Error ? err.message : 'Failed to save cohort tag');
    } finally {
      setTagsSaving(false);
    }
  };

  const handleRemoveTag = async (tagToRemove: string) => {
    if (!series || tagsSaving) return;
    setTagsSaving(true);
    setTagError(null);
    setTagStatus(null);
    try {
      const nextTags = localTags.filter((t) => t !== tagToRemove);
      const res = await updateSeriesTags(
        series.study_instance_uid,
        series.series_instance_uid,
        nextTags,
      );
      setLocalTags(res.cohort_tags);
      setTagStatus(
        res.cohort_tags.length > 0
          ? `Removed "${tagToRemove}" (${res.cohort_tags.length} remaining).`
          : `Removed "${tagToRemove}".`,
      );
      await onCatalogUpdated?.();
    } catch (err) {
      setTagError(err instanceof Error ? err.message : 'Failed to remove cohort tag');
    } finally {
      setTagsSaving(false);
    }
  };

  const handleCopySrReport = async (text: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setReportCopyStatus('Report copied to clipboard.');
    } catch {
      setReportCopyStatus('Clipboard copy unavailable.');
    }
  };

  const handleRemoveMeasurement = (uid: string) => {
    annotation.state.removeAnnotation(uid);
    syncMeasurements();
    for (const vpId of viewportIdsRef.current) {
      engineRef.current?.getViewport(vpId)?.render();
    }
  };

  const handleSaveMeasurementSr = async () => {
    if (!series || measurements.length === 0) return;
    setSavingSr(true);
    setSrSaveStatus(null);
    try {
      const payload = {
        findings_note: findingsNote.trim() || undefined,
        measurements: measurements.map((m) => ({
          tool: m.tool,
          label: (measurementLabels[m.uid] ?? m.label).trim() || m.label,
          sop_instance_uid: m.sop_instance_uid,
          frame_number: m.frame_number,
          slice_z_mm: m.slice_z_mm,
          length_mm: m.length_mm,
          width_mm: m.width_mm,
          area_mm2: m.area_mm2,
          mean_hu: m.mean_hu,
          std_dev_hu: m.std_dev_hu,
          unit: m.unit,
          points_world: m.points_world,
        })),
      };
      if (deidentifyEnabled) {
        await createMeasurementSrDirect(
          series.study_instance_uid,
          series.series_instance_uid,
          payload,
        );
      } else {
        const dcmBytes = await createMeasurementSrDicom(
          series.study_instance_uid,
          series.series_instance_uid,
          payload,
        );
        await stowDicomParts([dcmBytes]);
      }
      await onCatalogUpdated?.();
      setSrSaveStatus('Saved TID 1500 DICOM SR to Lance.');
    } catch (err) {
      setSrSaveStatus(err instanceof Error ? err.message : 'Failed to save DICOM SR');
    } finally {
      setSavingSr(false);
    }
  };

  const handleSelectSimilarHit = async (hit: SimilarFrameHit) => {
    if (series && hit.series_instance_uid === series.series_instance_uid) {
      const clamped = Math.min(
        Math.max(0, hit.slice_sort_index),
        Math.max(0, frames.length - 1),
      );
      if (viewMode !== 'stack') {
        onNavigateToSlice?.(hit.series_instance_uid, clamped);
        setViewMode('stack');
      } else {
        await handleSliceChange(clamped);
      }
      return;
    }
    setShowSimilar(false);
    onNavigateToSlice?.(hit.series_instance_uid, hit.slice_sort_index);
  };

  const volumetricSibling = useMemo(
    () => siblingSeries.find((s) => s.frame_count > 0 && s.modality !== 'SEG') ?? null,
    [siblingSeries],
  );

  const srSiblingSeries = useMemo(
    () => siblingSeries.filter((s) => s.modality === 'SR'),
    [siblingSeries],
  );

  const studySrSummary = useMemo(
    () => collectStudySrSummary(srSiblingSeries),
    [srSiblingSeries],
  );

  const handleCopyWadoUrl = async (kind: 'rs' | 'uri') => {
    if (!series) return;
    if (wadoCopyTimerRef.current !== null) {
      clearTimeout(wadoCopyTimerRef.current);
      wadoCopyTimerRef.current = null;
    }
    const origin =
      typeof window !== 'undefined' && window.location?.origin
        ? window.location.origin
        : 'http://127.0.0.1:8090';
    let targetUrl: string;
    if (kind === 'rs') {
      targetUrl = buildWadoRsSeriesMetadataUrl(
        origin,
        series.study_instance_uid,
        series.series_instance_uid,
      );
    } else {
      if (!activeFrame?.sop_instance_uid) return;
      targetUrl = buildWadoUriInstanceUrl(
        origin,
        series.study_instance_uid,
        series.series_instance_uid,
        activeFrame.sop_instance_uid,
        { frameNumber: activeFrame.frame_number },
      );
    }
    try {
      await navigator.clipboard.writeText(targetUrl);
      setWadoCopyStatus(kind === 'rs' ? 'Copied WADO-RS URL' : 'Copied WADO-URI URL');
    } catch {
      setWadoCopyStatus('Copy failed');
    }
    wadoCopyTimerRef.current = setTimeout(() => {
      setWadoCopyStatus('');
      wadoCopyTimerRef.current = null;
    }, 2000);
  };

  const activePresets = useMemo(
    () => getPresetsForModality(series?.modality),
    [series?.modality],
  );

  const matchedProtocol = useMemo(
    () => (series ? matchHangingProtocol(series) : null),
    [series],
  );
  const applicableProtocols = useMemo(
    () => (series ? getApplicableProtocols(series) : []),
    [series],
  );
  const vrPresets = useMemo(
    () => getVolume3dPresetsForModality(series?.modality),
    [series?.modality],
  );
  const pendingWindowPresetRef = useRef<string | null>(null);

  const handlePreset = useCallback(
    (id: string) => {
      setPresetId(id);
      const preset = activePresets.find((p) => p.id === id);
      if (!preset || !series || !engineRef.current) return;

      const wc = preset.wc ?? series.window_center_default;
      const ww = preset.ww ?? series.window_width_default;
      const voiRange = computeVoiRange(wc, ww);

      for (const vpId of viewportIdsRef.current) {
        if (vpId === 'COMPARE_RIGHT' && !syncWlRef.current) {
          continue;
        }
        const vp = engineRef.current.getViewport(vpId) as
          | Types.IStackViewport
          | Types.IVolumeViewport
          | undefined;
        if (vpId === 'COMPARE_RIGHT' && preset.wc === null && compareSeries) {
          vp?.setProperties({
            voiRange: computeVoiRange(
              compareSeries.window_center_default,
              compareSeries.window_width_default,
            ),
          });
        } else {
          vp?.setProperties({ voiRange });
        }
        vp?.render();
      }
    },
    [activePresets, series, compareSeries],
  );

  const handleResetView = useCallback(() => {
    if (!engineRef.current) return;
    if (viewMode === 'vr' && series) {
      const vp = engineRef.current.getViewport('VR_3D') as Types.IVolumeViewport | undefined;
      if (vp) {
        const volumeId = `cornerstoneStreamingImageVolume:${series.series_instance_uid}`;
        vp.resetCamera();
        try {
          vp.setProperties({ preset: vrPreset }, volumeId);
        } catch {
          // ignore if volume not loaded yet
        }
        vp.render();
      }
      return;
    }
    setPresetId('auto');
    setActiveGspsId(null);
    setGspsInverted(false);
    setGspsRotationDeg(0);
    setGspsFlipH(false);
    setActiveGspsAnnotations([]);
    for (const vpId of viewportIdsRef.current) {
      const vp = engineRef.current.getViewport(vpId) as
        | Types.IStackViewport
        | Types.IVolumeViewport
        | undefined;
      vp?.resetCamera();
      vp?.resetProperties();
      try {
        vp?.setViewPresentation?.({ rotation: 0, flipHorizontal: false });
      } catch {
        // ignore on mock viewports without full presentation state support
      }
      if (vpId === 'COMPARE_RIGHT' && compareSeries) {
        vp?.setProperties({
          invert: false,
          voiRange: computeVoiRange(
            compareSeries.window_center_default,
            compareSeries.window_width_default,
          ),
        });
      } else if (series) {
        vp?.setProperties({
          invert: false,
          voiRange: computeVoiRange(
            series.window_center_default,
            series.window_width_default,
          ),
        });
      }
      vp?.render();
    }
  }, [series, compareSeries, viewMode, vrPreset]);

  const applyPresentationTransforms = useCallback(
    (
      wc: number | null | undefined,
      ww: number | null | undefined,
      invert: boolean,
      rotationDeg: number,
      flipH: boolean,
    ) => {
      if (!series) return;
      const effWc = wc ?? series.window_center_default;
      const effWw = ww ?? series.window_width_default;
      const voiRange = computeVoiRange(effWc, effWw);
      if (!engineRef.current) return;
      for (const vpId of viewportIdsRef.current) {
        const vp = engineRef.current.getViewport(vpId) as
          | Types.IStackViewport
          | Types.IVolumeViewport
          | undefined;
        if (!vp) continue;
        try {
          vp.setProperties({ voiRange, invert });
          vp.setViewPresentation?.({ rotation: rotationDeg, flipHorizontal: flipH });
          vp.render();
        } catch {
          // ignore on mock WebGL viewports
        }
      }
    },
    [series],
  );

  const handleApplyGsps = useCallback(
    (ps: GspsSummary) => {
      setActiveGspsId(ps.pr_sop_instance_uid);
      setGspsInverted(ps.invert);
      setGspsRotationDeg(ps.rotation_deg);
      setGspsFlipH(ps.horizontal_flip);
      setActiveGspsAnnotations(ps.text_annotations);
      applyPresentationTransforms(
        ps.window_center,
        ps.window_width,
        ps.invert,
        ps.rotation_deg,
        ps.horizontal_flip,
      );
      setGspsStatus(`Applied GSPS "${ps.label}"`);
    },
    [applyPresentationTransforms],
  );

  useEffect(() => {
    const pendingId = pendingWindowPresetRef.current;
    if (!pendingId || !series || frames.length === 0) return;
    const timer = setTimeout(() => {
      if (engineRef.current) {
        handlePreset(pendingId);
        pendingWindowPresetRef.current = null;
      }
    }, 120);
    return () => clearTimeout(timer);
  }, [viewMode, series, frames.length, handlePreset]);

  const handleApplyProtocol = useCallback(
    (protocolIdToApply?: string) => {
      const targetId = protocolIdToApply ?? selectedProtocolId;
      const proto =
        applicableProtocols.find((p) => p.id === targetId) ?? matchedProtocol;
      if (!proto) return;

      setSelectedProtocolId(proto.id);
      if (proto.mprProjection) {
        setMprProjectionMode(proto.mprProjection);
      }
      if (proto.vrPreset) {
        setVrPreset(proto.vrPreset);
      }
      setSegOverlayEnabled(proto.enableSegOverlay && segmentations.length > 0);
      setShowReports(proto.openReportsDrawer && srSiblingSeries.length > 0);

      if (proto.viewMode !== viewMode) {
        pendingWindowPresetRef.current = proto.windowPresetId;
        setPresetId(proto.windowPresetId);
        setViewMode(proto.viewMode);
      } else {
        handlePreset(proto.windowPresetId);
      }
      setProtocolStatus(`Applied ${proto.name}`);
    },
    [
      selectedProtocolId,
      applicableProtocols,
      matchedProtocol,
      segmentations.length,
      srSiblingSeries.length,
      viewMode,
      handlePreset,
    ],
  );

  const handleSliceChange = useCallback(
    async (nextIdx: number) => {
      setSliceIndex(nextIdx);
      const primaryVpId = viewMode === 'compare' ? 'COMPARE_LEFT' : 'STACK_AXIAL';
      const vp = engineRef.current?.getViewport(primaryVpId) as
        | Types.IStackViewport
        | undefined;
      if (viewMode === 'compare' && syncScrollRef.current && compareFrames.length > 0) {
        const syncedRight = resolveCompareSliceIndex(frames, nextIdx, compareFrames);
        setCompareSliceIndex(syncedRight);
        const rightVp = engineRef.current?.getViewport('COMPARE_RIGHT') as
          | Types.IStackViewport
          | undefined;
        compareSyncingRef.current = true;
        try {
          if (vp) {
            await vp.setImageIdIndex(nextIdx);
          }
          if (rightVp) {
            await rightVp.setImageIdIndex(syncedRight);
          }
        } finally {
          compareSyncingRef.current = false;
        }
        return;
      }
      if (vp) {
        await vp.setImageIdIndex(nextIdx);
      }
    },
    [viewMode, frames, compareFrames],
  );

  useEffect(() => {
    if (!cinePlaying) return;
    if ((viewMode !== 'stack' && viewMode !== 'compare') || frames.length <= 1) {
      setCinePlaying(false);
      return;
    }
    const intervalMs = Math.round(1000 / clampCineFps(cineFps));
    const timer = window.setInterval(() => {
      const next = nextCineSliceIndex(
        sliceIndexRef.current,
        frames.length,
        cineMode,
        cineDirRef.current,
      );
      cineDirRef.current = next.direction;
      sliceIndexRef.current = next.index;
      void handleSliceChange(next.index);
    }, intervalMs);
    return () => window.clearInterval(timer);
  }, [cinePlaying, cineFps, cineMode, viewMode, frames.length, handleSliceChange]);

  useEffect(() => {
    if (!showHistogram || (viewMode !== 'stack' && viewMode !== 'compare')) {
      setHistogramData(null);
      return;
    }
    const vpId = viewMode === 'compare' ? 'COMPARE_LEFT' : 'STACK_AXIAL';
    const vp = engineRef.current?.getViewport(vpId) as
      | (Types.IStackViewport & {
          getCornerstoneImage?: () =>
            | {
                getPixelData?: () => ArrayLike<number>;
                slope?: number;
                intercept?: number;
              }
            | undefined;
        })
      | undefined;
    if (!vp) {
      setHistogramData(null);
      return;
    }
    const csImg = typeof vp.getCornerstoneImage === 'function' ? vp.getCornerstoneImage() : undefined;
    const csPixels = csImg?.getPixelData?.();
    if (csPixels && csPixels.length > 0) {
      setHistogramData(
        computeIntensityHistogram(csPixels, {
          binCount: 64,
          rescaleSlope: csImg?.slope ?? 1,
          rescaleIntercept: csImg?.intercept ?? 0,
          modality: series?.modality,
        }),
      );
      return;
    }
    const imgData = vp.getImageData?.() as { scalarData?: ArrayLike<number> } | undefined;
    if (imgData?.scalarData && imgData.scalarData.length > 0) {
      setHistogramData(
        computeIntensityHistogram(imgData.scalarData, {
          binCount: 64,
          modality: series?.modality,
        }),
      );
      return;
    }
    setHistogramData(null);
  }, [showHistogram, viewMode, sliceIndex, series?.series_instance_uid, series?.modality, loadStatus]);

  const handleJumpToReportZ = useCallback(
    async (targetZMm: number) => {
      const targetIdx = findNearestSliceIndexForZ(frames, targetZMm);
      if (targetIdx === null) return;
      if (viewMode !== 'stack') {
        setViewMode('stack');
        onNavigateToSlice?.(series?.series_instance_uid ?? '', targetIdx);
        return;
      }
      await handleSliceChange(targetIdx);
    },
    [frames, viewMode, series?.series_instance_uid, onNavigateToSlice, handleSliceChange],
  );

  // Roving tabindex fallback for toolbar arrow-key navigation when native focusgroup is unavailable
  useEffect(() => {
    const bar = toolbarRef.current;
    if (!bar || 'focusGroup' in HTMLElement.prototype) return;

    const getButtons = () =>
      Array.from(bar.querySelectorAll<HTMLButtonElement>('button:not([disabled])'));

    const buttons = getButtons();
    if (buttons.length > 0) {
      const hasZero = buttons.some((b) => b.tabIndex === 0);
      if (!hasZero) {
        buttons.forEach((b, idx) => {
          b.tabIndex = idx === 0 ? 0 : -1;
        });
      } else {
        for (const b of buttons) {
          if (b.tabIndex !== 0) b.tabIndex = -1;
        }
      }
    }

    const onFocusIn = (evt: FocusEvent) => {
      const target = evt.target as HTMLButtonElement | null;
      if (!target || target.tagName !== 'BUTTON') return;
      const list = getButtons();
      if (!list.includes(target)) return;
      for (const b of list) {
        b.tabIndex = b === target ? 0 : -1;
      }
    };

    const onKeyDown = (evt: KeyboardEvent) => {
      const list = getButtons();
      if (list.length === 0) return;
      const activeIdx = list.indexOf(document.activeElement as HTMLButtonElement);
      if (activeIdx === -1) return;

      const isRtl = getComputedStyle(bar).direction === 'rtl';
      let nextIdx: number | null = null;
      if (evt.key === 'ArrowRight') {
        nextIdx = (activeIdx + (isRtl ? -1 : 1) + list.length) % list.length;
      } else if (evt.key === 'ArrowLeft') {
        nextIdx = (activeIdx + (isRtl ? 1 : -1) + list.length) % list.length;
      } else if (evt.key === 'Home') {
        nextIdx = 0;
      } else if (evt.key === 'End') {
        nextIdx = list.length - 1;
      }
      if (nextIdx !== null) {
        evt.preventDefault();
        for (const b of list) b.tabIndex = -1;
        list[nextIdx].tabIndex = 0;
        list[nextIdx].focus();
      }
    };

    bar.addEventListener('focusin', onFocusIn);
    bar.addEventListener('keydown', onKeyDown);
    return () => {
      bar.removeEventListener('focusin', onFocusIn);
      bar.removeEventListener('keydown', onKeyDown);
    };
  }, [
    viewMode,
    segmentations.length,
    srSiblingSeries.length,
    compareCandidates.length,
    localTags.length,
    series?.series_instance_uid,
  ]);

  // Global keyboard shortcuts ([ / ] slice scroll, 1-5 presets, R reset, M MPR, S SEG, Escape close drawer)
  useEffect(() => {
    const onKeyDown = (evt: KeyboardEvent) => {
      if (isEditableEventTarget(evt.target)) return;
      const action = resolveWorkstationShortcut(
        evt.key,
        { ctrlKey: evt.ctrlKey, metaKey: evt.metaKey, altKey: evt.altKey },
        {
          viewMode,
          isVolumetric: Boolean(series?.is_volumetric),
          hasSegmentations: segmentations.length > 0,
          hasOpenDrawer:
            showSimilar ||
            showMeasurements ||
            showReports ||
            showTags ||
            showHeaderInspector ||
            showHistogram ||
            showGsps,
          presetCount: activePresets.length,
          canCine: frames.length > 1,
        },
      );
      if (!action) return;
      evt.preventDefault();

      switch (action.type) {
        case 'closeDrawer':
          setShowSimilar(false);
          setShowMeasurements(false);
          setShowReports(false);
          setShowTags(false);
          setShowHeaderInspector(false);
          setShowHistogram(false);
          setShowGsps(false);
          break;
        case 'sliceDelta': {
          setCinePlaying(false);
          const next = Math.min(Math.max(0, sliceIndex + action.delta), Math.max(0, frames.length - 1));
          if (next !== sliceIndex && frames.length > 0) {
            void handleSliceChange(next);
          }
          break;
        }
        case 'presetIndex': {
          const chosen = activePresets[action.index];
          if (chosen) {
            handlePreset(chosen.id);
          }
          break;
        }
        case 'resetView':
          handleResetView();
          break;
        case 'toggleViewMode':
          setViewMode((prev) => (prev === 'stack' ? 'mpr' : 'stack'));
          break;
        case 'toggleSegOverlay':
          setSegOverlayEnabled((prev) => !prev);
          break;
        case 'toggleHeaderInspector':
          if (activeFrame) {
            handleToggleHeaderInspector();
          }
          break;
        case 'toggleCine':
          if (frames.length > 1) {
            setCinePlaying((prev) => !prev);
          }
          break;
        case 'toggleHistogram':
          handleToggleHistogram();
          break;
        case 'toggleShortcutsHelp':
          break;
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [
    viewMode,
    series?.is_volumetric,
    segmentations.length,
    showSimilar,
    showMeasurements,
    showReports,
    showTags,
    showHeaderInspector,
    showHistogram,
    showGsps,
    activePresets,
    sliceIndex,
    frames.length,
    activeFrame,
    handleSliceChange,
    handlePreset,
    handleResetView,
    handleToggleHeaderInspector,
    handleToggleHistogram,
  ]);

  if (!series) {
    return (
      <section className="empty-stage" aria-label="Empty Viewer">
        <div>
          <h2>No DICOM Series Selected</h2>
          <p>
            Click <strong>Seed 3D Phantoms</strong> or upload Part-10 <code>.dcm</code> files to
            populate Lance v2.2 datasets and launch the Cornerstone3D viewer.
          </p>
        </div>
      </section>
    );
  }

  if (series.modality === 'PR') {
    let parsedPr: GspsSummary | null = null;
    try {
      const rawPr = series.sr_text.split('\n---\n')[0]?.trim();
      if (rawPr?.startsWith('{')) {
        parsedPr = JSON.parse(rawPr) as GspsSummary;
      }
    } catch {
      parsedPr = null;
    }
    return (
      <section className="sr-report-card" aria-label="Presentation State">
        <h2>{parsedPr ? `GSPS: ${parsedPr.label}` : series.series_description}</h2>
        <p>
          <strong>Patient:</strong> {series.patient_name} ({series.patient_id}) ·{' '}
          <strong>Study:</strong> {series.study_description}
        </p>
        {parsedPr ? (
          <pre className="sr-report-pre">
            {[
              `Description: ${parsedPr.description}`,
              `LUT Shape: ${parsedPr.invert ? 'INVERSE' : 'IDENTITY'}`,
              `Rotation: ${parsedPr.rotation_deg}° · Flip Horizontal: ${parsedPr.horizontal_flip ? 'Y' : 'N'}`,
              parsedPr.window_center != null && parsedPr.window_width != null
                ? `Softcopy VOI LUT: L:${parsedPr.window_center} / W:${parsedPr.window_width}`
                : 'Softcopy VOI LUT: Series default',
              parsedPr.text_annotations.length > 0
                ? `Annotations: ${parsedPr.text_annotations.map((a) => a.text).join('; ')}`
                : 'Annotations: None',
            ].join('\n')}
          </pre>
        ) : (
          <pre className="sr-report-pre">{series.sr_text || 'Grayscale Softcopy Presentation State (PR)'}</pre>
        )}
        {volumetricSibling && (
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => onSelectSeries(volumetricSibling)}
          >
            Open Paired {volumetricSibling.modality} Volume ({volumetricSibling.frame_count} slices)
          </button>
        )}
      </section>
    );
  }

  if (series.modality === 'RTSTRUCT') {
    let parsedRt: RtStructSummary | null = null;
    try {
      const rawRt = series.sr_text.split('\n---\n')[0]?.trim();
      if (rawRt?.startsWith('{')) {
        parsedRt = JSON.parse(rawRt) as RtStructSummary;
      }
    } catch {
      parsedRt = null;
    }
    return (
      <section className="sr-report-card" aria-label="RT Structure Set">
        <h2>{parsedRt ? `RTSTRUCT: ${parsedRt.structure_set_label}` : series.series_description}</h2>
        <p>
          <strong>Patient:</strong> {series.patient_name} ({series.patient_id}) ·{' '}
          <strong>Study:</strong> {series.study_description}
        </p>
        {parsedRt ? (
          <ul className="gsps-list">
            {parsedRt.rois.map((roi) => (
              <li key={roi.roi_number} className="gsps-item">
                <div className="gsps-item-head">
                  <span className="rtstruct-roi-label">
                    <span
                      className="rtstruct-roi-swatch"
                      style={{
                        backgroundColor: `rgb(${roi.display_color_rgb[0]}, ${roi.display_color_rgb[1]}, ${roi.display_color_rgb[2]})`,
                      }}
                    />
                    <strong>{roi.roi_name}</strong>
                    <span className="rtstruct-roi-badge">{roi.roi_interpreted_type}</span>
                  </span>
                  <span className="similar-panel-sub">
                    {roi.contour_count} contour(s) · {roi.point_count} pt(s)
                  </span>
                </div>
              </li>
            ))}
          </ul>
        ) : (
          <pre className="sr-report-pre">{series.sr_text || 'DICOM RT Structure Set (RTSTRUCT)'}</pre>
        )}
        {volumetricSibling && (
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => onSelectSeries(volumetricSibling)}
          >
            Open Paired {volumetricSibling.modality} Volume ({volumetricSibling.frame_count} slices)
          </button>
        )}
      </section>
    );
  }

  if (series.modality === 'SM') {
    return <WsiViewerPanel series={series} />;
  }

  if (series.modality === 'DOC') {
    let parsedDoc: EncapsulatedPdfSummary | null = null;
    try {
      const rawDoc = series.sr_text.split('\n---\n')[0]?.trim();
      if (rawDoc?.startsWith('{')) {
        parsedDoc = JSON.parse(rawDoc) as EncapsulatedPdfSummary;
      }
    } catch {
      parsedDoc = null;
    }
    const title = parsedDoc?.document_title || series.series_description;
    return (
      <section className="sr-report-card pdf-viewer-card" aria-label="Encapsulated PDF Document">
        <div className="pdf-meta-bar">
          <div>
            <h2>{title}</h2>
            <p className="similar-panel-sub">
              <strong>Patient:</strong> {series.patient_name} ({series.patient_id}) ·{' '}
              <strong>Study:</strong> {series.study_description}
              {parsedDoc ? ` · ${parsedDoc.byte_length.toLocaleString()} bytes` : ''}
            </p>
          </div>
          <div className="toolbar-group">
            {pdfBlobUrl && (
              <a
                className="btn"
                href={pdfBlobUrl}
                download={`${title.replace(/[^a-zA-Z0-9._-]/g, '_')}.pdf`}
              >
                Download PDF
              </a>
            )}
            {volumetricSibling && (
              <button
                type="button"
                className="btn btn-primary"
                onClick={() => onSelectSeries(volumetricSibling)}
              >
                Open Paired {volumetricSibling.modality}
              </button>
            )}
          </div>
        </div>
        {pdfLoadError ? (
          <div role="alert" className="tag-error-msg">
            {pdfLoadError}
          </div>
        ) : pdfBlobUrl ? (
          <iframe
            className="pdf-embed-frame"
            title={title}
            src={pdfBlobUrl}
          />
        ) : (
          <p className="similar-status">Loading PDF document…</p>
        )}
      </section>
    );
  }

  if (series.modality === 'SR' || series.frame_count === 0) {
    return (
      <section className="sr-report-card" aria-label="Structured Report">
        <h2>{series.series_description}</h2>
        <p>
          <strong>Patient:</strong> {series.patient_name} ({series.patient_id}) ·{' '}
          <strong>Study:</strong> {series.study_description}
        </p>
        <pre className="sr-report-pre">{series.sr_text || 'No structured text content extracted.'}</pre>
        {volumetricSibling && (
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => onSelectSeries(volumetricSibling)}
          >
            Open Paired {volumetricSibling.modality} Volume ({volumetricSibling.frame_count} slices)
          </button>
        )}
      </section>
    );
  }

  const activePreset = activePresets.find((p) => p.id === presetId);
  const hudWc = activePreset?.wc ?? series.window_center_default;
  const hudWw = activePreset?.ww ?? series.window_width_default;

  const handleSaveGsps = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!series || gspsSaving) return;
    const cleanLabel = gspsLabel.trim();
    if (!cleanLabel) {
      setGspsError('Enter a presentation state label (1-16 chars).');
      return;
    }
    setGspsSaving(true);
    setGspsError(null);
    setGspsStatus(null);
    try {
      const cleanNote = gspsNote.trim();
      const created = await createSeriesPresentationState(
        series.study_instance_uid,
        series.series_instance_uid,
        {
          label: cleanLabel,
          description: gspsDesc.trim() || undefined,
          window_center: hudWc,
          window_width: hudWw,
          invert: gspsInverted,
          rotation_deg: gspsRotationDeg,
          horizontal_flip: gspsFlipH,
          referenced_sop_instance_uids: activeFrame?.sop_instance_uid
            ? [activeFrame.sop_instance_uid]
            : [],
          text_annotations: cleanNote
            ? [
                {
                  text: cleanNote,
                  anchor_x: 0.5,
                  anchor_y: 0.14,
                },
              ]
            : [],
          deidentify: deidentifyEnabled ? true : undefined,
        },
      );
      setSeriesData((prev) => ({
        ...prev,
        presentationStates: [
          ...prev.presentationStates.filter(
            (p) => p.pr_sop_instance_uid !== created.summary.pr_sop_instance_uid,
          ),
          created.summary,
        ],
      }));
      handleApplyGsps(created.summary);
      setGspsNote('');
      setGspsStatus(`Saved GSPS "${created.summary.label}" to Lance.`);
      await onCatalogUpdated?.();
    } catch (err) {
      setGspsError(err instanceof Error ? err.message : 'Failed to save presentation state');
    } finally {
      setGspsSaving(false);
    }
  };

  return (
    <>
      <div
        ref={toolbarRef}
        className="viewer-toolbar"
        role="toolbar"
        aria-label="Viewer controls"
        {...({ focusgroup: 'toolbar wrap' } as Record<string, string>)}
      >
        <div className="toolbar-group" role="group" aria-label="Viewport layout mode">
          <button
            type="button"
            className="btn"
            aria-pressed={viewMode === 'stack'}
            onClick={() => setViewMode('stack')}
          >
            2D Stack
          </button>
          <button
            type="button"
            className="btn"
            disabled={!series.is_volumetric}
            aria-pressed={viewMode === 'mpr'}
            onClick={() => setViewMode('mpr')}
          >
            3D MPR
          </button>
          <button
            type="button"
            className="btn"
            disabled={!series.is_volumetric}
            aria-pressed={viewMode === 'vr'}
            onClick={() => setViewMode('vr')}
          >
            3D VR
          </button>
          <button
            type="button"
            className="btn"
            disabled={compareCandidates.length === 0}
            aria-pressed={viewMode === 'compare'}
            onClick={() => setViewMode('compare')}
          >
            Compare
          </button>
          {bestPrior && (
            <button
              type="button"
              className="btn"
              aria-pressed={
                viewMode === 'compare' &&
                compareSeries?.series_instance_uid === bestPrior.series.series_instance_uid
              }
              aria-label={`Compare Prior (${formatPriorDeltaLabel(bestPrior.deltaDays, bestPrior.studyDateIso)})`}
              onClick={() => {
                setCompareSeriesUid(bestPrior.series.series_instance_uid);
                setSyncScroll(true);
                setSyncWl(true);
                setViewMode('compare');
              }}
            >
              Compare Prior
            </button>
          )}
        </div>
        <span className="toolbar-separator" role="separator" aria-orientation="vertical" />

        <div className="toolbar-group" role="group" aria-label="Interactive pointer tools">
          {(
            [
              ['WindowLevel', 'W/L'],
              ['Pan', 'Pan'],
              ['Zoom', 'Zoom'],
              ['Length', 'Length'],
              ['Bidirectional', 'RECIST'],
              ['EllipticalROI', 'ROI'],
            ] as [ToolMode, string][]
          ).map(([modeKey, label]) => (
            <button
              key={modeKey}
              type="button"
              className="btn"
              aria-pressed={toolMode === modeKey}
              onClick={() => setToolMode(modeKey)}
            >
              {label}
            </button>
          ))}
          {viewMode === 'mpr' && (
            <button
              type="button"
              className="btn"
              aria-pressed={toolMode === 'Crosshairs'}
              onClick={() => setToolMode('Crosshairs')}
            >
              Crosshairs
            </button>
          )}
        </div>
        <span className="toolbar-separator" role="separator" aria-orientation="vertical" />

        <div className="toolbar-group" role="group" aria-label="Window level presets">
          {activePresets.map((preset) => (
            <button
              key={preset.id}
              type="button"
              className="btn"
              aria-pressed={presetId === preset.id}
              onClick={() => handlePreset(preset.id)}
            >
              {preset.label}
            </button>
          ))}
          <button type="button" className="btn" onClick={handleResetView}>
            Reset View
          </button>
        </div>
        <span className="toolbar-separator" role="separator" aria-orientation="vertical" />

        <div className="toolbar-group" role="group" aria-label="Segmentation and similarity search">
          {segmentations.length > 0 && (
            <button
              type="button"
              className="btn"
              aria-pressed={segOverlayEnabled}
              onClick={() => setSegOverlayEnabled((prev) => !prev)}
            >
              SEG Overlay
            </button>
          )}
          {series.modality === 'SEG' && volumetricSibling && (
            <button
              type="button"
              className="btn"
              onClick={() => onSelectSeries(volumetricSibling)}
            >
              View on Paired {volumetricSibling.modality}
            </button>
          )}
          <button
            type="button"
            className="btn"
            aria-expanded={showSimilar}
            disabled={!activeFrame || similarLoading}
            onClick={() => void handleToggleSimilar()}
          >
            {similarLoading ? 'Searching...' : 'Similar Slices'}
          </button>
          <button
            type="button"
            className="btn"
            aria-expanded={showMeasurements}
            onClick={handleToggleMeasurements}
          >
            {measurements.length > 0 ? `Measurements (${measurements.length})` : 'Measurements'}
          </button>
          {srSiblingSeries.length > 0 && (
            <button
              type="button"
              className="btn"
              aria-expanded={showReports}
              onClick={handleToggleReports}
            >
              Reports ({srSiblingSeries.length})
            </button>
          )}
          <button
            type="button"
            className="btn"
            aria-expanded={showGsps}
            onClick={handleToggleGsps}
          >
            {presentationStates.length > 0 ? `GSPS (${presentationStates.length})` : 'GSPS'}
          </button>
          <button
            type="button"
            className="btn"
            aria-expanded={showRtStructs}
            onClick={handleToggleRtStructs}
          >
            {rtstructs.length > 0 ? `RTSTRUCT (${rtstructs.length})` : 'RTSTRUCT'}
          </button>
          <button
            type="button"
            className="btn"
            aria-expanded={showDocuments}
            onClick={handleToggleDocuments}
          >
            {documents.length > 0 ? `Docs (${documents.length})` : 'Docs'}
          </button>
          <button
            type="button"
            className="btn"
            aria-expanded={showTags}
            onClick={handleToggleTags}
          >
            {localTags.length > 0 ? `Tags (${localTags.length})` : 'Tags'}
          </button>
          <button
            type="button"
            className="btn"
            disabled={!activeFrame}
            aria-expanded={showHeaderInspector}
            title="Inspect active slice DICOM header tags (H · PS3.18 WADO-RS)"
            onClick={handleToggleHeaderInspector}
          >
            Header
          </button>
          <button
            type="button"
            className="btn"
            disabled={viewMode !== 'stack' && viewMode !== 'compare'}
            aria-pressed={showHistogram}
            title="Toggle HU / Intensity Histogram (I)"
            onClick={handleToggleHistogram}
          >
            Histogram
          </button>
          <button
            type="button"
            className="btn"
            onClick={() => void handleCopyWadoUrl('rs')}
          >
            Copy WADO-RS
          </button>
          <button
            type="button"
            className="btn"
            disabled={!activeFrame?.sop_instance_uid}
            onClick={() => void handleCopyWadoUrl('uri')}
          >
            Copy WADO-URI
          </button>
        </div>
      </div>

      <div
        role="status"
        aria-live="polite"
        className={wadoCopyStatus ? 'wado-copy-status visible' : 'wado-copy-status sr-only'}
      >
        {wadoCopyStatus}
      </div>

      {matchedProtocol && (
        <div
          className="compare-bar protocol-bar"
          role="region"
          aria-label="Hanging Protocol Controls"
        >
          <div className="compare-picker-group">
            <span className="protocol-pill">Protocol: {matchedProtocol.name}</span>
            <label htmlFor="hanging-protocol-select">Hanging Protocol</label>
            <select
              id="hanging-protocol-select"
              name="hanging_protocol"
              className="compare-select"
              value={selectedProtocolId}
              onChange={(e) => setSelectedProtocolId(e.target.value)}
            >
              {applicableProtocols.map((proto) => (
                <option key={proto.id} value={proto.id}>
                  {proto.name} ({proto.viewMode.toUpperCase()})
                </option>
              ))}
            </select>
            <button
              type="button"
              className="btn"
              onClick={() => handleApplyProtocol()}
            >
              Apply Protocol
            </button>
          </div>
          {protocolStatus && <span className="protocol-status-note">{protocolStatus}</span>}
        </div>
      )}

      {viewMode === 'vr' && (
        <div
          className="compare-bar mpr-projection-bar"
          role="region"
          aria-label="3D Volume Rendering Controls"
        >
          <div className="compare-picker-group">
            <label htmlFor="vr-preset-select">VR Transfer Preset</label>
            <select
              id="vr-preset-select"
              name="vr_preset"
              className="compare-select"
              value={vrPreset}
              onChange={(e) => setVrPreset(e.target.value as Volume3dPresetId)}
            >
              {vrPresets.map((p) => (
                <option key={p.id} value={p.id}>
                  {p.label}
                </option>
              ))}
            </select>
            <button type="button" className="btn" onClick={handleResetView}>
              Reset 3D Camera
            </button>
          </div>
          <span className="mpr-slab-readout">
            Drag: Trackball Rotate · Right-Drag: Zoom · Middle-Drag: Pan
          </span>
        </div>
      )}

      {viewMode === 'mpr' && (
        <div
          className="compare-bar mpr-projection-bar"
          role="region"
          aria-label="3D MPR Projection Controls"
        >
          <div className="compare-picker-group">
            <label htmlFor="mpr-projection-select">MPR Projection</label>
            <select
              id="mpr-projection-select"
              name="mpr_projection_mode"
              className="compare-select"
              aria-label="3D MPR projection mode"
              value={mprProjectionMode}
              onChange={(e) => setMprProjectionMode(e.target.value as MprProjectionMode)}
            >
              {MPR_PROJECTION_MODES.map((mode) => (
                <option key={mode} value={mode}>
                  {getMprProjectionLabel(mode)}
                </option>
              ))}
            </select>
          </div>
          <div className="mpr-slab-control">
            <label htmlFor="mpr-slab-slider">Slab Thickness</label>
            <input
              id="mpr-slab-slider"
              name="mpr_slab_thickness_mm"
              type="range"
              min={MIN_MPR_SLAB_THICKNESS_MM}
              max={MAX_MPR_SLAB_THICKNESS_MM}
              step={1}
              disabled={!isSlabProjectionMode(mprProjectionMode)}
              aria-label="MPR slab thickness (mm)"
              value={mprSlabThicknessMm}
              onChange={(e) => setMprSlabThicknessMm(clampSlabThicknessMm(Number(e.target.value)))}
            />
            <span className="mpr-slab-readout">
              {isSlabProjectionMode(mprProjectionMode) ? `${mprSlabThicknessMm} mm` : 'Thin'}
            </span>
          </div>
        </div>
      )}

      {loadError && (
        <div role="alert" className="status-banner">
          {loadError}
        </div>
      )}

      {viewMode === 'compare' && compareCandidates.length > 0 && (
        <div className="compare-bar" role="region" aria-label="2-Up Comparison Controls">
          <div className="compare-picker-group">
            <label htmlFor="compare-series-select">Compare with</label>
            <select
              id="compare-series-select"
              name="compare_series"
              className="compare-select"
              value={compareSeries?.series_instance_uid ?? ''}
              onChange={(e) => setCompareSeriesUid(e.target.value)}
            >
              {priorMatches.length > 0 ? (
                <>
                  <optgroup label="Patient Priors">
                    {priorMatches.map((m) => (
                      <option
                        key={m.series.series_instance_uid}
                        value={m.series.series_instance_uid}
                      >
                        Prior {formatPriorDeltaLabel(m.deltaDays, m.studyDateIso)} · [
                        {m.series.modality}] {m.series.series_description} ({m.series.frame_count}{' '}
                        frames)
                      </option>
                    ))}
                  </optgroup>
                  {otherCompareCandidates.length > 0 && (
                    <optgroup label="Other Imaging Series">
                      {otherCompareCandidates.map((cand) => (
                        <option key={cand.series_instance_uid} value={cand.series_instance_uid}>
                          [{cand.modality}] {cand.patient_name} · {cand.series_description} (
                          {cand.frame_count} frames)
                        </option>
                      ))}
                    </optgroup>
                  )}
                </>
              ) : (
                compareCandidates.map((cand) => (
                  <option key={cand.series_instance_uid} value={cand.series_instance_uid}>
                    [{cand.modality}] {cand.patient_name} · {cand.series_description} (
                    {cand.frame_count} frames)
                  </option>
                ))
              )}
            </select>
            {activePriorMatch && (
              <span className="prior-delta-badge">
                Current {formatDicomDateIso(series.study_date)} vs Prior{' '}
                {formatPriorDeltaLabel(activePriorMatch.deltaDays, activePriorMatch.studyDateIso)}
              </span>
            )}
          </div>
          <div className="compare-toggles-group">
            <button
              type="button"
              className="btn"
              aria-pressed={syncScroll}
              onClick={() => setSyncScroll((prev) => !prev)}
            >
              Sync Scroll
            </button>
            <button
              type="button"
              className="btn"
              aria-pressed={syncWl}
              onClick={() => setSyncWl((prev) => !prev)}
            >
              Sync W/L
            </button>
          </div>
        </div>
      )}

      {segOverlayEnabled && segLegendSegments.length > 0 && viewMode === 'mpr' && (
        <div className="mpr-seg-bar" role="region" aria-label="3D MPR Segmentation Controls">
          <div className="seg-toggles-group">
            {segLegendSegments.map((seg) => {
              const visible = !hiddenSegments[seg.segment_number];
              return (
                <button
                  key={seg.segment_number}
                  type="button"
                  className="seg-toggle-btn"
                  aria-pressed={visible}
                  onClick={() => toggleSegmentVisibility(seg.segment_number)}
                >
                  <span
                    className="seg-swatch"
                    aria-hidden="true"
                    style={{
                      backgroundColor: `rgb(${seg.color_rgba[0]}, ${seg.color_rgba[1]}, ${seg.color_rgba[2]})`,
                    }}
                  />
                  <span>{seg.segment_label}</span>
                </button>
              );
            })}
          </div>
          <div className="seg-opacity-control">
            <label htmlFor="seg-opacity-slider">Opacity</label>
            <input
              id="seg-opacity-slider"
              className="seg-opacity-slider"
              type="range"
              min={10}
              max={100}
              step={5}
              value={Math.round(segOpacity * 100)}
              onChange={(e) => setSegOpacity(Number(e.target.value) / 100)}
            />
            <span>{Math.round(segOpacity * 100)}%</span>
            <button type="button" className="btn seg-center-btn" onClick={centerMprCamerasOnSeg}>
              Center SEG
            </button>
          </div>
        </div>
      )}

      <div className="viewport-body">
        {viewMode === 'stack' ? (
          <div className="viewport-stage mode-stack">
            <div className="viewport-cell">
              <div
                ref={stackElRef}
                role="region"
                className="viewport-canvas-host"
                aria-label="2D Stack Viewport"
                onContextMenu={(e) => e.preventDefault()}
              />
              {segOverlayEnabled && (
                <>
                  <canvas
                    ref={segCanvasRef}
                    className="viewport-seg-overlay"
                    data-testid="seg-overlay-canvas"
                    aria-hidden="true"
                  />
                  {segLegendSegments.length > 0 && (
                    <div className="seg-legend" role="region" aria-label="Segmentation Legend">
                      <div className="seg-toggles-group">
                        {segLegendSegments.map((seg) => {
                          const visible = !hiddenSegments[seg.segment_number];
                          const isActiveOnSlice = matchedSegLayers.some(
                            (l) => l.segment.segment_number === seg.segment_number,
                          );
                          return (
                            <button
                              key={seg.segment_number}
                              type="button"
                              className="seg-toggle-btn"
                              aria-pressed={visible}
                              data-active={isActiveOnSlice ? 'true' : 'false'}
                              onClick={() => toggleSegmentVisibility(seg.segment_number)}
                            >
                              <span
                                className="seg-swatch"
                                aria-hidden="true"
                                style={{
                                  backgroundColor: `rgb(${seg.color_rgba[0]}, ${seg.color_rgba[1]}, ${seg.color_rgba[2]})`,
                                }}
                              />
                              <span>{seg.segment_label}</span>
                            </button>
                          );
                        })}
                      </div>
                      <div className="seg-opacity-control">
                        <label htmlFor="seg-opacity-slider">Opacity</label>
                        <input
                          id="seg-opacity-slider"
                          className="seg-opacity-slider"
                          type="range"
                          min={10}
                          max={100}
                          step={5}
                          value={Math.round(segOpacity * 100)}
                          onChange={(e) => setSegOpacity(Number(e.target.value) / 100)}
                        />
                        <span>{Math.round(segOpacity * 100)}%</span>
                      </div>
                    </div>
                  )}
                </>
              )}
              {activeFrame && rtstructs.length > 0 && (() => {
                const geom = frameGeometries[activeFrame.sop_instance_uid];
                const cols = geom?.cols ?? Math.max(series.columns, 1);
                const rows = geom?.rows ?? Math.max(series.rows, 1);
                const ipp: [number, number, number] = geom?.ipp ?? [0, 0, activeFrame.ipp_z];
                const iop: [number, number, number, number, number, number] =
                  geom?.iop ?? [1, 0, 0, 0, 1, 0];
                const rSp = geom?.rowSpacingMm ?? Math.max(series.spacing_y_mm, 1e-3);
                const cSp = geom?.colSpacingMm ?? Math.max(series.spacing_x_mm, 1e-3);
                const sliceTol = Math.max((series.spacing_z_mm || 1) * 0.55, 0.75);
                const shapes: {
                  key: string;
                  geomType: string;
                  color: string;
                  pointsStr: string;
                  cx?: number;
                  cy?: number;
                }[] = [];
                for (const rs of rtstructs) {
                  for (const roi of rs.rois) {
                    const roiKey = `${rs.rt_sop_instance_uid}:${roi.roi_number}`;
                    if (hiddenRtRois[roiKey]) continue;
                    const color = `rgb(${roi.display_color_rgb[0]}, ${roi.display_color_rgb[1]}, ${roi.display_color_rgb[2]})`;
                    roi.contours.forEach((c, cIdx) => {
                      const matchesSop =
                        Boolean(c.referenced_sop_instance_uid) &&
                        c.referenced_sop_instance_uid === activeFrame.sop_instance_uid;
                      const matchesZ =
                        c.z_mm != null && Math.abs(c.z_mm - activeFrame.ipp_z) <= sliceTol;
                      if (!matchesSop && !matchesZ) return;
                      const projected = c.points
                        .map((pt) => projectRtPointToPixel(pt, ipp, iop, rSp, cSp))
                        .filter((p): p is [number, number] => p !== null);
                      if (projected.length === 0) return;
                      shapes.push({
                        key: `${roiKey}:${cIdx}`,
                        geomType: c.geometric_type,
                        color,
                        pointsStr: projected.map((p) => `${p[0].toFixed(2)},${p[1].toFixed(2)}`).join(' '),
                        cx: projected[0][0],
                        cy: projected[0][1],
                      });
                    });
                  }
                }
                if (shapes.length === 0) return null;
                return (
                  <svg
                    className="rtstruct-overlay-svg"
                    viewBox={`0 0 ${cols} ${rows}`}
                    preserveAspectRatio="xMidYMid meet"
                    aria-label="RTSTRUCT contour overlays"
                  >
                    {shapes.map((s) =>
                      s.geomType === 'POINT' && s.cx != null && s.cy != null ? (
                        <circle
                          key={s.key}
                          cx={s.cx}
                          cy={s.cy}
                          r={Math.max(Math.min(cols, rows) * 0.012, 2.5)}
                          fill={s.color}
                          stroke="#0f172a"
                          strokeWidth={1}
                        />
                      ) : s.geomType === 'OPEN_PLANAR' ? (
                        <polyline
                          key={s.key}
                          points={s.pointsStr}
                          fill="none"
                          stroke={s.color}
                          strokeWidth={Math.max(Math.min(cols, rows) * 0.004, 1.25)}
                        />
                      ) : (
                        <polygon
                          key={s.key}
                          points={s.pointsStr}
                          fill={s.color}
                          fillOpacity={rtFillOpacity}
                          stroke={s.color}
                          strokeWidth={Math.max(Math.min(cols, rows) * 0.004, 1.25)}
                        />
                      ),
                    )}
                  </svg>
                );
              })()}
              {activeGspsAnnotations.length > 0 && (
                <div
                  className="gsps-overlay-layer"
                  aria-label="GSPS text annotations"
                >
                  {activeGspsAnnotations.map((ann, idx) => {
                    const leftPct = ((ann.anchor_x ?? 0.5) * 100).toFixed(1);
                    const topPct = ((ann.anchor_y ?? 0.14) * 100).toFixed(1);
                    return (
                      <span
                        key={`${ann.text}-${idx}`}
                        className="gsps-overlay-label"
                        style={{ left: `${leftPct}%`, top: `${topPct}%` }}
                      >
                        {ann.text}
                      </span>
                    );
                  })}
                </div>
              )}
              <div className="viewport-hud">
                {series.modality} · {series.rows}×{series.columns} · Slice {sliceIndex + 1}/
                {Math.max(frames.length, series.frame_count)}
                {activeFrame ? ` · z = ${activeFrame.ipp_z.toFixed(1)} mm` : ''} · W:{hudWw} L:
                {hudWc}
              </div>
            </div>
          </div>
        ) : viewMode === 'compare' ? (
          <div className="viewport-stage mode-compare">
            <div className="viewport-cell">
              <div
                ref={compareLeftElRef}
                role="region"
                className="viewport-canvas-host"
                aria-label="Primary Comparison Viewport"
                onContextMenu={(e) => e.preventDefault()}
              />
              {activeGspsAnnotations.length > 0 && (
                <div
                  className="gsps-overlay-layer"
                  aria-label="GSPS text annotations"
                >
                  {activeGspsAnnotations.map((ann, idx) => {
                    const leftPct = ((ann.anchor_x ?? 0.5) * 100).toFixed(1);
                    const topPct = ((ann.anchor_y ?? 0.14) * 100).toFixed(1);
                    return (
                      <span
                        key={`${ann.text}-${idx}`}
                        className="gsps-overlay-label"
                        style={{ left: `${leftPct}%`, top: `${topPct}%` }}
                      >
                        {ann.text}
                      </span>
                    );
                  })}
                </div>
              )}
              <div className="viewport-hud">
                {activePriorMatch
                  ? `Current (${formatDicomDateIso(series.study_date)}): `
                  : 'Primary: '}
                {series.modality} · {series.series_description} · Slice {sliceIndex + 1}/
                {Math.max(frames.length, series.frame_count)}
                {activeFrame ? ` · z = ${activeFrame.ipp_z.toFixed(1)} mm` : ''} · W:{hudWw} L:
                {hudWc}
              </div>
            </div>
            <div className="viewport-cell">
              <div
                ref={compareRightElRef}
                role="region"
                className="viewport-canvas-host"
                aria-label="Secondary Comparison Viewport"
                onContextMenu={(e) => e.preventDefault()}
              />
              {activeGspsAnnotations.length > 0 && (
                <div
                  className="gsps-overlay-layer"
                  aria-label="GSPS text annotations"
                >
                  {activeGspsAnnotations.map((ann, idx) => {
                    const leftPct = ((ann.anchor_x ?? 0.5) * 100).toFixed(1);
                    const topPct = ((ann.anchor_y ?? 0.14) * 100).toFixed(1);
                    return (
                      <span
                        key={`${ann.text}-${idx}`}
                        className="gsps-overlay-label"
                        style={{ left: `${leftPct}%`, top: `${topPct}%` }}
                      >
                        {ann.text}
                      </span>
                    );
                  })}
                </div>
              )}
              <div className="viewport-hud">
                {activePriorMatch
                  ? `Prior (${formatPriorDeltaLabel(activePriorMatch.deltaDays, activePriorMatch.studyDateIso)}): `
                  : 'Secondary: '}
                {compareSeries?.modality ?? 'CMP'} ·{' '}
                {compareSeries?.series_description ?? ''} · Slice {compareSliceIndex + 1}/
                {Math.max(compareFrames.length, compareSeries?.frame_count ?? 1)}
                {compareFrames[compareSliceIndex]
                  ? ` · z = ${compareFrames[compareSliceIndex].ipp_z.toFixed(1)} mm`
                  : ''}
                {' · '}
                {syncScroll
                  ? `Sync: ${getCompareSyncBasis(frames, compareFrames, sliceIndex) === 'ipp_z' ? 'z-mm' : 'ratio'}`
                  : 'Independent'}
              </div>
            </div>
          </div>
        ) : viewMode === 'vr' ? (
          <div className="viewport-stage mode-vr">
            <div className="viewport-cell">
              <div
                ref={vrElRef}
                role="region"
                className="viewport-canvas-host"
                aria-label="3D Volume Rendering Viewport"
                onContextMenu={(e) => e.preventDefault()}
              />
              {activeGspsAnnotations.length > 0 && (
                <div
                  className="gsps-overlay-layer"
                  aria-label="GSPS text annotations"
                >
                  {activeGspsAnnotations.map((ann, idx) => {
                    const leftPct = ((ann.anchor_x ?? 0.5) * 100).toFixed(1);
                    const topPct = ((ann.anchor_y ?? 0.14) * 100).toFixed(1);
                    return (
                      <span
                        key={`${ann.text}-${idx}`}
                        className="gsps-overlay-label"
                        style={{ left: `${leftPct}%`, top: `${topPct}%` }}
                      >
                        {ann.text}
                      </span>
                    );
                  })}
                </div>
              )}
              <div className="viewport-hud">
                3D VR · {getVolume3dPresetLabel(vrPreset)} ({vrPreset}) · Trackball Rotate
              </div>
            </div>
          </div>
        ) : (
          <div className="viewport-stage mode-mpr">
            <div className="viewport-cell">
              <div
                ref={axialElRef}
                role="region"
                className="viewport-canvas-host"
                aria-label="Axial MPR Viewport"
                onContextMenu={(e) => e.preventDefault()}
              />
              {segOverlayEnabled && (
                <canvas
                  ref={mprSegAxialCanvasRef}
                  className="viewport-seg-overlay"
                  data-testid="mpr-seg-overlay-axial"
                  aria-hidden="true"
                />
              )}
              {activeGspsAnnotations.length > 0 && (
                <div
                  className="gsps-overlay-layer"
                  aria-label="GSPS text annotations"
                >
                  {activeGspsAnnotations.map((ann, idx) => {
                    const leftPct = ((ann.anchor_x ?? 0.5) * 100).toFixed(1);
                    const topPct = ((ann.anchor_y ?? 0.14) * 100).toFixed(1);
                    return (
                      <span
                        key={`${ann.text}-${idx}`}
                        className="gsps-overlay-label"
                        style={{ left: `${leftPct}%`, top: `${topPct}%` }}
                      >
                        {ann.text}
                      </span>
                    );
                  })}
                </div>
              )}
              <div className="viewport-hud">
                Axial
                {mprFocalPoint
                  ? ` · (${mprFocalPoint.map((c) => c.toFixed(1)).join(', ')}) mm`
                  : ''}
                {` · W:${hudWw} L:${hudWc}`}
              </div>
            </div>
            <div className="viewport-cell">
              <div
                ref={sagittalElRef}
                role="region"
                className="viewport-canvas-host"
                aria-label="Sagittal MPR Viewport"
                onContextMenu={(e) => e.preventDefault()}
              />
              {segOverlayEnabled && (
                <canvas
                  ref={mprSegSagittalCanvasRef}
                  className="viewport-seg-overlay"
                  data-testid="mpr-seg-overlay-sagittal"
                  aria-hidden="true"
                />
              )}
              {activeGspsAnnotations.length > 0 && (
                <div
                  className="gsps-overlay-layer"
                  aria-label="GSPS text annotations"
                >
                  {activeGspsAnnotations.map((ann, idx) => {
                    const leftPct = ((ann.anchor_x ?? 0.5) * 100).toFixed(1);
                    const topPct = ((ann.anchor_y ?? 0.14) * 100).toFixed(1);
                    return (
                      <span
                        key={`${ann.text}-${idx}`}
                        className="gsps-overlay-label"
                        style={{ left: `${leftPct}%`, top: `${topPct}%` }}
                      >
                        {ann.text}
                      </span>
                    );
                  })}
                </div>
              )}
              <div className="viewport-hud">Sagittal</div>
            </div>
            <div className="viewport-cell">
              <div
                ref={coronalElRef}
                role="region"
                className="viewport-canvas-host"
                aria-label="Coronal MPR Viewport"
                onContextMenu={(e) => e.preventDefault()}
              />
              {segOverlayEnabled && (
                <canvas
                  ref={mprSegCoronalCanvasRef}
                  className="viewport-seg-overlay"
                  data-testid="mpr-seg-overlay-coronal"
                  aria-hidden="true"
                />
              )}
              {activeGspsAnnotations.length > 0 && (
                <div
                  className="gsps-overlay-layer"
                  aria-label="GSPS text annotations"
                >
                  {activeGspsAnnotations.map((ann, idx) => {
                    const leftPct = ((ann.anchor_x ?? 0.5) * 100).toFixed(1);
                    const topPct = ((ann.anchor_y ?? 0.14) * 100).toFixed(1);
                    return (
                      <span
                        key={`${ann.text}-${idx}`}
                        className="gsps-overlay-label"
                        style={{ left: `${leftPct}%`, top: `${topPct}%` }}
                      >
                        {ann.text}
                      </span>
                    );
                  })}
                </div>
              )}
              <div className="viewport-hud">Coronal</div>
            </div>
          </div>
        )}

        {showSimilar && (
          <aside className="similar-panel scroller" aria-label="Similar Slices">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">Similar Slices</h2>
              <button
                type="button"
                className="btn"
                onClick={() => setShowSimilar(false)}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              768-d Lance cosine KNN from Slice #{activeFrame?.instance_number ?? sliceIndex + 1}
            </p>
            {similarError && (
              <div role="alert" className="similar-status">
                {similarError}
              </div>
            )}
            {!similarLoading && !similarError && similarHits.length === 0 && (
              <p className="similar-status">No similar slices indexed.</p>
            )}
            <ul className="similar-list">
              {similarHits.map((hit) => (
                <li key={`${hit.series_instance_uid}:${hit.sop_instance_uid}:${hit.frame_number}`}>
                  <button
                    type="button"
                    className="similar-hit-btn"
                    onClick={() => void handleSelectSimilarHit(hit)}
                  >
                    <div className="similar-hit-top">
                      <span className="similar-hit-label">
                        [{hit.modality}] Slice #{hit.instance_number}
                      </span>
                      <span className="similar-score-badge">
                        {(Math.max(0, hit.similarity) * 100).toFixed(1)}%
                      </span>
                    </div>
                    <div className="similar-hit-meta">
                      z = {hit.ipp_z.toFixed(1)} mm · {hit.series_description}
                    </div>
                  </button>
                </li>
              ))}
            </ul>
          </aside>
        )}

        {showMeasurements && (
          <aside className="similar-panel scroller" aria-label="Measurements">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">Measurements</h2>
              <button
                type="button"
                className="btn"
                onClick={() => setShowMeasurements(false)}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              Draw with Length, RECIST, or ROI tools, then persist as a DICOM TID 1500 SR via STOW-RS.
            </p>
            {srSaveStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {srSaveStatus}
              </div>
            )}
            {measurements.length === 0 ? (
              <p className="similar-status">No measurements on this series yet.</p>
            ) : (
              <ul className="similar-list">
                {measurements.map((m) => (
                  <li key={m.uid} className="measurement-card">
                    <div className="similar-hit-top">
                      <span className="similar-score-badge">{m.tool}</span>
                      <button
                        type="button"
                        className="btn measurement-remove-btn"
                        aria-label={`Remove measurement ${measurementLabels[m.uid] ?? m.label}`}
                        onClick={() => handleRemoveMeasurement(m.uid)}
                      >
                        Remove
                      </button>
                    </div>
                    <input
                      type="text"
                      className="measurement-input"
                      aria-label={`Label for ${m.tool} measurement`}
                      value={measurementLabels[m.uid] ?? m.label}
                      onChange={(e) =>
                        setMeasurementLabels((prev) => ({ ...prev, [m.uid]: e.target.value }))
                      }
                    />
                    <div className="similar-hit-meta">
                      {formatMeasurementSummary(m)}
                      {m.slice_z_mm !== null ? ` · z = ${m.slice_z_mm.toFixed(1)} mm` : ''}
                    </div>
                  </li>
                ))}
              </ul>
            )}
            <div className="field-group">
              <label htmlFor="sr-findings-note" className="similar-panel-sub">
                Findings Note
              </label>
              <textarea
                id="sr-findings-note"
                className="measurement-textarea"
                rows={3}
                placeholder="Optional clinical impression..."
                value={findingsNote}
                onChange={(e) => setFindingsNote(e.target.value)}
              />
            </div>
            <button
              type="button"
              className="btn btn-primary"
              disabled={!canAnnotate || savingSr || measurements.length === 0}
              title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
              onClick={() => void handleSaveMeasurementSr()}
            >
              {savingSr ? 'Saving SR...' : 'Save DICOM SR (STOW-RS)'}
            </button>
          </aside>
        )}

        {showReports && srSiblingSeries.length > 0 && (
          <aside className="similar-panel scroller" aria-label="Clinical Reports">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">Clinical Reports</h2>
              <button
                type="button"
                className="btn"
                onClick={() => setShowReports(false)}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              Paired DICOM Structured Reports (`TID 1500` / clinical narrative) alongside {series.modality}.
            </p>
            <p className="sr-summary-badges">
              {studySrSummary.totalFindings} finding{studySrSummary.totalFindings === 1 ? '' : 's'} ·{' '}
              {studySrSummary.totalBadges} quantitative badge
              {studySrSummary.totalBadges === 1 ? '' : 's'}
            </p>
            {reportCopyStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {reportCopyStatus}
              </div>
            )}
            <div className="similar-list">
              {studySrSummary.reports.map((report) => (
                <section key={report.seriesUid} className="sr-report-block">
                  <div className="similar-hit-top">
                    <span className="similar-hit-label">{report.seriesDescription}</span>
                    <button
                      type="button"
                      className="btn sr-jump-btn"
                      disabled={!report.srText.trim()}
                      onClick={() => void handleCopySrReport(report.srText)}
                    >
                      Copy Report
                    </button>
                  </div>
                  {report.entries.length === 0 ? (
                    <p className="similar-status">No structured text content extracted.</p>
                  ) : (
                    <dl className="sr-findings-list">
                      {report.entries.map((entry, idx) => (
                        <div key={`${report.seriesUid}-${idx}`} className="sr-finding-row">
                          <dt>{entry.label}</dt>
                          <dd>
                            {entry.value}
                            {entry.badges.length > 0 && (
                              <div className="sr-badge-row" aria-label="Quantitative measurements">
                                {entry.badges.map((badge) => (
                                  <span key={badge} className="sr-badge">
                                    {badge}
                                  </span>
                                ))}
                              </div>
                            )}
                            {entry.sliceZMm !== null && frames.length > 0 && (
                              <div>
                                <button
                                  type="button"
                                  className="btn sr-jump-btn"
                                  onClick={() => void handleJumpToReportZ(entry.sliceZMm!)}
                                >
                                  Jump to z = {entry.sliceZMm.toFixed(1)} mm
                                </button>
                              </div>
                            )}
                          </dd>
                        </div>
                      ))}
                    </dl>
                  )}
                </section>
              ))}
            </div>
          </aside>
        )}
        {showDocuments && (
          <aside className="similar-panel scroller rtstruct-drawer" aria-label="Encapsulated PDF Documents">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">Encapsulated PDF Documents</h2>
              <button
                type="button"
                className="btn"
                onClick={() => setShowDocuments(false)}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              DICOM Encapsulated PDF (`1.2.840.10008.5.1.4.1.1.104.1`) documents attached to this study.
            </p>
            {pdfUploadStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {pdfUploadStatus}
              </div>
            )}
            {pdfUploadError && (
              <div role="alert" className="tag-error-msg">
                {pdfUploadError}
              </div>
            )}
            {documents.length === 0 ? (
              <p className="similar-status">No PDF documents attached to this study yet.</p>
            ) : (
              <ul className="gsps-list">
                {documents.map((doc) => {
                  const docSeries = siblingSeries.find(
                    (s) => s.series_instance_uid === doc.series_instance_uid,
                  );
                  return (
                    <li key={doc.sop_instance_uid} className="gsps-item">
                      <div className="gsps-item-head">
                        <strong>{doc.document_title}</strong>
                        <div className="toolbar-group">
                          {docSeries && (
                            <button
                              type="button"
                              className="btn"
                              onClick={() => onSelectSeries(docSeries)}
                            >
                              View
                            </button>
                          )}
                          <button
                            type="button"
                            className="btn"
                            onClick={() => {
                              void fetchEncapsulatedPdfBlob(
                                doc.study_instance_uid,
                                doc.series_instance_uid,
                                doc.sop_instance_uid,
                              ).then((blob) => {
                                const url = URL.createObjectURL(blob);
                                const a = document.createElement('a');
                                a.href = url;
                                a.download = `${doc.document_title.replace(/[^a-zA-Z0-9._-]/g, '_')}.pdf`;
                                a.click();
                                URL.revokeObjectURL(url);
                              });
                            }}
                          >
                            Download
                          </button>
                        </div>
                      </div>
                      <div className="similar-panel-sub">
                        {doc.byte_length.toLocaleString()} bytes
                        {doc.content_date ? ` · ${doc.content_date}` : ''}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
            {canAnnotate && (
              <form
                className="tag-form"
                onSubmit={(e) => {
                  e.preventDefault();
                }}
              >
                <div className="field-group">
                  <label htmlFor="pdf-title-input" className="similar-panel-sub">
                    Document Title
                  </label>
                  <input
                    id="pdf-title-input"
                    type="text"
                    className="measurement-input"
                    value={pdfTitleInput}
                    onChange={(e) => setPdfTitleInput(e.target.value)}
                  />
                </div>
                <div className="field-group">
                  <label htmlFor="pdf-file-input" className="similar-panel-sub">
                    Upload PDF
                  </label>
                  <input
                    id="pdf-file-input"
                    type="file"
                    accept="application/pdf,.pdf"
                    disabled={pdfUploading}
                    onChange={(e) => {
                      const file = e.target.files?.[0];
                      if (!file || !series) return;
                      setPdfUploading(true);
                      setPdfUploadError(null);
                      setPdfUploadStatus(null);
                      void uploadSeriesEncapsulatedPdf(
                        series.study_instance_uid,
                        series.series_instance_uid,
                        file,
                        {
                          title: pdfTitleInput.trim() || file.name.replace(/\.pdf$/i, ''),
                          deidentify: deidentifyEnabled ? true : undefined,
                        },
                      )
                        .then(async (res) => {
                          setSeriesData((prev) => ({
                            ...prev,
                            documents: [...prev.documents, res.summary],
                          }));
                          setPdfUploadStatus(`Uploaded "${res.summary.document_title}".`);
                          await onCatalogUpdated?.();
                        })
                        .catch((err) => {
                          setPdfUploadError(
                            err instanceof Error ? err.message : 'PDF upload failed',
                          );
                        })
                        .finally(() => {
                          setPdfUploading(false);
                          e.target.value = '';
                        });
                    }}
                  />
                </div>
              </form>
            )}
          </aside>
        )}
        {showRtStructs && (
          <aside className="similar-panel scroller rtstruct-drawer" aria-label="RT Structure Sets">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">RT Structure Sets</h2>
              <button
                type="button"
                className="btn"
                onClick={() => setShowRtStructs(false)}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              DICOM PS3.3 RTSTRUCT (`1.2.840.10008.5.1.4.1.1.481.3`) 3D ROI contour overlays.
            </p>
            <div className="field-group">
              <label htmlFor="rt-fill-opacity" className="similar-panel-sub">
                Contour Fill Opacity ({Math.round(rtFillOpacity * 100)}%)
              </label>
              <input
                id="rt-fill-opacity"
                type="range"
                min={0}
                max={60}
                step={2}
                value={Math.round(rtFillOpacity * 100)}
                onChange={(e) => setRtFillOpacity(Number(e.target.value) / 100)}
              />
            </div>
            {rtstructs.length === 0 ? (
              <p className="similar-status">No RT Structure Sets linked to this series yet.</p>
            ) : (
              rtstructs.map((rs) => (
                <section key={rs.rt_sop_instance_uid} className="rtstruct-group">
                  <h3 className="similar-panel-title">
                    {rs.structure_set_label}
                    {rs.structure_set_date ? ` · ${rs.structure_set_date}` : ''}
                  </h3>
                  <ul className="gsps-list">
                    {rs.rois.map((roi) => {
                      const roiKey = `${rs.rt_sop_instance_uid}:${roi.roi_number}`;
                      const visible = !hiddenRtRois[roiKey];
                      const firstContour = roi.contours[0];
                      const targetSliceIdx = (() => {
                        if (!firstContour || frames.length === 0) return -1;
                        if (firstContour.referenced_sop_instance_uid) {
                          const bySop = frames.findIndex(
                            (f) => f.sop_instance_uid === firstContour.referenced_sop_instance_uid,
                          );
                          if (bySop >= 0) return bySop;
                        }
                        if (firstContour.z_mm != null) {
                          let bestIdx = 0;
                          let bestDist = Infinity;
                          frames.forEach((f, idx) => {
                            const d = Math.abs(f.ipp_z - firstContour.z_mm!);
                            if (d < bestDist) {
                              bestDist = d;
                              bestIdx = idx;
                            }
                          });
                          return bestIdx;
                        }
                        return -1;
                      })();
                      return (
                        <li key={roiKey} className="gsps-item">
                          <div className="gsps-item-head">
                            <label className="gsps-checkbox-row">
                              <input
                                type="checkbox"
                                checked={visible}
                                onChange={(e) =>
                                  setHiddenRtRois((prev) => ({
                                    ...prev,
                                    [roiKey]: !e.target.checked,
                                  }))
                                }
                              />
                              <span
                                className="rtstruct-roi-swatch"
                                style={{
                                  backgroundColor: `rgb(${roi.display_color_rgb[0]}, ${roi.display_color_rgb[1]}, ${roi.display_color_rgb[2]})`,
                                }}
                              />
                              <strong>{roi.roi_name}</strong>
                              <span className="rtstruct-roi-badge">
                                {roi.roi_interpreted_type}
                              </span>
                            </label>
                            {targetSliceIdx >= 0 && (
                              <button
                                type="button"
                                className="btn"
                                onClick={() => {
                                  setSliceIndex(targetSliceIdx);
                                  const vp = engineRef.current?.getViewport(
                                    'STACK_AXIAL',
                                  ) as Types.IStackViewport | undefined;
                                  if (vp) {
                                    void vp.setImageIdIndex(targetSliceIdx);
                                  }
                                }}
                              >
                                Jump
                              </button>
                            )}
                          </div>
                          <div className="similar-panel-sub">
                            {roi.contour_count} contour(s) · {roi.point_count} pt(s)
                            {roi.roi_description ? ` · ${roi.roi_description}` : ''}
                          </div>
                        </li>
                      );
                    })}
                  </ul>
                </section>
              ))
            )}
          </aside>
        )}
        {showGsps && (
          <aside className="similar-panel scroller gsps-drawer" aria-label="GSPS Presentation States">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">GSPS Presentation States</h2>
              <button
                type="button"
                className="btn"
                onClick={() => setShowGsps(false)}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              DICOM PS3.3 Softcopy Presentation States (W/L, LUT invert, rotation, flip &amp; graphic text).
            </p>
            {gspsStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {gspsStatus}
              </div>
            )}
            {gspsError && (
              <div role="alert" className="tag-error-msg">
                {gspsError}
              </div>
            )}
            {presentationStates.length === 0 ? (
              <p className="similar-status">No GSPS presentation states saved for this series yet.</p>
            ) : (
              <ul className="gsps-list">
                {presentationStates.map((ps) => {
                  const isActive = activeGspsId === ps.pr_sop_instance_uid;
                  return (
                    <li
                      key={ps.pr_sop_instance_uid}
                      className={isActive ? 'gsps-item is-active' : 'gsps-item'}
                    >
                      <div className="gsps-item-head">
                        <strong>{ps.label}</strong>
                        <button
                          type="button"
                          className="btn"
                          onClick={() => handleApplyGsps(ps)}
                        >
                          {isActive ? 'Applied' : 'Apply'}
                        </button>
                      </div>
                      <div className="similar-panel-sub">
                        {ps.window_center != null && ps.window_width != null
                          ? `L:${ps.window_center} W:${ps.window_width}`
                          : 'Default W/L'}{' '}
                        · {ps.invert ? 'INVERSE' : 'IDENTITY'} · {ps.rotation_deg}°
                        {ps.horizontal_flip ? ' · Flip H' : ''}
                        {ps.text_annotations.length > 0
                          ? ` · ${ps.text_annotations.length} note(s)`
                          : ''}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}

            <form className="tag-form" method="POST" onSubmit={(e) => void handleSaveGsps(e)}>
              <h3 className="similar-panel-title">Save Current View as GSPS</h3>
              <div className="field-group">
                <label htmlFor="gsps-label-input" className="similar-panel-sub">
                  Label (CS, 1–16 chars)
                </label>
                <input
                  id="gsps-label-input"
                  name="gsps_label"
                  type="text"
                  maxLength={16}
                  className="measurement-input"
                  value={gspsLabel}
                  onChange={(e) => setGspsLabel(e.target.value)}
                />
              </div>
              <div className="field-group">
                <label htmlFor="gsps-desc-input" className="similar-panel-sub">
                  Description
                </label>
                <input
                  id="gsps-desc-input"
                  name="gsps_description"
                  type="text"
                  className="measurement-input"
                  placeholder="Optional description"
                  value={gspsDesc}
                  onChange={(e) => setGspsDesc(e.target.value)}
                />
              </div>
              <div className="field-group">
                <label htmlFor="gsps-note-input" className="similar-panel-sub">
                  Overlay Text Note
                </label>
                <input
                  id="gsps-note-input"
                  name="gsps_note"
                  type="text"
                  className="measurement-input"
                  placeholder="Optional graphic annotation"
                  value={gspsNote}
                  onChange={(e) => setGspsNote(e.target.value)}
                />
              </div>
              <label className="gsps-checkbox-row">
                <input
                  type="checkbox"
                  checked={gspsInverted}
                  onChange={(e) => {
                    const next = e.target.checked;
                    setGspsInverted(next);
                    applyPresentationTransforms(hudWc, hudWw, next, gspsRotationDeg, gspsFlipH);
                  }}
                />
                <span>Invert Grayscale LUT (INVERSE)</span>
              </label>
              <label className="gsps-checkbox-row">
                <input
                  type="checkbox"
                  checked={gspsFlipH}
                  onChange={(e) => {
                    const next = e.target.checked;
                    setGspsFlipH(next);
                    applyPresentationTransforms(hudWc, hudWw, gspsInverted, gspsRotationDeg, next);
                  }}
                />
                <span>Flip Horizontal</span>
              </label>
              <div className="field-group">
                <label htmlFor="gsps-rotation-select" className="similar-panel-sub">
                  Rotation
                </label>
                <select
                  id="gsps-rotation-select"
                  className="measurement-input"
                  value={gspsRotationDeg}
                  onChange={(e) => {
                    const next = Number(e.target.value);
                    setGspsRotationDeg(next);
                    applyPresentationTransforms(hudWc, hudWw, gspsInverted, next, gspsFlipH);
                  }}
                >
                  <option value={0}>0°</option>
                  <option value={90}>90°</option>
                  <option value={180}>180°</option>
                  <option value={270}>270°</option>
                </select>
              </div>
              <button
                type="submit"
                className="btn btn-primary"
                disabled={!canAnnotate || gspsSaving}
                title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
              >
                {gspsSaving ? 'Saving GSPS...' : 'Save GSPS'}
              </button>
            </form>
          </aside>
        )}

        {showTags && (
          <aside className="similar-panel scroller" aria-label="Cohort Tags">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">Cohort Tags</h2>
              <button
                type="button"
                className="btn"
                onClick={() => setShowTags(false)}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              Persistent labels stored on <code>dicom_series.lance</code> for cohort search and CSV/JSON export.
            </p>
            {tagStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {tagStatus}
              </div>
            )}
            {tagError && (
              <div id="cohort-tag-error" role="alert" className="tag-error-msg">
                {tagError}
              </div>
            )}
            {localTags.length === 0 ? (
              <p className="similar-status">No cohort tags assigned to this series yet.</p>
            ) : (
              <ul className="tag-list">
                {localTags.map((tag) => (
                  <li key={tag} className="tag-chip-item">
                    <span className="tag-chip">{tag}</span>
                    <button
                      type="button"
                      className="btn tag-remove-btn"
                      disabled={!canAnnotate || tagsSaving}
                      title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
                      aria-label={`Remove tag ${tag}`}
                      onClick={() => void handleRemoveTag(tag)}
                    >
                      Remove
                    </button>
                  </li>
                ))}
              </ul>
            )}
            <form
              className="tag-form"
              method="POST"
              onSubmit={(e) => void handleAddTag(e)}
            >
              <div className="field-group">
                <label htmlFor="cohort-tag-input" className="similar-panel-sub">
                  Add cohort tag
                </label>
                <span id="cohort-tag-hint" className="similar-panel-sub">
                  Lowercase letters, numbers, dots, underscores, or hyphens (1-48 chars).
                </span>
                <input
                  ref={tagInputRef}
                  id="cohort-tag-input"
                  name="cohort_tag"
                  type="text"
                  list="workspace-available-tags"
                  className="measurement-input"
                  placeholder="e.g. lung-rads-4b"
                  pattern={String.raw`[a-zA-Z0-9][a-zA-Z0-9._\-]{0,47}`}
                  autoCorrect="off"
                  autoCapitalize="none"
                  spellCheck={false}
                  enterKeyHint="done"
                  aria-invalid={tagInteracted && !isTagCandidateValid ? 'true' : 'false'}
                  aria-describedby={
                    tagInteracted && !isTagCandidateValid && tagError
                      ? 'cohort-tag-hint cohort-tag-error'
                      : 'cohort-tag-hint'
                  }
                  value={tagInput}
                  onBlur={() => {
                    if (tagInput.trim().length > 0) {
                      setTagInteracted(true);
                    }
                  }}
                  onChange={(e) => {
                    setTagInput(e.target.value);
                    if (tagError) setTagError(null);
                  }}
                />
                <datalist id="workspace-available-tags">
                  {availableTags
                    .filter((t) => !localTags.includes(t))
                    .map((t) => (
                      <option key={t} value={t} />
                    ))}
                </datalist>
              </div>
              <button
                type="submit"
                className="btn btn-primary"
                disabled={!canAnnotate || tagsSaving}
                title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
              >
                {tagsSaving ? 'Saving...' : 'Add Tag'}
              </button>
            </form>
          </aside>
        )}
        {showHeaderInspector && (
          <aside
            className="similar-panel header-inspector-panel scroller"
            aria-label="DICOM Header Tags"
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                e.stopPropagation();
                setShowHeaderInspector(false);
              }
            }}
          >
            <div className="similar-panel-header">
              <h2 id={headerTitleId} className="similar-panel-title">
                DICOM Header
              </h2>
              <div className="header-inspector-actions">
                <button
                  type="button"
                  className="btn"
                  disabled={!headerDoc}
                  onClick={() => void handleCopyHeaderJson()}
                >
                  Copy JSON
                </button>
                <button
                  type="button"
                  className="btn"
                  onClick={() => setShowHeaderInspector(false)}
                >
                  Close
                </button>
              </div>
            </div>
            <p className="similar-panel-sub">
              Slice #{activeFrame?.instance_number ?? sliceIndex + 1} · SOP{' '}
              <code>
                {activeFrame
                  ? activeFrame.sop_instance_uid.slice(-16)
                  : 'N/A'}
              </code>
            </p>
            {(() => {
              const specs: Array<{ label: string; value: string }> = [];
              const scanner = [series.manufacturer, series.manufacturer_model_name]
                .map((s) => s?.trim())
                .filter(Boolean)
                .join(' ');
              if (scanner) specs.push({ label: 'Scanner', value: scanner });
              if (series.institution_name?.trim()) {
                specs.push({ label: 'Institution', value: series.institution_name.trim() });
              }
              if (series.station_name?.trim()) {
                specs.push({ label: 'Station', value: series.station_name.trim() });
              }
              if (series.protocol_name?.trim()) {
                specs.push({ label: 'Protocol', value: series.protocol_name.trim() });
              }
              if (series.convolution_kernel?.trim()) {
                specs.push({ label: 'Recon Kernel', value: series.convolution_kernel.trim() });
              }
              if (series.reconstruction_method?.trim()) {
                specs.push({ label: 'Recon Method', value: series.reconstruction_method.trim() });
              }
              if (
                typeof series.slice_thickness_mm === 'number' &&
                Number.isFinite(series.slice_thickness_mm) &&
                series.slice_thickness_mm > 0
              ) {
                specs.push({ label: 'Slice Thickness', value: `${series.slice_thickness_mm} mm` });
              }
              if (
                typeof series.ctdi_vol === 'number' &&
                Number.isFinite(series.ctdi_vol) &&
                series.ctdi_vol > 0
              ) {
                specs.push({ label: 'CTDIvol', value: `${series.ctdi_vol} mGy` });
              }
              if (series.scanner_software_version?.trim()) {
                specs.push({ label: 'Software', value: series.scanner_software_version.trim() });
              }
              if (series.device_serial_number?.trim()) {
                specs.push({ label: 'Serial #', value: series.device_serial_number.trim() });
              }
              if (series.study_time?.trim()) {
                specs.push({ label: 'Study Time', value: series.study_time.trim() });
              }
              if (specs.length === 0) return null;
              return (
                <section className="acq-inspector-section" aria-label="Acquisition Specifications">
                  <h3 className="acq-inspector-title">Acquisition Specifications</h3>
                  <dl className="acq-spec-grid">
                    {specs.map((spec) => (
                      <div key={spec.label} className="acq-spec-item">
                        <dt>{spec.label}</dt>
                        <dd>{spec.value}</dd>
                      </div>
                    ))}
                  </dl>
                </section>
              );
            })()}
            {headerCopyStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {headerCopyStatus}
              </div>
            )}
            <div className="field-group">
              <label htmlFor={headerFilterId} className="similar-panel-sub">
                Filter DICOM tags
              </label>
              <input
                id={headerFilterId}
                type="search"
                className="measurement-input"
                placeholder="Tag, keyword, or value..."
                autoCorrect="off"
                autoCapitalize="none"
                spellCheck={false}
                value={headerFilter}
                onChange={(e) => setHeaderFilter(e.target.value)}
              />
            </div>
            {headerLoading && (
              <p className="similar-panel-sub">Loading PS3.18 instance metadata...</p>
            )}
            {headerError && (
              <div role="alert" className="tag-error-msg">
                {headerError}
              </div>
            )}
            {!headerLoading && !headerError && (
              <>
                <p className="similar-panel-sub">
                  Showing {filteredHeaderRows.length} of {allHeaderRows.length} tags
                </p>
                {filteredHeaderRows.length === 0 ? (
                  <p className="similar-status">No matching DICOM tags found.</p>
                ) : (
                  <div
                    className="header-tag-table-wrap"
                    role="region"
                    aria-labelledby={headerTitleId}
                    tabIndex={0}
                  >
                    <table className="header-tag-table">
                      <thead>
                        <tr>
                          <th scope="col">Tag</th>
                          <th scope="col">VR</th>
                          <th scope="col">Keyword</th>
                          <th scope="col">Value</th>
                        </tr>
                      </thead>
                      <tbody>
                        {filteredHeaderRows.map((row) => (
                          <tr key={row.rawTag}>
                            <th scope="row" className="header-tag-id">
                              {row.tag}
                            </th>
                            <td className="header-tag-vr">{row.vr}</td>
                            <td className="header-tag-kw">{row.keyword}</td>
                            <td className="header-tag-val">{row.value}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
              </>
            )}
          </aside>
        )}

        {showHistogram && (
          <aside className="similar-panel scroller histogram-panel" aria-label="Intensity Histogram">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">
                {series.modality === 'CT' ? 'HU Histogram' : 'Intensity Histogram'}
              </h2>
              <button
                type="button"
                className="btn"
                onClick={() => setShowHistogram(false)}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              Slice #{activeFrame?.instance_number ?? sliceIndex + 1} · Active W:{hudWw} L:{hudWc}
            </p>
            {histogramData ? (
              <>
                {(() => {
                  const winBand = windowRangeFraction(
                    histogramData.min,
                    histogramData.max,
                    hudWc,
                    hudWw,
                  );
                  const bandX = (winBand.leftPct / 100) * 320;
                  const bandW = (winBand.widthPct / 100) * 320;
                  const barW = 320 / histogramData.bins.length;
                  return (
                    <svg
                      className="histogram-svg"
                      viewBox="0 0 320 110"
                      role="img"
                      aria-label={`${histogramData.unit} distribution from ${histogramData.min.toFixed(0)} to ${histogramData.max.toFixed(0)} ${histogramData.unit}, mean ${histogramData.mean.toFixed(1)}, active window center ${hudWc} width ${hudWw}`}
                    >
                      <rect x={0} y={0} width={320} height={110} fill="#020617" rx={6} />
                      <rect
                        x={bandX}
                        y={6}
                        width={Math.max(2, bandW)}
                        height={98}
                        fill="rgba(56, 189, 248, 0.16)"
                        stroke="#38bdf8"
                        strokeWidth={1}
                        strokeDasharray="3 2"
                      />
                      {histogramData.bins.map((bin) => {
                        const h = Math.max(1, bin.normalizedHeight * 92);
                        return (
                          <rect
                            key={bin.index}
                            x={bin.index * barW}
                            y={104 - h}
                            width={Math.max(1, barW - 0.8)}
                            height={h}
                            fill="#7dd3fc"
                          />
                        );
                      })}
                    </svg>
                  );
                })()}
                <dl className="histogram-stats">
                  <div>
                    <dt>Min / Max</dt>
                    <dd>
                      {histogramData.min.toFixed(0)} / {histogramData.max.toFixed(0)}{' '}
                      {histogramData.unit}
                    </dd>
                  </div>
                  <div>
                    <dt>Mean ± SD</dt>
                    <dd>
                      {histogramData.mean.toFixed(1)} ± {histogramData.stdDev.toFixed(1)}
                    </dd>
                  </div>
                  <div>
                    <dt>P5 – P95</dt>
                    <dd>
                      {histogramData.p5.toFixed(0)} – {histogramData.p95.toFixed(0)}{' '}
                      {histogramData.unit}
                    </dd>
                  </div>
                  <div>
                    <dt>Sampled Pixels</dt>
                    <dd>
                      {histogramData.sampleCount.toLocaleString()} /{' '}
                      {histogramData.totalPixels.toLocaleString()}
                    </dd>
                  </div>
                </dl>
              </>
            ) : (
              <p className="similar-status">
                Pixel distribution unavailable until the active slice image finishes loading.
              </p>
            )}
          </aside>
        )}
      </div>

      <div className="slice-scrubber">
        {(viewMode === 'stack' || viewMode === 'compare') && frames.length > 1 && (
          <>
            <div className="cine-controls" role="group" aria-label="Cine playback controls">
              <button
                type="button"
                className="btn cine-btn"
                aria-pressed={cinePlaying}
                title="Play or pause Cine loop (P)"
                onClick={() => setCinePlaying((prev) => !prev)}
              >
                {cinePlaying ? 'Pause Cine' : 'Play Cine'}
              </button>
              <select
                aria-label="Cine frame rate"
                className="cine-fps-select"
                value={cineFps}
                onChange={(e) => setCineFps(clampCineFps(Number(e.target.value)))}
              >
                {CINE_FPS_OPTIONS.map((fps) => (
                  <option key={fps} value={fps}>
                    {fps} fps
                  </option>
                ))}
              </select>
              <button
                type="button"
                className="btn cine-btn"
                title="Toggle Cine playback mode (Loop / Boomerang)"
                aria-pressed={cineMode === 'boomerang'}
                onClick={() =>
                  setCineMode((prev) => (prev === 'loop' ? 'boomerang' : 'loop'))
                }
              >
                {cineMode === 'loop' ? 'Loop' : 'Boomerang'}
              </button>
            </div>
            <label htmlFor="slice-slider">Slice index</label>
            <input
              id="slice-slider"
              className="slice-range"
              type="range"
              min={0}
              max={frames.length - 1}
              value={sliceIndex}
              onChange={(e) => {
                setCinePlaying(false);
                void handleSliceChange(Number(e.target.value));
              }}
            />
          </>
        )}
        <span role="status" aria-live="polite">
          {loadStatus}
        </span>
      </div>
    </>
  );
}
