import { forwardRef, useImperativeHandle, useMemo, useRef, useState, type FormEvent } from 'react';
import {
  ApiUnauthorizedError,
  type PrefetchExecutionReport,
  prefetchStudyPriors,
  type SeriesSummary,
  type StoreStats,
  type StudySummary,
} from '../api/client';
import { pickBestPriorForStudy } from '../cornerstone/priorPairing';
import { useDialogBackdropFallback } from './dialogUtils';

export interface PrefetchPriorsModalHandle {
  open: (study: StudySummary) => void;
}

interface PrefetchPriorsModalProps {
  stats: StoreStats | null;
  allImagingSeries: SeriesSummary[];
  onRefreshData: () => Promise<void>;
  onCompareWithPrior: (study: StudySummary) => void;
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
}

export const PrefetchPriorsModal = forwardRef<PrefetchPriorsModalHandle, PrefetchPriorsModalProps>(
  function PrefetchPriorsModal(
    { stats, allImagingSeries, onRefreshData, onCompareWithPrior, onApiError, onStatus },
    ref,
  ) {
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

  useDialogBackdropFallback(prefetchDialogRef);

  const prefetchPriorPair = useMemo(
    () => (prefetchStudy ? pickBestPriorForStudy(prefetchStudy, allImagingSeries) : null),
    [prefetchStudy, allImagingSeries],
  );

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
        onStatus(
          `Prefetch preview (${report.source_ae}): ${report.selected_prior_uids.length} prior(s) eligible (${report.already_local_uids.length} already local).`,
        );
      } else {
        onStatus(
          `Prefetched ${movedCount}/${report.selected_prior_uids.length} prior(s) from ${report.source_ae} (${report.total_completed_subops} instances).`,
        );
        if (movedCount > 0) {
          await onRefreshData();
        }
      }
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        prefetchDialogRef.current?.close();
        onApiError(err, 'Prior-study prefetch requires authentication');
      } else {
        setPrefetchError(err instanceof Error ? err.message : 'Prior-study prefetch failed');
      }
    } finally {
      setPrefetchBusy(false);
    }
  };


    useImperativeHandle(ref, () => ({
      open: openPrefetchDialog,
    }));

    return (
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
                      onCompareWithPrior(prefetchStudy);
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

    );
  },
);
