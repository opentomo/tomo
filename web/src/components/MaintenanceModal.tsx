import {
  forwardRef,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
  type Dispatch,
  type FormEvent,
  type SetStateAction,
} from 'react';
import {
  cancelJob,
  compactDatasets,
  fetchJobs,
  type JobRecord,
  parseTagListInput,
  reembedDatasets,
  type RetentionReport,
  runRetentionPolicy,
  startCompactJob,
  startReembedJob,
  type StoreStats,
  type StudySummary,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface MaintenanceModalHandle {
  open: () => void;
}

interface MaintenanceModalProps {
  stats: StoreStats | null;
  studies: StudySummary[];
  authRequired: boolean;
  busy: boolean;
  setBusy: (busy: boolean) => void;
  activeJobCount: number;
  setActiveJobCount: Dispatch<SetStateAction<number>>;
  onRefreshData: () => Promise<void>;
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
}

export const MaintenanceModal = forwardRef<MaintenanceModalHandle, MaintenanceModalProps>(
  function MaintenanceModal(
    {
      stats,
      studies,
      authRequired,
      busy,
      setBusy,
      activeJobCount,
      setActiveJobCount,
      onRefreshData,
      onApiError,
      onStatus,
    },
    ref,
  ) {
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
  const seenTerminalJobIdsRef = useRef<Set<string>>(new Set());

  useDialogBackdropFallback(maintDialogRef);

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
              await onRefreshData();
              onStatus(`Background ${job.kind} job ${job.id} completed.`);
            } else if (job.status === 'failed') {
              onStatus(
                `Background ${job.kind} job ${job.id} failed: ${job.error ?? 'unknown error'}`,
              );
            } else if (job.status === 'cancelled') {
              onStatus(`Background ${job.kind} job ${job.id} cancelled.`);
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
  }, [activeJobCount, authRequired, onRefreshData, onStatus, setActiveJobCount]);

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
      onStatus(`Started background re-embedding job ${job.id}.`);
    } catch (err) {
      onApiError(err, 'Async re-embedding failed');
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
      onStatus(`Started background compaction job ${job.id}.`);
    } catch (err) {
      onApiError(err, 'Async compaction failed');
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
        onStatus(`Cancelled job ${updated.id}.`);
      } else {
        onStatus(`Cancellation requested for job ${updated.id}.`);
      }
    } catch (err) {
      onApiError(err, 'Cancel job failed');
    }
  };

  const handleMaintDialogClose = () => {
    const dialog = maintDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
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
      await onRefreshData();
      maintDialogRef.current?.close();
      const skippedS = report.series_skipped ?? 0;
      const skippedF = report.frames_skipped ?? 0;
      const skipNote =
        skippedS > 0 || skippedF > 0 ? ` (${skippedS} series, ${skippedF} frames skipped)` : '';
      onStatus(
        `Re-embedded ${report.series_reembedded} series (${report.frames_reembedded} frames) with ${report.embedder} in ${report.duration_ms} ms.${skipNote}`,
      );
    } catch (err) {
      onApiError(err, 'Re-embedding failed');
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
      await onRefreshData();
      maintDialogRef.current?.close();
      const totalReclaimed = report.series.bytes_removed + report.frames.bytes_removed;
      onStatus(
        `Compacted Lance datasets (series v${report.series.version}, frames v${report.frames.version}, ${totalReclaimed} bytes reclaimed).`,
      );
    } catch (err) {
      onApiError(err, 'Compaction failed');
    } finally {
      setBusy(false);
    }
  };

  const handleRetentionDryRun = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!retentionCutoffDate.trim()) {
      onStatus('Select a retention cutoff date.');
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
      onStatus(
        `Retention dry-run (${report.cutoff_date}): ${report.matched_studies} study candidate(s), ${report.protected_by_tags} protected by tags.`,
      );
    } catch (err) {
      onApiError(err, 'Retention preview failed');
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
      await onRefreshData();
      maintDialogRef.current?.close();
      onStatus(
        `Retention applied (${report.cutoff_date}): deleted ${report.deleted_studies} studies (${report.deleted_frames} frames)${report.compacted ? ' and compacted storage' : ''}.`,
      );
    } catch (err) {
      onApiError(err, 'Retention apply failed');
    } finally {
      setRetentionBusy(false);
    }
  };


  const staleSeriesCount = stats?.embedding_provenance?.stale_series_count ?? 0;
  const staleFramesCount = stats?.embedding_provenance?.stale_frames_count ?? 0;
  const totalStaleVectors = staleSeriesCount + staleFramesCount;
  const provenanceSeriesSummary = Object.entries(stats?.embedding_provenance?.series_by_model ?? {})
    .map(([model, count]) => `${model}: ${count}`)
    .join(', ');

  useImperativeHandle(
      ref,
      () => ({
        open: openMaintenanceDialog,
      }),
      [openMaintenanceDialog],
    );

    return (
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

    );
  },
);
