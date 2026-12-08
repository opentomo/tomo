import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent } from 'react';
import {
  apiFetch,
  ApiForbiddenError,
  type ApiRole,
  ApiUnauthorizedError,
  type AuditTailReport,
  buildAuditLogCsv,
  bulkUpdateSeriesTags,
  type BulkTagSeriesTarget,
  cancelJob,
  cancelWorkitem,
  type CohortExportFormat,
  type CohortScope,
  compactDatasets,
  createWebhookTarget,
  createWorkitem,
  type DatasetVersionsReport,
  type DeidDateStrategy,
  type DeidPreviewReport,
  type DeidProfile,
  deleteSeries,
  deleteStudy,
  deleteWebhookTarget,
  deleteWorkitem,
  downloadCohortExport,
  downloadSeriesNifti,
  downloadSeriesZip,
  downloadStudyZip,
  fetchAuditLog,
  fetchDatasetVersions,
  fetchJobs,
  fetchStats,
  fetchWebhooks,
  fetchWorkitems,
  getAuthToken,
  importNiftiSegmentation,
  ingestDirectory,
  type JobRecord,
  parseTagListInput,
  previewDeidPolicy,
  reembedDatasets,
  type RetentionReport,
  routeStudyToPacs,
  runLakehouseSql,
  runRetentionPolicy,
  searchByImage,
  type SearchFacetFilters,
  type SearchMode,
  searchStudies,
  seedPhantoms,
  setAuthToken,
  type SimilarFrameHit,
  type SqlQueryResponse,
  startCompactJob,
  startReembedJob,
  subscribeServerEvents,
  testWebhookTarget,
  transitionWorkitemState,
  uploadDicomFiles,
  type UpsPriority,
  type UpsState,
  type UpsWorkitem,
  type SeriesSummary,
  type StoreStats,
  type WebhooksListResponse,
  type StudySummary,
  type WorkitemsListResponse,
} from './api/client';
import {
  buildSqlCsvContent,
  formatSqlCellValue,
  SQL_LAKEHOUSE_PRESETS,
} from './api/sqlPresets';
import { DicomWorkspace } from './cornerstone/DicomWorkspace';
import { purgeCornerstoneMemory } from './cornerstone/init';
import { isEditableEventTarget, WORKSTATION_SHORTCUTS } from './cornerstone/workstationShortcuts';

const MODALITY_FILTERS = ['ALL', 'CT', 'MR', 'SR', 'SEG'];
const SEARCH_MODES: { id: SearchMode; label: string }[] = [
  { id: 'hybrid', label: 'Hybrid' },
  { id: 'bm25', label: 'BM25' },
  { id: 'vector', label: 'Vector' },
];

function triggerBlobDownload(blob: Blob, filename: string): void {
  const objectUrl = URL.createObjectURL(blob);
  const link = document.createElement('a');
  link.href = objectUrl;
  link.download = filename;
  link.style.display = 'none';
  document.body.appendChild(link);
  link.click();
  document.body.removeChild(link);
  setTimeout(() => URL.revokeObjectURL(objectUrl), 0);
}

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
  const [pendingSliceIndex, setPendingSliceIndex] = useState<number | null>(null);
  const [statusMessage, setStatusMessage] = useState('Initializing Lance v2.2 catalog...');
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

  const maintDialogRef = useRef<HTMLDialogElement | null>(null);
  const [reembedScope, setReembedScope] = useState<'all' | 'study'>('all');
  const [reembedStudyUid, setReembedStudyUid] = useState('');
  const [reembedBatchSize, setReembedBatchSize] = useState('32');
  const [reembedOnlyStale, setReembedOnlyStale] = useState(false);
  const [compactRetainVersions, setCompactRetainVersions] = useState('1');
  const [compactDeleteUnverified, setCompactDeleteUnverified] = useState(false);
  const [retentionCutoffDate, setRetentionCutoffDate] = useState('2025-01-01');
  const [retentionExcludeTags, setRetentionExcludeTags] = useState('validated,baseline');
  const [retentionCompactAfter, setRetentionCompactAfter] = useState(true);
  const [retentionPreview, setRetentionPreview] = useState<RetentionReport | null>(null);
  const [retentionBusy, setRetentionBusy] = useState(false);
  const [jobs, setJobs] = useState<JobRecord[]>([]);
  const [activeJobCount, setActiveJobCount] = useState(0);
  const seenTerminalJobIdsRef = useRef<Set<string>>(new Set());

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

  const auditDialogRef = useRef<HTMLDialogElement | null>(null);
  const [auditReport, setAuditReport] = useState<AuditTailReport | null>(null);
  const [auditLoading, setAuditLoading] = useState(false);
  const [auditError, setAuditError] = useState<string | null>(null);
  const [auditFilterQuery, setAuditFilterQuery] = useState('');
  const [auditFilterOutcome, setAuditFilterOutcome] = useState('ALL');
  const [auditFilterRole, setAuditFilterRole] = useState('ALL');

  const deidDialogRef = useRef<HTMLDialogElement | null>(null);
  const [deidSourceMode, setDeidSourceMode] = useState<'series' | 'json'>('json');
  const [deidProfile, setDeidProfile] = useState<DeidProfile>('basic');
  const [deidDateStrategy, setDeidDateStrategy] = useState<DeidDateStrategy>('generalize_year');
  const [deidSaltInput, setDeidSaltInput] = useState('');
  const [deidKeepStudyYear, setDeidKeepStudyYear] = useState(true);
  const [deidKeepTagsInput, setDeidKeepTagsInput] = useState('');
  const [deidRemoveTagsInput, setDeidRemoveTagsInput] = useState('');
  const [deidSafeCreatorsInput, setDeidSafeCreatorsInput] = useState('');
  const [deidCustomJsonInput, setDeidCustomJsonInput] = useState(
    JSON.stringify(
      {
        '00100010': { vr: 'PN', Value: [{ Alphabetic: 'Doe^Jane' }] },
        '00100020': { vr: 'LO', Value: ['PAT-12345'] },
        '00080020': { vr: 'DA', Value: ['20260415'] },
        '00080060': { vr: 'CS', Value: ['CT'] },
      },
      null,
      2,
    ),
  );
  const [deidBusy, setDeidBusy] = useState(false);
  const [deidError, setDeidError] = useState<string | null>(null);
  const [deidReport, setDeidReport] = useState<DeidPreviewReport | null>(null);

  const webhooksDialogRef = useRef<HTMLDialogElement | null>(null);
  const [webhooksData, setWebhooksData] = useState<WebhooksListResponse | null>(null);
  const [webhooksLoading, setWebhooksLoading] = useState(false);
  const [webhooksError, setWebhooksError] = useState<string | null>(null);
  const [webhookUrlInput, setWebhookUrlInput] = useState('');
  const [webhookSecretInput, setWebhookSecretInput] = useState('');
  const [webhookSelectedEvents, setWebhookSelectedEvents] = useState<string[]>([
    'study.ingested',
    'sr.created',
    'study.deleted',
    'series.deleted',
    'retention.completed',
  ]);
  const [webhookBusy, setWebhookBusy] = useState(false);

  const routeDialogRef = useRef<HTMLDialogElement | null>(null);
  const [routeStudy, setRouteStudy] = useState<StudySummary | null>(null);
  const [routeDestAe, setRouteDestAe] = useState('');
  const [routeSeriesUid, setRouteSeriesUid] = useState('');
  const [routeBusy, setRouteBusy] = useState(false);
  const [routeError, setRouteError] = useState<string | null>(null);
  const shortcutsDialogRef = useRef<HTMLDialogElement | null>(null);

  const sqlDialogRef = useRef<HTMLDialogElement | null>(null);
  const [sqlText, setSqlText] = useState(SQL_LAKEHOUSE_PRESETS[0].sql);
  const [sqlMaxRows, setSqlMaxRows] = useState('500');
  const [sqlBusy, setSqlBusy] = useState(false);
  const [sqlError, setSqlError] = useState<string | null>(null);
  const [sqlResult, setSqlResult] = useState<SqlQueryResponse | null>(null);

  const niftiDialogRef = useRef<HTMLDialogElement | null>(null);
  const niftiFileInputRef = useRef<HTMLInputElement | null>(null);
  const [niftiTarget, setNiftiTarget] = useState<{ study: StudySummary; series: SeriesSummary } | null>(null);
  const [niftiFile, setNiftiFile] = useState<File | null>(null);
  const [niftiDescInput, setNiftiDescInput] = useState('');
  const [niftiLabelsInput, setNiftiLabelsInput] = useState('1:Lesion');
  const [niftiBusy, setNiftiBusy] = useState(false);
  const [niftiError, setNiftiError] = useState<string | null>(null);

  const worklistDialogRef = useRef<HTMLDialogElement | null>(null);
  const [worklistData, setWorklistData] = useState<WorkitemsListResponse | null>(null);
  const [worklistFilterState, setWorklistFilterState] = useState<UpsState | 'ALL'>('ALL');
  const [worklistLoading, setWorklistLoading] = useState(false);
  const [worklistBusy, setWorklistBusy] = useState(false);
  const [worklistError, setWorklistError] = useState<string | null>(null);
  const [workitemStepLabel, setWorkitemStepLabel] = useState('Clinical & AI Nodule Review');
  const [workitemLabelInput, setWorkitemLabelInput] = useState('AI_TRIAGE');
  const [workitemPriority, setWorkitemPriority] = useState<UpsPriority>('HIGH');
  const [sseConnected, setSseConnected] = useState(false);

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

  const refreshData = useCallback(
    async (
      nextQuery: string,
      nextModality: string,
      nextMode: SearchMode,
      nextFilters: SearchFacetFilters = {},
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
      setStatusMessage(
        studyResults.length === 0
          ? 'No matching studies in Lance catalog.'
          : `Showing ${studyResults.length} studies (${totalSeries} series).`,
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
          ev.event === 'study.ingested' ||
          ev.event === 'sr.created' ||
          ev.event === 'seg.imported' ||
          ev.event === 'study.deleted' ||
          ev.event === 'series.deleted' ||
          ev.event === 'tags.updated' ||
          ev.event === 'retention.completed' ||
          ev.event === 'workitem.created' ||
          ev.event === 'workitem.updated'
        ) {
          if (refreshTimer !== null) {
            window.clearTimeout(refreshTimer);
          }
          refreshTimer = window.setTimeout(() => {
            void refreshData(query, modality, searchMode, {
              bodyPart: bodyPart || undefined,
              studyDateFrom: studyDateFrom || undefined,
              studyDateTo: studyDateTo || undefined,
              tag: cohortTag || undefined,
            }).catch(() => undefined);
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
      maintDialogRef.current,
      imageSearchDialogRef.current,
      bulkTagDialogRef.current,
      auditDialogRef.current,
      webhooksDialogRef.current,
      routeDialogRef.current,
      sqlDialogRef.current,
      shortcutsDialogRef.current,
      niftiDialogRef.current,
      worklistDialogRef.current,
      deidDialogRef.current,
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

  const executeSqlQuery = useCallback(async (querySql: string, maxRowsRaw: string) => {
    setSqlBusy(true);
    setSqlError(null);
    try {
      const parsedMax = Number.parseInt(maxRowsRaw, 10);
      const maxRows = Number.isFinite(parsedMax) && parsedMax >= 1 ? parsedMax : 500;
      const res = await runLakehouseSql({ sql: querySql, max_rows: maxRows });
      setSqlResult(res);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        handleApiError(err, 'SQL query denied');
      }
      setSqlError(err instanceof Error ? err.message : 'SQL query failed');
    } finally {
      setSqlBusy(false);
    }
  }, [handleApiError]);

  const openSqlDialog = useCallback(() => {
    setSqlError(null);
    sqlDialogRef.current?.showModal();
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
        const dialog = sqlDialogRef.current;
        if (!dialog || dialog.open) return;
        evt.preventDefault();
        openSqlDialog();
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [authRequired, openSqlDialog]);

  const currentFacetFilters = (): SearchFacetFilters => ({
    bodyPart,
    studyDateFrom,
    studyDateTo,
    tag: cohortTag,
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
    if (!query.trim() && !bodyPart.trim() && !studyDateFrom.trim() && !studyDateTo.trim()) return;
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

  const openMaintenanceDialog = () => {
    if (!reembedStudyUid && studies.length > 0) {
      setReembedStudyUid(studies[0].study_instance_uid);
    }
    const dialog = maintDialogRef.current;
    if (dialog && !dialog.open) {
      dialog.showModal();
    }
    void fetchJobs(20)
      .then((res) => {
        for (const j of res.jobs) {
          if (j.status === 'succeeded' || j.status === 'failed' || j.status === 'cancelled') {
            seenTerminalJobIdsRef.current.add(j.id);
          }
        }
        setJobs(res.jobs);
        setActiveJobCount(res.active_count);
      })
      .catch(() => {
        // Optional background job history may not be present in minimal mocks
      });
  };

  useEffect(() => {
    if (activeJobCount === 0 || authRequired) return;
    let cancelled = false;
    const timer = window.setInterval(() => {
      void fetchJobs(20)
        .then(async (res) => {
          if (cancelled) return;
          setJobs(res.jobs);
          setActiveJobCount(res.active_count);
          for (const job of res.jobs) {
            const isTerminal =
              job.status === 'succeeded' ||
              job.status === 'failed' ||
              job.status === 'cancelled';
            if (!isTerminal || seenTerminalJobIdsRef.current.has(job.id)) continue;
            seenTerminalJobIdsRef.current.add(job.id);
            if (job.status === 'succeeded') {
              await refreshData(query, modality, searchMode, {
                bodyPart,
                studyDateFrom,
                studyDateTo,
              });
              setStatusMessage(`Background ${job.kind} job ${job.id} completed.`);
            } else if (job.status === 'failed') {
              setStatusMessage(
                `Background ${job.kind} job ${job.id} failed: ${job.error ?? 'unknown error'}`,
              );
            } else if (job.status === 'cancelled') {
              setStatusMessage(`Background ${job.kind} job ${job.id} cancelled.`);
            }
          }
        })
        .catch(() => {
          // Transient poll failures will retry next tick
        });
    }, 400);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [activeJobCount, authRequired, bodyPart, modality, query, refreshData, searchMode, studyDateFrom, studyDateTo]);

  const handleStartAsyncReembed = async () => {
    setBusy(true);
    try {
      const parsedBatch = Number.parseInt(reembedBatchSize.trim(), 10);
      const batchSize =
        Number.isFinite(parsedBatch) && parsedBatch >= 1 ? Math.min(256, parsedBatch) : 32;
      const targetStudy = reembedScope === 'study' ? reembedStudyUid.trim() || null : null;
      const job = await startReembedJob({
        ...(targetStudy ? { study_uid: targetStudy } : {}),
        batch_size: batchSize,
        only_stale: reembedOnlyStale,
      });
      setJobs((prev) => [job, ...prev.filter((existing) => existing.id !== job.id)]);
      if (job.status === 'queued' || job.status === 'running') {
        setActiveJobCount((prev) => Math.max(prev, 1));
      }
      setStatusMessage(`Started background re-embedding job ${job.id}.`);
    } catch (err) {
      handleApiError(err, 'Async re-embedding failed');
    } finally {
      setBusy(false);
    }
  };

  const handleStartAsyncCompact = async () => {
    setBusy(true);
    try {
      const parsedRetain = Number.parseInt(compactRetainVersions.trim(), 10);
      const retainVersions =
        Number.isFinite(parsedRetain) && parsedRetain >= 1 ? parsedRetain : 1;
      const job = await startCompactJob({
        retain_versions: retainVersions,
        delete_unverified: compactDeleteUnverified,
      });
      setJobs((prev) => [job, ...prev.filter((existing) => existing.id !== job.id)]);
      if (job.status === 'queued' || job.status === 'running') {
        setActiveJobCount((prev) => Math.max(prev, 1));
      }
      setStatusMessage(`Started background compaction job ${job.id}.`);
    } catch (err) {
      handleApiError(err, 'Async compaction failed');
    } finally {
      setBusy(false);
    }
  };

  const handleCancelJob = async (jobId: string) => {
    try {
      const updated = await cancelJob(jobId);
      setJobs((prev) => prev.map((j) => (j.id === updated.id ? updated : j)));
      if (updated.status === 'cancelled') {
        seenTerminalJobIdsRef.current.add(updated.id);
        setStatusMessage(`Cancelled job ${updated.id}.`);
      } else {
        setStatusMessage(`Cancellation requested for job ${updated.id}.`);
      }
    } catch (err) {
      handleApiError(err, 'Cancel job failed');
    }
  };

  const handleMaintDialogClose = () => {
    const dialog = maintDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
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
      await refreshData(query, modality, searchMode, currentFacetFilters());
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

  const refreshAuditLog = async () => {
    setAuditLoading(true);
    setAuditError(null);
    try {
      const report = await fetchAuditLog(100);
      setAuditReport(report);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        auditDialogRef.current?.close();
        handleApiError(err, 'Audit inspection requires admin authentication');
      } else {
        setAuditError(err instanceof Error ? err.message : 'Failed loading audit log');
      }
    } finally {
      setAuditLoading(false);
    }
  };

  const openAuditDialog = async () => {
    setAuditError(null);
    auditDialogRef.current?.showModal();
    await refreshAuditLog();
  };

  const handleAuditDialogClose = () => {
    const dialog = auditDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const filteredAuditEntries = useMemo(() => {
    const raw = auditReport?.entries ?? [];
    const q = auditFilterQuery.trim().toLowerCase();
    return raw
      .filter((entry) => {
        if (auditFilterOutcome !== 'ALL' && entry.outcome.toLowerCase() !== auditFilterOutcome) {
          return false;
        }
        if (auditFilterRole !== 'ALL' && (entry.actor_role ?? '').toLowerCase() !== auditFilterRole) {
          return false;
        }
        if (!q) return true;
        const haystack = [
          String(entry.seq),
          entry.event,
          entry.outcome,
          entry.actor_role ?? '',
          entry.actor_fingerprint ?? '',
          JSON.stringify(entry.details ?? {}),
        ]
          .join(' ')
          .toLowerCase();
        return haystack.includes(q);
      })
      .slice()
      .reverse();
  }, [auditReport, auditFilterQuery, auditFilterOutcome, auditFilterRole]);

  const handleExportAuditCsv = () => {
    if (filteredAuditEntries.length === 0) return;
    const csv = buildAuditLogCsv(filteredAuditEntries);
    const blob = new Blob([csv], { type: 'text/csv;charset=utf-8' });
    triggerBlobDownload(blob, 'tomo-audit-log.csv');
  };

  const openDeidDialog = () => {
    setDeidError(null);
    setDeidSourceMode(selectedSeries ? 'series' : 'json');
    deidDialogRef.current?.showModal();
  };

  const handleDeidDialogClose = () => {
    const dialog = deidDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleRunDeidPreview = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    setDeidBusy(true);
    setDeidError(null);
    try {
      let dicomJson: Record<string, unknown> | undefined;
      if (deidSourceMode === 'json' || !selectedSeries) {
        try {
          const parsed = JSON.parse(deidCustomJsonInput) as unknown;
          if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
            throw new Error('Custom DICOM JSON must be a JSON object.');
          }
          dicomJson = parsed as Record<string, unknown>;
        } catch (err) {
          setDeidError(err instanceof Error ? err.message : 'Invalid DICOM JSON input');
          setDeidBusy(false);
          return;
        }
      }

      const report = await previewDeidPolicy({
        ...(deidSourceMode === 'series' && selectedSeries
          ? {
              study_uid: selectedSeries.study_instance_uid,
              series_uid: selectedSeries.series_instance_uid,
            }
          : { dicom_json: dicomJson }),
        profile: deidProfile,
        date_strategy: deidDateStrategy,
        ...(deidSaltInput.trim() ? { salt: deidSaltInput.trim() } : {}),
        keep_study_date_year: deidKeepStudyYear,
        keep_tags: parseTagListInput(deidKeepTagsInput),
        remove_tags: parseTagListInput(deidRemoveTagsInput),
        retain_safe_private_creators: parseTagListInput(deidSafeCreatorsInput),
      });
      setDeidReport(report);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        deidDialogRef.current?.close();
        handleApiError(err, 'De-ID preview requires admin authentication');
      } else {
        setDeidError(err instanceof Error ? err.message : 'Failed running De-ID preview');
      }
    } finally {
      setDeidBusy(false);
    }
  };

  const refreshWebhooks = async () => {
    setWebhooksLoading(true);
    setWebhooksError(null);
    try {
      const data = await fetchWebhooks();
      setWebhooksData(data);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        webhooksDialogRef.current?.close();
        handleApiError(err, 'Webhook management requires admin authentication');
      } else {
        setWebhooksError(err instanceof Error ? err.message : 'Failed loading webhooks');
      }
    } finally {
      setWebhooksLoading(false);
    }
  };

  const openWebhooksDialog = async () => {
    setWebhooksError(null);
    webhooksDialogRef.current?.showModal();
    await refreshWebhooks();
  };

  const handleWebhooksDialogClose = () => {
    const dialog = webhooksDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const toggleWebhookEvent = (ev: string) => {
    setWebhookSelectedEvents((prev) =>
      prev.includes(ev) ? prev.filter((item) => item !== ev) : [...prev, ev],
    );
  };

  const handleAddWebhook = async (e: FormEvent) => {
    e.preventDefault();
    setWebhookBusy(true);
    setWebhooksError(null);
    try {
      const created = await createWebhookTarget({
        url: webhookUrlInput.trim(),
        secret: webhookSecretInput.trim() || undefined,
        events: webhookSelectedEvents,
      });
      setWebhookUrlInput('');
      setWebhookSecretInput('');
      setStatusMessage(`Registered webhook ${created.id} (${created.url}).`);
      await refreshWebhooks();
      const s = await fetchStats();
      setStats(s);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        webhooksDialogRef.current?.close();
        handleApiError(err, 'Webhook registration requires admin authentication');
      } else {
        setWebhooksError(err instanceof Error ? err.message : 'Failed registering webhook');
      }
    } finally {
      setWebhookBusy(false);
    }
  };

  const handleTestWebhook = async (id: string) => {
    setWebhookBusy(true);
    setWebhooksError(null);
    try {
      const rec = await testWebhookTarget(id);
      setStatusMessage(
        rec.ok
          ? `Webhook ${id} test succeeded (HTTP ${rec.status_code ?? 200}, ${rec.attempts} attempt(s)).`
          : `Webhook ${id} test failed (${rec.error ?? `HTTP ${rec.status_code ?? 'error'}`}).`,
      );
      await refreshWebhooks();
    } catch (err) {
      setWebhooksError(err instanceof Error ? err.message : 'Failed testing webhook');
    } finally {
      setWebhookBusy(false);
    }
  };

  const handleDeleteWebhook = async (id: string) => {
    setWebhookBusy(true);
    setWebhooksError(null);
    try {
      await deleteWebhookTarget(id);
      setStatusMessage(`Removed webhook ${id}.`);
      await refreshWebhooks();
      const s = await fetchStats();
      setStats(s);
    } catch (err) {
      setWebhooksError(err instanceof Error ? err.message : 'Failed removing webhook');
    } finally {
      setWebhookBusy(false);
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

  const refreshWorklist = useCallback(async (nextState: UpsState | 'ALL' = worklistFilterState) => {
    setWorklistLoading(true);
    setWorklistError(null);
    try {
      const data = await fetchWorkitems(nextState);
      setWorklistData(data);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        worklistDialogRef.current?.close();
        handleApiError(err, 'Worklist requires authentication');
      } else {
        setWorklistError(err instanceof Error ? err.message : 'Failed loading worklist');
      }
    } finally {
      setWorklistLoading(false);
    }
  }, [handleApiError, worklistFilterState]);

  const openWorklistDialog = async () => {
    setWorklistError(null);
    worklistDialogRef.current?.showModal();
    await refreshWorklist(worklistFilterState);
  };

  const handleWorklistDialogClose = () => {
    const dialog = worklistDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleCreateWorkitem = async (e: FormEvent) => {
    e.preventDefault();
    const studyUid = selectedSeries?.study_instance_uid ?? studies[0]?.study_instance_uid;
    if (!studyUid) {
      setWorklistError('Select or ingest a study first.');
      return;
    }
    setWorklistBusy(true);
    setWorklistError(null);
    try {
      await createWorkitem({
        study_instance_uid: studyUid,
        series_instance_uid: selectedSeries?.series_instance_uid,
        priority: workitemPriority,
        procedure_step_label: workitemStepLabel.trim() || 'Clinical & AI Review',
        worklist_label: workitemLabelInput.trim() || 'AI_TRIAGE',
        patient_id: selectedSeries?.patient_id,
        patient_name: selectedSeries?.patient_name,
        modality: selectedSeries?.modality,
      });
      await Promise.all([
        refreshWorklist(worklistFilterState),
        fetchStats().then(setStats).catch(() => undefined),
      ]);
      setStatusMessage('Created UPS-RS worklist item.');
    } catch (err) {
      setWorklistError(err instanceof Error ? err.message : 'Failed creating workitem');
    } finally {
      setWorklistBusy(false);
    }
  };

  const handleWorkitemTransition = async (item: UpsWorkitem, nextState: UpsState) => {
    setWorklistBusy(true);
    setWorklistError(null);
    try {
      await transitionWorkitemState(item.workitem_uid, {
        state: nextState,
        transaction_uid: item.transaction_uid ?? undefined,
        output_summary:
          nextState === 'COMPLETED' ? 'Reviewed in Tomo Workstation' : undefined,
      });
      await Promise.all([
        refreshWorklist(worklistFilterState),
        fetchStats().then(setStats).catch(() => undefined),
      ]);
    } catch (err) {
      setWorklistError(err instanceof Error ? err.message : 'Workitem transition failed');
    } finally {
      setWorklistBusy(false);
    }
  };

  const handleCancelWorkitem = async (item: UpsWorkitem) => {
    setWorklistBusy(true);
    setWorklistError(null);
    try {
      await cancelWorkitem(item.workitem_uid, 'Canceled in Tomo Workstation');
      await Promise.all([
        refreshWorklist(worklistFilterState),
        fetchStats().then(setStats).catch(() => undefined),
      ]);
    } catch (err) {
      setWorklistError(err instanceof Error ? err.message : 'Workitem cancel failed');
    } finally {
      setWorklistBusy(false);
    }
  };

  const handleDeleteWorkitem = async (item: UpsWorkitem) => {
    setWorklistBusy(true);
    setWorklistError(null);
    try {
      await deleteWorkitem(item.workitem_uid);
      await Promise.all([
        refreshWorklist(worklistFilterState),
        fetchStats().then(setStats).catch(() => undefined),
      ]);
    } catch (err) {
      setWorklistError(err instanceof Error ? err.message : 'Workitem delete failed');
    } finally {
      setWorklistBusy(false);
    }
  };

  const handleOpenWorkitemStudy = (item: UpsWorkitem) => {
    const study = studies.find((st) => st.study_instance_uid === item.study_instance_uid);
    if (study) {
      const targetSeries =
        study.series.find((s) => s.series_instance_uid === item.series_instance_uid) ??
        study.series.find((s) => s.frame_count > 0 && s.modality !== 'SEG') ??
        study.series[0];
      if (targetSeries) {
        setSelectedSeries(targetSeries);
        worklistDialogRef.current?.close();
        setStatusMessage(`Opened workitem study ${study.patient_name}.`);
      }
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

  const handleReembedSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    setBusy(true);
    try {
      const parsedBatch = Number.parseInt(reembedBatchSize.trim(), 10);
      const batchSize =
        Number.isFinite(parsedBatch) && parsedBatch >= 1 ? Math.min(256, parsedBatch) : 32;
      const targetStudy = reembedScope === 'study' ? reembedStudyUid.trim() || null : null;
      const report = await reembedDatasets({
        ...(targetStudy ? { study_uid: targetStudy } : {}),
        batch_size: batchSize,
        only_stale: reembedOnlyStale,
      });
      await refreshData(query, modality, searchMode, currentFacetFilters());
      maintDialogRef.current?.close();
      const skippedS = report.series_skipped ?? 0;
      const skippedF = report.frames_skipped ?? 0;
      const skipNote =
        skippedS > 0 || skippedF > 0 ? ` (${skippedS} series, ${skippedF} frames skipped)` : '';
      setStatusMessage(
        `Re-embedded ${report.series_reembedded} series (${report.frames_reembedded} frames) with ${report.embedder} in ${report.duration_ms} ms.${skipNote}`,
      );
    } catch (err) {
      handleApiError(err, 'Re-embedding failed');
    } finally {
      setBusy(false);
    }
  };

  const handleCompactSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    setBusy(true);
    try {
      const parsedRetain = Number.parseInt(compactRetainVersions.trim(), 10);
      const retainVersions =
        Number.isFinite(parsedRetain) && parsedRetain >= 1 ? parsedRetain : 1;
      const report = await compactDatasets({
        retain_versions: retainVersions,
        delete_unverified: compactDeleteUnverified,
      });
      await refreshData(query, modality, searchMode, currentFacetFilters());
      maintDialogRef.current?.close();
      const totalReclaimed = report.series.bytes_removed + report.frames.bytes_removed;
      setStatusMessage(
        `Compacted Lance datasets (series v${report.series.version}, frames v${report.frames.version}, ${totalReclaimed} bytes reclaimed).`,
      );
    } catch (err) {
      handleApiError(err, 'Compaction failed');
    } finally {
      setBusy(false);
    }
  };

  const handleRetentionDryRun = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!retentionCutoffDate.trim()) {
      setStatusMessage('Select a retention cutoff date.');
      return;
    }
    setRetentionBusy(true);
    try {
      const report = await runRetentionPolicy({
        older_than_date: retentionCutoffDate.trim(),
        exclude_tags: parseTagListInput(retentionExcludeTags),
        dry_run: true,
        compact_after: retentionCompactAfter,
      });
      setRetentionPreview(report);
      setStatusMessage(
        `Retention dry-run (${report.cutoff_date}): ${report.matched_studies} study candidate(s), ${report.protected_by_tags} protected by tags.`,
      );
    } catch (err) {
      handleApiError(err, 'Retention preview failed');
    } finally {
      setRetentionBusy(false);
    }
  };

  const handleRetentionApply = async () => {
    if (!retentionCutoffDate.trim()) return;
    setRetentionBusy(true);
    try {
      const report = await runRetentionPolicy({
        older_than_date: retentionCutoffDate.trim(),
        exclude_tags: parseTagListInput(retentionExcludeTags),
        dry_run: false,
        compact_after: retentionCompactAfter,
      });
      setRetentionPreview(null);
      await refreshData(query, modality, searchMode, currentFacetFilters());
      maintDialogRef.current?.close();
      setStatusMessage(
        `Retention applied (${report.cutoff_date}): deleted ${report.deleted_studies} studies (${report.deleted_frames} frames)${report.compacted ? ' and compacted storage' : ''}.`,
      );
    } catch (err) {
      handleApiError(err, 'Retention apply failed');
    } finally {
      setRetentionBusy(false);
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
  const scoreBadgePrefix =
    searchMode === 'bm25' ? 'BM25' : searchMode === 'vector' ? 'Vec' : 'RRF';
  const staleSeriesCount = stats?.embedding_provenance?.stale_series_count ?? 0;
  const staleFramesCount = stats?.embedding_provenance?.stale_frames_count ?? 0;
  const totalStaleVectors = staleSeriesCount + staleFramesCount;
  const provenanceSeriesSummary = Object.entries(stats?.embedding_provenance?.series_by_model ?? {})
    .map(([model, count]) => `${model}: ${count}`)
    .join(', ');

  return (
    <div className="app-shell">
      <header className="topbar">
        <div className="brand-block">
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
              <span className="pill">DIMSE :{stats.dimse_port}</span>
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
            onClick={openSqlDialog}
          >
            SQL Explorer
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired}
            title="DICOMweb UPS-RS AI & Clinical Worklist"
            onClick={() => void openWorklistDialog()}
          >
            Worklist{stats?.ups_open_workitems ? ` (${stats.ups_open_workitems})` : ''}
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={openMaintenanceDialog}
          >
            Maintenance
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={() => void openAuditDialog()}
          >
            Audit Log
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={openDeidDialog}
          >
            De-ID Preview
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={() => void openWebhooksDialog()}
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
                <summary className="facet-summary">Date &amp; Body Part Filters</summary>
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
                  <button type="submit" className="btn btn-primary" disabled={busy}>
                    Apply Filters
                  </button>
                </div>
              </details>
              {(query || bodyPart || studyDateFrom || studyDateTo || cohortTag) && (
                <button
                  type="button"
                  className="btn"
                  onClick={() => {
                    setQuery('');
                    setBodyPart('');
                    setStudyDateFrom('');
                    setStudyDateTo('');
                    setCohortTag('');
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
            {studies.map((study) => (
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
            ))}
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
            deidentifyEnabled={Boolean(stats?.deidentify_enabled)}
            canAnnotate={canAnnotate}
            onCatalogUpdated={() =>
              refreshData(query, modality, searchMode, currentFacetFilters())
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
        ref={maintDialogRef}
        className="upload-dialog maintenance-dialog"
        aria-labelledby="maint-dialog-title"
        onClose={handleMaintDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="maint-dialog-title">Lance Maintenance &amp; Embeddings</h2>

        <dl className="maint-stats-grid" aria-label="Lance Maintenance Summary">
          <div className="maint-stat-cell">
            <dt>Active Embedder</dt>
            <dd>{stats?.embedder ?? 'local-multimodal-768'}</dd>
          </div>
          <div className="maint-stat-cell">
            <dt>Series Dataset</dt>
            <dd>
              v{stats?.series_dataset.version ?? 0} · {stats?.series_dataset.row_count ?? 0} rows
            </dd>
          </div>
          <div className="maint-stat-cell">
            <dt>Frames Dataset</dt>
            <dd>
              v{stats?.frames_dataset.version ?? 0} · {stats?.frames_dataset.row_count ?? 0} rows
            </dd>
          </div>
          <div className="maint-stat-cell">
            <dt>Vector Provenance</dt>
            <dd>
              {totalStaleVectors === 0
                ? 'All fresh'
                : `${staleSeriesCount} stale series · ${staleFramesCount} stale frames`}
              {provenanceSeriesSummary ? ` (${provenanceSeriesSummary})` : ''}
            </dd>
          </div>
        </dl>

        <form
          className="dialog-form maint-section"
          action="/api/maintenance/reembed"
          method="POST"
          aria-labelledby="maint-reembed-heading"
          onSubmit={(e) => void handleReembedSubmit(e)}
        >
          <h3 id="maint-reembed-heading" className="maint-section-title">
            In-Place Re-Embedding (Zero Blob Rewrite)
          </h3>

          <fieldset className="radio-fieldset">
            <legend>Re-embed scope</legend>
            <div className="radio-row">
              <span className="radio-option">
                <input
                  id="reembed-scope-all"
                  name="reembed_scope"
                  type="radio"
                  value="all"
                  className="radio-input"
                  checked={reembedScope === 'all'}
                  autoFocus
                  onChange={() => setReembedScope('all')}
                />
                <label htmlFor="reembed-scope-all">All studies</label>
              </span>
              <span className="radio-option">
                <input
                  id="reembed-scope-study"
                  name="reembed_scope"
                  type="radio"
                  value="study"
                  className="radio-input"
                  checked={reembedScope === 'study'}
                  onChange={() => {
                    setReembedScope('study');
                    if (!reembedStudyUid && studies.length > 0) {
                      setReembedStudyUid(studies[0].study_instance_uid);
                    }
                  }}
                />
                <label htmlFor="reembed-scope-study">Single study</label>
              </span>
            </div>
          </fieldset>

          {reembedScope === 'study' && (
            <div className="field-group">
              <label htmlFor="maint-study-select">Target study</label>
              <select
                id="maint-study-select"
                name="study_uid"
                className="text-input"
                value={reembedStudyUid}
                onChange={(e) => setReembedStudyUid(e.target.value)}
              >
                {studies.map((st) => (
                  <option key={st.study_instance_uid} value={st.study_instance_uid}>
                    {st.patient_name} — {st.study_description || st.study_instance_uid}
                  </option>
                ))}
              </select>
            </div>
          )}

          <div className="field-group">
            <label htmlFor="maint-batch-size">Frame batch size (1–256)</label>
            <input
              id="maint-batch-size"
              name="batch_size"
              type="text"
              inputMode="numeric"
              pattern="[0-9]*"
              className="text-input"
              value={reembedBatchSize}
              onChange={(e) => setReembedBatchSize(e.target.value)}
            />
          </div>

          <div className="checkbox-row">
            <input
              id="maint-only-stale"
              name="only_stale"
              type="checkbox"
              className="deid-checkbox"
              checked={reembedOnlyStale}
              onChange={(e) => setReembedOnlyStale(e.target.checked)}
            />
            <label htmlFor="maint-only-stale">
              Only re-embed stale vectors (skip rows matching active embedder)
            </label>
          </div>

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => void handleStartAsyncReembed()}
            >
              Run in Background
            </button>
            <button type="submit" className="btn btn-primary" disabled={busy}>
              Re-embed Vectors
            </button>
          </div>
        </form>

        <form
          className="dialog-form maint-section"
          action="/api/maintenance/compact"
          method="POST"
          aria-labelledby="maint-compact-heading"
          onSubmit={(e) => void handleCompactSubmit(e)}
        >
          <h3 id="maint-compact-heading" className="maint-section-title">
            Compaction &amp; Version Cleanup
          </h3>

          <div className="field-group">
            <label htmlFor="maint-retain-versions">Retain latest versions</label>
            <input
              id="maint-retain-versions"
              name="retain_versions"
              type="text"
              inputMode="numeric"
              pattern="[0-9]*"
              className="text-input"
              value={compactRetainVersions}
              onChange={(e) => setCompactRetainVersions(e.target.value)}
            />
          </div>

          <div className="checkbox-row">
            <input
              id="maint-delete-unverified"
              name="delete_unverified"
              type="checkbox"
              className="deid-checkbox"
              checked={compactDeleteUnverified}
              onChange={(e) => setCompactDeleteUnverified(e.target.checked)}
            />
            <label htmlFor="maint-delete-unverified">
              Prune unverified superseded blobs immediately
            </label>
          </div>

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => maintDialogRef.current?.close()}
            >
              Close
            </button>
            <button
              type="button"
              className="btn"
              disabled={busy}
              onClick={() => void handleStartAsyncCompact()}
            >
              Compact in Background
            </button>
            <button type="submit" className="btn" disabled={busy}>
              Compact Storage
            </button>
          </div>
        </form>

        <form
          className="dialog-form maint-section"
          action="/api/maintenance/retention"
          method="POST"
          aria-labelledby="maint-retention-heading"
          onSubmit={(e) => void handleRetentionDryRun(e)}
        >
          <h3 id="maint-retention-heading" className="maint-section-title">
            Study Retention Policy
          </h3>

          <div className="field-group">
            <label htmlFor="maint-retention-date">Delete studies older than date</label>
            <input
              id="maint-retention-date"
              name="older_than_date"
              type="date"
              className="text-input"
              value={retentionCutoffDate}
              onChange={(e) => {
                setRetentionCutoffDate(e.target.value);
                setRetentionPreview(null);
              }}
            />
          </div>

          <div className="field-group">
            <label htmlFor="maint-retention-exclude-tags">
              Protect studies with cohort tags (comma-separated)
            </label>
            <input
              id="maint-retention-exclude-tags"
              name="exclude_tags"
              type="text"
              className="text-input"
              placeholder="e.g. validated,baseline"
              value={retentionExcludeTags}
              onChange={(e) => {
                setRetentionExcludeTags(e.target.value);
                setRetentionPreview(null);
              }}
            />
          </div>

          <div className="checkbox-row">
            <input
              id="maint-retention-compact"
              name="compact_after"
              type="checkbox"
              className="deid-checkbox"
              checked={retentionCompactAfter}
              onChange={(e) => setRetentionCompactAfter(e.target.checked)}
            />
            <label htmlFor="maint-retention-compact">
              Compact Lance storage after retention deletion
            </label>
          </div>

          {retentionPreview && (
            <div className="maint-stat-cell" role="status" aria-live="polite">
              <div>
                <strong>Dry-Run Preview (&lt; {retentionPreview.cutoff_date}):</strong>{' '}
                {retentionPreview.matched_studies} eligible · {retentionPreview.protected_by_tags}{' '}
                protected by tags
              </div>
              {retentionPreview.candidates.length > 0 && (
                <ul className="job-list" aria-label="Retention candidates">
                  {retentionPreview.candidates.map((cand) => (
                    <li key={cand.study_instance_uid} className="study-meta">
                      {cand.patient_id} ({cand.study_date}) · {cand.modalities.join(', ')} ·{' '}
                      {cand.series_count} series / {cand.frame_count} frames
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}

          <div className="dialog-actions">
            <button type="submit" className="btn" disabled={busy || retentionBusy}>
              {retentionBusy ? 'Evaluating...' : 'Preview Retention (Dry Run)'}
            </button>
            <button
              type="button"
              className="btn btn-danger-outline"
              disabled={
                busy ||
                retentionBusy ||
                !retentionPreview ||
                !retentionPreview.dry_run ||
                retentionPreview.matched_studies === 0
              }
              onClick={() => void handleRetentionApply()}
            >
              Apply Retention
            </button>
          </div>
        </form>

        <section className="maint-section" aria-labelledby="maint-jobs-heading">
          <h3 id="maint-jobs-heading" className="maint-section-title">
            Background Jobs
          </h3>
          {jobs.length === 0 ? (
            <p className="study-meta">No background maintenance jobs recorded yet.</p>
          ) : (
            <ul className="job-list" aria-label="Maintenance background jobs">
              {jobs.map((job) => {
                const isActive = job.status === 'queued' || job.status === 'running';
                const showProgress = isActive || job.status === 'succeeded';
                const progressLabel = `${job.progress.phase}${
                  job.progress.total > 0
                    ? ` (${job.progress.completed}/${job.progress.total})`
                    : ''
                }`;
                return (
                  <li key={job.id} className="job-card">
                    <div className="job-header">
                      <span className="job-title">
                        {job.id} · {job.kind}
                      </span>
                      <span className={isActive ? 'pill pill-warn' : 'pill'}>{job.status}</span>
                    </div>
                    <label htmlFor={`job-progress-${job.id}`} className="job-progress-label">
                      {progressLabel}
                    </label>
                    {showProgress && (
                      <progress
                        id={`job-progress-${job.id}`}
                        className="job-progress"
                        max={100}
                        value={job.progress.percent ?? undefined}
                      />
                    )}
                    {isActive && (
                      <div className="dialog-actions">
                        <button
                          type="button"
                          className="btn btn-danger-outline"
                          onClick={() => void handleCancelJob(job.id)}
                        >
                          Cancel
                        </button>
                      </div>
                    )}
                    {job.error && <p className="study-meta">{job.error}</p>}
                  </li>
                );
              })}
            </ul>
          )}
        </section>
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
        ref={auditDialogRef}
        className="upload-dialog audit-dialog"
        aria-labelledby="audit-dialog-title"
        onClose={handleAuditDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="audit-dialog-title">Security Audit Log</h2>
        {auditError && (
          <div role="alert" className="bulk-tag-error">
            {auditError}
          </div>
        )}
        {auditReport && !auditReport.enabled && (
          <p className="study-meta">
            Durable audit sink is disabled. Set <code>AUDIT_LOG_PATH</code> or{' '}
            <code>--audit-log</code> to persist tamper-evident SHA-256 hash-chained records.
          </p>
        )}
        {auditReport && auditReport.enabled && !auditReport.chain_valid && (
          <div role="alert" className="bulk-tag-error">
            Audit Chain Integrity Error: {auditReport.error || 'Hash verification failed'}
          </div>
        )}
        {auditReport && auditReport.enabled && auditReport.chain_valid && (
          <div className="audit-summary-row">
            <span className="pill">
              SHA-256 Chain Verified ({auditReport.total_entries} entries)
            </span>
            <span className="study-meta">
              Showing {filteredAuditEntries.length} of {auditReport.entries.length} loaded rows
            </span>
          </div>
        )}

        <div className="audit-filters" role="search" aria-label="Filter security audit log">
          <input
            type="search"
            className="text-input"
            aria-label="Filter audit events"
            placeholder="Filter by event, actor, seq, or details..."
            value={auditFilterQuery}
            onChange={(e) => setAuditFilterQuery(e.target.value)}
          />
          <select
            aria-label="Filter audit outcome"
            className="select-input"
            value={auditFilterOutcome}
            onChange={(e) => setAuditFilterOutcome(e.target.value)}
          >
            <option value="ALL">All outcomes</option>
            {Array.from(
              new Set([
                'ok',
                'success',
                'denied',
                'error',
                ...(auditReport?.entries ?? []).map((entry) => entry.outcome.toLowerCase()),
              ]),
            ).map((outcomeVal) => (
              <option key={outcomeVal} value={outcomeVal}>
                {outcomeVal}
              </option>
            ))}
          </select>
          <select
            aria-label="Filter audit role"
            className="select-input"
            value={auditFilterRole}
            onChange={(e) => setAuditFilterRole(e.target.value)}
          >
            <option value="ALL">All roles</option>
            {Array.from(
              new Set([
                'admin',
                'annotate',
                'read',
                'anonymous',
                ...(auditReport?.entries ?? [])
                  .map((entry) => (entry.actor_role ?? '').toLowerCase())
                  .filter(Boolean),
              ]),
            ).map((roleVal) => (
              <option key={roleVal} value={roleVal}>
                {roleVal}
              </option>
            ))}
          </select>
        </div>

        <div
          tabIndex={0}
          role="region"
          aria-labelledby="audit-table-caption"
          className="audit-table-wrap scroller"
        >
          <table className="audit-table">
            <caption id="audit-table-caption" className="audit-table-caption">
              Recent security and lifecycle audit events
            </caption>
            <thead>
              <tr>
                <th scope="col">Seq</th>
                <th scope="col">Time (UTC)</th>
                <th scope="col">Event</th>
                <th scope="col">Outcome</th>
                <th scope="col">Role</th>
                <th scope="col">Actor</th>
                <th scope="col">Details</th>
              </tr>
            </thead>
            <tbody>
              {filteredAuditEntries.map((entry) => (
                <tr key={`${entry.seq}-${entry.entry_hash}`}>
                  <th scope="row">#{entry.seq}</th>
                  <td>{new Date(entry.timestamp_unix_ms).toISOString()}</td>
                  <td>{entry.event}</td>
                  <td>{entry.outcome}</td>
                  <td>{entry.actor_role ?? '-'}</td>
                  <td>{entry.actor_fingerprint ?? '-'}</td>
                  <td className="audit-details-cell">
                    <code>{JSON.stringify(entry.details)}</code>
                  </td>
                </tr>
              ))}
              {filteredAuditEntries.length === 0 && (
                <tr>
                  <td colSpan={7}>
                    {auditLoading
                      ? 'Loading audit log...'
                      : auditReport && auditReport.entries.length > 0
                        ? 'No audit entries match the active filters.'
                        : 'No durable audit entries recorded yet.'}
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>

        <div className="dialog-actions">
          <button
            type="button"
            className="btn"
            disabled={filteredAuditEntries.length === 0}
            onClick={handleExportAuditCsv}
          >
            Export CSV
          </button>
          <button
            type="button"
            className="btn"
            disabled={auditLoading}
            onClick={() => void refreshAuditLog()}
          >
            {auditLoading ? 'Refreshing...' : 'Refresh'}
          </button>
          <button
            type="button"
            className="btn btn-primary"
            autoFocus
            onClick={() => auditDialogRef.current?.close()}
          >
            Close
          </button>
        </div>
      </dialog>

      <dialog
        ref={webhooksDialogRef}
        className="upload-dialog audit-dialog webhooks-dialog"
        aria-labelledby="webhooks-dialog-title"
        onClose={handleWebhooksDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="webhooks-dialog-title">Event-Driven AI Pipeline Webhooks</h2>
        <p className="study-meta">
          Register HTTP/HTTPS endpoints to receive signed <code>X-Tomo-Signature-256</code> HMAC-SHA256
          JSON events when studies, SRs, deletions, or retention runs complete.
        </p>

        {webhooksError && (
          <div role="alert" className="bulk-tag-error">
            {webhooksError}
          </div>
        )}

        <form className="webhooks-form" onSubmit={(e) => void handleAddWebhook(e)}>
          <div className="webhooks-input-row">
            <div className="webhooks-field">
              <label htmlFor="webhook-url-input" className="search-label">
                Endpoint URL (http:// or https://)
              </label>
              <input
                id="webhook-url-input"
                type="url"
                className="text-input"
                required
                placeholder="https://ai-worker.example.org/hooks/tomo"
                value={webhookUrlInput}
                onChange={(e) => setWebhookUrlInput(e.target.value)}
              />
            </div>
            <div className="webhooks-field">
              <label htmlFor="webhook-secret-input" className="search-label">
                HMAC-SHA256 Secret (optional)
              </label>
              <input
                id="webhook-secret-input"
                type="password"
                className="text-input"
                autoComplete="off"
                placeholder="Shared signing secret"
                value={webhookSecretInput}
                onChange={(e) => setWebhookSecretInput(e.target.value)}
              />
            </div>
          </div>

          <fieldset className="webhooks-events-fieldset">
            <legend className="search-label">Subscribed Events</legend>
            <div className="webhooks-events-grid">
              {(
                webhooksData?.supported_events ?? [
                  'study.ingested',
                  'sr.created',
                  'study.deleted',
                  'series.deleted',
                  'retention.completed',
                  'webhook.test',
                ]
              ).map((ev) => (
                <label key={ev} className="webhook-event-chip">
                  <input
                    type="checkbox"
                    checked={webhookSelectedEvents.includes(ev)}
                    onChange={() => toggleWebhookEvent(ev)}
                  />
                  <span>{ev}</span>
                </label>
              ))}
            </div>
          </fieldset>

          <div className="webhooks-form-actions">
            <button
              type="submit"
              className="btn btn-primary"
              disabled={webhookBusy || !webhookUrlInput.trim()}
            >
              {webhookBusy ? 'Saving...' : 'Register Webhook'}
            </button>
          </div>
        </form>

        <div
          tabIndex={0}
          role="region"
          aria-labelledby="webhooks-targets-caption"
          className="audit-table-wrap scroller"
        >
          <table className="audit-table webhooks-targets-table">
            <caption id="webhooks-targets-caption" className="audit-table-caption">
              Registered webhook targets
            </caption>
            <thead>
              <tr>
                <th scope="col">ID</th>
                <th scope="col">URL</th>
                <th scope="col">Signing</th>
                <th scope="col">Events</th>
                <th scope="col">Actions</th>
              </tr>
            </thead>
            <tbody>
              {(webhooksData?.targets ?? []).map((target) => (
                <tr key={target.id}>
                  <th scope="row">{target.id}</th>
                  <td className="audit-details-cell">
                    <code>{target.url}</code>
                  </td>
                  <td>{target.has_secret ? 'HMAC-SHA256' : 'Unsigned'}</td>
                  <td>{target.events.join(', ')}</td>
                  <td>
                    <div className="webhook-row-actions">
                      <button
                        type="button"
                        className="btn"
                        disabled={webhookBusy}
                        onClick={() => void handleTestWebhook(target.id)}
                      >
                        Test
                      </button>
                      <button
                        type="button"
                        className="btn"
                        disabled={webhookBusy}
                        onClick={() => void handleDeleteWebhook(target.id)}
                      >
                        Remove
                      </button>
                    </div>
                  </td>
                </tr>
              ))}
              {(!webhooksData || webhooksData.targets.length === 0) && (
                <tr>
                  <td colSpan={5}>
                    {webhooksLoading
                      ? 'Loading webhook targets...'
                      : 'No webhook endpoints registered.'}
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>

        <div
          tabIndex={0}
          role="region"
          aria-labelledby="webhooks-deliveries-caption"
          className="audit-table-wrap scroller"
        >
          <table className="audit-table webhooks-deliveries-table">
            <caption id="webhooks-deliveries-caption" className="audit-table-caption">
              Recent delivery attempts
            </caption>
            <thead>
              <tr>
                <th scope="col">Delivery</th>
                <th scope="col">Target</th>
                <th scope="col">Event</th>
                <th scope="col">Outcome</th>
                <th scope="col">Attempts</th>
                <th scope="col">Details</th>
              </tr>
            </thead>
            <tbody>
              {(webhooksData?.deliveries ?? []).map((rec) => (
                <tr key={rec.delivery_id}>
                  <th scope="row">{rec.delivery_id}</th>
                  <td>{rec.target_id}</td>
                  <td>{rec.event}</td>
                  <td>{rec.ok ? `OK (${rec.status_code ?? 200})` : `ERR (${rec.status_code ?? 'net'})`}</td>
                  <td>{rec.attempts}</td>
                  <td className="audit-details-cell">
                    {rec.error ?? new Date(rec.timestamp_unix_secs * 1000).toISOString()}
                  </td>
                </tr>
              ))}
              {(!webhooksData || webhooksData.deliveries.length === 0) && (
                <tr>
                  <td colSpan={6}>No webhook deliveries dispatched yet.</td>
                </tr>
              )}
            </tbody>
          </table>
        </div>

        <div className="dialog-actions">
          <button
            type="button"
            className="btn"
            disabled={webhooksLoading}
            onClick={() => void refreshWebhooks()}
          >
            {webhooksLoading ? 'Refreshing...' : 'Refresh'}
          </button>
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => webhooksDialogRef.current?.close()}
          >
            Close
          </button>
        </div>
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
        ref={sqlDialogRef}
        className="upload-dialog sql-dialog"
        aria-labelledby="sql-dialog-title"
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <form
          className="dialog-form"
          onSubmit={(e) => {
            e.preventDefault();
            void executeSqlQuery(sqlText, sqlMaxRows);
          }}
        >
          <h2 id="sql-dialog-title">Lakehouse SQL Explorer</h2>
          <p className="study-meta">
            Read-only Apache DataFusion SQL across <code>dicom_series</code> and{' '}
            <code>dicom_frames</code> (zero <code>pixel_frame_blob</code> reads unless projected).
          </p>

          <div className="sql-presets-row" role="group" aria-label="SQL query presets">
            {SQL_LAKEHOUSE_PRESETS.map((preset) => (
              <button
                key={preset.id}
                type="button"
                className="btn sql-preset-btn"
                title={preset.description}
                onClick={() => {
                  setSqlText(preset.sql);
                  setSqlError(null);
                }}
              >
                {preset.label}
              </button>
            ))}
          </div>

          <div className="field-group">
            <label htmlFor="sql-query-input">SQL Statement (Ctrl/Cmd + Enter to run)</label>
            <textarea
              id="sql-query-input"
              className="text-input sql-textarea"
              rows={5}
              spellCheck={false}
              value={sqlText}
              onChange={(e) => setSqlText(e.target.value)}
              onKeyDown={(e) => {
                if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
                  e.preventDefault();
                  void executeSqlQuery(sqlText, sqlMaxRows);
                }
              }}
            />
          </div>

          <div className="sql-controls-row">
            <div className="sql-limit-group">
              <label htmlFor="sql-max-rows-select">Max rows</label>
              <select
                id="sql-max-rows-select"
                className="text-input sql-max-rows-select"
                value={sqlMaxRows}
                onChange={(e) => setSqlMaxRows(e.target.value)}
              >
                <option value="100">100</option>
                <option value="500">500</option>
                <option value="1000">1000</option>
              </select>
            </div>
            <div className="sql-action-buttons">
              <button
                type="submit"
                className="btn btn-primary"
                disabled={sqlBusy || !sqlText.trim()}
              >
                {sqlBusy ? 'Running...' : 'Run Query'}
              </button>
              <button
                type="button"
                className="btn"
                disabled={!sqlResult || sqlResult.columns.length === 0}
                onClick={() => {
                  if (!sqlResult) return;
                  const csv = buildSqlCsvContent(sqlResult.columns, sqlResult.rows);
                  triggerBlobDownload(
                    new Blob([csv], { type: 'text/csv;charset=utf-8' }),
                    'tomo-sql-result.csv',
                  );
                }}
              >
                Download CSV
              </button>
              <button
                type="button"
                className="btn"
                disabled={!sqlResult}
                onClick={() => {
                  if (!sqlResult) return;
                  triggerBlobDownload(
                    new Blob([JSON.stringify(sqlResult, null, 2)], {
                      type: 'application/json;charset=utf-8',
                    }),
                    'tomo-sql-result.json',
                  );
                }}
              >
                Download JSON
              </button>
            </div>
          </div>

          {sqlError && (
            <div role="alert" className="bulk-tag-error">
              {sqlError}
            </div>
          )}

          {sqlResult && (
            <>
              <div className="audit-summary-row" aria-live="polite">
                <span className="pill">
                  {sqlResult.row_count} {sqlResult.row_count === 1 ? 'row' : 'rows'} in{' '}
                  {sqlResult.elapsed_ms} ms
                  {sqlResult.truncated ? ' (truncated)' : ''}
                </span>
              </div>

              <div
                tabIndex={0}
                role="region"
                aria-labelledby="sql-results-caption"
                className="sql-table-wrap scroller"
              >
                <table className="sql-table">
                  <caption id="sql-results-caption" className="sr-only">
                    Lakehouse DataFusion SQL query results
                  </caption>
                  <thead>
                    <tr>
                      {sqlResult.columns.map((col) => (
                        <th key={col.name} scope="col" title={col.data_type}>
                          {col.name}
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {sqlResult.rows.length === 0 ? (
                      <tr>
                        <td
                          colSpan={Math.max(1, sqlResult.columns.length)}
                          className="sql-empty-cell"
                        >
                          Query returned 0 rows.
                        </td>
                      </tr>
                    ) : (
                      sqlResult.rows.map((row, rowIdx) => (
                        <tr key={`sql-row-${rowIdx}`}>
                          {row.map((cell, colIdx) => {
                            const colName = sqlResult.columns[colIdx]?.name ?? `col_${colIdx}`;
                            const formatted = formatSqlCellValue(cell);
                            if (colIdx === 0) {
                              return (
                                <th key={`sql-cell-${rowIdx}-${colIdx}`} scope="row">
                                  {formatted}
                                </th>
                              );
                            }
                            return (
                              <td
                                key={`sql-cell-${rowIdx}-${colIdx}`}
                                data-col-label={colName}
                              >
                                {formatted}
                              </td>
                            );
                          })}
                        </tr>
                      ))
                    )}
                  </tbody>
                </table>
              </div>
            </>
          )}

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => sqlDialogRef.current?.close()}
            >
              Close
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
        ref={worklistDialogRef}
        className="modal-dialog sql-dialog"
        aria-labelledby="worklist-dialog-title"
        onClose={handleWorklistDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <div className="dialog-form">
          <h2 id="worklist-dialog-title">DICOMweb UPS-RS AI & Clinical Worklist</h2>
          <p className="dialog-help">
            Manage PS3.18 worklist procedures (SCHEDULED → IN PROGRESS → COMPLETED / CANCELED).
            {worklistData?.auto_enqueue
              ? ` Auto-enqueue is active (${worklistData.auto_label}).`
              : ''}
          </p>

          <div className="tag-action-row" role="group" aria-label="Filter worklist by state">
            {(['ALL', 'SCHEDULED', 'IN PROGRESS', 'COMPLETED', 'CANCELED'] as const).map((st) => (
              <button
                key={st}
                type="button"
                className="btn"
                aria-pressed={worklistFilterState === st}
                disabled={worklistLoading}
                onClick={() => {
                  setWorklistFilterState(st);
                  void refreshWorklist(st);
                }}
              >
                {st}
              </button>
            ))}
          </div>

          {canAnnotate && (
            <form className="search-form" onSubmit={(e) => void handleCreateWorkitem(e)}>
              <div className="facet-grid">
                <div className="field-group">
                  <label htmlFor="workitem-step-label">Procedure Step Label</label>
                  <input
                    id="workitem-step-label"
                    type="text"
                    className="text-input"
                    value={workitemStepLabel}
                    onChange={(e) => setWorkitemStepLabel(e.target.value)}
                  />
                </div>
                <div className="field-group">
                  <label htmlFor="workitem-queue-label">Worklist Label</label>
                  <input
                    id="workitem-queue-label"
                    type="text"
                    className="text-input"
                    value={workitemLabelInput}
                    onChange={(e) => setWorkitemLabelInput(e.target.value)}
                  />
                </div>
                <div className="field-group">
                  <label htmlFor="workitem-priority">Priority</label>
                  <select
                    id="workitem-priority"
                    className="text-input"
                    value={workitemPriority}
                    onChange={(e) => setWorkitemPriority(e.target.value as UpsPriority)}
                  >
                    <option value="HIGH">HIGH</option>
                    <option value="MEDIUM">MEDIUM</option>
                    <option value="LOW">LOW</option>
                  </select>
                </div>
              </div>
              <div className="tag-action-row">
                <button
                  type="submit"
                  className="btn btn-primary"
                  disabled={worklistBusy || (!selectedSeries && studies.length === 0)}
                >
                  {worklistBusy ? 'Working...' : 'Enqueue Selected Study'}
                </button>
              </div>
            </form>
          )}

          {worklistError && (
            <div role="alert" className="bulk-tag-error">
              {worklistError}
            </div>
          )}

          <div
            tabIndex={0}
            role="region"
            aria-labelledby="worklist-table-caption"
            className="sql-table-wrap scroller"
          >
            <table className="sql-table">
              <caption id="worklist-table-caption" className="sr-only">
                DICOMweb UPS-RS worklist tasks
              </caption>
              <thead>
                <tr>
                  <th scope="col">Patient / Study</th>
                  <th scope="col">Step &amp; Queue</th>
                  <th scope="col">Priority</th>
                  <th scope="col">State</th>
                  <th scope="col">Actions</th>
                </tr>
              </thead>
              <tbody>
                {worklistLoading ? (
                  <tr>
                    <td colSpan={5} className="sql-empty-cell">
                      Loading worklist...
                    </td>
                  </tr>
                ) : !worklistData || worklistData.workitems.length === 0 ? (
                  <tr>
                    <td colSpan={5} className="sql-empty-cell">
                      No workitems match the active filter.
                    </td>
                  </tr>
                ) : (
                  worklistData.workitems.map((item) => (
                    <tr key={item.workitem_uid}>
                      <th scope="row">
                        {item.patient_name || item.patient_id || item.study_instance_uid} ({item.modality})
                      </th>
                      <td data-col-label="Step">
                        {item.procedure_step_label} [{item.worklist_label}]
                      </td>
                      <td data-col-label="Priority">{item.priority}</td>
                      <td data-col-label="State">{item.state}</td>
                      <td data-col-label="Actions">
                        <div className="tag-action-row">
                          <button
                            type="button"
                            className="btn series-action-btn"
                            onClick={() => handleOpenWorkitemStudy(item)}
                          >
                            Open
                          </button>
                          {canAnnotate && item.state === 'SCHEDULED' && (
                            <button
                              type="button"
                              className="btn series-action-btn"
                              disabled={worklistBusy}
                              onClick={() => void handleWorkitemTransition(item, 'IN PROGRESS')}
                            >
                              Claim
                            </button>
                          )}
                          {canAnnotate && item.state === 'IN PROGRESS' && (
                            <button
                              type="button"
                              className="btn btn-primary series-action-btn"
                              disabled={worklistBusy}
                              onClick={() => void handleWorkitemTransition(item, 'COMPLETED')}
                            >
                              Complete
                            </button>
                          )}
                          {canAnnotate && (item.state === 'SCHEDULED' || item.state === 'IN PROGRESS') && (
                            <button
                              type="button"
                              className="btn series-action-btn"
                              disabled={worklistBusy}
                              onClick={() => void handleCancelWorkitem(item)}
                            >
                              Cancel
                            </button>
                          )}
                          {canAdmin && (
                            <button
                              type="button"
                              className="btn btn-danger-outline series-action-btn"
                              disabled={worklistBusy}
                              onClick={() => void handleDeleteWorkitem(item)}
                            >
                              Delete
                            </button>
                          )}
                        </div>
                      </td>
                    </tr>
                  ))
                )}
              </tbody>
            </table>
          </div>

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => worklistDialogRef.current?.close()}
            >
              Close
            </button>
          </div>
        </div>
      </dialog>

      <dialog
        ref={deidDialogRef}
        className="upload-dialog audit-dialog"
        aria-labelledby="deid-dialog-title"
        onClose={handleDeidDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="deid-dialog-title">De-Identification Policy Preview</h2>
        <p className="study-meta">
          Simulate DICOM PS3.15 tag removal, date shifting, and deterministic UID remapping without
          mutating stored studies.
        </p>

        <form className="dialog-form" onSubmit={(e) => void handleRunDeidPreview(e)}>
          <div className="webhooks-input-row">
            <div className="field-group">
              <label htmlFor="deid-source-select">Input Source</label>
              <select
                id="deid-source-select"
                className="select-input"
                value={selectedSeries ? deidSourceMode : 'json'}
                onChange={(e) => setDeidSourceMode(e.target.value as 'series' | 'json')}
              >
                {selectedSeries && (
                  <option value="series">
                    Selected Series ({selectedSeries.modality} ·{' '}
                    {selectedSeries.series_description || selectedSeries.series_instance_uid.slice(-10)})
                  </option>
                )}
                <option value="json">Custom PS3.18 DICOM JSON</option>
              </select>
            </div>
            <div className="field-group">
              <label htmlFor="deid-profile-select">PS3.15 Profile</label>
              <select
                id="deid-profile-select"
                className="select-input"
                value={deidProfile}
                onChange={(e) => setDeidProfile(e.target.value as DeidProfile)}
              >
                <option value="basic">basic</option>
                <option value="retain_longitudinal_dates">retain_longitudinal_dates</option>
                <option value="retain_safe_private">retain_safe_private</option>
                <option value="research_custom">research_custom</option>
              </select>
            </div>
            <div className="field-group">
              <label htmlFor="deid-date-strategy">Date Strategy</label>
              <select
                id="deid-date-strategy"
                className="select-input"
                value={deidDateStrategy}
                onChange={(e) => setDeidDateStrategy(e.target.value as DeidDateStrategy)}
              >
                <option value="generalize_year">generalize_year</option>
                <option value="strip">strip</option>
                <option value="shift_longitudinal">shift_longitudinal</option>
                <option value="retain">retain</option>
              </select>
            </div>
          </div>

          <div className="webhooks-input-row">
            <div className="field-group">
              <label htmlFor="deid-salt-input">Salt Override (optional)</label>
              <input
                id="deid-salt-input"
                type="text"
                className="text-input"
                placeholder="Uses server default salt if blank"
                value={deidSaltInput}
                onChange={(e) => setDeidSaltInput(e.target.value)}
              />
            </div>
            <div className="field-group">
              <label htmlFor="deid-keep-tags">Keep Tags (comma-separated hex)</label>
              <input
                id="deid-keep-tags"
                type="text"
                className="text-input"
                placeholder="e.g. 00100040, 00101010"
                value={deidKeepTagsInput}
                onChange={(e) => setDeidKeepTagsInput(e.target.value)}
              />
            </div>
            <div className="field-group">
              <label htmlFor="deid-remove-tags">Extra Remove Tags</label>
              <input
                id="deid-remove-tags"
                type="text"
                className="text-input"
                placeholder="e.g. 0008103E"
                value={deidRemoveTagsInput}
                onChange={(e) => setDeidRemoveTagsInput(e.target.value)}
              />
            </div>
          </div>

          <div className="webhooks-input-row">
            <div className="field-group">
              <label htmlFor="deid-safe-creators">Safe Private Creators</label>
              <input
                id="deid-safe-creators"
                type="text"
                className="text-input"
                placeholder="e.g. SIEMENS CSA, TOMO_RESEARCH"
                value={deidSafeCreatorsInput}
                onChange={(e) => setDeidSafeCreatorsInput(e.target.value)}
              />
            </div>
            <label className="webhook-event-chip">
              <input
                type="checkbox"
                checked={deidKeepStudyYear}
                onChange={(e) => setDeidKeepStudyYear(e.target.checked)}
              />
              Keep StudyDate Year
            </label>
          </div>

          {(deidSourceMode === 'json' || !selectedSeries) && (
            <div className="field-group">
              <label htmlFor="deid-json-textarea">PS3.18 DICOM JSON Payload</label>
              <textarea
                id="deid-json-textarea"
                className="measurement-textarea"
                rows={5}
                value={deidCustomJsonInput}
                onChange={(e) => setDeidCustomJsonInput(e.target.value)}
              />
            </div>
          )}

          {deidError && (
            <div role="alert" className="bulk-tag-error">
              {deidError}
            </div>
          )}

          <div className="dialog-actions">
            <button type="submit" className="btn btn-primary" disabled={deidBusy}>
              {deidBusy ? 'Simulating...' : 'Run Preview'}
            </button>
            <button
              type="button"
              className="btn"
              onClick={() => deidDialogRef.current?.close()}
            >
              Close
            </button>
          </div>
        </form>

        {deidReport && (
          <>
            <div className="audit-summary-row">
              <span className="pill">Total: {deidReport.total_input_tags}</span>
              <span className="pill">Removed: {deidReport.removed_count}</span>
              <span className="pill">Modified: {deidReport.modified_count}</span>
              <span className="pill">Retained: {deidReport.retained_count}</span>
              <span className="study-meta">{deidReport.deidentification_method}</span>
            </div>

            <div
              tabIndex={0}
              role="region"
              aria-labelledby="deid-table-caption"
              className="audit-table-wrap scroller"
            >
              <table className="audit-table deid-diff-table">
                <caption id="deid-table-caption" className="audit-table-caption">
                  De-identification tag simulation results ({deidReport.profile} /{' '}
                  {deidReport.date_strategy})
                </caption>
                <thead>
                  <tr>
                    <th scope="col">Tag</th>
                    <th scope="col">Action</th>
                    <th scope="col">Before</th>
                    <th scope="col">After</th>
                  </tr>
                </thead>
                <tbody>
                  {deidReport.entries.map((row) => (
                    <tr key={`${row.tag}-${row.action}`}>
                      <th scope="row">
                        <code>{row.tag}</code>
                      </th>
                      <td>
                        <span className={`deid-action-badge action-${row.action.toLowerCase()}`}>
                          {row.action}
                        </span>
                      </td>
                      <td className="audit-details-cell">
                        <code>{row.before}</code>
                      </td>
                      <td className="audit-details-cell">
                        <code>{row.after ?? '(removed)'}</code>
                      </td>
                    </tr>
                  ))}
                  {deidReport.entries.length === 0 && (
                    <tr>
                      <td colSpan={4}>No tag diffs produced for input dataset.</td>
                    </tr>
                  )}
                </tbody>
              </table>
            </div>
          </>
        )}
      </dialog>
    </div>
  );
}
export default App;
