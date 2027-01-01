import type { Dispatch, SetStateAction } from 'react';
import { formatMeasurementSummary, type SerializedMeasurement } from '../measurements';

interface MeasurementsDrawerProps {
  measurements: SerializedMeasurement[];
  measurementLabels: Record<string, string>;
  setMeasurementLabels: Dispatch<SetStateAction<Record<string, string>>>;
  findingsNote: string;
  setFindingsNote: (val: string) => void;
  savingSr: boolean;
  srSaveStatus: string | null;
  canAnnotate: boolean;
  onRemoveMeasurement: (uid: string) => void;
  onSaveMeasurementSr: () => Promise<void>;
  onClose: () => void;
}

export function MeasurementsDrawer({
  measurements,
  measurementLabels,
  setMeasurementLabels,
  findingsNote,
  setFindingsNote,
  savingSr,
  srSaveStatus,
  canAnnotate,
  onRemoveMeasurement,
  onSaveMeasurementSr,
  onClose,
}: MeasurementsDrawerProps) {
  return (
          <aside className="similar-panel scroller" aria-label="Measurements">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">Measurements</h2>
              <button
                type="button"
                className="btn"
                onClick={() => onClose()}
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
                        onClick={() => onRemoveMeasurement(m.uid)}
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
              onClick={() => void onSaveMeasurementSr()}
            >
              {savingSr ? 'Saving SR...' : 'Save DICOM SR (STOW-RS)'}
            </button>
          </aside>

  );
}
