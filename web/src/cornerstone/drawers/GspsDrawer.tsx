import type { FormEvent } from 'react';
import type { GspsSummary } from '../../api/client';

interface GspsDrawerProps {
  presentationStates: GspsSummary[];
  activeGspsId: string | null;
  gspsInverted: boolean;
  setGspsInverted: (v: boolean) => void;
  gspsRotationDeg: number;
  setGspsRotationDeg: (v: number) => void;
  gspsFlipH: boolean;
  setGspsFlipH: (v: boolean) => void;
  gspsLabel: string;
  setGspsLabel: (v: string) => void;
  gspsDesc: string;
  setGspsDesc: (v: string) => void;
  gspsNote: string;
  setGspsNote: (v: string) => void;
  gspsSaving: boolean;
  gspsStatus: string | null;
  gspsError: string | null;
  hudWc: number;
  hudWw: number;
  canAnnotate: boolean;
  applyPresentationTransforms: (
    wc: number | null | undefined,
    ww: number | null | undefined,
    invert: boolean,
    rotationDeg: number,
    flipH: boolean,
  ) => void;
  onApplyGsps: (ps: GspsSummary) => void;
  onSaveGsps: (e: FormEvent<HTMLFormElement>) => Promise<void>;
  onClose: () => void;
}

export function GspsDrawer({
  presentationStates,
  activeGspsId,
  gspsInverted,
  setGspsInverted,
  gspsRotationDeg,
  setGspsRotationDeg,
  gspsFlipH,
  setGspsFlipH,
  gspsLabel,
  setGspsLabel,
  gspsDesc,
  setGspsDesc,
  gspsNote,
  setGspsNote,
  gspsSaving,
  gspsStatus,
  gspsError,
  hudWc,
  hudWw,
  canAnnotate,
  applyPresentationTransforms,
  onApplyGsps,
  onSaveGsps,
  onClose,
}: GspsDrawerProps) {
  return (
          <aside className="similar-panel scroller gsps-drawer" aria-label="GSPS Presentation States">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">GSPS Presentation States</h2>
              <button
                type="button"
                className="btn"
                onClick={() => onClose()}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              DICOM PS3.3 Softcopy Presentation States (W/L, LUT invert, rotation, flip &amp; graphic text).
            </p>
            {gspsStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {gspsStatus}
              </div>
            )}
            {gspsError && (
              <div role="alert" className="tag-error-msg">
                {gspsError}
              </div>
            )}
            {presentationStates.length === 0 ? (
              <p className="similar-status">No GSPS presentation states saved for this series yet.</p>
            ) : (
              <ul className="gsps-list">
                {presentationStates.map((ps) => {
                  const isActive = activeGspsId === ps.pr_sop_instance_uid;
                  return (
                    <li
                      key={ps.pr_sop_instance_uid}
                      className={isActive ? 'gsps-item is-active' : 'gsps-item'}
                    >
                      <div className="gsps-item-head">
                        <strong>{ps.label}</strong>
                        <button
                          type="button"
                          className="btn"
                          onClick={() => onApplyGsps(ps)}
                        >
                          {isActive ? 'Applied' : 'Apply'}
                        </button>
                      </div>
                      <div className="similar-panel-sub">
                        {ps.window_center != null && ps.window_width != null
                          ? `L:${ps.window_center} W:${ps.window_width}`
                          : 'Default W/L'}{' '}
                        · {ps.invert ? 'INVERSE' : 'IDENTITY'} · {ps.rotation_deg}°
                        {ps.horizontal_flip ? ' · Flip H' : ''}
                        {ps.text_annotations.length > 0
                          ? ` · ${ps.text_annotations.length} note(s)`
                          : ''}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}

            <form className="tag-form" method="POST" onSubmit={(e) => void onSaveGsps(e)}>
              <h3 className="similar-panel-title">Save Current View as GSPS</h3>
              <div className="field-group">
                <label htmlFor="gsps-label-input" className="similar-panel-sub">
                  Label (CS, 1–16 chars)
                </label>
                <input
                  id="gsps-label-input"
                  name="gsps_label"
                  type="text"
                  maxLength={16}
                  className="measurement-input"
                  value={gspsLabel}
                  onChange={(e) => setGspsLabel(e.target.value)}
                />
              </div>
              <div className="field-group">
                <label htmlFor="gsps-desc-input" className="similar-panel-sub">
                  Description
                </label>
                <input
                  id="gsps-desc-input"
                  name="gsps_description"
                  type="text"
                  className="measurement-input"
                  placeholder="Optional description"
                  value={gspsDesc}
                  onChange={(e) => setGspsDesc(e.target.value)}
                />
              </div>
              <div className="field-group">
                <label htmlFor="gsps-note-input" className="similar-panel-sub">
                  Overlay Text Note
                </label>
                <input
                  id="gsps-note-input"
                  name="gsps_note"
                  type="text"
                  className="measurement-input"
                  placeholder="Optional graphic annotation"
                  value={gspsNote}
                  onChange={(e) => setGspsNote(e.target.value)}
                />
              </div>
              <label className="gsps-checkbox-row">
                <input
                  type="checkbox"
                  checked={gspsInverted}
                  onChange={(e) => {
                    const next = e.target.checked;
                    setGspsInverted(next);
                    applyPresentationTransforms(hudWc, hudWw, next, gspsRotationDeg, gspsFlipH);
                  }}
                />
                <span>Invert Grayscale LUT (INVERSE)</span>
              </label>
              <label className="gsps-checkbox-row">
                <input
                  type="checkbox"
                  checked={gspsFlipH}
                  onChange={(e) => {
                    const next = e.target.checked;
                    setGspsFlipH(next);
                    applyPresentationTransforms(hudWc, hudWw, gspsInverted, gspsRotationDeg, next);
                  }}
                />
                <span>Flip Horizontal</span>
              </label>
              <div className="field-group">
                <label htmlFor="gsps-rotation-select" className="similar-panel-sub">
                  Rotation
                </label>
                <select
                  id="gsps-rotation-select"
                  className="measurement-input"
                  value={gspsRotationDeg}
                  onChange={(e) => {
                    const next = Number(e.target.value);
                    setGspsRotationDeg(next);
                    applyPresentationTransforms(hudWc, hudWw, gspsInverted, next, gspsFlipH);
                  }}
                >
                  <option value={0}>0°</option>
                  <option value={90}>90°</option>
                  <option value={180}>180°</option>
                  <option value={270}>270°</option>
                </select>
              </div>
              <button
                type="submit"
                className="btn btn-primary"
                disabled={!canAnnotate || gspsSaving}
                title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
              >
                {gspsSaving ? 'Saving GSPS...' : 'Save GSPS'}
              </button>
            </form>
          </aside>

  );
}
