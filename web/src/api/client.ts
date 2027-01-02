import { wrapDicomInMultipartRelated } from '../cornerstone/measurements';

export interface SeriesSummary {
  study_instance_uid: string;
  series_instance_uid: string;
  patient_id: string;
  patient_name: string;
  accession_number: string;
  study_date: string;
  study_description: string;
  modality: string;
  body_part_examined: string;
  series_number: number;
  series_description: string;
  instance_count: number;
  frame_count: number;
  rows: number;
  columns: number;
  spacing_x_mm: number;
  spacing_y_mm: number;
  spacing_z_mm: number;
  window_center_default: number;
  window_width_default: number;
  is_volumetric: boolean;
  sr_text: string;
  cohort_tags?: string[];
  thumbnail_url: string | null;
  score: number | null;
  study_time?: string | null;
  institution_name?: string | null;
  station_name?: string | null;
  device_serial_number?: string | null;
  manufacturer?: string | null;
  manufacturer_model_name?: string | null;
  scanner_software_version?: string | null;
  protocol_name?: string | null;
  convolution_kernel?: string | null;
  reconstruction_method?: string | null;
  slice_thickness_mm?: number | null;
  ctdi_vol?: number | null;
  referenced_series_uids?: string[];
}

export interface StudySummary {
  study_instance_uid: string;
  patient_id: string;
  patient_name: string;
  accession_number: string;
  study_date: string;
  study_description: string;
  modalities: string[];
  max_score: number | null;
  series: SeriesSummary[];
}

export interface FrameDescriptor {
  sop_instance_uid: string;
  sop_class_uid: string;
  instance_number: number;
  frame_number: number;
  slice_sort_index: number;
  rows: number;
  columns: number;
  window_center: number;
  window_width: number;
  slice_location: number;
  ipp_z: number;
  transfer_syntax_uid: string;
}

export type SearchMode = 'hybrid' | 'bm25' | 'vector';

export interface SimilarFrameHit {
  study_instance_uid: string;
  series_instance_uid: string;
  sop_instance_uid: string;
  frame_number: number;
  slice_sort_index: number;
  instance_number: number;
  slice_location: number;
  ipp_z: number;
  modality: string;
  series_description: string;
  patient_name: string;
  similarity: number;
  distance: number;
}

export interface SegmentDescriptor {
  segment_number: number;
  segment_label: string;
  segment_description: string;
  color_rgba: [number, number, number, number];
}

export interface SegFrameMapping {
  seg_frame_number: number;
  segment_number: number;
  referenced_sop_instance_uid: string | null;
  ipp: [number, number, number];
}

export interface SegmentationMetadata {
  seg_series_instance_uid: string;
  seg_sop_instance_uid: string;
  series_description: string;
  segmentation_type: string;
  referenced_series_uid: string | null;
  rows: number;
  columns: number;
  segments: SegmentDescriptor[];
  frames: SegFrameMapping[];
}

export interface DatasetStats {
  exists: boolean;
  version: number;
  row_count: number;
  fragment_count: number;
  storage_version: string;
  indexes: string[];
}

export interface EmbeddingProvenance {
  active_embedder: string;
  series_by_model: Record<string, number>;
  frames_by_model: Record<string, number>;
  stale_series_count: number;
  stale_frames_count: number;
}

export interface SearchFacetFilters {
  bodyPart?: string;
  studyDateFrom?: string;
  studyDateTo?: string;
  patientId?: string;
  tag?: string;
  manufacturer?: string;
  institution?: string;
  protocol?: string;
  kernel?: string;
  maxSliceThicknessMm?: number | string;
  maxCtdiVol?: number | string;
}

export interface UpdateSeriesTagsResponse {
  study_instance_uid: string;
  series_instance_uid: string;
  cohort_tags: string[];
}

export interface BulkTagSeriesTarget {
  study_instance_uid: string;
  series_instance_uid: string;
}

export interface BulkTagRequest {
  series: BulkTagSeriesTarget[];
  add_tags?: string[];
  remove_tags?: string[];
}

export interface BulkTagReport {
  series_matched: number;
  series_updated: number;
  series_missing: number;
  series_version: number;
  added_tags: string[];
  removed_tags: string[];
}

export function parseTagListInput(raw: string): string[] {
  const unique = new Set<string>();
  for (const part of raw.split(/[\s,|]+/)) {
    const cleaned = part.trim().toLowerCase();
    if (cleaned) {
      unique.add(cleaned);
    }
  }
  return Array.from(unique).sort();
}

export async function bulkUpdateSeriesTags(req: BulkTagRequest): Promise<BulkTagReport> {
  const res = await apiFetch('/api/tags/bulk', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const msg = await res.text();
    throw new Error(`Bulk tag update failed (${res.status}): ${msg}`);
  }
  return (await res.json()) as BulkTagReport;
}

export interface VisualSearchQueryInfo {
  source_kind: string;
  width: number;
  height: number;
  text_hint: string;
  modality: string | null;
}

export interface VisualSearchResponse {
  embedder: string;
  query: VisualSearchQueryInfo;
  hits: SimilarFrameHit[];
}

export type ApiRole = 'read' | 'annotate' | 'admin';

export interface StoreStats {
  data_dir: string;
  storage_uri?: string;
  embedder?: string;
  cache_hits_series?: number;
  cache_hits_frames?: number;
  deidentify_enabled?: boolean;
  auth_enabled?: boolean;
  oidc_enabled?: boolean;
  rbac_enabled?: boolean;
  current_role?: ApiRole;
  audit_sink_enabled?: boolean;
  allow_directory_ingest?: boolean;
  dimse_enabled?: boolean;
  dimse_ae_title?: string | null;
  dimse_port?: number | null;
  dimse_tls_enabled?: boolean;
  dimse_outbound_tls_enabled?: boolean;
  dimse_move_destinations?: string[];
  webhooks_configured?: number;
  ups_auto_enqueue?: boolean;
  ups_open_workitems?: number;
  prefetch_enabled?: boolean;
  prefetch_source_ae?: string | null;
  blob_v2_kind_sample: string | null;
  blob_v2_inline_threshold_bytes: number;
  series_dataset: DatasetStats;
  frames_dataset: DatasetStats;
  embedding_provenance?: EmbeddingProvenance;
  available_body_parts?: string[];
  available_tags?: string[];
  available_manufacturers?: string[];
  available_institutions?: string[];
  available_protocols?: string[];
  available_kernels?: string[];
}

export interface IngestReport {
  series_ingested: number;
  frames_ingested: number;
  study_uids: string[];
}

export interface DeleteStudyReport {
  study_instance_uid: string;
  series_deleted: number;
  frames_deleted: number;
}

export interface DeleteSeriesReport {
  study_instance_uid: string;
  series_instance_uid: string;
  series_deleted: number;
  frames_deleted: number;
}

export interface DatasetVersionInfo {
  version: number;
  timestamp: string;
  metadata: Record<string, string>;
}

export interface DatasetVersionsReport {
  series_latest_version: number;
  frames_latest_version: number;
  series: DatasetVersionInfo[];
  frames: DatasetVersionInfo[];
}

export type CohortScope = 'series' | 'frames';
export type CohortExportFormat = 'csv' | 'ndjson' | 'json' | 'parquet' | 'arrow';

export interface CohortExportOptions {
  scope: CohortScope;
  format: CohortExportFormat;
  version?: number | null;
  modality?: string;
  studyUid?: string;
  tag?: string;
  limit?: number | null;
}

export interface CohortExportDownload {
  blob: Blob;
  filename: string;
  datasetVersion: string | null;
  contentType: string;
}

export interface DatasetMaintenanceStats {
  exists: boolean;
  version: number;
  row_count: number;
  fragment_count: number;
  fragments_removed: number;
  fragments_added: number;
  files_removed: number;
  files_added: number;
  old_versions_removed: number;
  bytes_removed: number;
  data_files_removed: number;
  deletion_files_removed: number;
  index_files_removed: number;
}

export interface MaintenanceReport {
  series: DatasetMaintenanceStats;
  frames: DatasetMaintenanceStats;
}

export interface ReembedOptions {
  study_uid?: string | null;
  batch_size?: number;
  only_stale?: boolean;
}

export interface ReembedReport {
  embedder: string;
  study_uid: string | null;
  series_reembedded: number;
  frames_reembedded: number;
  series_skipped?: number;
  frames_skipped?: number;
  series_version: number;
  frames_version: number;
  duration_ms: number;
}

export type JobKind = 'reembed' | 'compact';
export type JobStatus = 'queued' | 'running' | 'succeeded' | 'failed' | 'cancelled';

export interface JobProgress {
  phase: string;
  completed: number;
  total: number;
  percent: number | null;
}

export interface JobRecord {
  id: string;
  kind: JobKind;
  status: JobStatus;
  created_at_ms: number;
  started_at_ms: number | null;
  finished_at_ms: number | null;
  progress: JobProgress;
  result: unknown;
  error: string | null;
}

export interface JobListResponse {
  jobs: JobRecord[];
  active_count: number;
}

export interface MeasurementSrInput {
  tool: 'Length' | 'Bidirectional' | 'EllipticalROI';
  label: string;
  sop_instance_uid: string | null;
  frame_number: number | null;
  slice_z_mm: number | null;
  length_mm: number | null;
  width_mm: number | null;
  area_mm2: number | null;
  mean_hu: number | null;
  std_dev_hu: number | null;
  unit: string | null;
  points_world: [number, number, number][];
}

export interface MeasurementSrRequest {
  series_description?: string;
  findings_note?: string;
  measurements: MeasurementSrInput[];
  deidentify?: boolean;
}

export interface MeasurementSrResponse {
  study_instance_uid: string;
  series_instance_uid: string;
  sop_instance_uid: string;
  sr_text: string;
  series_ingested: number;
  frames_ingested: number;
  study_uids: string[];
}

export class ApiUnauthorizedError extends Error {
  constructor(message = 'Authentication required (missing or invalid bearer token)') {
    super(message);
    this.name = 'ApiUnauthorizedError';
  }
}

export class ApiForbiddenError extends Error {
  constructor(message = 'Forbidden: insufficient role for this action') {
    super(message);
    this.name = 'ApiForbiddenError';
  }
}

export type ApiFetchImpl = (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>;

export interface ApiClientConfig {
  fetchImpl?: ApiFetchImpl | null;
  baseUrl?: string | null;
  getHeaders?: (() => Record<string, string> | Promise<Record<string, string>>) | null;
  withCredentials?: boolean;
}

// Strictly in-memory bearer token and runtime client overrides (Zero Browser Storage: never persisted)
let inMemoryAuthToken: string | null = null;
let configuredFetchImpl: ApiFetchImpl | null = null;
let configuredBaseUrl = '';
let configuredGetHeaders:
  | (() => Record<string, string> | Promise<Record<string, string>>)
  | null = null;
let configuredWithCredentials = false;

export function configureApiClient(config: ApiClientConfig): void {
  if ('fetchImpl' in config) {
    configuredFetchImpl = config.fetchImpl ?? null;
  }
  if ('baseUrl' in config) {
    configuredBaseUrl = config.baseUrl?.trim().replace(/\/+$/, '') ?? '';
  }
  if ('getHeaders' in config) {
    configuredGetHeaders = config.getHeaders ?? null;
  }
  if (typeof config.withCredentials === 'boolean') {
    configuredWithCredentials = config.withCredentials;
  }
}

export function resetApiClientConfig(): void {
  configuredFetchImpl = null;
  configuredBaseUrl = '';
  configuredGetHeaders = null;
  configuredWithCredentials = false;
}

export function getApiBaseUrl(): string {
  return configuredBaseUrl;
}

export function getCornerstoneWithCredentials(): boolean {
  return configuredWithCredentials;
}

export function resolveApiUrl(input: string): string {
  if (/^(https?:)?\/\//i.test(input) || !configuredBaseUrl) {
    return input;
  }
  const path = input.startsWith('/') ? input : `/${input}`;
  return `${configuredBaseUrl}${path}`;
}

export function resolveApiOrigin(origin: string): string {
  const cleanOrigin = origin.trim().replace(/\/+$/, '');
  if (!configuredBaseUrl) {
    return cleanOrigin;
  }
  if (/^https?:\/\//i.test(configuredBaseUrl)) {
    return configuredBaseUrl;
  }
  if (configuredBaseUrl.startsWith('//')) {
    try {
      const parsed = new URL(cleanOrigin);
      return `${parsed.protocol}${configuredBaseUrl}`;
    } catch {
      return configuredBaseUrl;
    }
  }
  const suffix = configuredBaseUrl.startsWith('/') ? configuredBaseUrl : `/${configuredBaseUrl}`;
  return `${cleanOrigin}${suffix}`;
}

export function setAuthToken(token: string | null): void {
  const trimmed = token?.trim() ?? '';
  inMemoryAuthToken = trimmed.length > 0 ? trimmed : null;
}

export function getAuthToken(): string | null {
  return inMemoryAuthToken;
}

export function getAuthHeaders(): Record<string, string> {
  return inMemoryAuthToken ? { Authorization: `Bearer ${inMemoryAuthToken}` } : {};
}

export async function getCornerstoneBeforeSendHeaders(): Promise<Record<string, string>> {
  const dynamicHeaders = configuredGetHeaders ? await configuredGetHeaders() : {};
  return {
    ...dynamicHeaders,
    ...getAuthHeaders(),
  };
}

export async function apiFetch(input: string, init: RequestInit = {}): Promise<Response> {
  const headers = new Headers(init.headers);
  const dynamicHeaders = configuredGetHeaders ? await configuredGetHeaders() : {};
  for (const [k, v] of Object.entries(dynamicHeaders)) {
    headers.set(k, v);
  }
  const auth = getAuthHeaders();
  for (const [k, v] of Object.entries(auth)) {
    headers.set(k, v);
  }
  const resolvedInput = resolveApiUrl(input);
  const fetchFn = configuredFetchImpl ?? fetch;
  const res = await fetchFn(resolvedInput, { ...init, headers });
  if (res.status === 401) {
    throw new ApiUnauthorizedError();
  }
  if (res.status === 403) {
    let detail = 'Forbidden: insufficient role for this action';
    try {
      const text = await res.text();
      if (text) {
        try {
          const parsed = JSON.parse(text) as { error?: string };
          detail = parsed.error || text;
        } catch {
          detail = text;
        }
      }
    } catch {
      // keep default detail
    }
    throw new ApiForbiddenError(detail);
  }
  return res;
}

export interface WindowPreset {
  id: string;
  label: string;
  wc: number | null;
  ww: number | null;
}

export const WINDOW_PRESETS: WindowPreset[] = [
  { id: 'auto', label: 'Auto (DICOM)', wc: null, ww: null },
  { id: 'lung', label: 'Lung (-600/1500)', wc: -600, ww: 1500 },
  { id: 'soft', label: 'Soft (40/400)', wc: 40, ww: 400 },
  { id: 'bone', label: 'Bone (300/1500)', wc: 300, ww: 1500 },
  { id: 'brain', label: 'Brain (40/80)', wc: 40, ww: 80 },
];

export const MR_WINDOW_PRESETS: WindowPreset[] = [
  { id: 'auto', label: 'Auto (DICOM)', wc: null, ww: null },
  { id: 'mr-brain', label: 'MR Brain (420/850)', wc: 420, ww: 850 },
  { id: 'mr-contrast', label: 'MR Contrast (350/500)', wc: 350, ww: 500 },
  { id: 'mr-wide', label: 'MR Wide (600/1600)', wc: 600, ww: 1600 },
];

export function getPresetsForModality(modality: string | undefined): WindowPreset[] {
  return modality?.trim().toUpperCase() === 'MR' ? MR_WINDOW_PRESETS : WINDOW_PRESETS;
}

export function computeVoiRange(wc: number, ww: number): { lower: number; upper: number } {
  const safeCenter = Number.isFinite(wc) ? wc : 40;
  const safeWidth = Number.isFinite(ww) ? Math.max(ww, 1) : 400;
  return {
    lower: safeCenter - safeWidth / 2,
    upper: safeCenter + safeWidth / 2,
  };
}

export function buildSearchUrl(
  query: string,
  modality: string,
  mode: SearchMode = 'hybrid',
  filters?: SearchFacetFilters,
): string {
  const params = new URLSearchParams();
  const trimmed = query.trim();
  if (trimmed) {
    params.set('q', trimmed);
  }
  if (modality && modality !== 'ALL') {
    params.set('modality', modality);
  }
  if (mode !== 'hybrid') {
    params.set('mode', mode);
  }
  const bodyPart = filters?.bodyPart?.trim() ?? '';
  if (bodyPart && bodyPart.toUpperCase() !== 'ALL') {
    params.set('body_part', bodyPart);
  }
  const dateFrom = filters?.studyDateFrom?.trim() ?? '';
  if (dateFrom) {
    params.set('study_date_from', dateFrom);
  }
  const dateTo = filters?.studyDateTo?.trim() ?? '';
  if (dateTo) {
    params.set('study_date_to', dateTo);
  }
  const patientId = filters?.patientId?.trim() ?? '';
  if (patientId) {
    params.set('patient_id', patientId);
  }
  const tag = filters?.tag?.trim().toLowerCase() ?? '';
  if (tag) {
    params.set('tag', tag);
  }
  for (const [key, raw] of [
    ['manufacturer', filters?.manufacturer],
    ['institution', filters?.institution],
    ['protocol', filters?.protocol],
    ['kernel', filters?.kernel],
  ] as const) {
    const val = raw?.trim() ?? '';
    if (val && val.toUpperCase() !== 'ALL') {
      params.set(key, val);
    }
  }
  const parsePosNumber = (val?: number | string): number | null => {
    if (typeof val === 'number') {
      return Number.isFinite(val) && val > 0 ? val : null;
    }
    if (typeof val === 'string') {
      const trimmedNum = val.trim();
      if (!trimmedNum) return null;
      const parsed = Number(trimmedNum);
      return Number.isFinite(parsed) && parsed > 0 ? parsed : null;
    }
    return null;
  };
  const maxSlice = parsePosNumber(filters?.maxSliceThicknessMm);
  if (maxSlice !== null) {
    params.set('max_slice_thickness_mm', String(maxSlice));
  }
  const maxCtdi = parsePosNumber(filters?.maxCtdiVol);
  if (maxCtdi !== null) {
    params.set('max_ctdi_vol', String(maxCtdi));
  }
  const qs = params.toString();
  return qs ? `/api/search?${qs}` : '/api/search';
}

export function buildWadoImageId(
  origin: string,
  studyUid: string,
  seriesUid: string,
  sopUid: string,
  frameNumber: number,
): string {
  const base = origin.replace(/\/+$/, '');
  return `wadors:${base}/dicomweb/studies/${studyUid}/series/${seriesUid}/instances/${sopUid}/frames/${frameNumber}`;
}

export function buildWadoRsSeriesMetadataUrl(
  origin: string,
  studyUid: string,
  seriesUid: string,
): string {
  const base = origin.replace(/\/+$/, '');
  return `${base}/dicomweb/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/metadata`;
}

export function buildWadoUriInstanceUrl(
  origin: string,
  studyUid: string,
  seriesUid: string,
  sopUid: string,
  options?: { contentType?: string; frameNumber?: number },
): string {
  const base = origin.replace(/\/+$/, '');
  const params = new URLSearchParams({
    requestType: 'WADO',
    studyUID: studyUid,
    seriesUID: seriesUid,
    objectUID: sopUid,
  });
  if (options?.contentType) {
    params.set('contentType', options.contentType);
  }
  if (
    typeof options?.frameNumber === 'number' &&
    Number.isFinite(options.frameNumber) &&
    options.frameNumber >= 1
  ) {
    params.set('frameNumber', String(Math.floor(options.frameNumber)));
  }
  return `${base}/wado?${params.toString()}`;
}

export async function fetchStats(): Promise<StoreStats> {
  const res = await apiFetch('/api/stats');
  if (!res.ok) {
    throw new Error(`Stats failed: ${res.status}`);
  }
  return (await res.json()) as StoreStats;
}

export async function searchStudies(
  query: string,
  modality: string,
  mode: SearchMode = 'hybrid',
  filters?: SearchFacetFilters,
): Promise<StudySummary[]> {
  const res = await apiFetch(buildSearchUrl(query, modality, mode, filters));
  if (!res.ok) {
    if (res.status === 400) {
      const body = await res.text();
      throw new Error(`Invalid search filter: ${body}`);
    }
    throw new Error(`Search failed: ${res.status}`);
  }
  const data = (await res.json()) as { studies: StudySummary[] };
  return data.studies;
}

export async function searchByImage(
  file: File,
  opts?: {
    textHint?: string;
    modality?: string;
    limit?: number;
    includeSeg?: boolean;
  },
): Promise<VisualSearchResponse> {
  const form = new FormData();
  form.append('file', file, file.name || 'query-image.png');
  const hint = opts?.textHint?.trim() ?? '';
  if (hint) {
    form.append('text_hint', hint);
  }
  const mod = opts?.modality?.trim() ?? '';
  if (mod && mod.toUpperCase() !== 'ALL') {
    form.append('modality', mod);
  }
  if (typeof opts?.limit === 'number' && Number.isFinite(opts.limit) && opts.limit >= 1) {
    form.append('limit', String(Math.min(50, Math.floor(opts.limit))));
  }
  if (opts?.includeSeg) {
    form.append('include_seg', 'true');
  }
  const res = await apiFetch('/api/search/by-image', {
    method: 'POST',
    body: form,
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Visual search failed (${res.status}): ${body}`);
  }
  return (await res.json()) as VisualSearchResponse;
}

export async function seedPhantoms(): Promise<IngestReport> {
  const res = await apiFetch('/api/ingest/seed-phantoms', { method: 'POST' });
  if (!res.ok) {
    throw new Error(`Seed phantoms failed: ${res.status}`);
  }
  return (await res.json()) as IngestReport;
}

export async function uploadDicomFiles(
  files: FileList | File[],
  deidentify = false,
): Promise<IngestReport> {
  const form = new FormData();
  for (const file of Array.from(files)) {
    form.append('files', file, file.name);
  }
  const url = deidentify ? '/api/ingest/upload?deidentify=true' : '/api/ingest/upload';
  const res = await apiFetch(url, {
    method: 'POST',
    body: form,
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Upload failed (${res.status}): ${body}`);
  }
  return (await res.json()) as IngestReport;
}

export async function ingestDirectory(
  path: string,
  deidentify = false,
): Promise<IngestReport> {
  const res = await apiFetch('/api/ingest/directory', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(deidentify ? { path, deidentify: true } : { path }),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Directory ingest failed (${res.status}): ${body}`);
  }
  return (await res.json()) as IngestReport;
}

export async function deleteStudy(studyUid: string): Promise<DeleteStudyReport> {
  const res = await apiFetch(`/api/studies/${encodeURIComponent(studyUid)}`, {
    method: 'DELETE',
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Delete study failed (${res.status}): ${body}`);
  }
  return (await res.json()) as DeleteStudyReport;
}

export async function compactDatasets(opts?: {
  retain_versions?: number;
  delete_unverified?: boolean;
  materialize_deletions_threshold?: number;
}): Promise<MaintenanceReport> {
  const res = await apiFetch('/api/maintenance/compact', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(opts ?? {}),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Compaction failed (${res.status}): ${body}`);
  }
  return (await res.json()) as MaintenanceReport;
}

export async function reembedDatasets(opts?: ReembedOptions): Promise<ReembedReport> {
  const res = await apiFetch('/api/maintenance/reembed', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(opts ?? {}),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Re-embedding failed (${res.status}): ${body}`);
  }
  return (await res.json()) as ReembedReport;
}

export async function startReembedJob(opts?: ReembedOptions): Promise<JobRecord> {
  const res = await apiFetch('/api/maintenance/reembed?async=true', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(opts ?? {}),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Async re-embedding failed (${res.status}): ${body}`);
  }
  return (await res.json()) as JobRecord;
}

export async function startCompactJob(opts?: {
  retain_versions?: number;
  delete_unverified?: boolean;
  materialize_deletions_threshold?: number;
}): Promise<JobRecord> {
  const res = await apiFetch('/api/maintenance/compact?async=true', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(opts ?? {}),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Async compaction failed (${res.status}): ${body}`);
  }
  return (await res.json()) as JobRecord;
}

export async function fetchJobs(limit = 20): Promise<JobListResponse> {
  const res = await apiFetch(`/api/jobs?limit=${Math.max(1, Math.floor(limit))}`);
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Fetch jobs failed (${res.status}): ${body}`);
  }
  return (await res.json()) as JobListResponse;
}

export async function fetchJob(jobId: string): Promise<JobRecord> {
  const res = await apiFetch(`/api/jobs/${encodeURIComponent(jobId)}`);
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Fetch job failed (${res.status}): ${body}`);
  }
  return (await res.json()) as JobRecord;
}

export async function cancelJob(jobId: string): Promise<JobRecord> {
  const res = await apiFetch(`/api/jobs/${encodeURIComponent(jobId)}/cancel`, {
    method: 'POST',
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Cancel job failed (${res.status}): ${body}`);
  }
  return (await res.json()) as JobRecord;
}

export function buildCohortExportUrl(opts: CohortExportOptions): string {
  const params = new URLSearchParams();
  params.set('format', opts.format);

  if (typeof opts.version === 'number' && Number.isFinite(opts.version) && opts.version >= 1) {
    params.set('version', String(Math.floor(opts.version)));
  }

  const trimmedModality = opts.modality?.trim() ?? '';
  if (trimmedModality && trimmedModality.toUpperCase() !== 'ALL') {
    params.set('modality', trimmedModality);
  }

  const trimmedStudyUid = opts.studyUid?.trim() ?? '';
  if (trimmedStudyUid) {
    params.set('study_uid', trimmedStudyUid);
  }

  const trimmedTag = opts.tag?.trim().toLowerCase() ?? '';
  if (trimmedTag) {
    params.set('tag', trimmedTag);
  }

  if (typeof opts.limit === 'number' && Number.isFinite(opts.limit) && opts.limit >= 1) {
    const clamped = Math.min(100_000, Math.floor(opts.limit));
    params.set('limit', String(clamped));
  }

  return `/api/export/${opts.scope}?${params.toString()}`;
}

export function parseContentDispositionFilename(
  header: string | null,
  fallback: string,
): string {
  if (!header) return fallback;
  const quoted = header.match(/filename="([^"]+)"/i);
  const unquoted = quoted ?? header.match(/filename=([^;\s]+)/i);
  const candidate = unquoted?.[1]?.trim() ?? '';
  const sanitized = candidate.replace(/^.*[/\\]/, '').trim();
  return sanitized.length > 0 ? sanitized : fallback;
}

export async function fetchDatasetVersions(): Promise<DatasetVersionsReport> {
  const res = await apiFetch('/api/datasets/versions');
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Dataset versions failed (${res.status}): ${body}`);
  }
  return (await res.json()) as DatasetVersionsReport;
}

export async function downloadCohortExport(
  opts: CohortExportOptions,
): Promise<CohortExportDownload> {
  const res = await apiFetch(buildCohortExportUrl(opts));
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Cohort export failed (${res.status}): ${body}`);
  }
  const fallbackName = `tomo-${opts.scope}.${opts.format}`;
  const filename = parseContentDispositionFilename(
    res.headers.get('Content-Disposition'),
    fallbackName,
  );
  const datasetVersion = res.headers.get('X-Lance-Dataset-Version');
  const contentType = res.headers.get('Content-Type') ?? 'application/octet-stream';
  const blob = await res.blob();
  return { blob, filename, datasetVersion, contentType };
}

export async function updateSeriesTags(
  studyUid: string,
  seriesUid: string,
  tags: string[],
): Promise<UpdateSeriesTagsResponse> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/tags`,
    {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ tags }),
    },
  );
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Update cohort tags failed (${res.status}): ${body}`);
  }
  return (await res.json()) as UpdateSeriesTagsResponse;
}

export async function fetchSeriesMetadata(
  studyUid: string,
  seriesUid: string,
): Promise<Record<string, unknown>[]> {
  const res = await apiFetch(`/dicomweb/studies/${studyUid}/series/${seriesUid}/metadata`);
  if (!res.ok) {
    throw new Error(`WADO-RS metadata failed: ${res.status}`);
  }
  return (await res.json()) as Record<string, unknown>[];
}

export async function fetchInstanceWadoMetadata(
  studyUid: string,
  seriesUid: string,
  sopUid: string,
): Promise<Record<string, unknown>[]> {
  const res = await apiFetch(
    `/dicomweb/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/instances/${encodeURIComponent(sopUid)}/metadata`,
    { headers: { Accept: 'application/dicom+json' } },
  );
  if (!res.ok) {
    throw new Error(`WADO-RS instance metadata failed: ${res.status}`);
  }
  return (await res.json()) as Record<string, unknown>[];
}

export async function deleteSeries(
  studyUid: string,
  seriesUid: string,
): Promise<DeleteSeriesReport> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}`,
    { method: 'DELETE' },
  );
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Delete series failed (${res.status}): ${body}`);
  }
  return (await res.json()) as DeleteSeriesReport;
}

export async function fetchFramesManifest(
  studyUid: string,
  seriesUid: string,
): Promise<FrameDescriptor[]> {
  const res = await apiFetch(`/api/studies/${studyUid}/series/${seriesUid}/frames-manifest`);
  if (!res.ok) {
    throw new Error(`Frames manifest failed: ${res.status}`);
  }
  const data = (await res.json()) as { frames: FrameDescriptor[] };
  return data.frames;
}

export async function fetchSimilarFrames(
  studyUid: string,
  seriesUid: string,
  sopUid: string,
  frameNumber: number,
  limit = 6,
): Promise<SimilarFrameHit[]> {
  const res = await apiFetch(
    `/api/studies/${studyUid}/series/${seriesUid}/instances/${sopUid}/frames/${frameNumber}/similar?limit=${limit}`,
  );
  if (!res.ok) {
    throw new Error(`Similar frames failed: ${res.status}`);
  }
  const data = (await res.json()) as { hits: SimilarFrameHit[] };
  return data.hits;
}

export async function fetchSeriesSegmentations(
  studyUid: string,
  seriesUid: string,
): Promise<SegmentationMetadata[]> {
  const res = await apiFetch(`/api/studies/${studyUid}/series/${seriesUid}/segmentations`);
  if (res.status === 404) {
    return [];
  }
  if (!res.ok) {
    throw new Error(`Segmentations fetch failed: ${res.status}`);
  }
  const data = (await res.json()) as { segmentations?: SegmentationMetadata[] };
  return data.segmentations ?? [];
}

export async function createMeasurementSrDicom(
  studyUid: string,
  seriesUid: string,
  req: MeasurementSrRequest,
): Promise<Uint8Array> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/measurements/sr`,
    {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Accept: 'application/dicom',
      },
      body: JSON.stringify(req),
    },
  );
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`SR serialization failed (${res.status}): ${body}`);
  }
  return new Uint8Array(await res.arrayBuffer());
}

export async function createMeasurementSrDirect(
  studyUid: string,
  seriesUid: string,
  req: MeasurementSrRequest,
): Promise<MeasurementSrResponse> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/measurements/sr`,
    {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Accept: 'application/json',
      },
      body: JSON.stringify(req),
    },
  );
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`SR creation failed (${res.status}): ${body}`);
  }
  return (await res.json()) as MeasurementSrResponse;
}

export interface AuditEntry {
  seq: number;
  timestamp_unix_ms: number;
  event: string;
  outcome: string;
  actor_role?: string;
  actor_fingerprint?: string;
  details: Record<string, unknown>;
  prev_hash: string;
  entry_hash: string;
}

export interface AuditTailReport {
  enabled: boolean;
  path: string | null;
  chain_valid: boolean;
  total_entries: number;
  error?: string;
  entries: AuditEntry[];
}

export async function fetchAuditLog(limit = 100): Promise<AuditTailReport> {
  const capped = Math.min(500, Math.max(1, Math.floor(limit)));
  const res = await apiFetch(`/api/audit?limit=${capped}`, {
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    throw new Error(`Audit log fetch failed (${res.status})`);
  }
  return (await res.json()) as AuditTailReport;
}

export async function downloadStudyZip(
  studyUid: string,
  opts?: { deidentify?: boolean },
): Promise<{ blob: Blob; filename: string }> {
  const qs = opts?.deidentify ? '?deidentify=true' : '';
  const suffix = opts?.deidentify ? '-deid' : '';
  const res = await apiFetch(`/api/studies/${encodeURIComponent(studyUid)}/archive.zip${qs}`);
  if (!res.ok) {
    const msg = await res.text();
    throw new Error(`Study ZIP export failed (${res.status}): ${msg}`);
  }
  const contentDisp = res.headers.get('content-disposition');
  const filename = parseContentDispositionFilename(
    contentDisp,
    `tomo-study-${studyUid}${suffix}.zip`,
  );
  const blob = await res.blob();
  return { blob, filename };
}

export async function downloadSeriesZip(
  studyUid: string,
  seriesUid: string,
  opts?: { deidentify?: boolean },
): Promise<{ blob: Blob; filename: string }> {
  const qs = opts?.deidentify ? '?deidentify=true' : '';
  const suffix = opts?.deidentify ? '-deid' : '';
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/archive.zip${qs}`,
  );
  if (!res.ok) {
    const msg = await res.text();
    throw new Error(`Series ZIP export failed (${res.status}): ${msg}`);
  }
  const contentDisp = res.headers.get('content-disposition');
  const filename = parseContentDispositionFilename(
    contentDisp,
    `tomo-series-${seriesUid}${suffix}.zip`,
  );
  const blob = await res.blob();
  return { blob, filename };
}

export interface RouteStudyRequest {
  destination_ae: string;
  series_uid?: string;
}

export interface RouteStudyResponse {
  study_instance_uid: string;
  series_instance_uid?: string | null;
  destination_ae: string;
  instances_total: number;
  instances_sent: number;
  instances_failed: number;
  status: string;
}

export async function routeStudyToPacs(
  studyUid: string,
  req: RouteStudyRequest,
): Promise<RouteStudyResponse> {
  const res = await apiFetch(`/api/studies/${encodeURIComponent(studyUid)}/route`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const msg = await res.text();
    throw new Error(`Study PACS route failed (${res.status}): ${msg}`);
  }
  return (await res.json()) as RouteStudyResponse;
}

export interface PrefetchStudyRequest {
  source_ae?: string;
  move_destination_ae?: string;
  max_priors?: number;
  lookback_days?: number;
  match_modality?: boolean;
  match_body_part?: boolean;
  dry_run?: boolean;
}

export interface PrefetchPriorOutcome {
  study_instance_uid: string;
  status_hex: string;
  completed: number;
  failed: number;
  warning: number;
  succeeded: boolean;
}

export interface PrefetchExecutionReport {
  current_study_uid: string;
  source_ae: string;
  move_destination_ae: string;
  dry_run: boolean;
  candidates_found: number;
  selected_prior_uids: string[];
  already_local_uids: string[];
  moved_priors: PrefetchPriorOutcome[];
  total_completed_subops: number;
  total_failed_subops: number;
}

export async function prefetchStudyPriors(
  studyUid: string,
  req: PrefetchStudyRequest = {},
): Promise<PrefetchExecutionReport> {
  const res = await apiFetch(`/api/studies/${encodeURIComponent(studyUid)}/prefetch`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const msg = await res.text();
    throw new Error(`Prior-study prefetch failed (${res.status}): ${msg}`);
  }
  return (await res.json()) as PrefetchExecutionReport;
}

export interface ScBoundingBox {
  x: number;
  y: number;
  width: number;
  height: number;
  color_rgb?: [number, number, number];
  label?: string;
  thickness?: number;
}

export interface CreateSecondaryCaptureRequest {
  sop_instance_uid?: string;
  frame_index?: number;
  series_description?: string;
  series_number?: number;
  window?: string;
  viewport?: string;
  banner_text?: string;
  boxes?: ScBoundingBox[];
  seed?: string;
  deidentify?: boolean;
}

export interface CreateSecondaryCaptureResponse {
  study_instance_uid: string;
  referenced_series_uid: string;
  sc_series_instance_uid: string;
  sc_sop_instance_uid: string;
  rows: number;
  columns: number;
  ingested_instances: number;
}

export async function createSecondaryCapture(
  studyUid: string,
  seriesUid: string,
  req: CreateSecondaryCaptureRequest = {},
): Promise<CreateSecondaryCaptureResponse> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/secondary-capture`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(req),
    },
  );
  if (!res.ok) {
    const msg = await res.text();
    throw new Error(`Secondary capture export failed (${res.status}): ${msg}`);
  }
  return (await res.json()) as CreateSecondaryCaptureResponse;
}

export interface RetentionPolicyRequest {
  older_than_date?: string;
  max_age_days?: number;
  modality?: string;
  exclude_tags?: string[];
  dry_run?: boolean;
  compact_after?: boolean;
  retain_versions?: number;
}

export interface RetentionCandidate {
  study_instance_uid: string;
  patient_id: string;
  study_date: string;
  modalities: string[];
  series_count: number;
  frame_count: number;
}

export interface RetentionReport {
  dry_run: boolean;
  cutoff_date: string;
  excluded_tags: string[];
  matched_studies: number;
  protected_by_tags: number;
  deleted_studies: number;
  deleted_series: number;
  deleted_frames: number;
  compacted: boolean;
  candidates: RetentionCandidate[];
}

export async function runRetentionPolicy(req: RetentionPolicyRequest): Promise<RetentionReport> {
  const res = await apiFetch('/api/maintenance/retention', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const msg = await res.text();
    throw new Error(`Retention policy failed (${res.status}): ${msg}`);
  }
  return (await res.json()) as RetentionReport;
}

export async function stowDicomParts(parts: Uint8Array[]): Promise<IngestReport> {
  if (parts.length === 0) {
    throw new Error('STOW-RS requires at least one DICOM object');
  }
  const boundary = `tomo-stow-${Date.now()}`;
  const body =
    parts.length === 1
      ? wrapDicomInMultipartRelated(parts[0], boundary)
      : (() => {
          const enc = new TextEncoder();
          const chunks: Uint8Array[] = [];
          let total = 0;
          for (const part of parts) {
            const hdr = enc.encode(
              `--${boundary}\r\nContent-Type: application/dicom\r\nContent-Length: ${part.byteLength}\r\n\r\n`,
            );
            const crlf = enc.encode('\r\n');
            chunks.push(hdr, part, crlf);
            total += hdr.byteLength + part.byteLength + crlf.byteLength;
          }
          const end = enc.encode(`--${boundary}--\r\n`);
          chunks.push(end);
          total += end.byteLength;
          const merged = new Uint8Array(total);
          let off = 0;
          for (const c of chunks) {
            merged.set(c, off);
            off += c.byteLength;
          }
          return merged;
        })();

  const res = await apiFetch('/dicomweb/studies', {
    method: 'POST',
    headers: {
      'Content-Type': `multipart/related; type="application/dicom"; boundary="${boundary}"`,
    },
    body: body as unknown as BodyInit,
  });
  if (!res.ok) {
    const msg = await res.text();
    throw new Error(`STOW-RS failed (${res.status}): ${msg}`);
  }
  return (await res.json()) as IngestReport;
}

export interface SqlQueryColumn {
  name: string;
  data_type: string;
}

export interface SqlQueryRequest {
  sql: string;
  max_rows?: number;
  timeout_ms?: number;
  series_version?: number;
  frames_version?: number;
}

export interface SqlQueryResponse {
  columns: SqlQueryColumn[];
  rows: unknown[][];
  row_count: number;
  truncated: boolean;
  elapsed_ms: number;
  series_version: number | null;
  frames_version: number | null;
}

export async function runLakehouseSql(req: SqlQueryRequest): Promise<SqlQueryResponse> {
  const res = await apiFetch('/api/sql', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const raw = await res.text();
    let msg = raw;
    try {
      const parsed = JSON.parse(raw) as { error?: string };
      if (parsed.error) msg = parsed.error;
    } catch {
      // Keep raw error text when response is non-JSON.
    }
    throw new Error(msg || `SQL query failed (${res.status})`);
  }
  return (await res.json()) as SqlQueryResponse;
}

export interface WebhookTargetPublic {
  id: string;
  url: string;
  has_secret: boolean;
  events: string[];
  max_retries: number;
  timeout_ms: number;
}

export interface WebhookDeliveryRecord {
  delivery_id: string;
  target_id: string;
  url: string;
  event: string;
  status_code: number | null;
  attempts: number;
  ok: boolean;
  error: string | null;
  timestamp_unix_secs: number;
}

export interface WebhooksListResponse {
  targets: WebhookTargetPublic[];
  deliveries: WebhookDeliveryRecord[];
  supported_events: string[];
}

export interface CreateWebhookRequest {
  url: string;
  secret?: string;
  events: string[];
  max_retries?: number;
  timeout_ms?: number;
}

export async function fetchWebhooks(): Promise<WebhooksListResponse> {
  const res = await apiFetch('/api/webhooks', {
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    const raw = await res.text();
    throw new Error(`Webhook fetch failed (${res.status}): ${raw}`);
  }
  return (await res.json()) as WebhooksListResponse;
}

export async function createWebhookTarget(req: CreateWebhookRequest): Promise<WebhookTargetPublic> {
  const res = await apiFetch('/api/webhooks', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const raw = await res.text();
    let msg = raw;
    try {
      const parsed = JSON.parse(raw) as { error?: string };
      if (parsed.error) msg = parsed.error;
    } catch {
      // keep raw message
    }
    throw new Error(msg || `Webhook creation failed (${res.status})`);
  }
  return (await res.json()) as WebhookTargetPublic;
}

export async function deleteWebhookTarget(id: string): Promise<WebhookTargetPublic> {
  const res = await apiFetch(`/api/webhooks/${encodeURIComponent(id)}`, {
    method: 'DELETE',
  });
  if (!res.ok) {
    const raw = await res.text();
    throw new Error(`Webhook delete failed (${res.status}): ${raw}`);
  }
  return (await res.json()) as WebhookTargetPublic;
}

export async function testWebhookTarget(id: string): Promise<WebhookDeliveryRecord> {
  const res = await apiFetch(`/api/webhooks/${encodeURIComponent(id)}/test`, {
    method: 'POST',
  });
  if (!res.ok) {
    const raw = await res.text();
    throw new Error(`Webhook test failed (${res.status}): ${raw}`);
  }
  return (await res.json()) as WebhookDeliveryRecord;
}

export interface NiftiSegImportResult {
  seg_series_instance_uid: string;
  seg_sop_instance_uid: string;
  referenced_series_uid: string;
  series_description: string;
  segments_created: number;
  seg_frames_written: number;
}

export async function downloadSeriesNifti(
  studyUid: string,
  seriesUid: string,
  opts?: { gzip?: boolean },
): Promise<{ blob: Blob; filename: string }> {
  const gzip = opts?.gzip ?? true;
  const qs = gzip ? '' : '?gzip=false';
  const ext = gzip ? 'nii.gz' : 'nii';
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/nifti${qs}`,
  );
  if (!res.ok) {
    const msg = await res.text();
    throw new Error(`NIfTI export failed (${res.status}): ${msg}`);
  }
  const contentDisp = res.headers.get('content-disposition');
  const filename = parseContentDispositionFilename(
    contentDisp,
    `tomo-${seriesUid}.${ext}`,
  );
  const blob = await res.blob();
  return { blob, filename };
}

export async function importNiftiSegmentation(
  studyUid: string,
  seriesUid: string,
  file: File | Blob,
  opts?: { seriesDescription?: string; labels?: string },
): Promise<NiftiSegImportResult> {
  const form = new FormData();
  if (opts?.seriesDescription?.trim()) {
    form.append('series_description', opts.seriesDescription.trim());
  }
  if (opts?.labels?.trim()) {
    form.append('labels', opts.labels.trim());
  }
  form.append('file', file, file instanceof File ? file.name : 'mask.nii.gz');

  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/segmentations/nifti`,
    {
      method: 'POST',
      body: form,
    },
  );
  if (!res.ok) {
    const raw = await res.text();
    let msg = raw;
    try {
      const parsed = JSON.parse(raw) as { error?: string };
      if (parsed.error) msg = parsed.error;
    } catch {
      // keep raw message
    }
    throw new Error(msg || `NIfTI SEG import failed (${res.status})`);
  }
  return (await res.json()) as NiftiSegImportResult;
}

export type UpsState = 'SCHEDULED' | 'IN PROGRESS' | 'COMPLETED' | 'CANCELED';
export type UpsPriority = 'HIGH' | 'MEDIUM' | 'LOW';

export interface UpsWorkitem {
  workitem_uid: string;
  state: UpsState;
  transaction_uid: string | null;
  priority: UpsPriority;
  procedure_step_label: string;
  worklist_label: string;
  study_instance_uid: string;
  series_instance_uid: string | null;
  patient_id: string;
  patient_name: string;
  modality: string;
  assigned_to: string | null;
  output_summary: string | null;
  cancellation_reason: string | null;
  created_at_unix_secs: number;
  updated_at_unix_secs: number;
}

export interface WorkitemsListResponse {
  workitems: UpsWorkitem[];
  total: number;
  open_count: number;
  auto_enqueue: boolean;
  auto_label: string;
}

export interface CreateWorkitemRequest {
  study_instance_uid: string;
  series_instance_uid?: string;
  priority?: UpsPriority;
  procedure_step_label?: string;
  worklist_label?: string;
  patient_id?: string;
  patient_name?: string;
  modality?: string;
}

export interface TransitionWorkitemRequest {
  state: UpsState;
  transaction_uid?: string;
  assigned_to?: string;
  output_summary?: string;
  cancellation_reason?: string;
}

export async function fetchWorkitems(state?: UpsState | 'ALL'): Promise<WorkitemsListResponse> {
  const qs = state && state !== 'ALL' ? `?state=${encodeURIComponent(state)}` : '';
  const res = await apiFetch(`/api/workitems${qs}`, {
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    const raw = await res.text();
    throw new Error(`Worklist fetch failed (${res.status}): ${raw}`);
  }
  return (await res.json()) as WorkitemsListResponse;
}

export async function createWorkitem(req: CreateWorkitemRequest): Promise<UpsWorkitem> {
  const res = await apiFetch('/api/workitems', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const raw = await res.text();
    throw new Error(`Create workitem failed (${res.status}): ${raw}`);
  }
  return (await res.json()) as UpsWorkitem;
}

export async function transitionWorkitemState(
  workitemUid: string,
  req: TransitionWorkitemRequest,
): Promise<UpsWorkitem> {
  const res = await apiFetch(`/api/workitems/${encodeURIComponent(workitemUid)}/state`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const raw = await res.text();
    throw new Error(`Workitem transition failed (${res.status}): ${raw}`);
  }
  return (await res.json()) as UpsWorkitem;
}

export async function cancelWorkitem(
  workitemUid: string,
  reason?: string,
): Promise<UpsWorkitem> {
  const res = await apiFetch(`/api/workitems/${encodeURIComponent(workitemUid)}/cancel`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(reason ? { reason } : {}),
  });
  if (!res.ok) {
    const raw = await res.text();
    throw new Error(`Workitem cancel failed (${res.status}): ${raw}`);
  }
  return (await res.json()) as UpsWorkitem;
}

export async function deleteWorkitem(workitemUid: string): Promise<UpsWorkitem> {
  const res = await apiFetch(`/api/workitems/${encodeURIComponent(workitemUid)}`, {
    method: 'DELETE',
  });
  if (!res.ok) {
    const raw = await res.text();
    throw new Error(`Workitem delete failed (${res.status}): ${raw}`);
  }
  return (await res.json()) as UpsWorkitem;
}

export interface LiveServerEvent {
  id?: string;
  event: string;
  data: Record<string, unknown>;
}

/**
 * Streams authenticated Server-Sent Events from `GET /api/events` using `fetch`
 * (compatible with RAM-only Bearer tokens and Zero Browser Storage).
 */
export async function subscribeServerEvents(
  onEvent: (ev: LiveServerEvent) => void,
  onStatus: (connected: boolean) => void,
  signal: AbortSignal,
): Promise<void> {
  let attempt = 0;
  while (!signal.aborted) {
    try {
      const res = await apiFetch('/api/events', {
        headers: { Accept: 'text/event-stream' },
        signal,
      });
      if (res.status === 401 || res.status === 403) {
        onStatus(false);
        return;
      }
      if (!res.ok || !res.body) {
        onStatus(false);
        throw new Error(`SSE HTTP ${res.status}`);
      }
      onStatus(true);
      attempt = 0;

      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buffer = '';

      while (!signal.aborted) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true }).replace(/\r\n/g, '\n');

        let splitIdx = buffer.indexOf('\n\n');
        while (splitIdx !== -1) {
          const rawBlock = buffer.slice(0, splitIdx);
          buffer = buffer.slice(splitIdx + 2);

          let evName = 'message';
          let evId: string | undefined;
          const dataLines: string[] = [];
          for (const line of rawBlock.split('\n')) {
            if (!line || line.startsWith(':')) continue;
            if (line.startsWith('event:')) {
              evName = line.slice(6).trim();
            } else if (line.startsWith('id:')) {
              evId = line.slice(3).trim();
            } else if (line.startsWith('data:')) {
              dataLines.push(line.slice(5).trim());
            }
          }
          if (dataLines.length > 0) {
            const rawData = dataLines.join('\n');
            let parsed: Record<string, unknown> = {};
            try {
              const j = JSON.parse(rawData) as unknown;
              if (j && typeof j === 'object' && !Array.isArray(j)) {
                parsed = j as Record<string, unknown>;
              }
            } catch {
              parsed = { raw: rawData };
            }
            onEvent({ id: evId, event: evName, data: parsed });
          }

          splitIdx = buffer.indexOf('\n\n');
        }
      }
    } catch {
      if (signal.aborted) {
        onStatus(false);
        return;
      }
      onStatus(false);
    }

    if (signal.aborted) {
      onStatus(false);
      return;
    }
    const backoffMs = Math.min(10000, 1500 * Math.pow(2, Math.min(attempt, 3)));
    attempt += 1;
    await new Promise<void>((resolve) => {
      const timer = setTimeout(resolve, backoffMs);
      signal.addEventListener(
        'abort',
        () => {
          clearTimeout(timer);
          resolve();
        },
        { once: true },
      );
    });
  }
}

export type DeidProfile =
  | 'basic'
  | 'retain_longitudinal_dates'
  | 'retain_safe_private'
  | 'research_custom';

export type DeidDateStrategy =
  | 'generalize_year'
  | 'strip'
  | 'shift_longitudinal'
  | 'retain';

export interface DeidPreviewRequest {
  dicom_json?: Record<string, unknown>;
  study_uid?: string;
  series_uid?: string;
  profile?: DeidProfile;
  date_strategy?: DeidDateStrategy;
  salt?: string;
  keep_study_date_year?: boolean;
  keep_tags?: string[];
  remove_tags?: string[];
  retain_safe_private_creators?: string[];
}

export interface DeidPreviewTagEntry {
  tag: string;
  action: string;
  before: string;
  after: string | null;
}

export interface DeidPreviewReport {
  profile: DeidProfile;
  date_strategy: DeidDateStrategy;
  deidentification_method: string;
  total_input_tags: number;
  removed_count: number;
  modified_count: number;
  retained_count: number;
  entries: DeidPreviewTagEntry[];
}

export async function previewDeidPolicy(req: DeidPreviewRequest): Promise<DeidPreviewReport> {
  const res = await apiFetch('/api/deid/preview', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      Accept: 'application/json',
    },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`De-ID preview failed (${res.status}): ${body}`);
  }
  return (await res.json()) as DeidPreviewReport;
}

function escapeCsvCell(raw: string): string {
  if (raw.includes(',') || raw.includes('"') || raw.includes('\n') || raw.includes('\r')) {
    return `"${raw.replace(/"/g, '""')}"`;
  }
  return raw;
}

export function buildAuditLogCsv(entries: AuditEntry[]): string {
  const header = 'seq,timestamp_utc,event,outcome,actor_role,actor_fingerprint,details,entry_hash';
  const rows = entries.map((entry) => {
    const cells = [
      String(entry.seq),
      new Date(entry.timestamp_unix_ms).toISOString(),
      entry.event,
      entry.outcome,
      entry.actor_role ?? '',
      entry.actor_fingerprint ?? '',
      JSON.stringify(entry.details ?? {}),
      entry.entry_hash,
    ];
    return cells.map((cell) => escapeCsvCell(cell)).join(',');
  });
  return `${[header, ...rows].join('\n')}\n`;
}

export interface InferenceModelDescriptor {
  id: string;
  name: string;
  kind: 'builtin_cpu' | 'http_nifti';
  modalities: string[];
  description: string;
  outputs: string[];
}

export interface InferenceFinding {
  label: string;
  voxel_count: number;
  volume_mm3: number;
  max_diameter_mm: number;
  mean_value: number;
  std_dev: number;
  centroid_z_mm: number;
  slice_index: number;
}

export interface InferenceRunRequest {
  model_id?: string;
  workitem_uid?: string;
  min_hu?: number;
  max_hu?: number;
  z_threshold?: number;
  segment_label?: string;
  create_seg?: boolean;
  create_sr?: boolean;
  deidentify?: boolean;
}

export interface InferenceRunResponse {
  model_id: string;
  study_instance_uid: string;
  series_instance_uid: string;
  findings: InferenceFinding[];
  summary_text: string;
  execution_ms: number;
  seg_series_instance_uid: string | null;
  sr_series_instance_uid: string | null;
  workitem_uid: string | null;
  workitem_state: string | null;
}

export async function fetchInferenceModels(): Promise<InferenceModelDescriptor[]> {
  const res = await apiFetch('/api/inference/models', {
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    throw new Error(`Failed loading AI models (${res.status})`);
  }
  const json = (await res.json()) as { models?: InferenceModelDescriptor[] };
  return json.models ?? [];
}

export async function runSeriesInference(
  studyUid: string,
  seriesUid: string,
  req: InferenceRunRequest = {},
): Promise<InferenceRunResponse> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/inference`,
    {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Accept: 'application/json',
      },
      body: JSON.stringify(req),
    },
  );
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`AI inference failed (${res.status}): ${body}`);
  }
  return (await res.json()) as InferenceRunResponse;
}

export interface GspsTextAnnotation {
  text: string;
  anchor_x?: number | null;
  anchor_y?: number | null;
  bounding_box_tl?: [number, number] | null;
  bounding_box_br?: [number, number] | null;
}

export interface GspsSummary {
  pr_series_instance_uid: string;
  pr_sop_instance_uid: string;
  referenced_study_uid: string;
  referenced_series_uid?: string | null;
  referenced_sop_instance_uids: string[];
  label: string;
  description: string;
  creator_name: string;
  creation_date: string;
  window_center?: number | null;
  window_width?: number | null;
  invert: boolean;
  rotation_deg: number;
  horizontal_flip: boolean;
  text_annotations: GspsTextAnnotation[];
}

export interface CreateGspsRequest {
  label: string;
  description?: string;
  creator_name?: string;
  window_center?: number;
  window_width?: number;
  invert?: boolean;
  rotation_deg?: number;
  horizontal_flip?: boolean;
  referenced_sop_instance_uids?: string[];
  text_annotations?: GspsTextAnnotation[];
  deidentify?: boolean;
}

export interface CreateGspsResponse {
  pr_series_instance_uid: string;
  pr_sop_instance_uid: string;
  summary: GspsSummary;
  ingested_instances: number;
}

export async function fetchSeriesPresentationStates(
  studyUid: string,
  seriesUid: string,
): Promise<GspsSummary[]> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/presentation-states`,
    {
      headers: { Accept: 'application/json' },
    },
  );
  if (!res.ok) {
    throw new Error(`Failed loading presentation states (${res.status})`);
  }
  const json = (await res.json()) as { presentation_states?: GspsSummary[] };
  return json.presentation_states ?? [];
}

export async function createSeriesPresentationState(
  studyUid: string,
  seriesUid: string,
  req: CreateGspsRequest,
): Promise<CreateGspsResponse> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/presentation-states`,
    {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Accept: 'application/json',
      },
      body: JSON.stringify(req),
    },
  );
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed creating presentation state (${res.status}): ${body}`);
  }
  return (await res.json()) as CreateGspsResponse;
}

export interface RtContourSlice {
  referenced_sop_instance_uid?: string | null;
  geometric_type: string;
  z_mm?: number | null;
  points: [number, number, number][];
}

export interface RtRoi {
  roi_number: number;
  roi_name: string;
  roi_description: string;
  roi_interpreted_type: string;
  display_color_rgb: [number, number, number];
  contour_count: number;
  point_count: number;
  contours: RtContourSlice[];
}

export interface RtStructSummary {
  rt_series_instance_uid: string;
  rt_sop_instance_uid: string;
  referenced_study_uid: string;
  referenced_series_uids: string[];
  referenced_frame_of_reference_uid?: string | null;
  structure_set_label: string;
  structure_set_name: string;
  structure_set_date: string;
  rois: RtRoi[];
}

export interface CreateRtContourInput {
  referenced_sop_instance_uid?: string;
  geometric_type?: 'CLOSED_PLANAR' | 'OPEN_PLANAR' | 'POINT';
  points: [number, number, number][];
}

export interface CreateRtRoiInput {
  roi_number?: number;
  roi_name: string;
  roi_description?: string;
  roi_interpreted_type?: string;
  display_color_rgb?: [number, number, number];
  contours: CreateRtContourInput[];
}

export interface CreateRtStructRequest {
  label: string;
  name?: string;
  description?: string;
  frame_of_reference_uid?: string;
  rois: CreateRtRoiInput[];
  deidentify?: boolean;
}

export interface CreateRtStructResponse {
  rt_series_instance_uid: string;
  rt_sop_instance_uid: string;
  summary: RtStructSummary;
  ingested_instances: number;
}

export async function fetchSeriesRtStructs(
  studyUid: string,
  seriesUid: string,
): Promise<RtStructSummary[]> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/rtstructs`,
    {
      headers: { Accept: 'application/json' },
    },
  );
  if (!res.ok) {
    throw new Error(`Failed loading RTSTRUCTs (${res.status})`);
  }
  const json = (await res.json()) as { rtstructs?: RtStructSummary[] };
  return json.rtstructs ?? [];
}

export async function createSeriesRtStruct(
  studyUid: string,
  seriesUid: string,
  req: CreateRtStructRequest,
): Promise<CreateRtStructResponse> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/rtstructs`,
    {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Accept: 'application/json',
      },
      body: JSON.stringify(req),
    },
  );
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed creating RTSTRUCT (${res.status}): ${body}`);
  }
  return (await res.json()) as CreateRtStructResponse;
}

/** Projects a 3D patient-space point [x,y,z] (mm) onto 2D image [col, row] pixel coordinates. */
export function projectRtPointToPixel(
  pointMm: [number, number, number],
  ipp: [number, number, number],
  iop: [number, number, number, number, number, number],
  rowSpacingMm: number,
  colSpacingMm: number,
): [number, number] | null {
  if (
    !Number.isFinite(rowSpacingMm) ||
    !Number.isFinite(colSpacingMm) ||
    rowSpacingMm <= 0 ||
    colSpacingMm <= 0
  ) {
    return null;
  }
  const dx = pointMm[0] - ipp[0];
  const dy = pointMm[1] - ipp[1];
  const dz = pointMm[2] - ipp[2];
  if (!Number.isFinite(dx) || !Number.isFinite(dy) || !Number.isFinite(dz)) {
    return null;
  }
  const colMm = dx * iop[0] + dy * iop[1] + dz * iop[2];
  const rowMm = dx * iop[3] + dy * iop[4] + dz * iop[5];
  return [colMm / colSpacingMm, rowMm / rowSpacingMm];
}

export interface EncapsulatedPdfSummary {
  study_instance_uid: string;
  series_instance_uid: string;
  sop_instance_uid: string;
  document_title: string;
  mime_type: string;
  byte_length: number;
  content_date: string;
  series_description: string;
  referenced_series_uids: string[];
}

export interface CreateEncapsulatedPdfResponse {
  series_instance_uid: string;
  sop_instance_uid: string;
  summary: EncapsulatedPdfSummary;
  ingested_instances: number;
}

export function buildEncapsulatedPdfUrl(
  studyUid: string,
  seriesUid: string,
  sopUid: string,
): string {
  return `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/instances/${encodeURIComponent(sopUid)}/pdf`;
}

export async function fetchStudyDocuments(
  studyUid: string,
): Promise<EncapsulatedPdfSummary[]> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/documents`,
    {
      headers: { Accept: 'application/json' },
    },
  );
  if (!res.ok) {
    throw new Error(`Failed loading study documents (${res.status})`);
  }
  const json = (await res.json()) as { documents?: EncapsulatedPdfSummary[] };
  return json.documents ?? [];
}

export async function uploadSeriesEncapsulatedPdf(
  studyUid: string,
  seriesUid: string,
  pdfData: Blob | ArrayBuffer | Uint8Array,
  opts: { title?: string; description?: string; deidentify?: boolean } = {},
): Promise<CreateEncapsulatedPdfResponse> {
  const params = new URLSearchParams();
  if (opts.title?.trim()) params.set('title', opts.title.trim());
  if (opts.description?.trim()) params.set('description', opts.description.trim());
  if (opts.deidentify) params.set('deidentify', 'true');
  const qs = params.toString();
  const body: BodyInit =
    pdfData instanceof Uint8Array
      ? (pdfData as unknown as BodyInit)
      : (pdfData as BodyInit);
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/documents/pdf${qs ? `?${qs}` : ''}`,
    {
      method: 'POST',
      headers: {
        'Content-Type': 'application/pdf',
        Accept: 'application/json',
      },
      body,
    },
  );
  if (!res.ok) {
    const errText = await res.text();
    throw new Error(`Failed uploading PDF (${res.status}): ${errText}`);
  }
  return (await res.json()) as CreateEncapsulatedPdfResponse;
}

export interface KosTitleCode {
  code_value: string;
  coding_scheme_designator: string;
  code_meaning: string;
}

export interface KosReferencedObject {
  study_instance_uid: string;
  series_instance_uid: string;
  sop_instance_uid: string;
  sop_class_uid: string;
  frame_numbers: number[];
}

export interface KosSummary {
  study_instance_uid: string;
  kos_series_instance_uid: string;
  kos_sop_instance_uid: string;
  series_description: string;
  content_date: string;
  content_time: string;
  title: KosTitleCode;
  description: string;
  retrieve_ae_title?: string | null;
  referenced_series_uids: string[];
  referenced_objects: KosReferencedObject[];
}

export interface CreateKosReferenceInput {
  series_instance_uid: string;
  sop_instance_uid: string;
  sop_class_uid?: string;
  frame_numbers?: number[];
}

export interface CreateKosRequest {
  title_code?: string;
  title_meaning?: string;
  description?: string;
  series_description?: string;
  retrieve_ae_title?: string;
  references: CreateKosReferenceInput[];
  deidentify?: boolean;
}

export interface CreateKosResponse {
  kos_series_instance_uid: string;
  kos_sop_instance_uid: string;
  summary: KosSummary;
  ingested_instances: number;
}

export const KOS_CID7010_TITLES: readonly KosTitleCode[] = [
  { code_value: '113000', coding_scheme_designator: 'DCM', code_meaning: 'Of Interest' },
  { code_value: '113001', coding_scheme_designator: 'DCM', code_meaning: 'Rejected for Quality Reasons' },
  { code_value: '113002', coding_scheme_designator: 'DCM', code_meaning: 'For Referring Provider' },
  { code_value: '113003', coding_scheme_designator: 'DCM', code_meaning: 'For Surgery' },
  { code_value: '113004', coding_scheme_designator: 'DCM', code_meaning: 'For Teaching' },
  { code_value: '113005', coding_scheme_designator: 'DCM', code_meaning: 'For Conference' },
  { code_value: '113006', coding_scheme_designator: 'DCM', code_meaning: 'For Therapy' },
  { code_value: '113007', coding_scheme_designator: 'DCM', code_meaning: 'For Patient' },
  { code_value: '113008', coding_scheme_designator: 'DCM', code_meaning: 'For Peer Review' },
  { code_value: '113009', coding_scheme_designator: 'DCM', code_meaning: 'For Research' },
  { code_value: '113010', coding_scheme_designator: 'DCM', code_meaning: 'Quality Issue' },
  { code_value: '113013', coding_scheme_designator: 'DCM', code_meaning: 'Best In Set' },
  { code_value: '113018', coding_scheme_designator: 'DCM', code_meaning: 'For Printing' },
  { code_value: '113020', coding_scheme_designator: 'DCM', code_meaning: 'For Report Attachment' },
  { code_value: '113030', coding_scheme_designator: 'DCM', code_meaning: 'Manifest' },
  { code_value: '113031', coding_scheme_designator: 'DCM', code_meaning: 'Signed Manifest' },
];

export async function fetchStudyKeyObjects(studyUid: string): Promise<KosSummary[]> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/key-objects`,
    {
      headers: { Accept: 'application/json' },
    },
  );
  if (!res.ok) {
    throw new Error(`Failed loading key objects (${res.status})`);
  }
  const json = (await res.json()) as { key_objects?: KosSummary[] };
  return json.key_objects ?? [];
}

export async function createStudyKeyObject(
  studyUid: string,
  req: CreateKosRequest,
): Promise<CreateKosResponse> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/key-objects`,
    {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Accept: 'application/json',
      },
      body: JSON.stringify(req),
    },
  );
  if (!res.ok) {
    const errText = await res.text();
    throw new Error(`Failed creating key object (${res.status}): ${errText}`);
  }
  return (await res.json()) as CreateKosResponse;
}

export async function fetchKeyObjectDicomBlob(
  studyUid: string,
  kosSeriesUid: string,
  kosSopUid: string,
): Promise<Blob> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/key-objects/${encodeURIComponent(kosSeriesUid)}/${encodeURIComponent(kosSopUid)}/dicom`,
    {
      headers: { Accept: 'application/dicom' },
    },
  );
  if (!res.ok) {
    throw new Error(`Failed downloading KOS DICOM (${res.status})`);
  }
  return res.blob();
}

export async function fetchEncapsulatedPdfBlob(
  studyUid: string,
  seriesUid: string,
  sopUid: string,
): Promise<Blob> {
  const res = await apiFetch(buildEncapsulatedPdfUrl(studyUid, seriesUid, sopUid), {
    headers: { Accept: 'application/pdf' },
  });
  if (!res.ok) {
    throw new Error(`Failed fetching PDF (${res.status})`);
  }
  return res.blob();
}

export interface WsiLevelInfo {
  level_index: number;
  sop_instance_uid: string;
  image_type: string;
  total_width: number;
  total_height: number;
  tile_width: number;
  tile_height: number;
  tiles_x: number;
  tiles_y: number;
  frame_count: number;
  downsample: number;
  dimension_organization_type: string;
  pixel_spacing_mm?: [number, number] | null;
}

export interface WsiPyramidDescriptor {
  study_instance_uid: string;
  series_instance_uid: string;
  base_width: number;
  base_height: number;
  imaged_volume_width_mm?: number | null;
  imaged_volume_height_mm?: number | null;
  levels: WsiLevelInfo[];
  ancillary_images: WsiLevelInfo[];
}

export function buildWsiTileUrl(
  studyUid: string,
  seriesUid: string,
  level: number,
  col: number,
  row: number,
  format: 'jpeg' | 'png' = 'jpeg',
): string {
  return `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/wsi/tiles/${level}/${col}/${row}?format=${format}`;
}

export async function fetchWsiPyramid(
  studyUid: string,
  seriesUid: string,
): Promise<WsiPyramidDescriptor> {
  const res = await apiFetch(
    `/api/studies/${encodeURIComponent(studyUid)}/series/${encodeURIComponent(seriesUid)}/wsi/pyramid`,
    {
      headers: { Accept: 'application/json' },
    },
  );
  if (!res.ok) {
    throw new Error(`Failed loading WSI pyramid (${res.status})`);
  }
  return (await res.json()) as WsiPyramidDescriptor;
}

export async function fetchWsiTileBlob(
  studyUid: string,
  seriesUid: string,
  level: number,
  col: number,
  row: number,
  format: 'jpeg' | 'png' = 'jpeg',
): Promise<Blob | null> {
  const res = await apiFetch(buildWsiTileUrl(studyUid, seriesUid, level, col, row, format), {
    headers: { Accept: format === 'png' ? 'image/png' : 'image/jpeg' },
  });
  if (res.status === 204) {
    return null;
  }
  if (!res.ok) {
    throw new Error(`Failed fetching WSI tile ${level}/${col}/${row} (${res.status})`);
  }
  return res.blob();
}

export interface FhirTaskResource {
  resourceType: 'Task';
  id?: string;
  status: string;
  intent?: string;
  priority?: string;
  code?: { text?: string; coding?: Array<{ code?: string; display?: string }> };
  description?: string;
  focus?: { reference?: string };
  for?: { identifier?: { value?: string }; display?: string };
  owner?: { display?: string; reference?: string };
  identifier?: Array<{ system?: string; value?: string }>;
  input?: Array<{ type?: { text?: string }; valueString?: string }>;
  output?: Array<{ type?: { text?: string }; valueString?: string }>;
  statusReason?: { text?: string };
}

export async function fetchFhirTasks(params?: {
  status?: string;
  priority?: string;
  patient?: string;
  focus?: string;
  code?: string;
}): Promise<FhirTaskResource[]> {
  const qs = new URLSearchParams();
  if (params?.status) qs.set('status', params.status);
  if (params?.priority) qs.set('priority', params.priority);
  if (params?.patient) qs.set('patient', params.patient);
  if (params?.focus) qs.set('focus', params.focus);
  if (params?.code) qs.set('code', params.code);
  const query = qs.toString();
  const res = await apiFetch(`/fhir/Task${query ? `?${query}` : ''}`, {
    headers: { Accept: 'application/fhir+json, application/json' },
  });
  if (!res.ok) {
    throw new Error(`Failed searching FHIR Tasks (${res.status})`);
  }
  const bundle = (await res.json()) as {
    entry?: Array<{ resource?: FhirTaskResource }>;
  };
  return (bundle.entry ?? [])
    .map((e) => e.resource)
    .filter((r): r is FhirTaskResource => Boolean(r));
}

export async function createFhirTask(
  task: Omit<FhirTaskResource, 'resourceType'> & { resourceType?: 'Task' },
): Promise<FhirTaskResource> {
  const res = await apiFetch('/fhir/Task', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/fhir+json',
      Accept: 'application/fhir+json, application/json',
    },
    body: JSON.stringify({ resourceType: 'Task', ...task }),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed creating FHIR Task (${res.status}): ${body}`);
  }
  return (await res.json()) as FhirTaskResource;
}

export async function updateFhirTask(
  id: string,
  task: Partial<FhirTaskResource> & { status: string },
): Promise<FhirTaskResource> {
  const res = await apiFetch(`/fhir/Task/${encodeURIComponent(id)}`, {
    method: 'PUT',
    headers: {
      'Content-Type': 'application/fhir+json',
      Accept: 'application/fhir+json, application/json',
    },
    body: JSON.stringify({ resourceType: 'Task', id, ...task }),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed updating FHIR Task (${res.status}): ${body}`);
  }
  return (await res.json()) as FhirTaskResource;
}

export interface SavedSqlQuery {
  id: string;
  name: string;
  description: string;
  sql: string;
  created_at_unix_secs: number;
  updated_at_unix_secs: number;
}

export interface CreateSavedSqlRequest {
  name: string;
  description?: string;
  sql: string;
}

export async function fetchSavedSqlQueries(): Promise<SavedSqlQuery[]> {
  const res = await apiFetch('/api/sql/saved', {
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    throw new Error(`Failed loading saved SQL queries (${res.status})`);
  }
  const json = (await res.json()) as { queries?: SavedSqlQuery[] };
  return json.queries ?? [];
}

export async function saveSqlQuery(req: CreateSavedSqlRequest): Promise<SavedSqlQuery> {
  const res = await apiFetch('/api/sql/saved', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      Accept: 'application/json',
    },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed saving SQL query (${res.status}): ${body}`);
  }
  return (await res.json()) as SavedSqlQuery;
}

export async function deleteSavedSqlQuery(id: string): Promise<void> {
  const res = await apiFetch(`/api/sql/saved/${encodeURIComponent(id)}`, {
    method: 'DELETE',
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed deleting saved SQL query (${res.status}): ${body}`);
  }
}

export interface GatewayPeerStatus {
  ae_title: string;
  protocol: 'dimse' | 'dimse_tls' | 'stow_rs' | 'stow_rs_tls' | string;
  endpoint: string;
  tls_enabled: boolean;
  supports_prefetch: boolean;
  source?: 'config' | 'runtime' | string;
  removable?: boolean;
  has_egress_policy?: boolean;
}

export interface SpoolInflightStudySnapshot {
  study_uid_sha256: string;
  sop_count: number;
  active_associations: number;
  age_ms: number;
  idle_ms: number;
  released: boolean;
  calling_aes: string[];
}

export interface SpoolRecentAssembly {
  study_uid_sha256: string;
  ingest_mode: string;
  sop_count: number;
  series_count: number;
  modalities: string[];
  calling_aes: string[];
  receive_count: number;
  is_duplicate_resend: boolean;
  lance_series_ingested: number;
  lance_frames_ingested: number;
  assembled_at_micros: number;
}

export interface SpoolStatusSnapshot {
  enabled: boolean;
  ingest_mode: string;
  spool_dir?: string | null;
  grace_ms: number;
  idle_debounce_ms: number;
  max_study_wait_ms: number;
  inflight_bytes: number;
  max_inflight_bytes: number;
  inflight_utilization_pct: number;
  inflight_studies_count: number;
  inflight_studies: SpoolInflightStudySnapshot[];
  assembled_history_entries: number;
  max_history_entries: number;
  recent_assemblies: SpoolRecentAssembly[];
}

export interface GatewayMetricsSummary {
  dimse_associations_active: number;
  dimse_associations_accepted: number;
  dimse_associations_rejected: number;
  study_routes_total: number;
  stow_pushes_total: number;
  prefetch_runs_total: number;
  prefetch_priors_moved_total: number;
  outbound_retry_queue_depth?: number;
}

export interface GatewayStatusResponse {
  dimse_enabled: boolean;
  dimse_ae_title: string | null;
  dimse_port: number | null;
  dimse_strict_ae: boolean;
  dimse_tls_enabled: boolean;
  dimse_mtls_enabled: boolean;
  dimse_outbound_tls_enabled: boolean;
  dimse_allowed_calling_aes: string[];
  ingest_mode: string;
  prefetch_enabled: boolean;
  prefetch_source_ae: string | null;
  prefetch_move_destination_ae: string | null;
  prefetch_max_priors: number;
  prefetch_lookback_days: number;
  prefetch_match_modality: boolean;
  prefetch_match_body_part: boolean;
  peers: GatewayPeerStatus[];
  spool: SpoolStatusSnapshot;
  telemetry: GatewayMetricsSummary;
}

export async function fetchGatewayStatus(): Promise<GatewayStatusResponse> {
  const res = await apiFetch('/api/gateway/status', {
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed loading gateway status (${res.status}): ${body}`);
  }
  return (await res.json()) as GatewayStatusResponse;
}

export interface GatewayPeerTestResponse {
  ae_title: string;
  protocol: string;
  endpoint: string;
  tls_enabled: boolean;
  ok: boolean;
  latency_ms: number;
  dimse_status?: number;
  http_status?: number;
  detail: string;
}

export interface GatewaySpoolFlushResponse {
  flushed_studies: number;
  total_sops: number;
  assembled: SpoolRecentAssembly[];
}

export async function registerGatewayPeer(
  aeTitle: string,
  endpoint: string,
): Promise<GatewayPeerStatus> {
  const res = await apiFetch('/api/gateway/peers', {
    method: 'POST',
    headers: {
      Accept: 'application/json',
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({ ae_title: aeTitle, endpoint }),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed registering peer ${aeTitle} (${res.status}): ${body}`);
  }
  return (await res.json()) as GatewayPeerStatus;
}

export async function deleteGatewayPeer(
  aeTitle: string,
): Promise<{ deleted: boolean; ae_title: string }> {
  const res = await apiFetch(`/api/gateway/peers/${encodeURIComponent(aeTitle)}`, {
    method: 'DELETE',
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed removing peer ${aeTitle} (${res.status}): ${body}`);
  }
  return (await res.json()) as { deleted: boolean; ae_title: string };
}

export async function testGatewayPeer(aeTitle: string): Promise<GatewayPeerTestResponse> {
  const res = await apiFetch(`/api/gateway/peers/${encodeURIComponent(aeTitle)}/test`, {
    method: 'POST',
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed testing peer ${aeTitle} (${res.status}): ${body}`);
  }
  return (await res.json()) as GatewayPeerTestResponse;
}

export async function flushGatewaySpool(
  studyUidHash?: string,
): Promise<GatewaySpoolFlushResponse> {
  const res = await apiFetch('/api/gateway/spool/flush', {
    method: 'POST',
    headers: {
      Accept: 'application/json',
      'Content-Type': 'application/json',
    },
    body: JSON.stringify(studyUidHash ? { study_uid_hash: studyUidHash } : {}),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed flushing spool (${res.status}): ${body}`);
  }
  return (await res.json()) as GatewaySpoolFlushResponse;
}

export interface ReplaceCallingAesResponse {
  static_calling_aes: string[];
  runtime_calling_aes: string[];
  allowed_calling_aes: string[];
  enforced: boolean;
}

export async function replaceGatewayCallingAes(
  callingAes: string[],
): Promise<ReplaceCallingAesResponse> {
  const res = await apiFetch('/api/gateway/calling-aes', {
    method: 'PUT',
    headers: {
      Accept: 'application/json',
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({ calling_aes: callingAes }),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed updating calling-AE allowlist (${res.status}): ${body}`);
  }
  return (await res.json()) as ReplaceCallingAesResponse;
}

export interface PeerEgressPolicy {
  target_transfer_syntax?: string | null;
  tag_overrides: Record<string, string>;
  strip_tags: string[];
  strip_private_tags: boolean;
}

export interface PeerEgressPolicyResponse {
  ae_title: string;
  configured: boolean;
  policy: PeerEgressPolicy;
}

export async function fetchGatewayPeerPolicy(
  aeTitle: string,
): Promise<PeerEgressPolicyResponse> {
  const res = await apiFetch(`/api/gateway/peers/${encodeURIComponent(aeTitle)}/policy`, {
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed loading egress policy for ${aeTitle} (${res.status}): ${body}`);
  }
  return (await res.json()) as PeerEgressPolicyResponse;
}

export async function upsertGatewayPeerPolicy(
  aeTitle: string,
  policy: PeerEgressPolicy,
): Promise<PeerEgressPolicyResponse> {
  const res = await apiFetch(`/api/gateway/peers/${encodeURIComponent(aeTitle)}/policy`, {
    method: 'PUT',
    headers: {
      Accept: 'application/json',
      'Content-Type': 'application/json',
    },
    body: JSON.stringify(policy),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed saving egress policy for ${aeTitle} (${res.status}): ${body}`);
  }
  return (await res.json()) as PeerEgressPolicyResponse;
}

export async function deleteGatewayPeerPolicy(
  aeTitle: string,
): Promise<{ deleted: boolean; ae_title: string }> {
  const res = await apiFetch(`/api/gateway/peers/${encodeURIComponent(aeTitle)}/policy`, {
    method: 'DELETE',
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed removing egress policy for ${aeTitle} (${res.status}): ${body}`);
  }
  return (await res.json()) as { deleted: boolean; ae_title: string };
}

export interface OutboundJobRecord {
  job_id: string;
  idempotency_key?: string | null;
  study_uid_sha256: string;
  series_uid_sha256?: string | null;
  destination_ae: string;
  destination_endpoint: string;
  transport: 'stow_rs' | 'dimse_c_store' | string;
  state: 'pending' | 'retrying' | 'delivered' | 'dead_letter' | string;
  attempts: number;
  max_attempts: number;
  instance_count: number;
  payload_bytes: number;
  next_attempt_at_ms: number;
  created_at_ms: number;
  updated_at_ms: number;
  last_error?: string | null;
}

export interface OutboundQueueStatus {
  enabled: boolean;
  queue_dir: string;
  pending: number;
  retrying: number;
  delivered: number;
  dead_letter: number;
  recent_jobs: OutboundJobRecord[];
}

export async function fetchOutboundQueueStatus(): Promise<OutboundQueueStatus> {
  const res = await apiFetch('/api/gateway/outbound/status', {
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed loading outbound queue status (${res.status}): ${body}`);
  }
  return (await res.json()) as OutboundQueueStatus;
}

export async function retryOutboundJob(jobId: string): Promise<OutboundJobRecord> {
  const res = await apiFetch(`/api/gateway/outbound/${encodeURIComponent(jobId)}/retry`, {
    method: 'POST',
    headers: { Accept: 'application/json' },
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`Failed retrying outbound job ${jobId} (${res.status}): ${body}`);
  }
  return (await res.json()) as OutboundJobRecord;
}

export interface MwlQueryRequest {
  source_ae: string;
  scheduled_station_ae?: string;
  modality?: string;
  scheduled_date?: string;
  accession_number?: string;
  patient_id?: string;
  study_instance_uid?: string;
  limit?: number;
}

export interface MwlWorklistItem {
  patient_id?: string;
  patient_name?: string;
  patient_birth_date?: string;
  patient_sex?: string;
  accession_number?: string;
  study_instance_uid?: string;
  study_uid_sha256?: string;
  requested_procedure_id?: string;
  requested_procedure_description?: string;
  referring_physician_name?: string;
  scheduled_station_ae?: string;
  scheduled_start_date?: string;
  scheduled_start_time?: string;
  modality?: string;
  scheduled_procedure_step_id?: string;
  scheduled_procedure_step_description?: string;
}

export interface MwlQueryResponse {
  source_ae: string;
  count: number;
  items: MwlWorklistItem[];
}

export async function queryGatewayMwl(req: MwlQueryRequest): Promise<MwlQueryResponse> {
  const res = await apiFetch('/api/gateway/mwl/query', {
    method: 'POST',
    headers: {
      Accept: 'application/json',
      'Content-Type': 'application/json',
    },
    body: JSON.stringify(req),
  });
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`MWL query failed (${res.status}): ${body}`);
  }
  return (await res.json()) as MwlQueryResponse;
}
