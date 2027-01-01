import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent } from 'react';
import {
  apiFetch,
  ApiForbiddenError,
  type ApiRole,
  ApiUnauthorizedError,
  bulkUpdateSeriesTags,
  type BulkTagSeriesTarget,
  type CohortExportFormat,
  type CohortScope,
  createSecondaryCapture,
  type CreateSecondaryCaptureResponse,
  type DatasetVersionsReport,
  deleteSeries,
  deleteStudy,
  downloadCohortExport,
  downloadSeriesNifti,
  downloadSeriesZip,
  downloadStudyZip,
  fetchDatasetVersions,
  fetchInferenceModels,
  fetchStats,
  getAuthToken,
  importNiftiSegmentation,
  type InferenceModelDescriptor,
  type InferenceRunResponse,
  ingestDirectory,
  parseTagListInput,
  prefetchStudyPriors,
  type PrefetchExecutionReport,
  routeStudyToPacs,
  runSeriesInference,
  type ScBoundingBox,
  searchByImage,
  type SearchFacetFilters,
  type SearchMode,
  searchStudies,
  seedPhantoms,
  setAuthToken,
  type SimilarFrameHit,
  subscribeServerEvents,
  uploadDicomFiles,
  type UpsWorkitem,
  type SeriesSummary,
  type StoreStats,
  type StudySummary,
} from './api/client';
import { DicomWorkspace } from './cornerstone/DicomWorkspace';
import { purgeCornerstoneMemory } from './cornerstone/init';
import { INITIAL_CATALOG_STATUS, resolveStatusAfterRefresh } from './statusMessage';
import {
  formatDicomDateIso,
  formatPriorDeltaLabel,
  pickBestPriorForStudy,
} from './cornerstone/priorPairing';
import { isEditableEventTarget, WORKSTATION_SHORTCUTS } from './cornerstone/workstationShortcuts';
import { AnalyticsModal, type AnalyticsModalHandle } from './components/AnalyticsModal';
import { AuditLogModal, type AuditLogModalHandle } from './components/AuditLogModal';
import { DeidPreviewModal, type DeidPreviewModalHandle } from './components/DeidPreviewModal';
import { triggerBlobDownload } from './components/dialogUtils';
import { GatewayModal, type GatewayModalHandle } from './components/GatewayModal';
import { MaintenanceModal, type MaintenanceModalHandle } from './components/MaintenanceModal';
import { SqlExplorerModal, type SqlExplorerModalHandle } from './components/SqlExplorerModal';
import { WebhooksModal, type WebhooksModalHandle } from './components/WebhooksModal';
import { WorklistModal, type WorklistModalHandle } from './components/WorklistModal';

const MODALITY_FILTERS = ['ALL', 'CT', 'MR', 'SR', 'SEG'];
const SEARCH_MODES: { id: SearchMode; label: string }[] = [
  { id: 'hybrid', label: 'Hybrid' },
  { id: 'bm25', label: 'BM25' },
  { id: 'vector', label: 'Vector' },
];

function SeriesThumbnail({ url, modality }: { url: string | null; modality: string }) {
  const hasToken = Boolean(getAuthToken());
  const [blobSrc, setBlobSrc] = useState<string | null>(null);

  useEffect(() => {
    if (!url || !hasToken) {
      setBlobSrc(null);
      return;
    }
    let cancelled = false;
    let objectUrl: string | null = null;
    void apiFetch(url)
      .then((res) => (res.ok ? res.blob() : null))
      .then((blob) => {
        if (cancelled || !blob) return;
        objectUrl = URL.createObjectURL(blob);
        setBlobSrc(objectUrl);
      })
      .catch(() => {
        if (!cancelled) setBlobSrc(null);
      });
    return () => {
      cancelled = true;
      if (objectUrl) {
        URL.revokeObjectURL(objectUrl);
      }
    };
  }, [url, hasToken]);

  const effectiveSrc = url ? (hasToken ? blobSrc : url) : null;
  if (!effectiveSrc) {
    return (
      <div className="series-thumb-placeholder" aria-hidden="true">
        {modality}
      </div>
    );
  }
  return (
    <img
      src={effectiveSrc}
      alt={`${modality} thumbnail`}
      className="series-thumb"
      width={44}
      height={44}
    />
  );
}

export function App() {
  const [studies, setStudies] = useState<StudySummary[]>([]);
  const [selectedSeries, setSelectedSeries] = useState<SeriesSummary | null>(null);
  const [stats, setStats] = useState<StoreStats | null>(null);
  const [query, setQuery] = useState('');
  const [modality, setModality] = useState('ALL');
  const [searchMode, setSearchMode] = useState<SearchMode>('hybrid');
  const [bodyPart, setBodyPart] = useState('');
  const [studyDateFrom, setStudyDateFrom] = useState('');
  const [studyDateTo, setStudyDateTo] = useState('');
  const [cohortTag, setCohortTag] = useState('');
  const [manufacturerFilter, setManufacturerFilter] = useState('');
  const [institutionFilter, setInstitutionFilter] = useState('');
  const [protocolFilter, setProtocolFilter] = useState('');
  const [kernelFilter, setKernelFilter] = useState('');
  const [maxSliceThicknessMm, setMaxSliceThicknessMm] = useState('');
  const [maxCtdiVol, setMaxCtdiVol] = useState('');
  const [pendingSliceIndex, setPendingSliceIndex] = useState<number | null>(null);
  const [pendingCompareSeriesUid, setPendingCompareSeriesUid] = useState<string | null>(null);
  const [statusMessage, setStatusMessage] = useState(INITIAL_CATALOG_STATUS);
  const [busy, setBusy] = useState(false);

  const [authRequired, setAuthRequired] = useState(false);
  const [tokenInput, setTokenInput] = useState('');
  const [confirmDeleteStudyUid, setConfirmDeleteStudyUid] = useState<string | null>(null);
  const [confirmDeleteSeriesKey, setConfirmDeleteSeriesKey] = useState<string | null>(null);

  const [dirPath, setDirPath] = useState('');
  const [selectedFiles, setSelectedFiles] = useState<FileList | null>(null);
  const [deidentifyUpload, setDeidentifyUpload] = useState(false);
  const uploadDialogRef = useRef<HTMLDialogElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  const exportDialogRef = useRef<HTMLDialogElement | null>(null);
  const [datasetVersions, setDatasetVersions] = useState<DatasetVersionsReport | null>(null);
  const [loadingVersions, setLoadingVersions] = useState(false);
  const [exportScope, setExportScope] = useState<CohortScope>('series');
  const [exportFormat, setExportFormat] = useState<CohortExportFormat>('csv');
  const [exportVersion, setExportVersion] = useState('');
  const [exportModality, setExportModality] = useState('ALL');
  const [exportStudyUid, setExportStudyUid] = useState('');
  const [exportTag, setExportTag] = useState('');
  const [exportLimit, setExportLimit] = useState('');

  const maintModalRef = useRef<MaintenanceModalHandle | null>(null);
  const auditModalRef = useRef<AuditLogModalHandle | null>(null);
  const deidModalRef = useRef<DeidPreviewModalHandle | null>(null);
  const webhooksModalRef = useRef<WebhooksModalHandle | null>(null);
  const sqlModalRef = useRef<SqlExplorerModalHandle | null>(null);
  const analyticsModalRef = useRef<AnalyticsModalHandle | null>(null);
  const worklistModalRef = useRef<WorklistModalHandle | null>(null);
  const gatewayModalRef = useRef<GatewayModalHandle | null>(null);

  const [activeJobCount, setActiveJobCount] = useState(0);

  const imageSearchDialogRef = useRef<HTMLDialogElement | null>(null);
  const visualFileInputRef = useRef<HTMLInputElement | null>(null);
  const [visualFile, setVisualFile] = useState<File | null>(null);
  const [visualTextHint, setVisualTextHint] = useState('');
  const [visualModality, setVisualModality] = useState('ALL');
  const [visualHits, setVisualHits] = useState<SimilarFrameHit[]>([]);
  const [visualBusy, setVisualBusy] = useState(false);
  const [visualStatus, setVisualStatus] = useState('');

  const bulkTagDialogRef = useRef<HTMLDialogElement | null>(null);
  const bulkAddTagsRef = useRef<HTMLInputElement | null>(null);
  const [bulkAddTagsInput, setBulkAddTagsInput] = useState('');
  const [bulkRemoveTagsInput, setBulkRemoveTagsInput] = useState('');
  const [bulkIncludeNonImaging, setBulkIncludeNonImaging] = useState(false);
  const [bulkTagError, setBulkTagError] = useState<string | null>(null);
  const [bulkTagBusy, setBulkTagBusy] = useState(false);

  const routeDialogRef = useRef<HTMLDialogElement | null>(null);
  const [routeStudy, setRouteStudy] = useState<StudySummary | null>(null);
  const [routeDestAe, setRouteDestAe] = useState('');
  const [routeSeriesUid, setRouteSeriesUid] = useState('');
  const [routeBusy, setRouteBusy] = useState(false);
  const [routeError, setRouteError] = useState<string | null>(null);
  const prefetchDialogRef = useRef<HTMLDialogElement | null>(null);
  const [prefetchStudy, setPrefetchStudy] = useState<StudySummary | null>(null);
  const [prefetchSourceAe, setPrefetchSourceAe] = useState('');
  const [prefetchMoveDestAe, setPrefetchMoveDestAe] = useState('');
  const [prefetchMaxPriors, setPrefetchMaxPriors] = useState('3');
  const [prefetchLookbackDays, setPrefetchLookbackDays] = useState('365');
  const [prefetchMatchModality, setPrefetchMatchModality] = useState(true);
  const [prefetchMatchBodyPart, setPrefetchMatchBodyPart] = useState(true);
  const [prefetchDryRun, setPrefetchDryRun] = useState(true);
  const [prefetchBusy, setPrefetchBusy] = useState(false);
  const [prefetchError, setPrefetchError] = useState<string | null>(null);
  const [prefetchReport, setPrefetchReport] = useState<PrefetchExecutionReport | null>(null);
  const shortcutsDialogRef = useRef<HTMLDialogElement | null>(null);


  const niftiDialogRef = useRef<HTMLDialogElement | null>(null);
  const niftiFileInputRef = useRef<HTMLInputElement | null>(null);
  const [niftiTarget, setNiftiTarget] = useState<{ study: StudySummary; series: SeriesSummary } | null>(null);
  const [niftiFile, setNiftiFile] = useState<File | null>(null);
  const [niftiDescInput, setNiftiDescInput] = useState('');
  const [niftiLabelsInput, setNiftiLabelsInput] = useState('1:Lesion');
  const [niftiBusy, setNiftiBusy] = useState(false);
  const [niftiError, setNiftiError] = useState<string | null>(null);

  const [sseConnected, setSseConnected] = useState(false);

  const inferenceDialogRef = useRef<HTMLDialogElement | null>(null);
  const [inferenceModels, setInferenceModels] = useState<InferenceModelDescriptor[]>([]);
  const [inferenceModelId, setInferenceModelId] = useState('ct-nodule-detector-v1');
  const [inferenceWorkitemUid, setInferenceWorkitemUid] = useState<string>('');
  const [inferenceMinHu, setInferenceMinHu] = useState('-350');
  const [inferenceMaxHu, setInferenceMaxHu] = useState('350');
  const [inferenceZThreshold, setInferenceZThreshold] = useState('2.0');
  const [inferenceSegmentLabel, setInferenceSegmentLabel] = useState('');
  const [inferenceCreateSeg, setInferenceCreateSeg] = useState(true);
  const [inferenceCreateSr, setInferenceCreateSr] = useState(true);
  const [inferenceBusy, setInferenceBusy] = useState(false);
  const [inferenceError, setInferenceError] = useState<string | null>(null);
  const [inferenceResult, setInferenceResult] = useState<InferenceRunResponse | null>(null);

  const scDialogRef = useRef<HTMLDialogElement | null>(null);
  const [scSeriesDesc, setScSeriesDesc] = useState('');
  const [scFrameIndex, setScFrameIndex] = useState('0');
  const [scWindow, setScWindow] = useState('');
  const [scBannerText, setScBannerText] = useState('');
  const [scIncludeBox, setScIncludeBox] = useState(false);
  const [scBoxX, setScBoxX] = useState('16');
  const [scBoxY, setScBoxY] = useState('16');
  const [scBoxW, setScBoxW] = useState('48');
  const [scBoxH, setScBoxH] = useState('48');
  const [scBoxLabel, setScBoxLabel] = useState('ROI');
  const [scDeidentify, setScDeidentify] = useState(false);
  const [scBusy, setScBusy] = useState(false);
  const [scError, setScError] = useState<string | null>(null);
  const [scResult, setScResult] = useState<CreateSecondaryCaptureResponse | null>(null);

  const bulkTargetSeries = useMemo<BulkTagSeriesTarget[]>(() => {
    const targets: BulkTagSeriesTarget[] = [];
    for (const st of studies) {
      for (const ser of st.series) {
        if (!bulkIncludeNonImaging && (ser.modality === 'SR' || ser.modality === 'SEG')) {
          continue;
        }
        targets.push({
          study_instance_uid: ser.study_instance_uid,
          series_instance_uid: ser.series_instance_uid,
        });
      }
    }
    return targets;
  }, [studies, bulkIncludeNonImaging]);

  const handleApiError = useCallback((err: unknown, fallback: string) => {
    if (err instanceof ApiUnauthorizedError) {
      setAuthToken(null);
      setAuthRequired(true);
      setStatusMessage('Authentication required: enter bearer token to unlock catalog.');
      return;
    }
    if (err instanceof ApiForbiddenError) {
      setStatusMessage(err.message);
      return;
    }
    setStatusMessage(err instanceof Error ? err.message : fallback);
  }, []);

  const currentRole: ApiRole = stats?.current_role ?? 'admin';
  const canAnnotate = currentRole === 'annotate' || currentRole === 'admin';
  const canAdmin = currentRole === 'admin';

  const refreshStatsQuiet = useCallback(() => {
    void fetchStats()
      .then(setStats)
      .catch(() => undefined);
  }, []);

  const refreshData = useCallback(
    async (
      nextQuery: string,
      nextModality: string,
      nextMode: SearchMode,
      nextFilters: SearchFacetFilters = {},
      options?: { preserveStatus?: boolean },
    ) => {
      const [studyResults, nextStats] = await Promise.all([
        searchStudies(nextQuery, nextModality, nextMode, nextFilters),
        fetchStats(),
      ]);
      setAuthRequired(false);
      setStudies(studyResults);
      setStats(nextStats);
      setSelectedSeries((prev) => {
        if (prev) {
          for (const st of studyResults) {
            const match = st.series.find(
              (s) => s.series_instance_uid === prev.series_instance_uid,
            );
            if (match) return match;
          }
        }
        for (const st of studyResults) {
          const imaging = st.series.find((s) => s.frame_count > 0 && s.modality !== 'SEG');
          if (imaging) return imaging;
        }
        for (const st of studyResults) {
          const anyFrames = st.series.find((s) => s.frame_count > 0);
          if (anyFrames) return anyFrames;
        }
        return studyResults[0]?.series[0] ?? null;
      });
      const totalSeries = studyResults.reduce((acc, st) => acc + st.series.length, 0);
      const preserveStatus = options?.preserveStatus === true;
      setStatusMessage((prev) =>
        resolveStatusAfterRefresh(prev, studyResults.length, totalSeries, preserveStatus),
      );
    },
    [],
  );

  useEffect(() => {
    void refreshData('', 'ALL', 'hybrid', {}).catch((err) => {
      handleApiError(err, 'Failed to load catalog');
    });
    return () => {
      purgeCornerstoneMemory();
    };
  }, [refreshData, handleApiError]);

  useEffect(() => {
    if (authRequired) {
      setSseConnected(false);
      return;
    }
    const controller = new AbortController();
    let refreshTimer: number | null = null;
    void subscribeServerEvents(
      (ev) => {
        if (
          ev.event === 'gateway.peers_updated' ||
          ev.event === 'gateway.calling_aes_updated' ||
          ev.event === 'gateway.peer_policy_updated'
        ) {
          gatewayModalRef.current?.refreshIfOpen();
          void fetchStats()
            .then(setStats)
            .catch(() => undefined);
          return;
        }
        if (
          ev.event === 'study.ingested' ||
          ev.event === 'study.assembled' ||
          ev.event === 'prefetch.completed' ||
          ev.event === 'sr.created' ||
          ev.event === 'sc.created' ||
          ev.event === 'gsps.created' ||
          ev.event === 'rtstruct.created' ||
          ev.event === 'document.created' ||
          ev.event === 'inference.completed' ||
          ev.event === 'seg.imported' ||
          ev.event === 'study.deleted' ||
          ev.event === 'series.deleted' ||
          ev.event === 'tags.updated' ||
          ev.event === 'retention.completed' ||
          ev.event === 'workitem.created' ||
          ev.event === 'workitem.updated'
        ) {
          if (ev.event === 'prefetch.completed' && typeof ev.data.priors_moved === 'number') {
            setStatusMessage(
              `Prefetch completed from ${String(ev.data.source_ae ?? 'PACS')}: moved ${ev.data.priors_moved} prior(s).`,
            );
          }
          if (ev.event === 'study.assembled' || ev.event === 'prefetch.completed') {
            gatewayModalRef.current?.refreshIfOpen();
          }
          if (refreshTimer !== null) {
            window.clearTimeout(refreshTimer);
          }
          refreshTimer = window.setTimeout(() => {
            void refreshData(
              query,
              modality,
              searchMode,
              {
                bodyPart: bodyPart || undefined,
                studyDateFrom: studyDateFrom || undefined,
                studyDateTo: studyDateTo || undefined,
                tag: cohortTag || undefined,
              },
              { preserveStatus: true },
            ).catch(() => undefined);
          }, 350);
        }
      },
      setSseConnected,
      controller.signal,
    );
    return () => {
      if (refreshTimer !== null) {
        window.clearTimeout(refreshTimer);
      }
      controller.abort();
      setSseConnected(false);
    };
  }, [
    authRequired,
    query,
    modality,
    searchMode,
    bodyPart,
    studyDateFrom,
    studyDateTo,
    cohortTag,
    refreshData,
  ]);

  // Progressive fallback for browsers without native <dialog closedby="any">
  useEffect(() => {
    if ('closedBy' in HTMLDialogElement.prototype) return;
    const dialogs = [
      uploadDialogRef.current,
      exportDialogRef.current,
      imageSearchDialogRef.current,
      bulkTagDialogRef.current,
      routeDialogRef.current,
      prefetchDialogRef.current,
      shortcutsDialogRef.current,
      niftiDialogRef.current,
      inferenceDialogRef.current,
      scDialogRef.current,
    ].filter((d): d is HTMLDialogElement => d !== null);
    if (dialogs.length === 0) return;

    const cleanups = dialogs.map((dialog) => {
      let pressedOutside = false;
      const isOutside = (e: PointerEvent) => {
        const r = dialog.getBoundingClientRect();
        return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
      };
      const onDown = (e: PointerEvent) => {
        pressedOutside = isOutside(e);
      };
      const onUp = (e: PointerEvent) => {
        if (pressedOutside && isOutside(e)) {
          dialog.close();
        }
      };
      dialog.addEventListener('pointerdown', onDown);
      dialog.addEventListener('pointerup', onUp);
      return () => {
        dialog.removeEventListener('pointerdown', onDown);
        dialog.removeEventListener('pointerup', onUp);
      };
    });
    return () => {
      for (const cleanup of cleanups) {
        cleanup();
      }
    };
  }, []);

  // Toggle Keyboard Shortcuts (`?`) and SQL Explorer (`Q`) outside editable controls
  useEffect(() => {
    const onKeyDown = (evt: KeyboardEvent) => {
      if (evt.ctrlKey || evt.metaKey || evt.altKey) return;
      if (evt.key === '?') {
        const dialog = shortcutsDialogRef.current;
        if (!dialog) return;
        if (dialog.open) {
          evt.preventDefault();
          dialog.close();
          return;
        }
        if (isEditableEventTarget(evt.target)) return;
        evt.preventDefault();
        dialog.showModal();
        return;
      }
      if ((evt.key === 'q' || evt.key === 'Q') && !authRequired) {
        if (isEditableEventTarget(evt.target)) return;
        evt.preventDefault();
        sqlModalRef.current?.toggle();
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [authRequired]);

  const currentFacetFilters = (): SearchFacetFilters => ({
    bodyPart,
    studyDateFrom,
    studyDateTo,
    tag: cohortTag,
    manufacturer: manufacturerFilter,
    institution: institutionFilter,
    protocol: protocolFilter,
    kernel: kernelFilter,
    maxSliceThicknessMm,
    maxCtdiVol,
  });

  const handleTokenUnlock = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!tokenInput.trim()) return;
    setAuthToken(tokenInput);
    setBusy(true);
    try {
      await refreshData(query, modality, searchMode, currentFacetFilters());
      setTokenInput('');
      setAuthRequired(false);
    } catch (err) {
      handleApiError(err, 'Authentication failed');
    } finally {
      setBusy(false);
    }
  };

  const handleLockSession = () => {
    setAuthToken(null);
    setStudies([]);
    setSelectedSeries(null);
    setConfirmDeleteStudyUid(null);
    setConfirmDeleteSeriesKey(null);
    setAuthRequired(true);
    setStatusMessage('Session locked: bearer token cleared from memory.');
  };

  const handleConfirmDeleteStudy = async (studyUid: string) => {
    setBusy(true);
    try {
      const report = await deleteStudy(studyUid);
      setConfirmDeleteStudyUid(null);
      if (selectedSeries?.study_instance_uid === studyUid) {
        setSelectedSeries(null);
      }
      await refreshData(query, modality, searchMode, currentFacetFilters());
      setStatusMessage(
        `Deleted study (${report.series_deleted} series, ${report.frames_deleted} frames).`,
      );
    } catch (err) {
      handleApiError(err, 'Delete study failed');
    } finally {
      setBusy(false);
    }
  };

  const handleConfirmDeleteSeries = async (studyUid: string, seriesUid: string) => {
    setBusy(true);
    try {
      const report = await deleteSeries(studyUid, seriesUid);
      setConfirmDeleteSeriesKey(null);
      if (selectedSeries?.series_instance_uid === seriesUid) {
        setSelectedSeries(null);
      }
      await refreshData(query, modality, searchMode, currentFacetFilters());
      setStatusMessage(`Deleted series (${report.frames_deleted} frames).`);
    } catch (err) {
      handleApiError(err, 'Delete series failed');
    } finally {
      setBusy(false);
    }
  };

  const handleSearchSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    setBusy(true);
    try {
      await refreshData(query, modality, searchMode, currentFacetFilters());
    } catch (err) {
      handleApiError(err, 'Search failed');
    } finally {
      setBusy(false);
    }
  };

  const handleModalitySelect = async (nextModality: string) => {
    setModality(nextModality);
    setBusy(true);
    try {
      await refreshData(query, nextModality, searchMode, currentFacetFilters());
    } catch (err) {
      handleApiError(err, 'Filter failed');
    } finally {
      setBusy(false);
    }
  };

  const handleSearchModeSelect = async (nextMode: SearchMode) => {
    setSearchMode(nextMode);
    if (
      !query.trim() &&
      !bodyPart.trim() &&
      !studyDateFrom.trim() &&
      !studyDateTo.trim() &&
      !manufacturerFilter.trim() &&
      !institutionFilter.trim() &&
      !protocolFilter.trim() &&
      !kernelFilter.trim() &&
      !maxSliceThicknessMm.trim() &&
      !maxCtdiVol.trim()
    ) {
      return;
    }
    setBusy(true);
    try {
      await refreshData(query, modality, nextMode, currentFacetFilters());
    } catch (err) {
      handleApiError(err, 'Search failed');
    } finally {
      setBusy(false);
    }
  };

  const handleNavigateToSlice = (targetSeriesUid: string, sliceSortIndex: number) => {
    setPendingSliceIndex(sliceSortIndex);
    for (const st of studies) {
      const match = st.series.find((s) => s.series_instance_uid === targetSeriesUid);
      if (match) {
        setSelectedSeries(match);
        return;
      }
    }
  };

  const handleSeedPhantoms = async () => {
    setBusy(true);
    setStatusMessage('Generating 3D CT + SR + SEG + Brain MRI phantoms into Lance v2.2...');
    try {
      const report = await seedPhantoms();
      await refreshData(query, modality, searchMode, currentFacetFilters());
      setStatusMessage(
        `Ingested ${report.series_ingested} series (${report.frames_ingested} frames) into Lance v2.2.`,
      );
    } catch (err) {
      handleApiError(err, 'Phantom seed failed');
    } finally {
      setBusy(false);
    }
  };

  const openUploadDialog = () => {
    const dialog = uploadDialogRef.current;
    if (dialog && !dialog.open) {
      dialog.showModal();
    }
  };

  const handleDialogClose = () => {
    const dialog = uploadDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
    setDeidentifyUpload(false);
  };

  const openExportDialog = async () => {
    setExportModality(modality);
    setExportVersion('');
    const dialog = exportDialogRef.current;
    if (dialog && !dialog.open) {
      dialog.showModal();
    }
    setLoadingVersions(true);
    try {
      const versions = await fetchDatasetVersions();
      setDatasetVersions(versions);
    } catch (err) {
      handleApiError(err, 'Failed to load Lance dataset versions');
    } finally {
      setLoadingVersions(false);
    }
  };

  const handleExportDialogClose = () => {
    const dialog = exportDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const openImageSearchDialog = () => {
    const dialog = imageSearchDialogRef.current;
    if (dialog && !dialog.open) {
      dialog.showModal();
    }
  };

  const handleImageSearchDialogClose = () => {
    const dialog = imageSearchDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleVisualSearchSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!visualFile) {
      setVisualStatus('Choose a PNG, JPEG, WebP, or DICOM (.dcm) query image first.');
      visualFileInputRef.current?.focus();
      return;
    }
    setVisualBusy(true);
    setVisualStatus('Embedding query image & scanning Lance vectors...');
    try {
      const resp = await searchByImage(visualFile, {
        textHint: visualTextHint,
        modality: visualModality,
        limit: 8,
      });
      setVisualHits(resp.hits);
      setVisualStatus(
        resp.hits.length === 0
          ? `No matching frames found (${resp.embedder}).`
          : `Found ${resp.hits.length} matching slices (${resp.query.source_kind} ${resp.query.width}x${resp.query.height}, ${resp.embedder}).`,
      );
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        imageSearchDialogRef.current?.close();
        handleApiError(err, 'Authentication required');
      } else {
        setVisualStatus(err instanceof Error ? err.message : 'Visual search failed');
      }
    } finally {
      setVisualBusy(false);
    }
  };

  const handleSelectVisualHit = async (hit: SimilarFrameHit) => {
    let foundSeries: SeriesSummary | null = null;
    for (const st of studies) {
      const match = st.series.find((s) => s.series_instance_uid === hit.series_instance_uid);
      if (match) {
        foundSeries = match;
        break;
      }
    }
    if (!foundSeries) {
      try {
        const allStudies = await searchStudies('', 'ALL', searchMode, {});
        setStudies(allStudies);
        for (const st of allStudies) {
          const match = st.series.find((s) => s.series_instance_uid === hit.series_instance_uid);
          if (match) {
            foundSeries = match;
            break;
          }
        }
      } catch (err) {
        handleApiError(err, 'Failed loading matched series');
        return;
      }
    }
    setPendingSliceIndex(hit.slice_sort_index);
    if (foundSeries) {
      setSelectedSeries(foundSeries);
    }
    imageSearchDialogRef.current?.close();
  };

  const openBulkTagDialog = () => {
    setBulkAddTagsInput('');
    setBulkRemoveTagsInput('');
    setBulkIncludeNonImaging(false);
    setBulkTagError(null);
    bulkTagDialogRef.current?.showModal();
  };

  const handleBulkTagDialogClose = () => {
    setBulkTagError(null);
    const dialog = bulkTagDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleBulkTagSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (bulkTargetSeries.length === 0) {
      setBulkTagError('No matching series are available to tag.');
      return;
    }

    const addTags = parseTagListInput(bulkAddTagsInput);
    const removeTags = parseTagListInput(bulkRemoveTagsInput);
    if (addTags.length === 0 && removeTags.length === 0) {
      setBulkTagError('Enter at least one tag to add or remove.');
      bulkAddTagsRef.current?.focus();
      return;
    }

    const tagPattern = /^[a-z0-9][a-z0-9._-]{0,47}$/;
    const invalidTag = [...addTags, ...removeTags].find((t) => !tagPattern.test(t));
    if (invalidTag) {
      setBulkTagError(
        `Invalid tag "${invalidTag}": use 1-48 chars matching [a-z0-9][a-z0-9._-].`,
      );
      bulkAddTagsRef.current?.focus();
      return;
    }

    const removeSet = new Set(removeTags);
    const overlap = addTags.find((t) => removeSet.has(t));
    if (overlap) {
      setBulkTagError(`Tag "${overlap}" cannot appear in both add and remove lists.`);
      bulkAddTagsRef.current?.focus();
      return;
    }

    setBulkTagError(null);
    setBulkTagBusy(true);
    try {
      const report = await bulkUpdateSeriesTags({
        series: bulkTargetSeries,
        add_tags: addTags,
        remove_tags: removeTags,
      });
      await refreshData(query, modality, searchMode, currentFacetFilters(), {
        preserveStatus: true,
      });
      bulkTagDialogRef.current?.close();
      setStatusMessage(
        `Bulk tagged ${report.series_updated}/${report.series_matched} series (series v${report.series_version}).`,
      );
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        bulkTagDialogRef.current?.close();
        handleApiError(err, 'Bulk tagging requires authentication');
      } else {
        setBulkTagError(err instanceof Error ? err.message : 'Bulk tagging failed');
      }
    } finally {
      setBulkTagBusy(false);
    }
  };

  const openInferenceDialog = async (workitem?: UpsWorkitem) => {
    setInferenceError(null);
    setInferenceResult(null);
    if (workitem) {
      const targetStudy = studies.find((st) => st.study_instance_uid === workitem.study_instance_uid);
      const targetSeries =
        targetStudy?.series.find((s) => s.series_instance_uid === workitem.series_instance_uid) ??
        targetStudy?.series.find((s) => s.frame_count > 0 && s.modality !== 'SEG' && s.modality !== 'SR') ??
        targetStudy?.series[0] ??
        null;
      if (targetSeries) {
        setSelectedSeries(targetSeries);
      }
      setInferenceWorkitemUid(workitem.workitem_uid);
      worklistModalRef.current?.closeIfOpen();
    } else {
      setInferenceWorkitemUid('');
    }
    const activeMod = (workitem?.modality ?? selectedSeries?.modality ?? 'CT').toUpperCase();
    if (activeMod === 'MR' || activeMod === 'PT') {
      setInferenceModelId('mr-hyperintensity-seg-v1');
    } else if (activeMod === 'CT') {
      setInferenceModelId('ct-nodule-detector-v1');
    } else {
      setInferenceModelId('radiomics-qc-v1');
    }
    inferenceDialogRef.current?.showModal();
    try {
      const models = await fetchInferenceModels();
      if (models.length > 0) {
        setInferenceModels(models);
      }
    } catch (err) {
      setInferenceError(err instanceof Error ? err.message : 'Failed loading inference models');
    }
  };

  const handleInferenceDialogClose = () => {
    const dialog = inferenceDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleRunInference = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!selectedSeries) {
      setInferenceError('Select a series in the sidebar first.');
      return;
    }
    setInferenceBusy(true);
    setInferenceError(null);
    try {
      const minHu = Number.parseFloat(inferenceMinHu);
      const maxHu = Number.parseFloat(inferenceMaxHu);
      const zThresh = Number.parseFloat(inferenceZThreshold);
      const res = await runSeriesInference(
        selectedSeries.study_instance_uid,
        selectedSeries.series_instance_uid,
        {
          model_id: inferenceModelId,
          ...(inferenceWorkitemUid.trim() ? { workitem_uid: inferenceWorkitemUid.trim() } : {}),
          ...(Number.isFinite(minHu) ? { min_hu: minHu } : {}),
          ...(Number.isFinite(maxHu) ? { max_hu: maxHu } : {}),
          ...(Number.isFinite(zThresh) ? { z_threshold: zThresh } : {}),
          ...(inferenceSegmentLabel.trim() ? { segment_label: inferenceSegmentLabel.trim() } : {}),
          create_seg: inferenceCreateSeg,
          create_sr: inferenceCreateSr,
        },
      );
      setInferenceResult(res);
      setStatusMessage(res.summary_text);
      await refreshData(query, modality, searchMode, currentFacetFilters(), {
        preserveStatus: true,
      });
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        inferenceDialogRef.current?.close();
        handleApiError(err, 'AI inference requires annotate or admin role');
      } else {
        setInferenceError(err instanceof Error ? err.message : 'AI inference execution failed');
      }
    } finally {
      setInferenceBusy(false);
    }
  };

  const openScDialog = () => {
    if (!selectedSeries || selectedSeries.frame_count === 0) return;
    const midIdx = Math.max(0, Math.floor((selectedSeries.frame_count - 1) / 2));
    setScSeriesDesc(`${selectedSeries.modality} Secondary Capture`);
    setScFrameIndex(String(midIdx));
    setScWindow(
      `${selectedSeries.window_center_default},${selectedSeries.window_width_default}`,
    );
    setScBannerText('');
    setScIncludeBox(false);
    setScBoxX('16');
    setScBoxY('16');
    setScBoxW('48');
    setScBoxH('48');
    setScBoxLabel('ROI');
    setScDeidentify(Boolean(stats?.deidentify_enabled));
    setScError(null);
    setScResult(null);
    scDialogRef.current?.showModal();
  };

  const handleScDialogClose = () => {
    const dialog = scDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleScSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!selectedSeries || selectedSeries.frame_count === 0) {
      setScError('Select an imaging series in the sidebar first.');
      return;
    }
    const frameIdx = Number.parseInt(scFrameIndex.trim(), 10);
    if (
      !Number.isFinite(frameIdx) ||
      frameIdx < 0 ||
      frameIdx >= selectedSeries.frame_count
    ) {
      setScError(`Frame index must be between 0 and ${selectedSeries.frame_count - 1}.`);
      return;
    }

    const boxes: ScBoundingBox[] = [];
    if (scIncludeBox) {
      const x = Number.parseInt(scBoxX.trim(), 10);
      const y = Number.parseInt(scBoxY.trim(), 10);
      const width = Number.parseInt(scBoxW.trim(), 10);
      const height = Number.parseInt(scBoxH.trim(), 10);
      if (
        !Number.isFinite(x) ||
        !Number.isFinite(y) ||
        !Number.isFinite(width) ||
        !Number.isFinite(height) ||
        width <= 0 ||
        height <= 0
      ) {
        setScError('ROI box requires integer X/Y coordinates and positive Width/Height.');
        return;
      }
      boxes.push({
        x,
        y,
        width,
        height,
        ...(scBoxLabel.trim() ? { label: scBoxLabel.trim() } : {}),
      });
    }

    setScBusy(true);
    setScError(null);
    try {
      const res = await createSecondaryCapture(
        selectedSeries.study_instance_uid,
        selectedSeries.series_instance_uid,
        {
          frame_index: frameIdx,
          ...(scSeriesDesc.trim() ? { series_description: scSeriesDesc.trim() } : {}),
          ...(scWindow.trim() ? { window: scWindow.trim() } : {}),
          ...(scBannerText.trim() ? { banner_text: scBannerText.trim() } : {}),
          ...(boxes.length > 0 ? { boxes } : {}),
          ...(scDeidentify ? { deidentify: true } : {}),
        },
      );
      setScResult(res);
      setStatusMessage(
        `Created DICOM Secondary Capture (${res.rows}×${res.columns} RGB) in Lance.`,
      );
      await refreshData(query, modality, searchMode, currentFacetFilters(), {
        preserveStatus: true,
      });
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        scDialogRef.current?.close();
        handleApiError(err, 'Secondary Capture requires annotate or admin role');
      } else {
        setScError(err instanceof Error ? err.message : 'Secondary Capture export failed');
      }
    } finally {
      setScBusy(false);
    }
  };

  const handleDownloadStudyZip = async (study: StudySummary, deidentify = false) => {
    setBusy(true);
    try {
      const result = await downloadStudyZip(study.study_instance_uid, { deidentify });
      triggerBlobDownload(result.blob, result.filename);
      setStatusMessage(
        deidentify
          ? `Downloaded de-identified study ZIP archive (${result.filename}).`
          : `Downloaded study ZIP archive (${result.filename}).`,
      );
    } catch (err) {
      handleApiError(err, 'Study ZIP export failed');
    } finally {
      setBusy(false);
    }
  };

  const handleDownloadSeriesZip = async (
    study: StudySummary,
    ser: SeriesSummary,
    deidentify = false,
  ) => {
    setBusy(true);
    try {
      const result = await downloadSeriesZip(
        study.study_instance_uid,
        ser.series_instance_uid,
        { deidentify },
      );
      triggerBlobDownload(result.blob, result.filename);
      setStatusMessage(
        deidentify
          ? `Downloaded de-identified series ZIP archive (${result.filename}).`
          : `Downloaded series ZIP archive (${result.filename}).`,
      );
    } catch (err) {
      handleApiError(err, 'Series ZIP export failed');
    } finally {
      setBusy(false);
    }
  };

  const openRouteDialog = (study: StudySummary) => {
    const destinations = stats?.dimse_move_destinations ?? [];
    setRouteStudy(study);
    setRouteDestAe((prev) => (destinations.includes(prev) ? prev : destinations[0] ?? ''));
    setRouteSeriesUid('');
    setRouteError(null);
    routeDialogRef.current?.showModal();
  };

  const handleRouteDialogClose = () => {
    const dialog = routeDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleDownloadSeriesNifti = async (study: StudySummary, ser: SeriesSummary) => {
    setBusy(true);
    try {
      const result = await downloadSeriesNifti(
        study.study_instance_uid,
        ser.series_instance_uid,
      );
      triggerBlobDownload(result.blob, result.filename);
      setStatusMessage(`Downloaded NIfTI-1 volume (${result.filename}).`);
    } catch (err) {
      handleApiError(err, 'NIfTI export failed');
    } finally {
      setBusy(false);
    }
  };

  const openNiftiSegDialog = (study: StudySummary, ser: SeriesSummary) => {
    setNiftiTarget({ study, series: ser });
    setNiftiFile(null);
    setNiftiDescInput(`${ser.modality} NIfTI AI Segmentation`);
    setNiftiLabelsInput('1:Lesion');
    setNiftiError(null);
    if (niftiFileInputRef.current) {
      niftiFileInputRef.current.value = '';
    }
    niftiDialogRef.current?.showModal();
  };

  const handleNiftiDialogClose = () => {
    const dialog = niftiDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleNiftiSegSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (!niftiTarget || !niftiFile) {
      setNiftiError('Choose a .nii or .nii.gz segmentation mask file.');
      return;
    }
    setNiftiBusy(true);
    setNiftiError(null);
    try {
      const res = await importNiftiSegmentation(
        niftiTarget.study.study_instance_uid,
        niftiTarget.series.series_instance_uid,
        niftiFile,
        {
          seriesDescription: niftiDescInput,
          labels: niftiLabelsInput,
        },
      );
      niftiDialogRef.current?.close();
      await refreshData(query, modality, searchMode, currentFacetFilters());
      setStatusMessage(
        `Imported NIfTI SEG "${res.series_description}" (${res.segments_created} segments, ${res.seg_frames_written} frames).`,
      );
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        niftiDialogRef.current?.close();
        handleApiError(err, 'NIfTI SEG import failed');
      } else {
        setNiftiError(err instanceof Error ? err.message : 'NIfTI SEG import failed');
      }
    } finally {
      setNiftiBusy(false);
    }
  };

  const openPrefetchDialog = (study: StudySummary) => {
    const options = Array.from(
      new Set([
        ...(stats?.dimse_move_destinations ?? []),
        ...(stats?.prefetch_source_ae ? [stats.prefetch_source_ae] : []),
      ]),
    );
    const preferred =
      (stats?.prefetch_source_ae && options.includes(stats.prefetch_source_ae)
        ? stats.prefetch_source_ae
        : options[0]) ?? '';
    setPrefetchStudy(study);
    setPrefetchSourceAe((prev) => (options.includes(prev) ? prev : preferred));
    setPrefetchMoveDestAe(stats?.dimse_ae_title ?? '');
    setPrefetchMaxPriors('3');
    setPrefetchLookbackDays('365');
    setPrefetchMatchModality(true);
    setPrefetchMatchBodyPart(true);
    setPrefetchDryRun(true);
    setPrefetchError(null);
    setPrefetchReport(null);
    prefetchDialogRef.current?.showModal();
  };

  const handlePrefetchDialogClose = () => {
    const dialog = prefetchDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handlePrefetchSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!prefetchStudy || !prefetchSourceAe) {
      setPrefetchError('Select a configured PACS source AE first.');
      return;
    }
    const maxPriorsParsed = Number.parseInt(prefetchMaxPriors.trim(), 10);
    if (!Number.isFinite(maxPriorsParsed) || maxPriorsParsed < 1 || maxPriorsParsed > 20) {
      setPrefetchError('Max priors must be an integer between 1 and 20.');
      return;
    }
    const lookbackParsed = Number.parseInt(prefetchLookbackDays.trim(), 10);
    if (!Number.isFinite(lookbackParsed) || lookbackParsed < 1 || lookbackParsed > 3650) {
      setPrefetchError('Lookback days must be an integer between 1 and 3650.');
      return;
    }
    setPrefetchBusy(true);
    setPrefetchError(null);
    try {
      const report = await prefetchStudyPriors(prefetchStudy.study_instance_uid, {
        source_ae: prefetchSourceAe,
        ...(prefetchMoveDestAe.trim()
          ? { move_destination_ae: prefetchMoveDestAe.trim() }
          : {}),
        max_priors: maxPriorsParsed,
        lookback_days: lookbackParsed,
        match_modality: prefetchMatchModality,
        match_body_part: prefetchMatchBodyPart,
        dry_run: prefetchDryRun,
      });
      setPrefetchReport(report);
      const movedCount = report.moved_priors.filter((p) => p.succeeded).length;
      if (report.dry_run) {
        setStatusMessage(
          `Prefetch preview (${report.source_ae}): ${report.selected_prior_uids.length} prior(s) eligible (${report.already_local_uids.length} already local).`,
        );
      } else {
        setStatusMessage(
          `Prefetched ${movedCount}/${report.selected_prior_uids.length} prior(s) from ${report.source_ae} (${report.total_completed_subops} instances).`,
        );
        if (movedCount > 0) {
          await refreshData(query, modality, searchMode, currentFacetFilters(), {
            preserveStatus: true,
          });
        }
      }
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        prefetchDialogRef.current?.close();
        handleApiError(err, 'Prior-study prefetch requires authentication');
      } else {
        setPrefetchError(err instanceof Error ? err.message : 'Prior-study prefetch failed');
      }
    } finally {
      setPrefetchBusy(false);
    }
  };

  const handleRouteSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!routeStudy || !routeDestAe) return;
    setRouteBusy(true);
    setRouteError(null);
    try {
      const report = await routeStudyToPacs(routeStudy.study_instance_uid, {
        destination_ae: routeDestAe,
        ...(routeSeriesUid ? { series_uid: routeSeriesUid } : {}),
      });
      routeDialogRef.current?.close();
      setStatusMessage(
        `Routed ${report.instances_sent}/${report.instances_total} instances to ${report.destination_ae} (${report.status}).`,
      );
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        routeDialogRef.current?.close();
        handleApiError(err, 'PACS routing requires authentication');
      } else {
        setRouteError(err instanceof Error ? err.message : 'Study routing failed');
      }
    } finally {
      setRouteBusy(false);
    }
  };

  const handleExportSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    setBusy(true);
    try {
      const trimmedVer = exportVersion.trim();
      const parsedVer = trimmedVer ? Number.parseInt(trimmedVer, 10) : null;
      const trimmedLim = exportLimit.trim();
      const parsedLim = trimmedLim ? Number.parseInt(trimmedLim, 10) : null;

      const result = await downloadCohortExport({
        scope: exportScope,
        format: exportFormat,
        version: parsedVer && Number.isFinite(parsedVer) && parsedVer >= 1 ? parsedVer : null,
        modality: exportModality,
        studyUid: exportStudyUid,
        tag: exportScope === 'series' ? exportTag : undefined,
        limit: parsedLim && Number.isFinite(parsedLim) && parsedLim >= 1 ? parsedLim : null,
      });

      triggerBlobDownload(result.blob, result.filename);

      exportDialogRef.current?.close();
      setStatusMessage(
        `Exported ${exportScope} cohort (${result.filename}${
          result.datasetVersion ? `, Lance v${result.datasetVersion}` : ''
        }).`,
      );
    } catch (err) {
      handleApiError(err, 'Cohort export failed');
    } finally {
      setBusy(false);
    }
  };

  const handleUploadSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    setBusy(true);
    const useDeid = Boolean(stats?.deidentify_enabled) || deidentifyUpload;
    try {
      let report;
      if (selectedFiles && selectedFiles.length > 0) {
        report = await uploadDicomFiles(selectedFiles, useDeid);
      } else if (dirPath.trim() && stats?.allow_directory_ingest !== false) {
        report = await ingestDirectory(dirPath.trim(), useDeid);
      } else {
        setStatusMessage(
          stats?.allow_directory_ingest === false
            ? 'Choose one or more .dcm files (server directory ingest is disabled).'
            : 'Choose one or more .dcm files or enter a local directory path.',
        );
        setBusy(false);
        return;
      }
      if (fileInputRef.current) {
        fileInputRef.current.value = '';
      }
      setSelectedFiles(null);
      setDirPath('');
      setDeidentifyUpload(false);
      uploadDialogRef.current?.close();
      await refreshData(query, modality, searchMode, currentFacetFilters());
      setStatusMessage(
        `Ingested ${report.series_ingested} series (${report.frames_ingested} frames) into Lance v2.2.`,
      );
    } catch (err) {
      handleApiError(err, 'Ingest failed');
    } finally {
      setBusy(false);
    }
  };

  const selectedStudy =
    studies.find((st) => st.study_instance_uid === selectedSeries?.study_instance_uid) ?? null;
  const allImagingSeries = useMemo(
    () =>
      studies
        .flatMap((st) => st.series)
        .filter((ser) => ser.frame_count > 0 && ser.modality !== 'SEG'),
    [studies],
  );
  const prefetchPriorPair = useMemo(
    () => (prefetchStudy ? pickBestPriorForStudy(prefetchStudy, allImagingSeries) : null),
    [prefetchStudy, allImagingSeries],
  );
  const handleCompareWithPrior = (study: StudySummary) => {
    const pair = pickBestPriorForStudy(study, allImagingSeries);
    if (!pair) return;
    setSelectedSeries(pair.currentSeries);
    setPendingCompareSeriesUid(pair.priorMatch.series.series_instance_uid);
    setStatusMessage(
      `Comparing ${study.patient_name} (${formatDicomDateIso(pair.currentSeries.study_date)}) with prior ${formatPriorDeltaLabel(pair.priorMatch.deltaDays, pair.priorMatch.studyDateIso)}.`,
    );
  };
  const scoreBadgePrefix =
    searchMode === 'bm25' ? 'BM25' : searchMode === 'vector' ? 'Vec' : 'RRF';
  const staleSeriesCount = stats?.embedding_provenance?.stale_series_count ?? 0;
  const staleFramesCount = stats?.embedding_provenance?.stale_frames_count ?? 0;
  const totalStaleVectors = staleSeriesCount + staleFramesCount;

  return (
    <div className="app-shell">
      <header className="topbar">
        <div className="brand-block">
          <svg
            className="brand-mark"
            aria-hidden="true"
            viewBox="0 0 32 32"
            width="24"
            height="24"
          >
            <defs>
              <linearGradient id="tomo-brand-bg" x1="0" y1="0" x2="1" y2="1">
                <stop offset="0%" stopColor="#162842" />
                <stop offset="100%" stopColor="#0b111b" />
              </linearGradient>
              <linearGradient id="tomo-brand-top" x1="0" y1="0" x2="1" y2="1">
                <stop offset="0%" stopColor="#bae6fd" />
                <stop offset="100%" stopColor="#0ea5e9" />
              </linearGradient>
            </defs>
            <rect width="32" height="32" rx="7" fill="url(#tomo-brand-bg)" />
            <rect
              x="0.75"
              y="0.75"
              width="30.5"
              height="30.5"
              rx="6.25"
              fill="none"
              stroke="#38bdf8"
              strokeOpacity="0.3"
              strokeWidth="1"
            />
            <path
              d="M16 17.5 L26 22.2 L16 27 L6 22.2 Z"
              fill="#1e3a5f"
              stroke="#3b82f6"
              strokeWidth="0.9"
              strokeLinejoin="round"
            />
            <path
              d="M16 11.7 L26 16.4 L16 21.2 L6 16.4 Z"
              fill="#0b57d0"
              stroke="#7dd3fc"
              strokeOpacity="0.55"
              strokeWidth="0.9"
              strokeLinejoin="round"
            />
            <path
              d="M16 5.5 L26 10.2 L16 15 L6 10.2 Z"
              fill="url(#tomo-brand-top)"
              stroke="#e0f2fe"
              strokeOpacity="0.8"
              strokeWidth="0.8"
              strokeLinejoin="round"
            />
            <ellipse cx="16" cy="10.25" rx="2.4" ry="1.2" fill="#0b111b" />
          </svg>
          <h1 className="brand-title">Tomo · Lance v2.2</h1>
          <div className="telemetry-pills" aria-label="Lance Storage Telemetry">
            <span className="pill">
              Lance {stats?.frames_dataset.storage_version ?? '2.2'}
            </span>
            <span className="pill">
              Blob V2: {stats?.blob_v2_kind_sample ?? 'Ready'}
            </span>
            <span className="pill">
              Series: {stats?.series_dataset.row_count ?? 0}
            </span>
            <span className="pill">
              Frames: {stats?.frames_dataset.row_count ?? 0}
            </span>
            {stats?.embedder && (
              <span className={totalStaleVectors > 0 ? 'pill pill-warn' : 'pill'}>
                Embedder: {stats.embedder}
                {totalStaleVectors > 0 ? ` (${totalStaleVectors} stale)` : ''}
              </span>
            )}
            {stats?.dimse_enabled && stats?.dimse_port && (
              <span
                className="pill"
                title={
                  stats.dimse_outbound_tls_enabled
                    ? 'DIMSE SCP listener (outbound TLS enabled)'
                    : 'DIMSE SCP listener'
                }
              >
                {stats.dimse_tls_enabled
                  ? `DIMSE TLS :${stats.dimse_port}`
                  : `DIMSE :${stats.dimse_port}`}
              </span>
            )}
            {stats?.prefetch_enabled && (
              <span
                className="pill"
                title="Automatic DIMSE C-FIND/C-MOVE prior-study prefetch"
              >
                Prefetch: {stats.prefetch_source_ae ?? 'Auto'}
              </span>
            )}
            {stats?.auth_enabled && <span className="pill">Role: {currentRole}</span>}
            {stats?.oidc_enabled && <span className="pill">OIDC</span>}
            {stats?.audit_sink_enabled && <span className="pill">Audit: NDJSON</span>}
            {activeJobCount > 0 && (
              <span className="pill pill-warn">Jobs: {activeJobCount} active</span>
            )}
            <span className="pill" aria-live="polite" title="Real-time SSE event stream status">
              {sseConnected ? 'Live' : 'Offline'}
            </span>
          </div>
        </div>

        <div className="topbar-actions">
          {!authRequired && stats?.auth_enabled && (
            <button type="button" className="btn" onClick={handleLockSession}>
              Lock Session
            </button>
          )}
          <button
            type="button"
            className="btn btn-primary"
            disabled={busy || authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={() => void handleSeedPhantoms()}
          >
            Seed 3D Phantoms
          </button>
          <button type="button" className="btn" disabled={authRequired} onClick={openImageSearchDialog}>
            Visual Search
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={openUploadDialog}
          >
            Upload DICOM
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired}
            onClick={() => void openExportDialog()}
          >
            Export Cohort
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired}
            title="Run read-only Apache DataFusion SQL queries (Q)"
            onClick={() => sqlModalRef.current?.open()}
          >
            SQL Explorer
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired}
            title="Inspect cohort modality, anatomy, and year distributions"
            onClick={() => analyticsModalRef.current?.open()}
          >
            Analytics
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired}
            title="DICOMweb UPS-RS AI & Clinical Worklist"
            onClick={() => void worklistModalRef.current?.open()}
          >
            Worklist{stats?.ups_open_workitems ? ` (${stats.ups_open_workitems})` : ''}
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired}
            title="Inspect live DIMSE SCP, WAL study spooler, and configured PACS/STOW-RS peers"
            onClick={() => gatewayModalRef.current?.open()}
          >
            Gateway
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAnnotate || !selectedSeries || selectedSeries.frame_count === 0}
            title={!canAnnotate ? 'Requires annotate or admin role' : 'Run CPU or HTTP AI inference'}
            onClick={() => void openInferenceDialog()}
          >
            Run AI
          </button>
          <button
            type="button"
            className="btn"
            disabled={
              authRequired || !canAnnotate || !selectedSeries || selectedSeries.frame_count === 0
            }
            title={
              !canAnnotate
                ? 'Requires annotate or admin role'
                : 'Export DICOM Secondary Capture (SC) RGB snapshot series'
            }
            onClick={openScDialog}
          >
            Save SC
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={() => maintModalRef.current?.open()}
          >
            Maintenance
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={() => void auditModalRef.current?.open()}
          >
            Audit Log
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={() => deidModalRef.current?.open()}
          >
            De-ID Preview
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={() => void webhooksModalRef.current?.open()}
          >
            Webhooks{stats?.webhooks_configured ? ` (${stats.webhooks_configured})` : ''}
          </button>
          <button
            type="button"
            className="btn"
            aria-label="Keyboard shortcuts"
            title="Keyboard shortcuts (?)"
            onClick={() => shortcutsDialogRef.current?.showModal()}
          >
            Shortcuts (?)
          </button>
        </div>
      </header>

      <div className="workspace-grid">
        <aside className="sidebar scroller" aria-label="Studies and Series">
          {authRequired && (
            <form
              className="study-card auth-unlock-form"
              aria-label="Bearer Token Authentication"
              onSubmit={(e) => void handleTokenUnlock(e)}
            >
              <label htmlFor="api-bearer-token" className="search-label">
                Bearer Token (RAM-only session)
              </label>
              <div className="search-row">
                <input
                  id="api-bearer-token"
                  type="password"
                  className="text-input"
                  autoComplete="off"
                  placeholder="Enter API_TOKEN..."
                  value={tokenInput}
                  onChange={(e) => setTokenInput(e.target.value)}
                />
                <button
                  type="submit"
                  className="btn btn-primary"
                  disabled={busy || !tokenInput.trim()}
                >
                  Unlock
                </button>
              </div>
            </form>
          )}
          <search>
            <form
              className="search-form"
              action="/api/search"
              method="GET"
              onSubmit={(e) => void handleSearchSubmit(e)}
            >
              <label htmlFor="study-search" className="search-label">
                Search studies (Hybrid BM25 + Vector)
              </label>
              <div className="search-row">
                <input
                  id="study-search"
                  name="q"
                  type="search"
                  className="text-input"
                  placeholder="spiculated, Lung-RADS, nodular..."
                  value={query}
                  autoCorrect="off"
                  autoCapitalize="none"
                  spellCheck={false}
                  enterKeyHint="search"
                  onChange={(e) => setQuery(e.target.value)}
                />
                <button type="submit" className="btn btn-primary" disabled={busy}>
                  Search
                </button>
              </div>
              <details className="facet-disclosure">
                <summary className="facet-summary">Acquisition, Date &amp; Body Part Filters</summary>
                <div className="facet-grid">
                  <div className="field-group">
                    <label htmlFor="facet-body-part" className="search-label">
                      Body part examined
                    </label>
                    <input
                      id="facet-body-part"
                      name="body_part"
                      type="text"
                      list="available-body-parts"
                      className="text-input"
                      placeholder="e.g. CHEST, BRAIN"
                      value={bodyPart}
                      autoCorrect="off"
                      autoCapitalize="none"
                      spellCheck={false}
                      onChange={(e) => setBodyPart(e.target.value)}
                    />
                    <datalist id="available-body-parts">
                      {(stats?.available_body_parts ?? []).map((bp) => (
                        <option key={bp} value={bp} />
                      ))}
                    </datalist>
                  </div>
                  <div className="field-group">
                    <label htmlFor="facet-date-from" className="search-label">
                      Study date from
                    </label>
                    <input
                      id="facet-date-from"
                      name="study_date_from"
                      type="date"
                      className="text-input"
                      value={studyDateFrom}
                      onChange={(e) => setStudyDateFrom(e.target.value)}
                    />
                  </div>
                  <div className="field-group">
                    <label htmlFor="facet-date-to" className="search-label">
                      Study date to
                    </label>
                    <input
                      id="facet-date-to"
                      name="study_date_to"
                      type="date"
                      className="text-input"
                      value={studyDateTo}
                      onChange={(e) => setStudyDateTo(e.target.value)}
                    />
                  </div>
                  <div className="field-group">
                    <label htmlFor="facet-tag" className="search-label">
                      Cohort tag
                    </label>
                    <input
                      id="facet-tag"
                      name="tag"
                      type="text"
                      list="available-cohort-tags"
                      className="text-input"
                      placeholder="e.g. baseline, lung-rads-4b"
                      value={cohortTag}
                      autoCorrect="off"
                      autoCapitalize="none"
                      spellCheck={false}
                      onChange={(e) => setCohortTag(e.target.value)}
                    />
                    <datalist id="available-cohort-tags">
                      {(stats?.available_tags ?? []).map((t) => (
                        <option key={t} value={t} />
                      ))}
                    </datalist>
                  </div>
                  <div className="field-group">
                    <label htmlFor="facet-manufacturer" className="search-label">
                      Manufacturer
                    </label>
                    <input
                      id="facet-manufacturer"
                      name="manufacturer"
                      type="text"
                      list="available-manufacturers"
                      className="text-input"
                      placeholder="e.g. Siemens Healthineers"
                      value={manufacturerFilter}
                      autoCorrect="off"
                      autoCapitalize="none"
                      spellCheck={false}
                      onChange={(e) => setManufacturerFilter(e.target.value)}
                    />
                    <datalist id="available-manufacturers">
                      {(stats?.available_manufacturers ?? []).map((m) => (
                        <option key={m} value={m} />
                      ))}
                    </datalist>
                  </div>
                  <div className="field-group">
                    <label htmlFor="facet-institution" className="search-label">
                      Institution
                    </label>
                    <input
                      id="facet-institution"
                      name="institution"
                      type="text"
                      list="available-institutions"
                      className="text-input"
                      placeholder="e.g. Research Hospital"
                      value={institutionFilter}
                      autoCorrect="off"
                      autoCapitalize="none"
                      spellCheck={false}
                      onChange={(e) => setInstitutionFilter(e.target.value)}
                    />
                    <datalist id="available-institutions">
                      {(stats?.available_institutions ?? []).map((inst) => (
                        <option key={inst} value={inst} />
                      ))}
                    </datalist>
                  </div>
                  <div className="field-group">
                    <label htmlFor="facet-protocol" className="search-label">
                      Protocol
                    </label>
                    <input
                      id="facet-protocol"
                      name="protocol"
                      type="text"
                      list="available-protocols"
                      className="text-input"
                      placeholder="e.g. CHEST_LOWDOSE_CONTRAST"
                      value={protocolFilter}
                      autoCorrect="off"
                      autoCapitalize="none"
                      spellCheck={false}
                      onChange={(e) => setProtocolFilter(e.target.value)}
                    />
                    <datalist id="available-protocols">
                      {(stats?.available_protocols ?? []).map((proto) => (
                        <option key={proto} value={proto} />
                      ))}
                    </datalist>
                  </div>
                  <div className="field-group">
                    <label htmlFor="facet-kernel" className="search-label">
                      Recon kernel
                    </label>
                    <input
                      id="facet-kernel"
                      name="kernel"
                      type="text"
                      list="available-kernels"
                      className="text-input"
                      placeholder="e.g. Br40f"
                      value={kernelFilter}
                      autoCorrect="off"
                      autoCapitalize="none"
                      spellCheck={false}
                      onChange={(e) => setKernelFilter(e.target.value)}
                    />
                    <datalist id="available-kernels">
                      {(stats?.available_kernels ?? []).map((k) => (
                        <option key={k} value={k} />
                      ))}
                    </datalist>
                  </div>
                  <div className="field-group">
                    <label htmlFor="facet-max-slice-mm" className="search-label">
                      Max slice thickness (mm)
                    </label>
                    <input
                      id="facet-max-slice-mm"
                      name="max_slice_thickness_mm"
                      type="number"
                      step="0.1"
                      min="0.1"
                      className="text-input"
                      placeholder="e.g. 2.5"
                      value={maxSliceThicknessMm}
                      onChange={(e) => setMaxSliceThicknessMm(e.target.value)}
                    />
                  </div>
                  <div className="field-group">
                    <label htmlFor="facet-max-ctdi" className="search-label">
                      Max CTDIvol (mGy)
                    </label>
                    <input
                      id="facet-max-ctdi"
                      name="max_ctdi_vol"
                      type="number"
                      step="0.1"
                      min="0.1"
                      className="text-input"
                      placeholder="e.g. 10.0"
                      value={maxCtdiVol}
                      onChange={(e) => setMaxCtdiVol(e.target.value)}
                    />
                  </div>
                  <button type="submit" className="btn btn-primary" disabled={busy}>
                    Apply Filters
                  </button>
                </div>
              </details>
              {(query ||
                bodyPart ||
                studyDateFrom ||
                studyDateTo ||
                cohortTag ||
                manufacturerFilter ||
                institutionFilter ||
                protocolFilter ||
                kernelFilter ||
                maxSliceThicknessMm ||
                maxCtdiVol) && (
                <button
                  type="button"
                  className="btn"
                  onClick={() => {
                    setQuery('');
                    setBodyPart('');
                    setStudyDateFrom('');
                    setStudyDateTo('');
                    setCohortTag('');
                    setManufacturerFilter('');
                    setInstitutionFilter('');
                    setProtocolFilter('');
                    setKernelFilter('');
                    setMaxSliceThicknessMm('');
                    setMaxCtdiVol('');
                    void refreshData('', modality, searchMode, {});
                  }}
                >
                  Clear Search
                </button>
              )}
            </form>
          </search>

          <div className="modality-row" role="group" aria-label="Search mode">
            {SEARCH_MODES.map((m) => (
              <button
                key={m.id}
                type="button"
                className="btn"
                aria-pressed={searchMode === m.id}
                onClick={() => void handleSearchModeSelect(m.id)}
              >
                {m.label}
              </button>
            ))}
          </div>

          <div className="modality-row" role="group" aria-label="Modality filter">
            {MODALITY_FILTERS.map((m) => (
              <button
                key={m}
                type="button"
                className="btn"
                aria-pressed={modality === m}
                onClick={() => void handleModalitySelect(m)}
              >
                {m}
              </button>
            ))}
          </div>

          <div className="sidebar-cohort-bar">
            <div role="status" aria-live="polite" className="status-banner">
              {statusMessage}
            </div>
            <button
              type="button"
              className="btn"
              disabled={busy || authRequired || studies.length === 0 || !canAnnotate}
              title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
              onClick={openBulkTagDialog}
            >
              Tag Matching
            </button>
          </div>

          <ul className="study-list" aria-label="DICOM Studies">
            {studies.map((study) => {
              const bestPriorPair = pickBestPriorForStudy(study, allImagingSeries);
              return (
              <li key={study.study_instance_uid} className="study-card">
                <div className="study-header">
                  <div>
                    <h2 className="study-patient">{study.patient_name}</h2>
                    <div className="study-meta">
                      {study.patient_id} · {study.study_date || 'No date'} ·{' '}
                      {study.modalities.join(', ')}
                    </div>
                    <div className="study-meta">{study.study_description}</div>
                  </div>
                  <div className="study-actions">
                    {study.max_score !== null && (
                      <span className="pill">
                        {scoreBadgePrefix}{' '}
                        {study.max_score.toFixed(searchMode === 'hybrid' ? 4 : 2)}
                      </span>
                    )}
                    <button
                      type="button"
                      className="btn"
                      disabled={busy || authRequired}
                      aria-label={`Download ZIP for ${study.patient_name}`}
                      onClick={() => void handleDownloadStudyZip(study)}
                    >
                      Download ZIP
                    </button>
                    <button
                      type="button"
                      className="btn"
                      disabled={busy || authRequired}
                      title="Export PS3.15 Basic Profile de-identified Part-10 ZIP archive"
                      aria-label={`De-ID ZIP for ${study.patient_name}`}
                      onClick={() => void handleDownloadStudyZip(study, true)}
                    >
                      De-ID ZIP
                    </button>
                    {(stats?.dimse_move_destinations?.length ?? 0) > 0 && (
                      <button
                        type="button"
                        className="btn"
                        disabled={busy || authRequired || !canAnnotate}
                        title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
                        aria-label={`Send to PACS for ${study.patient_name}`}
                        onClick={() => openRouteDialog(study)}
                      >
                        Send to PACS
                      </button>
                    )}
                    {((stats?.dimse_move_destinations?.length ?? 0) > 0 ||
                      Boolean(stats?.prefetch_source_ae)) && (
                      <button
                        type="button"
                        className="btn"
                        disabled={busy || authRequired || !canAnnotate}
                        title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
                        aria-label={`Fetch priors for ${study.patient_name}`}
                        onClick={() => openPrefetchDialog(study)}
                      >
                        Fetch Priors
                      </button>
                    )}
                    {bestPriorPair && (
                      <button
                        type="button"
                        className="btn"
                        disabled={busy || authRequired}
                        aria-label={`Compare Prior for ${study.patient_name} (${formatPriorDeltaLabel(bestPriorPair.priorMatch.deltaDays, bestPriorPair.priorMatch.studyDateIso)})`}
                        onClick={() => handleCompareWithPrior(study)}
                      >
                        Compare Prior
                      </button>
                    )}
                    {confirmDeleteStudyUid === study.study_instance_uid ? (
                      <div
                        className="delete-confirm-group"
                        role="group"
                        aria-label={`Confirm delete ${study.patient_name}`}
                      >
                        <button
                          type="button"
                          className="btn btn-danger"
                          disabled={busy}
                          aria-label={`Confirm delete ${study.patient_name}`}
                          onClick={() => void handleConfirmDeleteStudy(study.study_instance_uid)}
                        >
                          Confirm
                        </button>
                        <button
                          type="button"
                          className="btn"
                          disabled={busy}
                          onClick={() => setConfirmDeleteStudyUid(null)}
                        >
                          Cancel
                        </button>
                      </div>
                    ) : (
                      <button
                        type="button"
                        className="btn btn-danger-outline"
                        disabled={busy || !canAdmin}
                        title={!canAdmin ? 'Requires admin role' : undefined}
                        aria-label={`Delete study ${study.patient_name}`}
                        onClick={() => setConfirmDeleteStudyUid(study.study_instance_uid)}
                      >
                        Delete
                      </button>
                    )}
                  </div>
                </div>

                <div className="series-list">
                  {study.series.map((ser) => {
                    const isSelected =
                      selectedSeries?.series_instance_uid === ser.series_instance_uid;
                    const seriesDeleteKey = `${study.study_instance_uid}::${ser.series_instance_uid}`;
                    return (
                      <div key={ser.series_instance_uid} className="series-row">
                        <button
                          type="button"
                          className="series-btn"
                          aria-current={isSelected ? 'true' : undefined}
                          onClick={() => setSelectedSeries(ser)}
                        >
                          <SeriesThumbnail url={ser.thumbnail_url} modality={ser.modality} />
                          <div className="series-info">
                            <span className="series-title">
                              [{ser.modality}] {ser.series_description}
                            </span>
                            <span className="series-sub">
                              {ser.frame_count > 0
                                ? `${ser.frame_count} frames · ${ser.rows}×${ser.columns}`
                                : 'Structured Report'}
                            </span>
                            {(() => {
                              const parts: string[] = [];
                              const scanner = [ser.manufacturer, ser.manufacturer_model_name]
                                .map((s) => s?.trim())
                                .filter(Boolean)
                                .join(' ');
                              if (scanner) parts.push(scanner);
                              if (ser.convolution_kernel?.trim()) {
                                parts.push(ser.convolution_kernel.trim());
                              }
                              if (
                                typeof ser.slice_thickness_mm === 'number' &&
                                Number.isFinite(ser.slice_thickness_mm) &&
                                ser.slice_thickness_mm > 0
                              ) {
                                parts.push(`${ser.slice_thickness_mm} mm`);
                              }
                              if (
                                typeof ser.ctdi_vol === 'number' &&
                                Number.isFinite(ser.ctdi_vol) &&
                                ser.ctdi_vol > 0
                              ) {
                                parts.push(`${ser.ctdi_vol} mGy`);
                              }
                              return parts.length > 0 ? (
                                <span className="series-acq-sub">{parts.join(' · ')}</span>
                              ) : null;
                            })()}
                            {(ser.cohort_tags?.length ?? 0) > 0 && (
                              <span className="series-tag-row">
                                {ser.cohort_tags!.map((tag) => (
                                  <span key={tag} className="tag-chip">
                                    {tag}
                                  </span>
                                ))}
                              </span>
                            )}
                          </div>
                        </button>
                        <div
                          className="series-item-actions"
                          role="group"
                          aria-label={`Actions for ${ser.series_description}`}
                        >
                          <button
                            type="button"
                            className="btn series-action-btn"
                            disabled={busy || authRequired}
                            title="Export single-series DICOM Part-10 ZIP archive"
                            aria-label={`Download series ZIP for ${ser.series_description}`}
                            onClick={() => void handleDownloadSeriesZip(study, ser)}
                          >
                            ZIP
                          </button>
                          <button
                            type="button"
                            className="btn series-action-btn"
                            disabled={busy || authRequired}
                            title="Export PS3.15 de-identified series ZIP archive"
                            aria-label={`De-ID series ZIP for ${ser.series_description}`}
                            onClick={() => void handleDownloadSeriesZip(study, ser, true)}
                          >
                            De-ID
                          </button>
                          {ser.frame_count > 0 && ser.modality !== 'SR' && (
                            <button
                              type="button"
                              className="btn series-action-btn"
                              disabled={busy || authRequired}
                              title="Export 3D NIfTI-1 (.nii.gz) volume with RAS affine"
                              aria-label={`Download NIfTI volume for ${ser.series_description}`}
                              onClick={() => void handleDownloadSeriesNifti(study, ser)}
                            >
                              NIfTI
                            </button>
                          )}
                          {ser.is_volumetric && ser.modality !== 'SR' && ser.modality !== 'SEG' && (
                            <button
                              type="button"
                              className="btn series-action-btn"
                              disabled={busy || authRequired || !canAnnotate}
                              title={
                                !canAnnotate
                                  ? 'Requires annotate or admin role'
                                  : 'Import NIfTI (.nii / .nii.gz) label mask into DICOM SEG'
                              }
                              aria-label={`Import NIfTI SEG for ${ser.series_description}`}
                              onClick={() => openNiftiSegDialog(study, ser)}
                            >
                              +SEG
                            </button>
                          )}
                          {confirmDeleteSeriesKey === seriesDeleteKey ? (
                            <div
                              className="delete-confirm-group"
                              role="group"
                              aria-label={`Confirm delete series ${ser.series_description}`}
                            >
                              <button
                                type="button"
                                className="btn btn-danger series-action-btn"
                                disabled={busy}
                                aria-label={`Confirm delete series ${ser.series_description}`}
                                onClick={() =>
                                  void handleConfirmDeleteSeries(
                                    study.study_instance_uid,
                                    ser.series_instance_uid,
                                  )
                                }
                              >
                                Confirm
                              </button>
                              <button
                                type="button"
                                className="btn series-action-btn"
                                disabled={busy}
                                onClick={() => setConfirmDeleteSeriesKey(null)}
                              >
                                Cancel
                              </button>
                            </div>
                          ) : (
                            <button
                              type="button"
                              className="btn btn-danger-outline series-action-btn"
                              disabled={busy || !canAdmin}
                              title={!canAdmin ? 'Requires admin role' : undefined}
                              aria-label={`Delete series ${ser.series_description}`}
                              onClick={() => setConfirmDeleteSeriesKey(seriesDeleteKey)}
                            >
                              Delete
                            </button>
                          )}
                        </div>
                      </div>
                    );
                  })}
                </div>
              </li>
              );
            })}
          </ul>
        </aside>

        <main className="viewer-main" aria-label="DICOM Viewport">
          <DicomWorkspace
            series={selectedSeries}
            siblingSeries={selectedStudy?.series ?? []}
            allImagingSeries={allImagingSeries}
            availableTags={stats?.available_tags ?? []}
            onSelectSeries={setSelectedSeries}
            onNavigateToSlice={handleNavigateToSlice}
            requestedSliceIndex={pendingSliceIndex}
            onConsumedRequestedSlice={() => setPendingSliceIndex(null)}
            requestedCompareSeriesUid={pendingCompareSeriesUid}
            onConsumedRequestedCompare={() => setPendingCompareSeriesUid(null)}
            deidentifyEnabled={Boolean(stats?.deidentify_enabled)}
            canAnnotate={canAnnotate}
            onCatalogUpdated={() =>
              refreshData(query, modality, searchMode, currentFacetFilters(), {
                preserveStatus: true,
              })
            }
          />
        </main>
      </div>

      <dialog
        ref={uploadDialogRef}
        className="upload-dialog"
        aria-labelledby="upload-dialog-title"
        onClose={handleDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <form className="dialog-form" method="POST" onSubmit={(e) => void handleUploadSubmit(e)}>
          <h2 id="upload-dialog-title">Ingest DICOM Files into Lance v2.2</h2>
          <div className="field-group">
            <label htmlFor="dcm-files">Select Part-10 .dcm files</label>
            <input
              ref={fileInputRef}
              id="dcm-files"
              name="files"
              type="file"
              multiple
              accept=".dcm,.dicom,application/dicom"
              autoFocus
              onChange={(e) => setSelectedFiles(e.target.files)}
            />
          </div>
          {stats?.allow_directory_ingest !== false ? (
            <div className="field-group">
              <label htmlFor="dcm-dir-path">Or scan a local server directory path</label>
              <input
                id="dcm-dir-path"
                name="directory_path"
                type="text"
                className="text-input"
                placeholder="/path/to/dicom/study"
                value={dirPath}
                autoCorrect="off"
                autoCapitalize="none"
                spellCheck={false}
                onChange={(e) => setDirPath(e.target.value)}
              />
            </div>
          ) : (
            <p className="study-meta">
              Server filesystem directory ingest is disabled by server security policy.
            </p>
          )}
          <div className="checkbox-row">
            <input
              id="dcm-deidentify"
              name="deidentify"
              type="checkbox"
              className="deid-checkbox"
              checked={Boolean(stats?.deidentify_enabled) || deidentifyUpload}
              disabled={Boolean(stats?.deidentify_enabled)}
              onChange={(e) => setDeidentifyUpload(e.target.checked)}
            />
            <label htmlFor="dcm-deidentify">
              De-identify PHI (DICOM PS3.15 Basic Profile)
              {stats?.deidentify_enabled ? ' — Enforced by server' : ''}
            </label>
          </div>
          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => uploadDialogRef.current?.close()}
            >
              Cancel
            </button>
            <button type="submit" className="btn btn-primary" disabled={busy}>
              Ingest to Lance
            </button>
          </div>
        </form>
      </dialog>

      <dialog
        ref={exportDialogRef}
        className="upload-dialog export-dialog"
        aria-labelledby="export-dialog-title"
        onClose={handleExportDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <form
          className="dialog-form"
          action={`/api/export/${exportScope}`}
          method="GET"
          aria-labelledby="export-dialog-title"
          onSubmit={(e) => void handleExportSubmit(e)}
        >
          <h2 id="export-dialog-title">Export Lakehouse Cohort (Time-Travel)</h2>

          <fieldset className="radio-fieldset">
            <legend>Dataset scope</legend>
            <div className="radio-row">
              <span className="radio-option">
                <input
                  id="export-scope-series"
                  name="scope"
                  type="radio"
                  value="series"
                  className="radio-input"
                  checked={exportScope === 'series'}
                  autoFocus
                  onChange={() => {
                    setExportScope('series');
                    setExportVersion('');
                  }}
                />
                <label htmlFor="export-scope-series">Series Cohort</label>
              </span>
              <span className="radio-option">
                <input
                  id="export-scope-frames"
                  name="scope"
                  type="radio"
                  value="frames"
                  className="radio-input"
                  checked={exportScope === 'frames'}
                  onChange={() => {
                    setExportScope('frames');
                    setExportVersion('');
                  }}
                />
                <label htmlFor="export-scope-frames">Frames Cohort</label>
              </span>
            </div>
          </fieldset>

          <fieldset className="radio-fieldset">
            <legend>Export format</legend>
            <div className="radio-row">
              <span className="radio-option">
                <input
                  id="export-fmt-csv"
                  name="format"
                  type="radio"
                  value="csv"
                  className="radio-input"
                  checked={exportFormat === 'csv'}
                  onChange={() => setExportFormat('csv')}
                />
                <label htmlFor="export-fmt-csv">CSV (RFC 4180)</label>
              </span>
              <span className="radio-option">
                <input
                  id="export-fmt-ndjson"
                  name="format"
                  type="radio"
                  value="ndjson"
                  className="radio-input"
                  checked={exportFormat === 'ndjson'}
                  onChange={() => setExportFormat('ndjson')}
                />
                <label htmlFor="export-fmt-ndjson">NDJSON</label>
              </span>
              <span className="radio-option">
                <input
                  id="export-fmt-json"
                  name="format"
                  type="radio"
                  value="json"
                  className="radio-input"
                  checked={exportFormat === 'json'}
                  onChange={() => setExportFormat('json')}
                />
                <label htmlFor="export-fmt-json">JSON</label>
              </span>
              <span className="radio-option">
                <input
                  id="export-fmt-parquet"
                  name="format"
                  type="radio"
                  value="parquet"
                  className="radio-input"
                  checked={exportFormat === 'parquet'}
                  onChange={() => setExportFormat('parquet')}
                />
                <label htmlFor="export-fmt-parquet">Apache Parquet (.parquet)</label>
              </span>
              <span className="radio-option">
                <input
                  id="export-fmt-arrow"
                  name="format"
                  type="radio"
                  value="arrow"
                  className="radio-input"
                  checked={exportFormat === 'arrow'}
                  onChange={() => setExportFormat('arrow')}
                />
                <label htmlFor="export-fmt-arrow">Apache Arrow IPC (.arrow)</label>
              </span>
            </div>
          </fieldset>

          <div className="field-group">
            <label htmlFor="export-version">Lance snapshot version</label>
            <select
              id="export-version"
              name="version"
              className="text-input"
              value={exportVersion}
              disabled={loadingVersions}
              onChange={(e) => setExportVersion(e.target.value)}
            >
              <option value="">
                {datasetVersions
                  ? `Latest (v${
                      exportScope === 'series'
                        ? datasetVersions.series_latest_version
                        : datasetVersions.frames_latest_version
                    })`
                  : loadingVersions
                    ? 'Loading versions...'
                    : 'Latest committed version'}
              </option>
              {(exportScope === 'series'
                ? [...(datasetVersions?.series ?? [])]
                : [...(datasetVersions?.frames ?? [])]
              )
                .sort((a, b) => b.version - a.version)
                .map((v) => (
                  <option key={v.version} value={String(v.version)}>
                    v{v.version} — {v.timestamp}
                  </option>
                ))}
            </select>
          </div>

          <div className="field-group">
            <label htmlFor="export-modality">Modality filter (optional)</label>
            <select
              id="export-modality"
              name="modality"
              className="text-input"
              value={exportModality}
              onChange={(e) => setExportModality(e.target.value)}
            >
              <option value="ALL">All modalities</option>
              <option value="CT">CT</option>
              <option value="MR">MR</option>
              <option value="SR">SR</option>
              <option value="SEG">SEG</option>
            </select>
          </div>

          <div className="field-group">
            <label htmlFor="export-study-uid">Study Instance UID (optional)</label>
            <input
              id="export-study-uid"
              name="study_uid"
              type="text"
              className="text-input"
              placeholder="All studies"
              value={exportStudyUid}
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
              onChange={(e) => setExportStudyUid(e.target.value)}
            />
          </div>

          {exportScope === 'series' && (
            <div className="field-group">
              <label htmlFor="export-tag">Cohort tag filter (optional)</label>
              <input
                id="export-tag"
                name="tag"
                type="text"
                list="available-cohort-tags"
                className="text-input"
                placeholder="All tags"
                value={exportTag}
                autoCorrect="off"
                autoCapitalize="none"
                spellCheck={false}
                onChange={(e) => setExportTag(e.target.value)}
              />
            </div>
          )}

          <div className="field-group">
            <label htmlFor="export-limit">Max rows (optional)</label>
            <input
              id="export-limit"
              name="limit"
              type="text"
              inputMode="numeric"
              pattern="[0-9]*"
              className="text-input"
              placeholder="All matching rows"
              value={exportLimit}
              onChange={(e) => setExportLimit(e.target.value)}
            />
          </div>

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => exportDialogRef.current?.close()}
            >
              Cancel
            </button>
            <button type="submit" className="btn btn-primary" disabled={busy}>
              Download Cohort
            </button>
          </div>
        </form>
      </dialog>

      <dialog
        ref={imageSearchDialogRef}
        className="upload-dialog visual-search-dialog"
        aria-labelledby="visual-search-dialog-title"
        onClose={handleImageSearchDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <form
          className="dialog-form"
          action="/api/search/by-image"
          method="POST"
          aria-labelledby="visual-search-dialog-title"
          onSubmit={(e) => void handleVisualSearchSubmit(e)}
        >
          <h2 id="visual-search-dialog-title">Visual Search (Image-to-Archive)</h2>
          <div className="field-group">
            <label htmlFor="visual-search-file">
              Query image (PNG, JPEG, WebP, or DICOM .dcm)
            </label>
            <input
              ref={visualFileInputRef}
              id="visual-search-file"
              name="file"
              type="file"
              accept=".dcm,.dicom,application/dicom,image/png,image/jpeg,image/webp"
              autoFocus
              onChange={(e) => setVisualFile(e.target.files?.[0] ?? null)}
            />
          </div>
          <div className="field-group">
            <label htmlFor="visual-search-hint">Clinical text hint (optional)</label>
            <input
              id="visual-search-hint"
              name="text_hint"
              type="text"
              className="text-input"
              placeholder="e.g. spiculated nodule, frontal lesion"
              value={visualTextHint}
              onChange={(e) => setVisualTextHint(e.target.value)}
            />
          </div>
          <div className="field-group">
            <label htmlFor="visual-search-modality">Modality filter</label>
            <select
              id="visual-search-modality"
              name="modality"
              className="text-input"
              value={visualModality}
              onChange={(e) => setVisualModality(e.target.value)}
            >
              <option value="ALL">All modalities</option>
              <option value="CT">CT</option>
              <option value="MR">MR</option>
            </select>
          </div>
          {visualStatus && (
            <div role="status" aria-live="polite" className="status-banner">
              {visualStatus}
            </div>
          )}
          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => imageSearchDialogRef.current?.close()}
            >
              Close
            </button>
            <button type="submit" className="btn btn-primary" disabled={visualBusy}>
              Find Matching Slices
            </button>
          </div>
        </form>
        {visualHits.length > 0 && (
          <ul className="visual-results-list" aria-label="Visual search results">
            {visualHits.map((hit) => (
              <li key={`${hit.series_instance_uid}-${hit.sop_instance_uid}-${hit.frame_number}`}>
                <button
                  type="button"
                  className="visual-hit-btn"
                  onClick={() => void handleSelectVisualHit(hit)}
                >
                  <div className="visual-hit-top">
                    <span className="visual-hit-label">
                      [{hit.modality}] {hit.series_description}
                    </span>
                    <span className="visual-score-badge">
                      {(hit.similarity * 100).toFixed(1)}%
                    </span>
                  </div>
                  <span className="visual-hit-meta">
                    {hit.patient_name || 'Patient'} · Instance #{hit.instance_number} · z=
                    {hit.slice_location.toFixed(1)} mm
                  </span>
                </button>
              </li>
            ))}
          </ul>
        )}
      </dialog>


      <dialog
        ref={bulkTagDialogRef}
        className="upload-dialog"
        aria-labelledby="bulk-tag-dialog-title"
        onClose={handleBulkTagDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="bulk-tag-dialog-title">Bulk Tag Matching Series</h2>
        <p className="study-meta" id="bulk-tag-help">
          Apply cohort tags to {bulkTargetSeries.length} matching{' '}
          {bulkTargetSeries.length === 1 ? 'series' : 'series'} across {studies.length}{' '}
          {studies.length === 1 ? 'study' : 'studies'} in one Lance commit (allowed:{' '}
          <code>[a-z0-9][a-z0-9._-]</code>).
        </p>

        <form
          className="dialog-form"
          action="/api/tags/bulk"
          method="POST"
          noValidate
          onSubmit={(e) => void handleBulkTagSubmit(e)}
        >
          <div className="checkbox-row">
            <input
              id="bulk-include-non-imaging"
              name="include_non_imaging"
              type="checkbox"
              className="deid-checkbox"
              checked={bulkIncludeNonImaging}
              onChange={(e) => setBulkIncludeNonImaging(e.target.checked)}
            />
            <label htmlFor="bulk-include-non-imaging">Include SR / SEG series</label>
          </div>

          <div className="field-group">
            <label htmlFor="bulk-add-tags">Add tags (comma-separated)</label>
            <input
              ref={bulkAddTagsRef}
              id="bulk-add-tags"
              name="add_tags"
              type="text"
              list="available-cohort-tags"
              className="text-input"
              placeholder="e.g. pneumo-cohort, train-v1"
              value={bulkAddTagsInput}
              autoFocus
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
              aria-invalid={bulkTagError ? true : undefined}
              aria-describedby={bulkTagError ? 'bulk-tag-help bulk-tag-error' : 'bulk-tag-help'}
              onChange={(e) => {
                setBulkAddTagsInput(e.target.value);
                if (bulkTagError) setBulkTagError(null);
              }}
            />
          </div>

          <div className="field-group">
            <label htmlFor="bulk-remove-tags">Remove tags (comma-separated)</label>
            <input
              id="bulk-remove-tags"
              name="remove_tags"
              type="text"
              list="available-cohort-tags"
              className="text-input"
              placeholder="e.g. draft"
              value={bulkRemoveTagsInput}
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
              aria-invalid={bulkTagError ? true : undefined}
              aria-describedby={bulkTagError ? 'bulk-tag-help bulk-tag-error' : 'bulk-tag-help'}
              onChange={(e) => {
                setBulkRemoveTagsInput(e.target.value);
                if (bulkTagError) setBulkTagError(null);
              }}
            />
          </div>

          {bulkTagError && (
            <div id="bulk-tag-error" role="alert" className="bulk-tag-error">
              {bulkTagError}
            </div>
          )}

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => bulkTagDialogRef.current?.close()}
            >
              Cancel
            </button>
            <button
              type="submit"
              className="btn btn-primary"
              disabled={bulkTagBusy || bulkTargetSeries.length === 0}
            >
              Apply Bulk Tags
            </button>
          </div>
        </form>
      </dialog>



      <dialog
        ref={routeDialogRef}
        className="upload-dialog"
        aria-labelledby="route-dialog-title"
        onClose={handleRouteDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="route-dialog-title">Send Study to PACS</h2>
        <p className="study-meta" id="route-dialog-help">
          Forward reconstructed DICOM Part-10 instances via DIMSE C-STORE for{' '}
          <strong>{routeStudy?.patient_name ?? 'selected study'}</strong>
          {routeStudy?.study_description ? ` (${routeStudy.study_description})` : ''}.
        </p>

        <form className="dialog-form" onSubmit={(e) => void handleRouteSubmit(e)}>
          <div className="field-group">
            <label htmlFor="route-dest-ae">Destination AE Title</label>
            <select
              id="route-dest-ae"
              name="destination_ae"
              className="text-input"
              value={routeDestAe}
              autoFocus
              onChange={(e) => setRouteDestAe(e.target.value)}
            >
              {(stats?.dimse_move_destinations ?? []).map((ae) => (
                <option key={ae} value={ae}>
                  {ae}
                </option>
              ))}
            </select>
          </div>

          <div className="field-group">
            <label htmlFor="route-series-scope">Series Scope</label>
            <select
              id="route-series-scope"
              name="series_uid"
              className="text-input"
              value={routeSeriesUid}
              onChange={(e) => setRouteSeriesUid(e.target.value)}
            >
              <option value="">Entire study ({routeStudy?.series.length ?? 0} series)</option>
              {(routeStudy?.series ?? []).map((ser) => (
                <option key={ser.series_instance_uid} value={ser.series_instance_uid}>
                  [{ser.modality}] {ser.series_description} ({ser.frame_count} frames)
                </option>
              ))}
            </select>
          </div>

          {routeError && (
            <div id="route-error" role="alert" className="bulk-tag-error">
              {routeError}
            </div>
          )}

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => routeDialogRef.current?.close()}
            >
              Cancel
            </button>
            <button
              type="submit"
              className="btn btn-primary"
              disabled={routeBusy || !routeDestAe}
            >
              {routeBusy ? 'Sending...' : 'Send via C-STORE'}
            </button>
          </div>
        </form>
      </dialog>

      <dialog
        ref={prefetchDialogRef}
        className="upload-dialog"
        aria-labelledby="prefetch-dialog-title"
        onClose={handlePrefetchDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="prefetch-dialog-title">Fetch Prior Studies (C-FIND / C-MOVE)</h2>
        <p className="study-meta" id="prefetch-dialog-help">
          Query and retrieve prior studies for{' '}
          <strong>{prefetchStudy?.patient_name ?? 'selected study'}</strong>
          {prefetchStudy?.study_description ? ` (${prefetchStudy.study_description})` : ''}.
        </p>

        <form className="dialog-form" onSubmit={(e) => void handlePrefetchSubmit(e)}>
          <div className="field-group">
            <label htmlFor="prefetch-source-ae">Source PACS AE Title</label>
            <select
              id="prefetch-source-ae"
              name="source_ae"
              className="text-input"
              value={prefetchSourceAe}
              autoFocus
              onChange={(e) => setPrefetchSourceAe(e.target.value)}
            >
              {Array.from(
                new Set([
                  ...(stats?.dimse_move_destinations ?? []),
                  ...(stats?.prefetch_source_ae ? [stats.prefetch_source_ae] : []),
                ]),
              ).map((ae) => (
                <option key={ae} value={ae}>
                  {ae}
                </option>
              ))}
            </select>
          </div>

          <div className="field-group">
            <label htmlFor="prefetch-move-dest-ae">C-MOVE Destination AE (optional)</label>
            <input
              id="prefetch-move-dest-ae"
              name="move_destination_ae"
              type="text"
              className="text-input"
              placeholder={stats?.dimse_ae_title ?? 'TOMO'}
              value={prefetchMoveDestAe}
              onChange={(e) => setPrefetchMoveDestAe(e.target.value)}
            />
          </div>

          <div className="prefetch-grid-2">
            <div className="field-group">
              <label htmlFor="prefetch-max-priors">Max Priors (1-20)</label>
              <input
                id="prefetch-max-priors"
                name="max_priors"
                type="number"
                min={1}
                max={20}
                step={1}
                className="text-input"
                value={prefetchMaxPriors}
                onChange={(e) => setPrefetchMaxPriors(e.target.value)}
              />
            </div>

            <div className="field-group">
              <label htmlFor="prefetch-lookback-days">Lookback (days)</label>
              <input
                id="prefetch-lookback-days"
                name="lookback_days"
                type="number"
                min={1}
                max={3650}
                step={1}
                className="text-input"
                value={prefetchLookbackDays}
                onChange={(e) => setPrefetchLookbackDays(e.target.value)}
              />
            </div>
          </div>

          <label className="checkbox-row" htmlFor="prefetch-match-modality">
            <input
              id="prefetch-match-modality"
              type="checkbox"
              className="deid-checkbox"
              checked={prefetchMatchModality}
              onChange={(e) => setPrefetchMatchModality(e.target.checked)}
            />
            <span>Match modality</span>
          </label>

          <label className="checkbox-row" htmlFor="prefetch-match-body-part">
            <input
              id="prefetch-match-body-part"
              type="checkbox"
              className="deid-checkbox"
              checked={prefetchMatchBodyPart}
              onChange={(e) => setPrefetchMatchBodyPart(e.target.checked)}
            />
            <span>Match body part</span>
          </label>

          <label className="checkbox-row" htmlFor="prefetch-dry-run">
            <input
              id="prefetch-dry-run"
              type="checkbox"
              className="deid-checkbox"
              checked={prefetchDryRun}
              onChange={(e) => setPrefetchDryRun(e.target.checked)}
            />
            <span>Dry run (C-FIND preview only)</span>
          </label>

          {prefetchError && (
            <div id="prefetch-error" role="alert" className="bulk-tag-error">
              {prefetchError}
            </div>
          )}

          {prefetchReport && (
            <div className="prefetch-report-box" role="status" aria-live="polite">
              <div className="prefetch-report-summary">
                <span>
                  <strong>Mode:</strong> {prefetchReport.dry_run ? 'Dry-run C-FIND' : 'Live C-MOVE'}
                </span>
                <span>
                  <strong>Candidates:</strong> {prefetchReport.candidates_found}
                </span>
                <span>
                  <strong>Selected:</strong> {prefetchReport.selected_prior_uids.length}
                </span>
                <span>
                  <strong>Already local:</strong> {prefetchReport.already_local_uids.length}
                </span>
                {!prefetchReport.dry_run && (
                  <span>
                    <strong>Sub-ops:</strong> {prefetchReport.total_completed_subops} ok /{' '}
                    {prefetchReport.total_failed_subops} failed
                  </span>
                )}
              </div>
              {prefetchReport.selected_prior_uids.length === 0 ? (
                <p className="study-meta">No new eligible prior studies matched policy.</p>
              ) : prefetchReport.moved_priors.length > 0 ? (
                <ul className="prefetch-outcome-list" aria-label="Prior transfer outcomes">
                  {prefetchReport.moved_priors.map((item) => (
                    <li key={item.study_instance_uid} className="prefetch-outcome-item">
                      <code>{item.study_instance_uid}</code>
                      <span>
                        {item.succeeded ? 'Moved' : 'Failed'} ({item.completed} ok, {item.failed}{' '}
                        fail, {item.status_hex})
                      </span>
                    </li>
                  ))}
                </ul>
              ) : (
                <ul className="prefetch-outcome-list" aria-label="Selected candidate priors">
                  {prefetchReport.selected_prior_uids.map((uid) => (
                    <li key={uid} className="prefetch-outcome-item">
                      <code>{uid}</code>
                      <span>Eligible prior (preview)</span>
                    </li>
                  ))}
                </ul>
              )}
              {prefetchStudy && prefetchPriorPair && (
                <div className="dialog-actions">
                  <button
                    type="button"
                    className="btn"
                    onClick={() => {
                      prefetchDialogRef.current?.close();
                      handleCompareWithPrior(prefetchStudy);
                    }}
                  >
                    Compare Prior
                  </button>
                </div>
              )}
            </div>
          )}

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => prefetchDialogRef.current?.close()}
            >
              Close
            </button>
            <button
              type="submit"
              className="btn btn-primary"
              disabled={prefetchBusy || !prefetchSourceAe}
            >
              {prefetchBusy
                ? prefetchDryRun
                  ? 'Querying...'
                  : 'Fetching...'
                : prefetchDryRun
                  ? 'Preview Priors'
                  : 'Fetch Priors'}
            </button>
          </div>
        </form>
      </dialog>



      <dialog
        ref={shortcutsDialogRef}
        closedby="any"
        className="modal-dialog shortcuts-dialog"
        aria-labelledby="shortcuts-dialog-title"
      >
        <div className="dialog-form">
          <h2 id="shortcuts-dialog-title">Keyboard Shortcuts</h2>
          <p className="dialog-help">
            Single-key shortcuts apply when the cursor is outside text inputs and dialogs.
          </p>
          <ul className="shortcuts-list">
            {WORKSTATION_SHORTCUTS.map((entry) => (
              <li key={entry.label} className="shortcut-row">
                <span className="shortcut-keys">
                  {entry.keys.map((k, idx) =>
                    k === '–' ? (
                      <span key={`${entry.label}-${idx}`} className="shortcut-sep" aria-hidden="true">
                        –
                      </span>
                    ) : (
                      <kbd key={`${entry.label}-${k}`} className="shortcut-kbd">
                        {k}
                      </kbd>
                    ),
                  )}
                </span>
                <span className="shortcut-label">{entry.label}</span>
                <span className="shortcut-scope">{entry.scope}</span>
              </li>
            ))}
          </ul>
          <div className="dialog-actions">
            <button
              type="button"
              className="btn btn-primary"
              onClick={() => shortcutsDialogRef.current?.close()}
            >
              Close
            </button>
          </div>
        </div>
      </dialog>

      <dialog
        ref={niftiDialogRef}
        className="modal-dialog"
        aria-labelledby="nifti-dialog-title"
        onClose={handleNiftiDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <form className="dialog-form" onSubmit={(e) => void handleNiftiSegSubmit(e)}>
          <h2 id="nifti-dialog-title">Import NIfTI-1 Mask into DICOM SEG</h2>
          {niftiTarget && (
            <p className="dialog-help">
              Target series: [{niftiTarget.series.modality}] {niftiTarget.series.series_description} (
              {niftiTarget.series.columns}×{niftiTarget.series.rows}×{niftiTarget.series.frame_count})
            </p>
          )}
          <div className="field-group">
            <label htmlFor="nifti-mask-file">Segmentation Mask (.nii or .nii.gz)</label>
            <input
              ref={niftiFileInputRef}
              id="nifti-mask-file"
              type="file"
              accept=".nii,.nii.gz,.gz,application/gzip,application/octet-stream"
              autoFocus
              onChange={(e) => setNiftiFile(e.target.files?.[0] ?? null)}
            />
          </div>
          <div className="field-group">
            <label htmlFor="nifti-seg-desc">Series Description</label>
            <input
              id="nifti-seg-desc"
              type="text"
              className="text-input"
              value={niftiDescInput}
              onChange={(e) => setNiftiDescInput(e.target.value)}
            />
          </div>
          <div className="field-group">
            <label htmlFor="nifti-seg-labels">Label Mapping (e.g. 1:Core, 2:Halo)</label>
            <input
              id="nifti-seg-labels"
              type="text"
              className="text-input"
              value={niftiLabelsInput}
              onChange={(e) => setNiftiLabelsInput(e.target.value)}
            />
          </div>
          {niftiError && (
            <div role="alert" className="bulk-tag-error">
              {niftiError}
            </div>
          )}
          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              disabled={niftiBusy}
              onClick={() => niftiDialogRef.current?.close()}
            >
              Cancel
            </button>
            <button
              type="submit"
              className="btn btn-primary"
              disabled={niftiBusy || !niftiFile}
            >
              {niftiBusy ? 'Importing...' : 'Import NIfTI SEG'}
            </button>
          </div>
        </form>
      </dialog>



      <dialog
        ref={inferenceDialogRef}
        className="upload-dialog audit-dialog"
        aria-labelledby="inference-dialog-title"
        onClose={handleInferenceDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="inference-dialog-title">Interactive AI Inference Runner</h2>
        <p className="study-meta">
          Execute built-in CPU 3D models or a remote HTTP NIfTI worker on{' '}
          <strong>
            {selectedSeries
              ? `${selectedSeries.modality} · ${selectedSeries.series_description || selectedSeries.series_instance_uid}`
              : 'the selected series'}
          </strong>
          , automatically storing paired DICOM SEG masks and TID 1500 SR findings.
        </p>

        <form className="dialog-form" onSubmit={(e) => void handleRunInference(e)}>
          <div className="webhooks-input-row">
            <div className="field-group">
              <label htmlFor="inference-model-select">AI Model</label>
              <select
                id="inference-model-select"
                className="select-input"
                value={inferenceModelId}
                onChange={(e) => setInferenceModelId(e.target.value)}
              >
                {(inferenceModels.length > 0
                  ? inferenceModels
                  : [
                      {
                        id: 'ct-nodule-detector-v1',
                        name: 'CT Pulmonary Nodule & Lesion Detector (CPU)',
                        kind: 'builtin_cpu' as const,
                        modalities: ['CT'],
                        description: '',
                        outputs: ['DICOM SEG', 'TID 1500 SR'],
                      },
                      {
                        id: 'mr-hyperintensity-seg-v1',
                        name: 'MR T2/FLAIR Hyperintensity Segmenter (CPU)',
                        kind: 'builtin_cpu' as const,
                        modalities: ['MR', 'PT'],
                        description: '',
                        outputs: ['DICOM SEG', 'TID 1500 SR'],
                      },
                      {
                        id: 'radiomics-qc-v1',
                        name: '3D Radiomics & Volume QC Profiler (CPU)',
                        kind: 'builtin_cpu' as const,
                        modalities: ['CT', 'MR'],
                        description: '',
                        outputs: ['TID 1500 SR'],
                      },
                    ]
                ).map((m) => (
                  <option key={m.id} value={m.id}>
                    {m.name} ({m.id})
                  </option>
                ))}
              </select>
            </div>
            <div className="field-group">
              <label htmlFor="inference-segment-label">Custom Finding Label (optional)</label>
              <input
                id="inference-segment-label"
                type="text"
                className="text-input"
                placeholder="e.g. RUL Nodule"
                value={inferenceSegmentLabel}
                onChange={(e) => setInferenceSegmentLabel(e.target.value)}
              />
            </div>
          </div>

          <div className="webhooks-input-row">
            <div className="field-group">
              <label htmlFor="inference-min-hu">CT Min HU</label>
              <input
                id="inference-min-hu"
                type="number"
                step="10"
                className="text-input"
                value={inferenceMinHu}
                onChange={(e) => setInferenceMinHu(e.target.value)}
              />
            </div>
            <div className="field-group">
              <label htmlFor="inference-max-hu">CT Max HU</label>
              <input
                id="inference-max-hu"
                type="number"
                step="10"
                className="text-input"
                value={inferenceMaxHu}
                onChange={(e) => setInferenceMaxHu(e.target.value)}
              />
            </div>
            <div className="field-group">
              <label htmlFor="inference-z-thresh">Z-Score Threshold</label>
              <input
                id="inference-z-thresh"
                type="number"
                step="0.25"
                min="0.25"
                max="15"
                className="text-input"
                value={inferenceZThreshold}
                onChange={(e) => setInferenceZThreshold(e.target.value)}
              />
            </div>
          </div>

          <div className="webhooks-events-grid">
            <label className="webhook-event-chip">
              <input
                type="checkbox"
                checked={inferenceCreateSeg}
                onChange={(e) => setInferenceCreateSeg(e.target.checked)}
              />
              Generate DICOM SEG
            </label>
            <label className="webhook-event-chip">
              <input
                type="checkbox"
                checked={inferenceCreateSr}
                onChange={(e) => setInferenceCreateSr(e.target.checked)}
              />
              Generate TID 1500 SR
            </label>
            {inferenceWorkitemUid && (
              <span className="pill">Linked UPS Workitem: {inferenceWorkitemUid.slice(-14)}</span>
            )}
          </div>

          {inferenceError && (
            <div role="alert" className="bulk-tag-error">
              {inferenceError}
            </div>
          )}

          <div className="dialog-actions">
            <button
              type="submit"
              className="btn btn-primary"
              disabled={inferenceBusy || !selectedSeries}
            >
              {inferenceBusy ? 'Running Inference...' : 'Execute AI Model'}
            </button>
            <button
              type="button"
              className="btn"
              onClick={() => inferenceDialogRef.current?.close()}
            >
              Close
            </button>
          </div>
        </form>

        {inferenceResult && (
          <>
            <div className="audit-summary-row">
              <span className="pill">Model: {inferenceResult.model_id}</span>
              <span className="pill">Time: {inferenceResult.execution_ms} ms</span>
              {inferenceResult.seg_series_instance_uid && (
                <span className="pill">
                  SEG: {inferenceResult.seg_series_instance_uid.slice(-12)}
                </span>
              )}
              {inferenceResult.sr_series_instance_uid && (
                <span className="pill">
                  SR: {inferenceResult.sr_series_instance_uid.slice(-12)}
                </span>
              )}
              {inferenceResult.workitem_state && (
                <span className="pill">UPS: {inferenceResult.workitem_state}</span>
              )}
            </div>
            <p className="study-meta">{inferenceResult.summary_text}</p>
            <div
              tabIndex={0}
              role="region"
              aria-labelledby="inference-table-caption"
              className="sql-table-wrap scroller"
            >
              <table className="sql-table">
                <caption id="inference-table-caption" className="sr-only">
                  Detected AI inference findings
                </caption>
                <thead>
                  <tr>
                    <th scope="col">Finding</th>
                    <th scope="col">Max Dia (mm)</th>
                    <th scope="col">Volume (mm3)</th>
                    <th scope="col">Mean ± SD</th>
                    <th scope="col">Z (mm)</th>
                  </tr>
                </thead>
                <tbody>
                  {inferenceResult.findings.map((f, idx) => (
                    <tr key={`${f.label}-${idx}`}>
                      <th scope="row">{f.label}</th>
                      <td>{f.max_diameter_mm.toFixed(1)}</td>
                      <td>{f.volume_mm3.toFixed(1)}</td>
                      <td>
                        {f.mean_value.toFixed(1)} ± {f.std_dev.toFixed(1)}
                      </td>
                      <td>{f.centroid_z_mm.toFixed(1)}</td>
                    </tr>
                  ))}
                  {inferenceResult.findings.length === 0 && (
                    <tr>
                      <td colSpan={5} className="sql-empty-cell">
                        No candidate regions above threshold.
                      </td>
                    </tr>
                  )}
                </tbody>
              </table>
            </div>
          </>
        )}
      </dialog>

      <dialog
        ref={scDialogRef}
        className="upload-dialog"
        aria-labelledby="sc-dialog-title"
        onClose={handleScDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="sc-dialog-title">Create DICOM Secondary Capture (SC)</h2>
        <p className="study-meta">
          Render an RGB Secondary Capture snapshot from{' '}
          <strong>
            {selectedSeries ? `${selectedSeries.modality} · ${selectedSeries.series_description}` : 'selected series'}
          </strong>{' '}
          into Lance.
        </p>

        <form className="dialog-form" onSubmit={(e) => void handleScSubmit(e)}>
          <div className="field-group">
            <label htmlFor="sc-series-desc">Series Description</label>
            <input
              id="sc-series-desc"
              name="series_description"
              type="text"
              className="text-input"
              value={scSeriesDesc}
              autoFocus
              onChange={(e) => setScSeriesDesc(e.target.value)}
            />
          </div>

          <div className="prefetch-grid-2">
            <div className="field-group">
              <label htmlFor="sc-frame-index">
                Frame Index (0–{Math.max(0, (selectedSeries?.frame_count ?? 1) - 1)})
              </label>
              <input
                id="sc-frame-index"
                name="frame_index"
                type="number"
                min={0}
                max={Math.max(0, (selectedSeries?.frame_count ?? 1) - 1)}
                step={1}
                className="text-input"
                value={scFrameIndex}
                onChange={(e) => setScFrameIndex(e.target.value)}
              />
            </div>

            <div className="field-group">
              <label htmlFor="sc-window">Window (center,width)</label>
              <input
                id="sc-window"
                name="window"
                type="text"
                className="text-input"
                placeholder="-600,1500"
                value={scWindow}
                onChange={(e) => setScWindow(e.target.value)}
              />
            </div>
          </div>

          <div className="field-group">
            <label htmlFor="sc-banner-text">Burned-in Banner Text (optional)</label>
            <input
              id="sc-banner-text"
              name="banner_text"
              type="text"
              className="text-input"
              placeholder="KEY IMAGE — RUL NODULE"
              value={scBannerText}
              onChange={(e) => setScBannerText(e.target.value)}
            />
          </div>

          <label className="checkbox-row" htmlFor="sc-include-box">
            <input
              id="sc-include-box"
              type="checkbox"
              className="deid-checkbox"
              checked={scIncludeBox}
              onChange={(e) => setScIncludeBox(e.target.checked)}
            />
            <span>Draw ROI bounding box overlay</span>
          </label>

          {scIncludeBox && (
            <div className="prefetch-grid-2">
              <div className="field-group">
                <label htmlFor="sc-box-x">Box X (px)</label>
                <input
                  id="sc-box-x"
                  type="number"
                  className="text-input"
                  value={scBoxX}
                  onChange={(e) => setScBoxX(e.target.value)}
                />
              </div>
              <div className="field-group">
                <label htmlFor="sc-box-y">Box Y (px)</label>
                <input
                  id="sc-box-y"
                  type="number"
                  className="text-input"
                  value={scBoxY}
                  onChange={(e) => setScBoxY(e.target.value)}
                />
              </div>
              <div className="field-group">
                <label htmlFor="sc-box-w">Box Width (px)</label>
                <input
                  id="sc-box-w"
                  type="number"
                  min={1}
                  className="text-input"
                  value={scBoxW}
                  onChange={(e) => setScBoxW(e.target.value)}
                />
              </div>
              <div className="field-group">
                <label htmlFor="sc-box-h">Box Height (px)</label>
                <input
                  id="sc-box-h"
                  type="number"
                  min={1}
                  className="text-input"
                  value={scBoxH}
                  onChange={(e) => setScBoxH(e.target.value)}
                />
              </div>
              <div className="field-group">
                <label htmlFor="sc-box-label">Box Label (optional)</label>
                <input
                  id="sc-box-label"
                  type="text"
                  className="text-input"
                  value={scBoxLabel}
                  onChange={(e) => setScBoxLabel(e.target.value)}
                />
              </div>
            </div>
          )}

          <label className="checkbox-row" htmlFor="sc-deidentify">
            <input
              id="sc-deidentify"
              type="checkbox"
              className="deid-checkbox"
              checked={scDeidentify}
              onChange={(e) => setScDeidentify(e.target.checked)}
            />
            <span>De-identify PHI (PS3.15)</span>
          </label>

          {scError && (
            <div id="sc-error" role="alert" className="bulk-tag-error">
              {scError}
            </div>
          )}

          {scResult && (
            <div className="prefetch-report-box" role="status" aria-live="polite">
              <div className="prefetch-report-summary">
                <span>
                  <strong>Output:</strong> {scResult.rows}×{scResult.columns} RGB
                </span>
                <span>
                  <strong>SC Series:</strong> <code>{scResult.sc_series_instance_uid}</code>
                </span>
                <span>
                  <strong>SOP:</strong> <code>{scResult.sc_sop_instance_uid}</code>
                </span>
              </div>
            </div>
          )}

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => scDialogRef.current?.close()}
            >
              Close
            </button>
            <button
              type="submit"
              className="btn btn-primary"
              disabled={scBusy || !selectedSeries}
            >
              {scBusy ? 'Creating...' : 'Create Secondary Capture'}
            </button>
          </div>
        </form>
      </dialog>

      <MaintenanceModal
        ref={maintModalRef}
        stats={stats}
        studies={studies}
        authRequired={authRequired}
        busy={busy}
        setBusy={setBusy}
        activeJobCount={activeJobCount}
        setActiveJobCount={setActiveJobCount}
        onRefreshData={() => refreshData(query, modality, searchMode, currentFacetFilters())}
        onApiError={handleApiError}
        onStatus={setStatusMessage}
      />

      <AuditLogModal
        ref={auditModalRef}
        onApiError={handleApiError}
      />

      <WebhooksModal
        ref={webhooksModalRef}
        onApiError={handleApiError}
        onStatus={setStatusMessage}
        onStatsRefresh={refreshStatsQuiet}
      />

      <SqlExplorerModal
        ref={sqlModalRef}
        canAnnotate={canAnnotate}
        canAdmin={canAdmin}
        onApiError={handleApiError}
      />

      <AnalyticsModal
        ref={analyticsModalRef}
        studies={studies}
        modality={modality}
        onSelectModality={(nextModality) => {
          void handleModalitySelect(nextModality);
        }}
        onSelectManufacturer={(manufacturer) => {
          setManufacturerFilter(manufacturer);
          void refreshData(query, modality, searchMode, {
            ...currentFacetFilters(),
            manufacturer,
          });
        }}
        onSelectProtocol={(protocol) => {
          setProtocolFilter(protocol);
          void refreshData(query, modality, searchMode, {
            ...currentFacetFilters(),
            protocol,
          });
        }}
      />

      <WorklistModal
        ref={worklistModalRef}
        studies={studies}
        selectedSeries={selectedSeries}
        canAnnotate={canAnnotate}
        canAdmin={canAdmin}
        onOpenStudy={(studyUid, seriesUid) => {
          const study = studies.find((st) => st.study_instance_uid === studyUid);
          if (!study) {
            return false;
          }
          const targetSeries =
            study.series.find((s) => s.series_instance_uid === seriesUid) ??
            study.series.find((s) => s.frame_count > 0 && s.modality !== 'SEG') ??
            study.series[0];
          if (!targetSeries) {
            return false;
          }
          setSelectedSeries(targetSeries);
          setStatusMessage(`Opened workitem study ${study.patient_name}.`);
          return true;
        }}
        onOpenInference={(item) => {
          void openInferenceDialog(item);
        }}
        onApiError={handleApiError}
        onStatus={setStatusMessage}
        onStatsRefresh={refreshStatsQuiet}
      />

      <DeidPreviewModal
        ref={deidModalRef}
        selectedSeries={selectedSeries}
        onApiError={handleApiError}
      />

      <GatewayModal
        ref={gatewayModalRef}
        canAdmin={canAdmin}
        onStatsRefresh={refreshStatsQuiet}
      />
    </div>
  );
}
export default App;
