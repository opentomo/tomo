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
  createSecondaryCapture,
  type CreateSecondaryCaptureResponse,
  createWebhookTarget,
  createWorkitem,
  type DatasetVersionsReport,
  type DeidDateStrategy,
  type DeidPreviewReport,
  type DeidProfile,
  deleteSeries,
  deleteGatewayPeer,
  deleteGatewayPeerPolicy,
  deleteSavedSqlQuery,
  deleteStudy,
  deleteWebhookTarget,
  deleteWorkitem,
  downloadCohortExport,
  downloadSeriesNifti,
  downloadSeriesZip,
  downloadStudyZip,
  fetchAuditLog,
  fetchDatasetVersions,
  fetchGatewayPeerPolicy,
  fetchGatewayStatus,
  fetchInferenceModels,
  fetchJobs,
  fetchOutboundQueueStatus,
  fetchSavedSqlQueries,
  fetchStats,
  fetchWebhooks,
  fetchWorkitems,
  flushGatewaySpool,
  type GatewayPeerTestResponse,
  type GatewayStatusResponse,
  getAuthToken,
  importNiftiSegmentation,
  type InferenceModelDescriptor,
  type InferenceRunResponse,
  ingestDirectory,
  type JobRecord,
  type MwlQueryResponse,
  type OutboundQueueStatus,
  parseTagListInput,
  type PeerEgressPolicy,
  prefetchStudyPriors,
  type PrefetchExecutionReport,
  previewDeidPolicy,
  queryGatewayMwl,
  reembedDatasets,
  registerGatewayPeer,
  replaceGatewayCallingAes,
  type RetentionReport,
  retryOutboundJob,
  routeStudyToPacs,
  runLakehouseSql,
  runRetentionPolicy,
  runSeriesInference,
  testGatewayPeer,
  type SavedSqlQuery,
  saveSqlQuery,
  type ScBoundingBox,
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
  upsertGatewayPeerPolicy,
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
import { computeCohortAnalytics } from './cornerstone/cohortCharts';
import { DicomWorkspace } from './cornerstone/DicomWorkspace';
import { purgeCornerstoneMemory } from './cornerstone/init';
import { INITIAL_CATALOG_STATUS, resolveStatusAfterRefresh } from './statusMessage';
import {
  formatDicomDateIso,
  formatPriorDeltaLabel,
  pickBestPriorForStudy,
} from './cornerstone/priorPairing';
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

  const sqlDialogRef = useRef<HTMLDialogElement | null>(null);
  const [sqlText, setSqlText] = useState(SQL_LAKEHOUSE_PRESETS[0].sql);
  const [sqlMaxRows, setSqlMaxRows] = useState('500');
  const [sqlBusy, setSqlBusy] = useState(false);
  const [sqlError, setSqlError] = useState<string | null>(null);
  const [sqlResult, setSqlResult] = useState<SqlQueryResponse | null>(null);
  const [savedSqlQueries, setSavedSqlQueries] = useState<SavedSqlQuery[]>([]);
  const [savedSqlName, setSavedSqlName] = useState('');
  const [savedSqlBusy, setSavedSqlBusy] = useState(false);
  const [savedSqlNotice, setSavedSqlNotice] = useState<string | null>(null);
  const analyticsDialogRef = useRef<HTMLDialogElement | null>(null);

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

  const gatewayDialogRef = useRef<HTMLDialogElement | null>(null);
  const [gatewayStatus, setGatewayStatus] = useState<GatewayStatusResponse | null>(null);
  const [gatewayLoading, setGatewayLoading] = useState(false);
  const [gatewayError, setGatewayError] = useState<string | null>(null);
  const [gatewayPeerTesting, setGatewayPeerTesting] = useState<Record<string, boolean>>({});
  const [gatewayPeerResults, setGatewayPeerResults] = useState<
    Record<string, GatewayPeerTestResponse>
  >({});
  const [gatewayFlushing, setGatewayFlushing] = useState(false);
  const [gatewayActionStatus, setGatewayActionStatus] = useState<string | null>(null);
  const [gatewayNewPeerAe, setGatewayNewPeerAe] = useState('');
  const [gatewayNewPeerEndpoint, setGatewayNewPeerEndpoint] = useState('');
  const [gatewayPeerSaving, setGatewayPeerSaving] = useState(false);
  const [gatewayPeerDeleting, setGatewayPeerDeleting] = useState<Record<string, boolean>>({});
  const [outboundStatus, setOutboundStatus] = useState<OutboundQueueStatus | null>(null);
  const [outboundRetrying, setOutboundRetrying] = useState<Record<string, boolean>>({});
  const [callingAesInput, setCallingAesInput] = useState('');
  const [callingAesSaving, setCallingAesSaving] = useState(false);
  const [editingPolicyAe, setEditingPolicyAe] = useState<string | null>(null);
  const [policyTransferSyntax, setPolicyTransferSyntax] = useState('');
  const [policyStripPrivate, setPolicyStripPrivate] = useState(false);
  const [policyStripTagsInput, setPolicyStripTagsInput] = useState('');
  const [policyTagOverridesInput, setPolicyTagOverridesInput] = useState('');
  const [policyConfigured, setPolicyConfigured] = useState(false);
  const [policyBusy, setPolicyBusy] = useState(false);
  const [mwlSourceAe, setMwlSourceAe] = useState('');
  const [mwlModality, setMwlModality] = useState('');
  const [mwlDate, setMwlDate] = useState('');
  const [mwlAccession, setMwlAccession] = useState('');
  const [mwlPatientId, setMwlPatientId] = useState('');
  const [mwlBusy, setMwlBusy] = useState(false);
  const [mwlResult, setMwlResult] = useState<MwlQueryResponse | null>(null);

  const loadGatewayStatus = useCallback(async () => {
    setGatewayLoading(true);
    setGatewayError(null);
    try {
      const next = await fetchGatewayStatus();
      setGatewayStatus(next);
      setCallingAesInput(next.dimse_allowed_calling_aes.join(', '));
      setMwlSourceAe((prev) => {
        if (prev && next.peers.some((p) => p.ae_title === prev && p.supports_prefetch)) {
          return prev;
        }
        const firstDimse = next.peers.find((p) => p.supports_prefetch);
        return firstDimse ? firstDimse.ae_title : '';
      });
      void fetchOutboundQueueStatus()
        .then(setOutboundStatus)
        .catch(() => setOutboundStatus(null));
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        setGatewayError(err.message);
      } else {
        setGatewayError(err instanceof Error ? err.message : 'Failed to load gateway status.');
      }
    } finally {
      setGatewayLoading(false);
    }
  }, []);

  const handleSaveCallingAes = useCallback(
    async (e: FormEvent<HTMLFormElement>) => {
      e.preventDefault();
      setGatewayError(null);
      setGatewayActionStatus(null);
      setCallingAesSaving(true);
      try {
        const list = callingAesInput
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean);
        const res = await replaceGatewayCallingAes(list);
        setGatewayActionStatus(
          res.enforced
            ? `Updated calling-AE allowlist (${res.allowed_calling_aes.join(', ')}).`
            : 'Cleared runtime calling-AE allowlist (any calling AE permitted).',
        );
        await loadGatewayStatus();
      } catch (err) {
        setGatewayError(
          err instanceof Error ? err.message : 'Failed updating calling-AE allowlist.',
        );
      } finally {
        setCallingAesSaving(false);
      }
    },
    [callingAesInput, loadGatewayStatus],
  );

  const handleOpenPolicyEditor = useCallback(async (aeTitle: string) => {
    setGatewayError(null);
    setGatewayActionStatus(null);
    setEditingPolicyAe(aeTitle);
    setPolicyBusy(true);
    try {
      const resp = await fetchGatewayPeerPolicy(aeTitle);
      setPolicyConfigured(resp.configured);
      setPolicyTransferSyntax(resp.policy.target_transfer_syntax ?? '');
      setPolicyStripPrivate(Boolean(resp.policy.strip_private_tags));
      setPolicyStripTagsInput((resp.policy.strip_tags ?? []).join(', '));
      setPolicyTagOverridesInput(
        Object.entries(resp.policy.tag_overrides ?? {})
          .map(([k, v]) => `${k}=${v}`)
          .join('\n'),
      );
    } catch (err) {
      setGatewayError(
        err instanceof Error ? err.message : `Failed loading policy for ${aeTitle}.`,
      );
    } finally {
      setPolicyBusy(false);
    }
  }, []);

  const handleSavePeerPolicy = useCallback(
    async (e: FormEvent<HTMLFormElement>) => {
      e.preventDefault();
      if (!editingPolicyAe) return;
      setGatewayError(null);
      setGatewayActionStatus(null);
      const tagOverrides: Record<string, string> = {};
      for (const rawLine of policyTagOverridesInput.split('\n')) {
        const line = rawLine.trim();
        if (!line) continue;
        const eqIdx = line.indexOf('=');
        if (eqIdx <= 0) {
          setGatewayError(`Invalid tag override "${line}": expected GGGGEEEE=VALUE.`);
          return;
        }
        tagOverrides[line.slice(0, eqIdx).trim()] = line.slice(eqIdx + 1).trim();
      }
      const stripTags = policyStripTagsInput
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean);
      const payload: PeerEgressPolicy = {
        target_transfer_syntax: policyTransferSyntax.trim() || null,
        tag_overrides: tagOverrides,
        strip_tags: stripTags,
        strip_private_tags: policyStripPrivate,
      };
      setPolicyBusy(true);
      try {
        await upsertGatewayPeerPolicy(editingPolicyAe, payload);
        setPolicyConfigured(true);
        setGatewayActionStatus(`Saved egress policy for ${editingPolicyAe}.`);
        await loadGatewayStatus();
      } catch (err) {
        setGatewayError(
          err instanceof Error ? err.message : `Failed saving policy for ${editingPolicyAe}.`,
        );
      } finally {
        setPolicyBusy(false);
      }
    },
    [
      editingPolicyAe,
      policyStripPrivate,
      policyStripTagsInput,
      policyTagOverridesInput,
      policyTransferSyntax,
      loadGatewayStatus,
    ],
  );

  const handleDeletePeerPolicy = useCallback(async () => {
    if (!editingPolicyAe) return;
    setGatewayError(null);
    setGatewayActionStatus(null);
    setPolicyBusy(true);
    try {
      await deleteGatewayPeerPolicy(editingPolicyAe);
      setGatewayActionStatus(`Removed egress policy for ${editingPolicyAe}.`);
      setEditingPolicyAe(null);
      await loadGatewayStatus();
    } catch (err) {
      setGatewayError(
        err instanceof Error ? err.message : `Failed removing policy for ${editingPolicyAe}.`,
      );
    } finally {
      setPolicyBusy(false);
    }
  }, [editingPolicyAe, loadGatewayStatus]);

  const handleRetryOutboundJob = useCallback(
    async (jobId: string) => {
      setGatewayError(null);
      setGatewayActionStatus(null);
      setOutboundRetrying((prev) => ({ ...prev, [jobId]: true }));
      try {
        await retryOutboundJob(jobId);
        setGatewayActionStatus(`Queued retry for outbound job ${jobId}.`);
        await loadGatewayStatus();
      } catch (err) {
        setGatewayError(
          err instanceof Error ? err.message : `Failed retrying outbound job ${jobId}.`,
        );
      } finally {
        setOutboundRetrying((prev) => ({ ...prev, [jobId]: false }));
      }
    },
    [loadGatewayStatus],
  );

  const handleQueryMwl = useCallback(
    async (e: FormEvent<HTMLFormElement>) => {
      e.preventDefault();
      if (!mwlSourceAe.trim()) {
        setGatewayError('Select a DIMSE peer to query MWL.');
        return;
      }
      setGatewayError(null);
      setGatewayActionStatus(null);
      setMwlBusy(true);
      try {
        const res = await queryGatewayMwl({
          source_ae: mwlSourceAe.trim(),
          modality: mwlModality.trim() || undefined,
          scheduled_date: mwlDate.trim() || undefined,
          accession_number: mwlAccession.trim() || undefined,
          patient_id: mwlPatientId.trim() || undefined,
          limit: 50,
        });
        setMwlResult(res);
        setGatewayActionStatus(`MWL query against ${res.source_ae}: ${res.count} item(s).`);
      } catch (err) {
        setGatewayError(err instanceof Error ? err.message : 'MWL query failed.');
      } finally {
        setMwlBusy(false);
      }
    },
    [mwlAccession, mwlDate, mwlModality, mwlPatientId, mwlSourceAe],
  );

  const handleTestGatewayPeer = useCallback(async (aeTitle: string) => {
    setGatewayError(null);
    setGatewayActionStatus(null);
    setGatewayPeerTesting((prev) => ({ ...prev, [aeTitle]: true }));
    try {
      const res = await testGatewayPeer(aeTitle);
      setGatewayPeerResults((prev) => ({ ...prev, [aeTitle]: res }));
      setGatewayActionStatus(
        res.ok
          ? `Peer ${aeTitle}: reachable (${res.latency_ms}ms)`
          : `Peer ${aeTitle}: failed (${res.detail})`,
      );
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        setGatewayError(err.message);
      } else {
        setGatewayError(err instanceof Error ? err.message : `Failed testing peer ${aeTitle}.`);
      }
    } finally {
      setGatewayPeerTesting((prev) => ({ ...prev, [aeTitle]: false }));
    }
  }, []);

  const handleFlushGatewaySpool = useCallback(
    async (studyUidHash?: string) => {
      setGatewayError(null);
      setGatewayActionStatus(null);
      setGatewayFlushing(true);
      try {
        const res = await flushGatewaySpool(studyUidHash);
        const noun = res.flushed_studies === 1 ? 'study' : 'studies';
        setGatewayActionStatus(
          `Flushed ${res.flushed_studies} ${noun} (${res.total_sops} SOPs).`,
        );
        await loadGatewayStatus();
      } catch (err) {
        if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
          setGatewayError(err.message);
        } else {
          setGatewayError(err instanceof Error ? err.message : 'Failed to flush spool.');
        }
      } finally {
        setGatewayFlushing(false);
      }
    },
    [loadGatewayStatus],
  );

  const handleRegisterGatewayPeer = useCallback(
    async (e: FormEvent<HTMLFormElement>) => {
      e.preventDefault();
      const ae = gatewayNewPeerAe.trim();
      const endpoint = gatewayNewPeerEndpoint.trim();
      if (!ae || !endpoint) {
        setGatewayError('AE title and endpoint URI are required.');
        return;
      }
      setGatewayError(null);
      setGatewayActionStatus(null);
      setGatewayPeerSaving(true);
      try {
        const created = await registerGatewayPeer(ae, endpoint);
        setGatewayNewPeerAe('');
        setGatewayNewPeerEndpoint('');
        setGatewayActionStatus(`Registered peer ${created.ae_title} (${created.protocol}).`);
        await loadGatewayStatus();
        void fetchStats()
          .then(setStats)
          .catch(() => undefined);
      } catch (err) {
        if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
          setGatewayError(err.message);
        } else {
          setGatewayError(err instanceof Error ? err.message : `Failed registering peer ${ae}.`);
        }
      } finally {
        setGatewayPeerSaving(false);
      }
    },
    [gatewayNewPeerAe, gatewayNewPeerEndpoint, loadGatewayStatus],
  );

  const handleDeleteGatewayPeer = useCallback(
    async (aeTitle: string) => {
      setGatewayError(null);
      setGatewayActionStatus(null);
      setGatewayPeerDeleting((prev) => ({ ...prev, [aeTitle]: true }));
      try {
        await deleteGatewayPeer(aeTitle);
        setGatewayPeerResults((prev) => {
          const next = { ...prev };
          delete next[aeTitle];
          return next;
        });
        setGatewayActionStatus(`Removed peer ${aeTitle}.`);
        await loadGatewayStatus();
        void fetchStats()
          .then(setStats)
          .catch(() => undefined);
      } catch (err) {
        if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
          setGatewayError(err.message);
        } else {
          setGatewayError(err instanceof Error ? err.message : `Failed removing peer ${aeTitle}.`);
        }
      } finally {
        setGatewayPeerDeleting((prev) => ({ ...prev, [aeTitle]: false }));
      }
    },
    [loadGatewayStatus],
  );

  const openGatewayDialog = useCallback(() => {
    setGatewayActionStatus(null);
    gatewayDialogRef.current?.showModal();
    void loadGatewayStatus();
  }, [loadGatewayStatus]);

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
          if (gatewayDialogRef.current?.open) {
            void loadGatewayStatus();
          }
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
          if (
            (ev.event === 'study.assembled' || ev.event === 'prefetch.completed') &&
            gatewayDialogRef.current?.open
          ) {
            void loadGatewayStatus();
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
    loadGatewayStatus,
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
      prefetchDialogRef.current,
      sqlDialogRef.current,
      shortcutsDialogRef.current,
      niftiDialogRef.current,
      worklistDialogRef.current,
      deidDialogRef.current,
      inferenceDialogRef.current,
      scDialogRef.current,
      analyticsDialogRef.current,
      gatewayDialogRef.current,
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

  const refreshSavedSqlQueries = useCallback(async () => {
    try {
      const list = await fetchSavedSqlQueries();
      setSavedSqlQueries(list);
    } catch {
      // ignore on read failure
    }
  }, []);

  const openSqlDialog = useCallback(() => {
    setSqlError(null);
    setSavedSqlNotice(null);
    sqlDialogRef.current?.showModal();
    void refreshSavedSqlQueries();
  }, [refreshSavedSqlQueries]);

  const handleSaveCurrentSql = async () => {
    const cleanName = savedSqlName.trim();
    if (!cleanName || !sqlText.trim() || savedSqlBusy) {
      setSqlError('Enter a name and non-empty SQL query before saving.');
      return;
    }
    setSavedSqlBusy(true);
    setSqlError(null);
    setSavedSqlNotice(null);
    try {
      const created = await saveSqlQuery({
        name: cleanName,
        sql: sqlText.trim(),
      });
      setSavedSqlQueries((prev) => [created, ...prev.filter((q) => q.id !== created.id)]);
      setSavedSqlName('');
      setSavedSqlNotice(`Saved "${created.name}" to server storage.`);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        handleApiError(err, 'Save SQL query denied');
      }
      setSqlError(err instanceof Error ? err.message : 'Failed to save SQL query');
    } finally {
      setSavedSqlBusy(false);
    }
  };

  const handleDeleteSavedSql = async (id: string, name: string) => {
    if (savedSqlBusy) return;
    setSavedSqlBusy(true);
    setSqlError(null);
    setSavedSqlNotice(null);
    try {
      await deleteSavedSqlQuery(id);
      setSavedSqlQueries((prev) => prev.filter((q) => q.id !== id));
      setSavedSqlNotice(`Deleted "${name}".`);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        handleApiError(err, 'Delete saved SQL denied');
      }
      setSqlError(err instanceof Error ? err.message : 'Failed to delete saved SQL query');
    } finally {
      setSavedSqlBusy(false);
    }
  };

  const openAnalyticsDialog = useCallback(() => {
    const dlg = analyticsDialogRef.current;
    if (dlg) {
      dlg.returnValue = '';
      dlg.showModal();
    }
  }, []);

  const cohortAnalytics = useMemo(() => computeCohortAnalytics(studies), [studies]);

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
      if (worklistDialogRef.current?.open) {
        worklistDialogRef.current.close();
      }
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
  const provenanceSeriesSummary = Object.entries(stats?.embedding_provenance?.series_by_model ?? {})
    .map(([model, count]) => `${model}: ${count}`)
    .join(', ');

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
            onClick={openSqlDialog}
          >
            SQL Explorer
          </button>
          <button
            type="button"
            className="btn"
            disabled={authRequired}
            title="Inspect cohort modality, anatomy, and year distributions"
            onClick={openAnalyticsDialog}
          >
            Analytics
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
            disabled={authRequired}
            title="Inspect live DIMSE SCP, WAL study spooler, and configured PACS/STOW-RS peers"
            onClick={openGatewayDialog}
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
                  'study.assembled',
                  'prefetch.completed',
                  'sr.created',
                  'sc.created',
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

          <div className="saved-sql-save-row">
            <label htmlFor="saved-sql-name">Save Query Name</label>
            <input
              id="saved-sql-name"
              type="text"
              maxLength={80}
              className="text-input"
              placeholder="e.g. CT Thoracic Cohort"
              value={savedSqlName}
              onChange={(e) => setSavedSqlName(e.target.value)}
            />
            <button
              type="button"
              className="btn"
              disabled={!canAnnotate || savedSqlBusy || !sqlText.trim()}
              title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
              onClick={() => void handleSaveCurrentSql()}
            >
              {savedSqlBusy ? 'Saving...' : 'Save Query'}
            </button>
          </div>

          {savedSqlNotice && (
            <div role="status" aria-live="polite" className="study-meta">
              {savedSqlNotice}
            </div>
          )}

          {savedSqlQueries.length > 0 && (
            <section className="saved-sql-section" aria-label="Saved SQL Queries">
              <h3 className="saved-sql-heading">Saved Server Queries</h3>
              <ul className="saved-sql-list">
                {savedSqlQueries.map((sq) => (
                  <li key={sq.id} className="saved-sql-item">
                    <div className="saved-sql-item-meta">
                      <strong>{sq.name}</strong>
                      <code className="saved-sql-code">{sq.sql}</code>
                    </div>
                    <div className="saved-sql-item-actions">
                      <button
                        type="button"
                        className="btn"
                        onClick={() => {
                          setSqlText(sq.sql);
                          setSqlError(null);
                        }}
                      >
                        Load
                      </button>
                      {canAdmin && (
                        <button
                          type="button"
                          className="btn"
                          disabled={savedSqlBusy}
                          onClick={() => void handleDeleteSavedSql(sq.id, sq.name)}
                        >
                          Delete
                        </button>
                      )}
                    </div>
                  </li>
                ))}
              </ul>
            </section>
          )}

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
        ref={analyticsDialogRef}
        className="upload-dialog analytics-dialog"
        aria-labelledby="analytics-dialog-title"
        {...({ closedby: 'any' } as Record<string, string>)}
        onClose={() => {
          if (analyticsDialogRef.current) analyticsDialogRef.current.returnValue = '';
        }}
      >
        <div className="dialog-form">
          <h2 id="analytics-dialog-title">Cohort Lakehouse Analytics</h2>
          <p className="study-meta">
            Interactive distribution summary across loaded Lance studies with one-click modality pivots and columnar exports.
          </p>

          <div className="analytics-kpis" role="region" aria-label="Cohort Totals">
            <div className="analytics-kpi-card">
              <span className="analytics-kpi-label">Studies</span>
              <strong className="analytics-kpi-value">{cohortAnalytics.totalStudies}</strong>
            </div>
            <div className="analytics-kpi-card">
              <span className="analytics-kpi-label">Series</span>
              <strong className="analytics-kpi-value">{cohortAnalytics.totalSeries}</strong>
            </div>
            <div className="analytics-kpi-card">
              <span className="analytics-kpi-label">Frames</span>
              <strong className="analytics-kpi-value">
                {cohortAnalytics.totalFrames.toLocaleString()}
              </strong>
            </div>
            <div className="analytics-kpi-card">
              <span className="analytics-kpi-label">3D Volumes</span>
              <strong className="analytics-kpi-value">{cohortAnalytics.volumetricSeries}</strong>
            </div>
            {cohortAnalytics.sliceThicknessSummary && (
              <div className="analytics-kpi-card">
                <span className="analytics-kpi-label">Median Slice</span>
                <strong className="analytics-kpi-value">
                  {cohortAnalytics.sliceThicknessSummary.median} mm
                </strong>
              </div>
            )}
            {cohortAnalytics.ctdiVolSummary && (
              <div className="analytics-kpi-card">
                <span className="analytics-kpi-label">Median CTDIvol</span>
                <strong className="analytics-kpi-value">
                  {cohortAnalytics.ctdiVolSummary.median} mGy
                </strong>
              </div>
            )}
          </div>

          {cohortAnalytics.modalities.length === 0 ? (
            <p className="study-meta">
              No studies match the current search filters. Seed phantoms or clear filters to inspect cohort distributions.
            </p>
          ) : (
            <>
              <div className="analytics-chart-grid">
                <section className="analytics-chart-card" aria-label="Modality Distribution">
                  <h3>Series by Modality</h3>
                  <svg
                    className="analytics-svg"
                    viewBox={`0 0 360 ${Math.max(48, cohortAnalytics.modalities.length * 30 + 16)}`}
                    role="img"
                    aria-label={`Series by modality: ${cohortAnalytics.modalities
                      .map((m) => `${m.label} ${m.count} series`)
                      .join(', ')}`}
                  >
                    {(() => {
                      const maxCnt = Math.max(1, ...cohortAnalytics.modalities.map((m) => m.count));
                      return cohortAnalytics.modalities.map((bin, idx) => {
                        const y = 8 + idx * 30;
                        const barWidth = Math.max(4, Math.round((bin.count / maxCnt) * 200));
                        return (
                          <g key={bin.label}>
                            <text x={4} y={y + 16} fill="#e2e8f0" fontSize="12" fontWeight="600">
                              {bin.label}
                            </text>
                            <rect
                              x={72}
                              y={y + 4}
                              width={barWidth}
                              height={18}
                              rx={4}
                              fill="#38bdf8"
                            />
                            <text x={282} y={y + 16} fill="#cbd5e1" fontSize="12">
                              {bin.count} ({bin.sharePct}%)
                            </text>
                          </g>
                        );
                      });
                    })()}
                  </svg>
                  <div className="analytics-pivots" role="group" aria-label="Filter by Modality">
                    <button
                      type="button"
                      className="btn"
                      onClick={() => {
                        void handleModalitySelect('ALL');
                        analyticsDialogRef.current?.close();
                      }}
                    >
                      All Modalities
                    </button>
                    {cohortAnalytics.modalities.map((m) => (
                      <button
                        key={m.label}
                        type="button"
                        className="btn"
                        onClick={() => {
                          void handleModalitySelect(m.label);
                          analyticsDialogRef.current?.close();
                        }}
                      >
                        Filter {m.label} ({m.count})
                      </button>
                    ))}
                  </div>
                </section>

                <section className="analytics-chart-card" aria-label="Body Part & Study Year Breakdown">
                  <h3>Top Body Parts</h3>
                  <svg
                    className="analytics-svg"
                    viewBox={`0 0 360 ${Math.max(48, cohortAnalytics.bodyParts.length * 30 + 16)}`}
                    role="img"
                    aria-label={`Series by body part: ${cohortAnalytics.bodyParts
                      .map((b) => `${b.label} ${b.count}`)
                      .join(', ')}`}
                  >
                    {(() => {
                      const maxCnt = Math.max(1, ...cohortAnalytics.bodyParts.map((b) => b.count));
                      return cohortAnalytics.bodyParts.map((bin, idx) => {
                        const y = 8 + idx * 30;
                        const barWidth = Math.max(4, Math.round((bin.count / maxCnt) * 185));
                        return (
                          <g key={bin.label}>
                            <text x={4} y={y + 16} fill="#e2e8f0" fontSize="11">
                              {bin.label.slice(0, 12)}
                            </text>
                            <rect
                              x={105}
                              y={y + 4}
                              width={barWidth}
                              height={18}
                              rx={4}
                              fill="#34d399"
                            />
                            <text x={300} y={y + 16} fill="#cbd5e1" fontSize="12">
                              {bin.count}
                            </text>
                          </g>
                        );
                      });
                    })()}
                  </svg>
                  {cohortAnalytics.years.length > 0 && (
                    <p className="study-meta">
                      Study Years:{' '}
                      {cohortAnalytics.years.map((y) => `${y.label} (${y.count})`).join(' · ')}
                    </p>
                  )}
                </section>
              </div>

              <div tabIndex={0} role="region" aria-labelledby="analytics-table-caption" className="sql-table-wrap scroller">
                <table className="sql-table">
                  <caption id="analytics-table-caption" className="sr-only">
                    Modality breakdown across loaded studies
                  </caption>
                  <thead>
                    <tr>
                      <th scope="col">Modality</th>
                      <th scope="col">Series</th>
                      <th scope="col">Frames</th>
                      <th scope="col">Share</th>
                    </tr>
                  </thead>
                  <tbody>
                    {cohortAnalytics.modalities.map((m) => (
                      <tr key={m.label}>
                        <th scope="row">{m.label}</th>
                        <td>{m.count}</td>
                        <td>{m.frameCount.toLocaleString()}</td>
                        <td>{m.sharePct}%</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>

              {(cohortAnalytics.manufacturers.length > 0 ||
                cohortAnalytics.protocols.length > 0) && (
                <div className="analytics-chart-grid">
                  {cohortAnalytics.manufacturers.length > 0 && (
                    <section
                      className="analytics-chart-card"
                      aria-label="Scanner Manufacturer Distribution"
                    >
                      <h3>Series by Manufacturer</h3>
                      <svg
                        className="analytics-svg"
                        viewBox={`0 0 360 ${Math.max(48, cohortAnalytics.manufacturers.length * 30 + 16)}`}
                        role="img"
                        aria-label={`Series by manufacturer: ${cohortAnalytics.manufacturers
                          .map((m) => `${m.label} ${m.count} series`)
                          .join(', ')}`}
                      >
                        {(() => {
                          const maxCnt = Math.max(
                            1,
                            ...cohortAnalytics.manufacturers.map((m) => m.count),
                          );
                          return cohortAnalytics.manufacturers.map((bin, idx) => {
                            const y = 8 + idx * 30;
                            const barWidth = Math.max(4, Math.round((bin.count / maxCnt) * 145));
                            return (
                              <g key={bin.label}>
                                <text x={4} y={y + 16} fill="#e2e8f0" fontSize="11">
                                  {bin.label.slice(0, 18)}
                                </text>
                                <rect
                                  x={135}
                                  y={y + 4}
                                  width={barWidth}
                                  height={18}
                                  rx={4}
                                  fill="#a78bfa"
                                />
                                <text x={288} y={y + 16} fill="#cbd5e1" fontSize="11">
                                  {bin.count} ({bin.sharePct}%)
                                </text>
                              </g>
                            );
                          });
                        })()}
                      </svg>
                      <div className="analytics-pivots" role="group" aria-label="Filter by Manufacturer">
                        <button
                          type="button"
                          className="btn"
                          onClick={() => {
                            setManufacturerFilter('');
                            void refreshData(query, modality, searchMode, {
                              ...currentFacetFilters(),
                              manufacturer: '',
                            });
                            analyticsDialogRef.current?.close();
                          }}
                        >
                          All Scanners
                        </button>
                        {cohortAnalytics.manufacturers.map((m) => (
                          <button
                            key={m.label}
                            type="button"
                            className="btn"
                            onClick={() => {
                              setManufacturerFilter(m.label);
                              void refreshData(query, modality, searchMode, {
                                ...currentFacetFilters(),
                                manufacturer: m.label,
                              });
                              analyticsDialogRef.current?.close();
                            }}
                          >
                            Filter {m.label} ({m.count})
                          </button>
                        ))}
                      </div>
                    </section>
                  )}

                  {cohortAnalytics.protocols.length > 0 && (
                    <section
                      className="analytics-chart-card"
                      aria-label="Protocol and Kernel Breakdown"
                    >
                      <h3>Top Protocols &amp; Kernels</h3>
                      <svg
                        className="analytics-svg"
                        viewBox={`0 0 360 ${Math.max(48, cohortAnalytics.protocols.length * 30 + 16)}`}
                        role="img"
                        aria-label={`Series by protocol: ${cohortAnalytics.protocols
                          .map((p) => `${p.label} ${p.count}`)
                          .join(', ')}`}
                      >
                        {(() => {
                          const maxCnt = Math.max(
                            1,
                            ...cohortAnalytics.protocols.map((p) => p.count),
                          );
                          return cohortAnalytics.protocols.map((bin, idx) => {
                            const y = 8 + idx * 30;
                            const barWidth = Math.max(4, Math.round((bin.count / maxCnt) * 145));
                            return (
                              <g key={bin.label}>
                                <text x={4} y={y + 16} fill="#e2e8f0" fontSize="11">
                                  {bin.label.slice(0, 18)}
                                </text>
                                <rect
                                  x={145}
                                  y={y + 4}
                                  width={barWidth}
                                  height={18}
                                  rx={4}
                                  fill="#fbbf24"
                                />
                                <text x={298} y={y + 16} fill="#cbd5e1" fontSize="11">
                                  {bin.count}
                                </text>
                              </g>
                            );
                          });
                        })()}
                      </svg>
                      <div className="analytics-pivots" role="group" aria-label="Filter by Protocol">
                        {cohortAnalytics.protocols.map((p) => (
                          <button
                            key={p.label}
                            type="button"
                            className="btn"
                            onClick={() => {
                              setProtocolFilter(p.label);
                              void refreshData(query, modality, searchMode, {
                                ...currentFacetFilters(),
                                protocol: p.label,
                              });
                              analyticsDialogRef.current?.close();
                            }}
                          >
                            Filter {p.label} ({p.count})
                          </button>
                        ))}
                      </div>
                      {(cohortAnalytics.kernels.length > 0 ||
                        cohortAnalytics.institutions.length > 0) && (
                        <p className="study-meta">
                          {cohortAnalytics.kernels.length > 0 && (
                            <>
                              Kernels:{' '}
                              {cohortAnalytics.kernels
                                .map((k) => `${k.label} (${k.count})`)
                                .join(' · ')}
                            </>
                          )}
                          {cohortAnalytics.kernels.length > 0 &&
                            cohortAnalytics.institutions.length > 0 &&
                            ' | '}
                          {cohortAnalytics.institutions.length > 0 && (
                            <>
                              Institutions:{' '}
                              {cohortAnalytics.institutions
                                .map((i) => `${i.label} (${i.count})`)
                                .join(' · ')}
                            </>
                          )}
                        </p>
                      )}
                    </section>
                  )}
                </div>
              )}

              {cohortAnalytics.acquisitionRows.length > 0 && (
                <div
                  tabIndex={0}
                  role="region"
                  aria-labelledby="analytics-acq-table-caption"
                  className="sql-table-wrap responsive-table-wrap scroller"
                >
                  <table className="sql-table responsive-acq-table">
                    <caption id="analytics-acq-table-caption">
                      Acquisition Parameters by Scanner &amp; Protocol
                    </caption>
                    <thead>
                      <tr>
                        <th scope="col">Manufacturer</th>
                        <th scope="col">Protocol</th>
                        <th scope="col">Kernel</th>
                        <th scope="col">Series</th>
                        <th scope="col">Slice (mm)</th>
                        <th scope="col">CTDIvol (mGy)</th>
                      </tr>
                    </thead>
                    <tbody>
                      {cohortAnalytics.acquisitionRows.map((row) => (
                        <tr key={row.key}>
                          <th scope="row">{row.manufacturer}</th>
                          <td>{row.protocol}</td>
                          <td>{row.kernel}</td>
                          <td>{row.seriesCount}</td>
                          <td>{row.medianSliceMm !== null ? row.medianSliceMm : '—'}</td>
                          <td>{row.medianCtdiVol !== null ? row.medianCtdiVol : '—'}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </>
          )}

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => {
                void downloadCohortExport({
                  scope: 'series',
                  format: 'arrow',
                  modality,
                }).then((dl) => triggerBlobDownload(dl.blob, dl.filename));
              }}
            >
              Export Arrow IPC (.arrow)
            </button>
            <button
              type="button"
              className="btn"
              onClick={() => {
                void downloadCohortExport({
                  scope: 'series',
                  format: 'parquet',
                  modality,
                }).then((dl) => triggerBlobDownload(dl.blob, dl.filename));
              }}
            >
              Export Parquet (.parquet)
            </button>
            <button
              type="button"
              className="btn btn-primary"
              onClick={() => analyticsDialogRef.current?.close()}
            >
              Close
            </button>
          </div>
        </div>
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
                          {canAnnotate && (item.state === 'SCHEDULED' || item.state === 'IN PROGRESS') && (
                            <button
                              type="button"
                              className="btn series-action-btn"
                              disabled={worklistBusy}
                              onClick={() => void openInferenceDialog(item)}
                            >
                              Run AI
                            </button>
                          )}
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

      <dialog
        ref={gatewayDialogRef}
        className="upload-dialog analytics-dialog"
        aria-labelledby="gateway-dialog-title"
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <div className="dialog-form">
          <div className="similar-panel-header">
            <h2 id="gateway-dialog-title">Gateway &amp; Spool Observability</h2>
            <div className="header-inspector-actions">
              <button
                type="button"
                className="btn"
                disabled={gatewayLoading}
                onClick={() => void loadGatewayStatus()}
              >
                {gatewayLoading ? 'Refreshing...' : 'Refresh'}
              </button>
              <button
                type="button"
                className="btn btn-primary"
                onClick={() => gatewayDialogRef.current?.close()}
              >
                Close
              </button>
            </div>
          </div>
          <p className="study-meta">
            Zero-PHI live status across the DIMSE SCP listener, durable WAL study spooler, and configured DIMSE / STOW-RS peers.
          </p>

          {gatewayError && (
            <div role="alert" className="tag-error-msg">
              {gatewayError}
            </div>
          )}

          {gatewayActionStatus && (
            <div className="status-banner" role="status" aria-live="polite">
              {gatewayActionStatus}
            </div>
          )}

          {gatewayStatus && (() => {
            const formatBytes = (bytes: number): string => {
              if (bytes >= 1024 * 1024 * 1024) {
                return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GiB`;
              }
              if (bytes >= 1024 * 1024) {
                return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
              }
              if (bytes >= 1024) {
                return `${(bytes / 1024).toFixed(1)} KiB`;
              }
              return `${bytes} B`;
            };
            const protoLabel = (proto: string): string => {
              switch (proto) {
                case 'dimse_tls':
                  return 'DIMSE TLS';
                case 'stow_rs_tls':
                  return 'STOW-RS TLS';
                case 'stow_rs':
                  return 'STOW-RS';
                default:
                  return 'DIMSE';
              }
            };
            const listenerBadge = !gatewayStatus.dimse_enabled
              ? 'Disabled'
              : gatewayStatus.dimse_mtls_enabled
                ? `DIMSE mTLS :${gatewayStatus.dimse_port}`
                : gatewayStatus.dimse_tls_enabled
                  ? `DIMSE TLS :${gatewayStatus.dimse_port}`
                  : `DIMSE :${gatewayStatus.dimse_port}`;

            return (
              <>
                <div className="analytics-kpis" role="region" aria-label="Gateway KPIs">
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">DIMSE SCP</span>
                    <strong className="analytics-kpi-value">{listenerBadge}</strong>
                  </div>
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">Ingest Mode</span>
                    <strong className="analytics-kpi-value">{gatewayStatus.ingest_mode}</strong>
                  </div>
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">Spool Buffer</span>
                    <strong className="analytics-kpi-value">
                      {gatewayStatus.spool.enabled
                        ? `${formatBytes(gatewayStatus.spool.inflight_bytes)} / ${formatBytes(gatewayStatus.spool.max_inflight_bytes)}`
                        : 'Direct'}
                    </strong>
                    {gatewayStatus.spool.enabled && (
                      <progress
                        className="gateway-meter"
                        max={100}
                        value={Math.min(100, Math.max(0, gatewayStatus.spool.inflight_utilization_pct))}
                        aria-label={`Spool buffer utilization ${gatewayStatus.spool.inflight_utilization_pct}%`}
                      />
                    )}
                  </div>
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">Inflight Studies</span>
                    <strong className="analytics-kpi-value">
                      {gatewayStatus.spool.inflight_studies_count}
                    </strong>
                  </div>
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">Active Assocs</span>
                    <strong className="analytics-kpi-value">
                      {gatewayStatus.telemetry.dimse_associations_active}
                    </strong>
                  </div>
                  <div className="analytics-kpi-card">
                    <span className="analytics-kpi-label">Priors Moved</span>
                    <strong className="analytics-kpi-value">
                      {gatewayStatus.telemetry.prefetch_priors_moved_total}
                    </strong>
                  </div>
                </div>

                <section className="acq-inspector-section" aria-label="Listener and Prefetch Posture">
                  <h3 className="acq-inspector-title">Listener, Security &amp; Prefetch Policy</h3>
                  <dl className="acq-spec-grid">
                    <div className="acq-spec-item">
                      <dt>AE Title</dt>
                      <dd>{gatewayStatus.dimse_ae_title ?? '—'}</dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Strict Called AE</dt>
                      <dd>{gatewayStatus.dimse_strict_ae ? 'Enforced' : 'Permissive'}</dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Inbound TLS / mTLS</dt>
                      <dd>
                        {gatewayStatus.dimse_mtls_enabled
                          ? 'mTLS required'
                          : gatewayStatus.dimse_tls_enabled
                            ? 'TLS enabled'
                            : 'Plaintext'}
                      </dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Outbound TLS</dt>
                      <dd>{gatewayStatus.dimse_outbound_tls_enabled ? 'Enabled' : 'Per-peer URI'}</dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Allowed Calling AEs</dt>
                      <dd>
                        {gatewayStatus.dimse_allowed_calling_aes.length > 0
                          ? gatewayStatus.dimse_allowed_calling_aes.join(', ')
                          : 'Any'}
                      </dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Auto-Prefetch</dt>
                      <dd>
                        {gatewayStatus.prefetch_enabled
                          ? `${gatewayStatus.prefetch_source_ae ?? 'Auto'} (max ${gatewayStatus.prefetch_max_priors}${gatewayStatus.prefetch_lookback_days ? `, ${gatewayStatus.prefetch_lookback_days}d` : ''})`
                          : 'Off'}
                      </dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Associations (OK / Rejected)</dt>
                      <dd>
                        {gatewayStatus.telemetry.dimse_associations_accepted} /{' '}
                        {gatewayStatus.telemetry.dimse_associations_rejected}
                      </dd>
                    </div>
                    <div className="acq-spec-item">
                      <dt>Routes / STOW-RS Pushes</dt>
                      <dd>
                        {gatewayStatus.telemetry.study_routes_total} /{' '}
                        {gatewayStatus.telemetry.stow_pushes_total}
                      </dd>
                    </div>
                    {gatewayStatus.spool.enabled && (
                      <>
                        <div className="acq-spec-item">
                          <dt>Spool Debounce</dt>
                          <dd>
                            grace {gatewayStatus.spool.grace_ms}ms · idle{' '}
                            {gatewayStatus.spool.idle_debounce_ms}ms · max{' '}
                            {gatewayStatus.spool.max_study_wait_ms}ms
                          </dd>
                        </div>
                        <div className="acq-spec-item">
                          <dt>Assembled History</dt>
                          <dd>
                            {gatewayStatus.spool.assembled_history_entries} /{' '}
                            {gatewayStatus.spool.max_history_entries}
                          </dd>
                        </div>
                      </>
                    )}
                  </dl>
                </section>

                <div className="gateway-section">
                  <form
                    className="gateway-peer-form"
                    onSubmit={(e) => void handleRegisterGatewayPeer(e)}
                    aria-label="Register runtime gateway peer"
                  >
                    <div className="gateway-peer-field">
                      <label htmlFor="gateway-peer-ae">AE Title</label>
                      <input
                        id="gateway-peer-ae"
                        type="text"
                        value={gatewayNewPeerAe}
                        onChange={(e) => setGatewayNewPeerAe(e.target.value)}
                        placeholder="AI_ROUTER"
                        maxLength={16}
                        disabled={!canAdmin || gatewayPeerSaving}
                      />
                    </div>
                    <div className="gateway-peer-field gateway-peer-field-endpoint">
                      <label htmlFor="gateway-peer-endpoint">Endpoint URI</label>
                      <input
                        id="gateway-peer-endpoint"
                        type="text"
                        value={gatewayNewPeerEndpoint}
                        onChange={(e) => setGatewayNewPeerEndpoint(e.target.value)}
                        placeholder="host:port, tls://host:port, or stows://..."
                        disabled={!canAdmin || gatewayPeerSaving}
                      />
                    </div>
                    <button
                      type="submit"
                      className="btn btn-primary gateway-action-btn"
                      disabled={!canAdmin || gatewayPeerSaving}
                      title={!canAdmin ? 'Requires admin role' : 'Register durable runtime peer'}
                    >
                      {gatewayPeerSaving ? 'Saving...' : 'Add Peer'}
                    </button>
                  </form>
                  <form
                    className="gateway-peer-form"
                    onSubmit={(e) => void handleSaveCallingAes(e)}
                    aria-label="Update allowed calling AE titles"
                  >
                    <div className="gateway-peer-field gateway-peer-field-endpoint">
                      <label htmlFor="gateway-calling-aes">
                        Allowed Calling AEs (comma-separated)
                      </label>
                      <input
                        id="gateway-calling-aes"
                        type="text"
                        value={callingAesInput}
                        onChange={(e) => setCallingAesInput(e.target.value)}
                        placeholder="CT_01, MR_02 (empty allows any)"
                        disabled={!canAdmin || callingAesSaving}
                      />
                    </div>
                    <button
                      type="submit"
                      className="btn gateway-action-btn"
                      disabled={!canAdmin || callingAesSaving}
                      title={!canAdmin ? 'Requires admin role' : 'Save runtime calling-AE allowlist'}
                    >
                      {callingAesSaving ? 'Saving...' : 'Save Calling AEs'}
                    </button>
                  </form>
                  {gatewayStatus.peers.length === 0 ? (
                    <p className="study-meta">
                      No outbound DIMSE or STOW-RS peers configured (<code>--dimse-move-dest</code>).
                    </p>
                  ) : (
                    <div
                      tabIndex={0}
                      role="region"
                      aria-labelledby="gateway-peers-caption"
                      className="sql-table-wrap responsive-table-wrap scroller"
                    >
                      <table className="sql-table responsive-gateway-table">
                        <caption id="gateway-peers-caption">
                          Configured Outbound &amp; Prefetch Peers
                        </caption>
                        <thead>
                          <tr>
                            <th scope="col">AE / Alias</th>
                            <th scope="col">Protocol</th>
                            <th scope="col">Endpoint</th>
                            <th scope="col">Prefetch</th>
                            <th scope="col">Health</th>
                          </tr>
                        </thead>
                        <tbody>
                          {gatewayStatus.peers.map((peer) => {
                            const probe = gatewayPeerResults[peer.ae_title];
                            const isTesting = Boolean(gatewayPeerTesting[peer.ae_title]);
                            return (
                              <tr key={peer.ae_title}>
                                <th scope="row">{peer.ae_title}</th>
                                <td>
                                  <span
                                    className={
                                      peer.tls_enabled
                                        ? 'gateway-proto-badge gateway-proto-tls'
                                        : 'gateway-proto-badge'
                                    }
                                  >
                                    {protoLabel(peer.protocol)}
                                  </span>
                                </td>
                                <td>
                                  <code>{peer.endpoint}</code>
                                </td>
                                <td>{peer.supports_prefetch ? 'Yes' : 'Route only'}</td>
                                <td>
                                  <div className="gateway-peer-health">
                                    <button
                                      type="button"
                                      className="btn gateway-action-btn"
                                      disabled={!canAdmin || isTesting}
                                      title={
                                        !canAdmin
                                          ? 'Requires admin role'
                                          : `Test ${peer.ae_title} connectivity`
                                      }
                                      aria-label={`Test peer ${peer.ae_title}`}
                                      onClick={() => void handleTestGatewayPeer(peer.ae_title)}
                                    >
                                      {isTesting ? 'Testing...' : 'Test'}
                                    </button>
                                    {probe && (
                                      <span
                                        className={
                                          probe.ok
                                            ? 'gateway-probe-badge gateway-probe-ok'
                                            : 'gateway-probe-badge gateway-probe-fail'
                                        }
                                        title={probe.detail}
                                      >
                                        {probe.ok
                                          ? `Pass · ${probe.latency_ms}ms`
                                          : `Fail · ${probe.latency_ms}ms`}
                                      </span>
                                    )}
                                    <button
                                      type="button"
                                      className={
                                        peer.has_egress_policy
                                          ? 'btn gateway-action-btn gateway-policy-active'
                                          : 'btn gateway-action-btn'
                                      }
                                      aria-label={`Edit policy for ${peer.ae_title}`}
                                      onClick={() => void handleOpenPolicyEditor(peer.ae_title)}
                                    >
                                      {peer.has_egress_policy ? 'Policy (On)' : 'Policy'}
                                    </button>
                                    {peer.removable && (
                                      <button
                                        type="button"
                                        className="btn gateway-action-btn gateway-remove-btn"
                                        disabled={
                                          !canAdmin || Boolean(gatewayPeerDeleting[peer.ae_title])
                                        }
                                        title={
                                          !canAdmin
                                            ? 'Requires admin role'
                                            : `Remove runtime peer ${peer.ae_title}`
                                        }
                                        aria-label={`Remove peer ${peer.ae_title}`}
                                        onClick={() => void handleDeleteGatewayPeer(peer.ae_title)}
                                      >
                                        {gatewayPeerDeleting[peer.ae_title]
                                          ? 'Removing...'
                                          : 'Remove'}
                                      </button>
                                    )}
                                  </div>
                                </td>
                              </tr>
                            );
                          })}
                        </tbody>
                      </table>
                    </div>
                  )}
                  {editingPolicyAe && (
                    <section
                      className="gateway-panel-card"
                      aria-label={`Egress policy editor for ${editingPolicyAe}`}
                    >
                      <div className="gateway-panel-header">
                        <h3 className="acq-inspector-title">
                          Egress Policy: {editingPolicyAe}
                        </h3>
                        <button
                          type="button"
                          className="btn gateway-action-btn"
                          onClick={() => setEditingPolicyAe(null)}
                        >
                          Close Policy
                        </button>
                      </div>
                      <form
                        className="gateway-policy-form"
                        onSubmit={(e) => void handleSavePeerPolicy(e)}
                      >
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-policy-ts">Target Transfer Syntax</label>
                          <select
                            id="gateway-policy-ts"
                            value={policyTransferSyntax}
                            onChange={(e) => setPolicyTransferSyntax(e.target.value)}
                            disabled={!canAdmin || policyBusy}
                          >
                            <option value="">Keep original</option>
                            <option value="1.2.840.10008.1.2.1">Explicit VR Little Endian</option>
                            <option value="1.2.840.10008.1.2">Implicit VR Little Endian</option>
                            <option value="1.2.840.10008.1.2.1.99">Deflated Explicit VR LE</option>
                            <option value="1.2.840.10008.1.2.5">RLE Lossless</option>
                          </select>
                        </div>
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-policy-strip-tags">
                            Strip Tags (comma-separated hex)
                          </label>
                          <input
                            id="gateway-policy-strip-tags"
                            type="text"
                            value={policyStripTagsInput}
                            onChange={(e) => setPolicyStripTagsInput(e.target.value)}
                            placeholder="00081010, 00101040"
                            disabled={!canAdmin || policyBusy}
                          />
                        </div>
                        <div className="gateway-peer-field gateway-policy-field-full">
                          <label htmlFor="gateway-policy-overrides">
                            Tag Overrides (one GGGGEEEE=VALUE per line)
                          </label>
                          <textarea
                            id="gateway-policy-overrides"
                            rows={2}
                            value={policyTagOverridesInput}
                            onChange={(e) => setPolicyTagOverridesInput(e.target.value)}
                            placeholder="00080080=ARCHIVE HOSPITAL"
                            disabled={!canAdmin || policyBusy}
                          />
                        </div>
                        <div className="gateway-policy-field-full">
                          <label className="gateway-policy-checkbox" htmlFor="gateway-policy-strip-private">
                            <input
                              id="gateway-policy-strip-private"
                              type="checkbox"
                              checked={policyStripPrivate}
                              onChange={(e) => setPolicyStripPrivate(e.target.checked)}
                              disabled={!canAdmin || policyBusy}
                            />
                            Strip odd-group private tags on egress
                          </label>
                        </div>
                        <div className="gateway-policy-actions gateway-policy-field-full">
                          <button
                            type="submit"
                            className="btn btn-primary gateway-action-btn"
                            disabled={!canAdmin || policyBusy}
                          >
                            {policyBusy ? 'Saving...' : 'Save Policy'}
                          </button>
                          {policyConfigured && (
                            <button
                              type="button"
                              className="btn gateway-action-btn gateway-remove-btn"
                              disabled={!canAdmin || policyBusy}
                              onClick={() => void handleDeletePeerPolicy()}
                            >
                              Remove Policy
                            </button>
                          )}
                        </div>
                      </form>
                    </section>
                  )}
                </div>

                {outboundStatus && (
                  <section className="gateway-section" aria-label="Outbound Writeback Queue">
                    <h3 className="acq-inspector-title">Outbound Writeback Queue</h3>
                    {!outboundStatus.enabled ? (
                      <p className="study-meta">Outbound writeback queue is disabled.</p>
                    ) : (
                      <>
                        <div className="analytics-kpis">
                          <div className="analytics-kpi-card">
                            <span className="analytics-kpi-label">Pending</span>
                            <strong className="analytics-kpi-value">{outboundStatus.pending}</strong>
                          </div>
                          <div className="analytics-kpi-card">
                            <span className="analytics-kpi-label">Retrying</span>
                            <strong className="analytics-kpi-value">{outboundStatus.retrying}</strong>
                          </div>
                          <div className="analytics-kpi-card">
                            <span className="analytics-kpi-label">Delivered</span>
                            <strong className="analytics-kpi-value">{outboundStatus.delivered}</strong>
                          </div>
                          <div className="analytics-kpi-card">
                            <span className="analytics-kpi-label">Dead Letter</span>
                            <strong className="analytics-kpi-value">{outboundStatus.dead_letter}</strong>
                          </div>
                        </div>
                        {outboundStatus.recent_jobs.length === 0 ? (
                          <p className="study-meta">No outbound writeback jobs recorded.</p>
                        ) : (
                          <div
                            tabIndex={0}
                            role="region"
                            aria-labelledby="gateway-outbound-caption"
                            className="sql-table-wrap responsive-table-wrap scroller"
                          >
                            <table className="sql-table">
                              <caption id="gateway-outbound-caption">
                                Recent Outbound Writeback Jobs (Zero-PHI)
                              </caption>
                              <thead>
                                <tr>
                                  <th scope="col">Job ID</th>
                                  <th scope="col">Study Hash</th>
                                  <th scope="col">Dest AE</th>
                                  <th scope="col">Transport</th>
                                  <th scope="col">State</th>
                                  <th scope="col">Attempts</th>
                                  <th scope="col">Action</th>
                                </tr>
                              </thead>
                              <tbody>
                                {outboundStatus.recent_jobs.map((job) => (
                                  <tr key={job.job_id}>
                                    <th scope="row">
                                      <code>{job.job_id.slice(0, 14)}</code>
                                    </th>
                                    <td>
                                      <code>{job.study_uid_sha256.slice(0, 12)}</code>
                                    </td>
                                    <td>{job.destination_ae}</td>
                                    <td>{job.transport === 'stow_rs' ? 'STOW-RS' : 'C-STORE'}</td>
                                    <td>
                                      <span
                                        className={
                                          job.state === 'dead_letter'
                                            ? 'gateway-state-badge gateway-state-dead-letter'
                                            : job.state === 'delivered'
                                              ? 'gateway-state-badge gateway-state-delivered'
                                              : 'gateway-state-badge'
                                        }
                                        title={job.last_error ?? undefined}
                                      >
                                        {job.state}
                                      </span>
                                    </td>
                                    <td>
                                      {job.attempts} / {job.max_attempts}
                                    </td>
                                    <td>
                                      {job.state === 'dead_letter' ? (
                                        <button
                                          type="button"
                                          className="btn gateway-action-btn"
                                          disabled={!canAdmin || Boolean(outboundRetrying[job.job_id])}
                                          aria-label={`Retry outbound job ${job.job_id}`}
                                          onClick={() => void handleRetryOutboundJob(job.job_id)}
                                        >
                                          {outboundRetrying[job.job_id] ? 'Retrying...' : 'Retry'}
                                        </button>
                                      ) : (
                                        '—'
                                      )}
                                    </td>
                                  </tr>
                                ))}
                              </tbody>
                            </table>
                          </div>
                        )}
                      </>
                    )}
                  </section>
                )}

                <section className="gateway-section" aria-label="Modality Worklist Query">
                  <h3 className="acq-inspector-title">Modality Worklist (MWL) Query</h3>
                  {gatewayStatus.peers.filter((p) => p.supports_prefetch).length === 0 ? (
                    <p className="study-meta">
                      Register a DIMSE peer to execute Modality Worklist C-FIND queries.
                    </p>
                  ) : (
                    <>
                      <form
                        className="gateway-mwl-form"
                        onSubmit={(e) => void handleQueryMwl(e)}
                      >
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-mwl-source">Source AE</label>
                          <select
                            id="gateway-mwl-source"
                            value={mwlSourceAe}
                            onChange={(e) => setMwlSourceAe(e.target.value)}
                            disabled={mwlBusy}
                          >
                            {gatewayStatus.peers
                              .filter((p) => p.supports_prefetch)
                              .map((p) => (
                                <option key={p.ae_title} value={p.ae_title}>
                                  {p.ae_title}
                                </option>
                              ))}
                          </select>
                        </div>
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-mwl-modality">Modality</label>
                          <input
                            id="gateway-mwl-modality"
                            type="text"
                            value={mwlModality}
                            onChange={(e) => setMwlModality(e.target.value)}
                            placeholder="CT"
                            disabled={mwlBusy}
                          />
                        </div>
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-mwl-date">Date (YYYYMMDD)</label>
                          <input
                            id="gateway-mwl-date"
                            type="text"
                            value={mwlDate}
                            onChange={(e) => setMwlDate(e.target.value)}
                            placeholder="20261230"
                            disabled={mwlBusy}
                          />
                        </div>
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-mwl-accession">Accession #</label>
                          <input
                            id="gateway-mwl-accession"
                            type="text"
                            value={mwlAccession}
                            onChange={(e) => setMwlAccession(e.target.value)}
                            placeholder="ACC-123"
                            disabled={mwlBusy}
                          />
                        </div>
                        <div className="gateway-peer-field">
                          <label htmlFor="gateway-mwl-patient">Patient ID</label>
                          <input
                            id="gateway-mwl-patient"
                            type="text"
                            value={mwlPatientId}
                            onChange={(e) => setMwlPatientId(e.target.value)}
                            placeholder="PAT-001"
                            disabled={mwlBusy}
                          />
                        </div>
                        <button
                          type="submit"
                          className="btn btn-primary gateway-action-btn"
                          disabled={mwlBusy}
                        >
                          {mwlBusy ? 'Querying...' : 'Query MWL'}
                        </button>
                      </form>
                      {mwlResult && mwlResult.items.length > 0 && (
                        <div
                          tabIndex={0}
                          role="region"
                          aria-labelledby="gateway-mwl-caption"
                          className="sql-table-wrap responsive-table-wrap scroller"
                        >
                          <table className="sql-table">
                            <caption id="gateway-mwl-caption">
                              MWL Results from {mwlResult.source_ae} ({mwlResult.count})
                            </caption>
                            <thead>
                              <tr>
                                <th scope="col">Patient ID</th>
                                <th scope="col">Accession</th>
                                <th scope="col">Modality</th>
                                <th scope="col">Scheduled</th>
                                <th scope="col">Station AE</th>
                                <th scope="col">Procedure</th>
                              </tr>
                            </thead>
                            <tbody>
                              {mwlResult.items.map((item, idx) => (
                                <tr key={`${item.accession_number ?? ''}-${item.study_uid_sha256 ?? idx}`}>
                                  <th scope="row">{item.patient_id ?? '—'}</th>
                                  <td>{item.accession_number ?? '—'}</td>
                                  <td>{item.modality ?? '—'}</td>
                                  <td>
                                    {item.scheduled_start_date ?? '—'}{' '}
                                    {item.scheduled_start_time ?? ''}
                                  </td>
                                  <td>{item.scheduled_station_ae ?? '—'}</td>
                                  <td>
                                    {item.requested_procedure_description ??
                                      item.scheduled_procedure_step_description ??
                                      '—'}
                                  </td>
                                </tr>
                              ))}
                            </tbody>
                          </table>
                        </div>
                      )}
                    </>
                  )}
                </section>

                {gatewayStatus.spool.inflight_studies.length > 0 && (
                  <div className="gateway-section">
                    <div className="gateway-inflight-toolbar">
                      <span className="study-meta">
                        {gatewayStatus.spool.inflight_studies.length} inflight{' '}
                        {gatewayStatus.spool.inflight_studies.length === 1 ? 'study' : 'studies'}
                      </span>
                      <button
                        type="button"
                        className="btn gateway-action-btn"
                        disabled={!canAdmin || gatewayFlushing}
                        title={
                          !canAdmin
                            ? 'Requires admin role'
                            : 'Force-assemble all inflight spooled studies now'
                        }
                        onClick={() => void handleFlushGatewaySpool()}
                      >
                        {gatewayFlushing ? 'Flushing...' : 'Flush All'}
                      </button>
                    </div>
                    <div
                      tabIndex={0}
                      role="region"
                      aria-labelledby="gateway-inflight-caption"
                      className="sql-table-wrap responsive-table-wrap scroller"
                    >
                      <table className="sql-table responsive-gateway-inflight-table">
                        <caption id="gateway-inflight-caption">
                          Active Inflight Spool Studies (Zero-PHI)
                        </caption>
                        <thead>
                          <tr>
                            <th scope="col">Study Hash</th>
                            <th scope="col">SOPs</th>
                            <th scope="col">Assocs</th>
                            <th scope="col">Age / Idle</th>
                            <th scope="col">Calling AEs</th>
                            <th scope="col">Action</th>
                          </tr>
                        </thead>
                        <tbody>
                          {gatewayStatus.spool.inflight_studies.map((s) => (
                            <tr key={s.study_uid_sha256}>
                              <th scope="row">
                                <code>{s.study_uid_sha256.slice(0, 16)}</code>
                              </th>
                              <td>{s.sop_count}</td>
                              <td>{s.released ? 'released' : s.active_associations}</td>
                              <td>
                                {s.age_ms}ms / {s.idle_ms}ms
                              </td>
                              <td>{s.calling_aes.join(', ') || '—'}</td>
                              <td>
                                <button
                                  type="button"
                                  className="btn gateway-action-btn"
                                  disabled={!canAdmin || gatewayFlushing}
                                  title={
                                    !canAdmin
                                      ? 'Requires admin role'
                                      : 'Force-assemble this inflight study now'
                                  }
                                  aria-label={`Flush study ${s.study_uid_sha256.slice(0, 16)}`}
                                  onClick={() =>
                                    void handleFlushGatewaySpool(s.study_uid_sha256)
                                  }
                                >
                                  Flush
                                </button>
                              </td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  </div>
                )}

                <div className="gateway-section">
                  {gatewayStatus.spool.recent_assemblies.length === 0 ? (
                    <p className="study-meta">
                      No recent spool assemblies recorded in this server session.
                    </p>
                  ) : (
                    <div
                      tabIndex={0}
                      role="region"
                      aria-labelledby="gateway-recent-caption"
                      className="sql-table-wrap responsive-table-wrap scroller"
                    >
                      <table className="sql-table responsive-gateway-recent-table">
                        <caption id="gateway-recent-caption">
                          Recent Assembled Studies (Zero-PHI)
                        </caption>
                        <thead>
                          <tr>
                            <th scope="col">Study Hash</th>
                            <th scope="col">Mode</th>
                            <th scope="col">SOPs</th>
                            <th scope="col">Series</th>
                            <th scope="col">Modalities</th>
                            <th scope="col">Calling AEs</th>
                            <th scope="col">Receives</th>
                          </tr>
                        </thead>
                        <tbody>
                          {gatewayStatus.spool.recent_assemblies.map((item) => (
                            <tr key={`${item.study_uid_sha256}-${item.assembled_at_micros}`}>
                              <th scope="row">
                                <code>{item.study_uid_sha256.slice(0, 16)}</code>
                              </th>
                              <td>{item.ingest_mode}</td>
                              <td>{item.sop_count}</td>
                              <td>{item.series_count}</td>
                              <td>{item.modalities.join(', ') || '—'}</td>
                              <td>{item.calling_aes.join(', ') || '—'}</td>
                              <td>
                                {item.receive_count}
                                {item.is_duplicate_resend ? ' (resend)' : ''}
                              </td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  )}
                </div>
              </>
            );
          })()}
        </div>
      </dialog>
    </div>
  );
}
export default App;
