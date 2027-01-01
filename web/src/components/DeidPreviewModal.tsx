import {
  forwardRef,
  useImperativeHandle,
  useRef,
  useState,
  type FormEvent,
} from 'react';
import {
  ApiForbiddenError,
  ApiUnauthorizedError,
  type DeidDateStrategy,
  type DeidPreviewReport,
  type DeidProfile,
  parseTagListInput,
  previewDeidPolicy,
  type SeriesSummary,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface DeidPreviewModalHandle {
  open: () => void;
}

interface DeidPreviewModalProps {
  selectedSeries: SeriesSummary | null;
  onApiError: (err: unknown, fallback: string) => void;
}

export const DeidPreviewModal = forwardRef<DeidPreviewModalHandle, DeidPreviewModalProps>(
  function DeidPreviewModal({ selectedSeries, onApiError }, ref) {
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


  useDialogBackdropFallback(deidDialogRef);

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
        onApiError(err, 'De-ID preview requires admin authentication');
      } else {
        setDeidError(err instanceof Error ? err.message : 'Failed running De-ID preview');
      }
    } finally {
      setDeidBusy(false);
    }
  };


    useImperativeHandle(
      ref,
      () => ({
        open: openDeidDialog,
      }),
      [],
    );

    return (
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

    );
  },
);
