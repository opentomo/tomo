import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState, type FormEvent } from 'react';
import {
  apiFetch,
  ApiForbiddenError,
  type ApiRole,
  ApiUnauthorizedError,
  deleteSeries,
  deleteStudy,
  downloadSeriesNifti,
  downloadSeriesZip,
  downloadStudyZip,
  fetchStats,
  getAuthToken,
  type SearchFacetFilters,
  type SearchMode,
  searchStudies,
  seedPhantoms,
  setAuthToken,
  subscribeServerEvents,
  type SeriesSummary,
  type StoreStats,
  type StudySummary,
} from './api/client';
import { INITIAL_CATALOG_STATUS, resolveStatusAfterRefresh } from './statusMessage';
import {
  formatDicomDateIso,
  formatPriorDeltaLabel,
  pickBestPriorForStudy,
} from './cornerstone/priorPairing';
import { isEditableEventTarget } from './cornerstone/workstationShortcuts';
import { AnalyticsModal, type AnalyticsModalHandle } from './components/AnalyticsModal';
import { AuditLogModal, type AuditLogModalHandle } from './components/AuditLogModal';
import { DeidPreviewModal, type DeidPreviewModalHandle } from './components/DeidPreviewModal';
import { triggerBlobDownload } from './components/dialogUtils';
import { GatewayModal, type GatewayModalHandle } from './components/GatewayModal';
import { MaintenanceModal, type MaintenanceModalHandle } from './components/MaintenanceModal';
import { SqlExplorerModal, type SqlExplorerModalHandle } from './components/SqlExplorerModal';
import { WebhooksModal, type WebhooksModalHandle } from './components/WebhooksModal';
import { WorklistModal, type WorklistModalHandle } from './components/WorklistModal';
import { BulkTagModal, type BulkTagModalHandle } from './components/BulkTagModal';
import { ExportCohortModal, type ExportCohortModalHandle } from './components/ExportCohortModal';
import { ImageSearchModal, type ImageSearchModalHandle } from './components/ImageSearchModal';
import { InferenceModal, type InferenceModalHandle } from './components/InferenceModal';
import { NiftiSegImportModal, type NiftiSegImportModalHandle } from './components/NiftiSegImportModal';
import { PrefetchPriorsModal, type PrefetchPriorsModalHandle } from './components/PrefetchPriorsModal';
import { RouteStudyModal, type RouteStudyModalHandle } from './components/RouteStudyModal';
import { SecondaryCaptureModal, type SecondaryCaptureModalHandle } from './components/SecondaryCaptureModal';
import { ShortcutsModal, type ShortcutsModalHandle } from './components/ShortcutsModal';
import { UploadModal, type UploadModalHandle } from './components/UploadModal';

const LazyDicomWorkspace = lazy(() =>
  import('./cornerstone/DicomWorkspace').then((mod) => ({
    default: mod.DicomWorkspace,
  })),
);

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


  const maintModalRef = useRef<MaintenanceModalHandle | null>(null);
  const auditModalRef = useRef<AuditLogModalHandle | null>(null);
  const deidModalRef = useRef<DeidPreviewModalHandle | null>(null);
  const webhooksModalRef = useRef<WebhooksModalHandle | null>(null);
  const sqlModalRef = useRef<SqlExplorerModalHandle | null>(null);
  const analyticsModalRef = useRef<AnalyticsModalHandle | null>(null);
  const worklistModalRef = useRef<WorklistModalHandle | null>(null);
  const gatewayModalRef = useRef<GatewayModalHandle | null>(null);
  const uploadModalRef = useRef<UploadModalHandle | null>(null);
  const exportModalRef = useRef<ExportCohortModalHandle | null>(null);
  const imageSearchModalRef = useRef<ImageSearchModalHandle | null>(null);
  const bulkTagModalRef = useRef<BulkTagModalHandle | null>(null);
  const routeModalRef = useRef<RouteStudyModalHandle | null>(null);
  const prefetchModalRef = useRef<PrefetchPriorsModalHandle | null>(null);
  const shortcutsModalRef = useRef<ShortcutsModalHandle | null>(null);
  const niftiModalRef = useRef<NiftiSegImportModalHandle | null>(null);
  const inferenceModalRef = useRef<InferenceModalHandle | null>(null);
  const scModalRef = useRef<SecondaryCaptureModalHandle | null>(null);

  const [activeJobCount, setActiveJobCount] = useState(0);





  const [sseConnected, setSseConnected] = useState(false);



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
          ev.event === 'kos.created' ||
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


  // Toggle Keyboard Shortcuts (`?`) and SQL Explorer (`Q`) outside editable controls
  useEffect(() => {
    const onKeyDown = (evt: KeyboardEvent) => {
      if (evt.ctrlKey || evt.metaKey || evt.altKey) return;
      if (evt.key === '?') {
        const shortcuts = shortcutsModalRef.current;
        if (!shortcuts) return;
        if (shortcuts.isOpen()) {
          evt.preventDefault();
          shortcuts.close();
          return;
        }
        if (isEditableEventTarget(evt.target)) return;
        evt.preventDefault();
        shortcuts.open();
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

  const selectedStudy =
    studies.find((st) => st.study_instance_uid === selectedSeries?.study_instance_uid) ?? null;
  const allImagingSeries = useMemo(
    () =>
      studies
        .flatMap((st) => st.series)
        .filter((ser) => ser.frame_count > 0 && ser.modality !== 'SEG'),
    [studies],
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
          <button type="button" className="btn" disabled={authRequired} onClick={() => imageSearchModalRef.current?.open()}>
            Visual Search
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired || !canAdmin}
            title={!canAdmin ? 'Requires admin role' : undefined}
            onClick={() => uploadModalRef.current?.open()}
          >
            Upload DICOM
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired}
            onClick={() => void exportModalRef.current?.open()}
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
            onClick={() => void inferenceModalRef.current?.open()}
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
            onClick={() => scModalRef.current?.open()}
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
            onClick={() => shortcutsModalRef.current?.open()}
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
              onClick={() => bulkTagModalRef.current?.open()}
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
                        onClick={() => routeModalRef.current?.open(study)}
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
                        onClick={() => prefetchModalRef.current?.open(study)}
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
                              onClick={() => niftiModalRef.current?.open(study, ser)}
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
          {selectedSeries ? (
            <Suspense
              fallback={
                <section className="empty-stage" aria-label="Loading Viewer">
                  <div>
                    <h2>Loading DICOM Workstation…</h2>
                    <p>Initializing Cornerstone3D viewport and image codecs.</p>
                  </div>
                </section>
              }
            >
              <LazyDicomWorkspace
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
            </Suspense>
          ) : (
            <section className="empty-stage" aria-label="Empty Viewer">
              <div>
                <h2>No DICOM Series Selected</h2>
                <p>
                  Click <strong>Seed 3D Phantoms</strong> or upload Part-10 <code>.dcm</code> files to
                  populate Lance v2.2 datasets and launch the Cornerstone3D viewer.
                </p>
              </div>
            </section>
          )}
        </main>
      </div>


















      <UploadModal
        ref={uploadModalRef}
        stats={stats}
        busy={busy}
        setBusy={setBusy}
        onRefreshData={() => refreshData(query, modality, searchMode, currentFacetFilters())}
        onApiError={handleApiError}
        onStatus={setStatusMessage}
      />

      <ExportCohortModal
        ref={exportModalRef}
        modality={modality}
        busy={busy}
        setBusy={setBusy}
        onApiError={handleApiError}
        onStatus={setStatusMessage}
      />

      <ImageSearchModal
        ref={imageSearchModalRef}
        studies={studies}
        searchMode={searchMode}
        onStudiesLoaded={setStudies}
        onSelectSeries={setSelectedSeries}
        onRequestSliceIndex={setPendingSliceIndex}
        onApiError={handleApiError}
      />

      <BulkTagModal
        ref={bulkTagModalRef}
        studies={studies}
        onRefreshData={() =>
          refreshData(query, modality, searchMode, currentFacetFilters(), {
            preserveStatus: true,
          })
        }
        onApiError={handleApiError}
        onStatus={setStatusMessage}
      />

      <RouteStudyModal
        ref={routeModalRef}
        stats={stats}
        onApiError={handleApiError}
        onStatus={setStatusMessage}
      />

      <PrefetchPriorsModal
        ref={prefetchModalRef}
        stats={stats}
        allImagingSeries={allImagingSeries}
        onRefreshData={() =>
          refreshData(query, modality, searchMode, currentFacetFilters(), {
            preserveStatus: true,
          })
        }
        onCompareWithPrior={handleCompareWithPrior}
        onApiError={handleApiError}
        onStatus={setStatusMessage}
      />

      <ShortcutsModal ref={shortcutsModalRef} />

      <NiftiSegImportModal
        ref={niftiModalRef}
        onRefreshData={() => refreshData(query, modality, searchMode, currentFacetFilters())}
        onApiError={handleApiError}
        onStatus={setStatusMessage}
      />

      <InferenceModal
        ref={inferenceModalRef}
        studies={studies}
        selectedSeries={selectedSeries}
        onSelectSeries={setSelectedSeries}
        onBeforeOpenFromWorklist={() => worklistModalRef.current?.closeIfOpen()}
        onRefreshData={() =>
          refreshData(query, modality, searchMode, currentFacetFilters(), {
            preserveStatus: true,
          })
        }
        onApiError={handleApiError}
        onStatus={setStatusMessage}
      />

      <SecondaryCaptureModal
        ref={scModalRef}
        stats={stats}
        selectedSeries={selectedSeries}
        onRefreshData={() =>
          refreshData(query, modality, searchMode, currentFacetFilters(), {
            preserveStatus: true,
          })
        }
        onApiError={handleApiError}
        onStatus={setStatusMessage}
      />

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
          void inferenceModalRef.current?.open(item);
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
