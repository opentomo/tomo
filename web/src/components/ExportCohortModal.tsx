import { forwardRef, useImperativeHandle, useRef, useState, type FormEvent } from 'react';
import {
  type CohortExportFormat,
  type CohortScope,
  type DatasetVersionsReport,
  downloadCohortExport,
  fetchDatasetVersions,
} from '../api/client';
import { triggerBlobDownload, useDialogBackdropFallback } from './dialogUtils';

export interface ExportCohortModalHandle {
  open: () => Promise<void>;
}

interface ExportCohortModalProps {
  modality: string;
  busy: boolean;
  setBusy: (busy: boolean) => void;
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
}

export const ExportCohortModal = forwardRef<ExportCohortModalHandle, ExportCohortModalProps>(
  function ExportCohortModal({ modality, busy, setBusy, onApiError, onStatus }, ref) {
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

  useDialogBackdropFallback(exportDialogRef);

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
      onApiError(err, 'Failed to load Lance dataset versions');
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
      onStatus(
        `Exported ${exportScope} cohort (${result.filename}${
          result.datasetVersion ? `, Lance v${result.datasetVersion}` : ''
        }).`,
      );
    } catch (err) {
      onApiError(err, 'Cohort export failed');
    } finally {
      setBusy(false);
    }
  };


    useImperativeHandle(ref, () => ({
      open: openExportDialog,
    }));

    return (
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

    );
  },
);
