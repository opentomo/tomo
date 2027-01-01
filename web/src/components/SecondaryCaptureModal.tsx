import { forwardRef, useImperativeHandle, useRef, useState, type FormEvent } from 'react';
import {
  ApiForbiddenError,
  ApiUnauthorizedError,
  createSecondaryCapture,
  type CreateSecondaryCaptureResponse,
  type ScBoundingBox,
  type SeriesSummary,
  type StoreStats,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface SecondaryCaptureModalHandle {
  open: () => void;
}

interface SecondaryCaptureModalProps {
  stats: StoreStats | null;
  selectedSeries: SeriesSummary | null;
  onRefreshData: () => Promise<void>;
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
}

export const SecondaryCaptureModal = forwardRef<SecondaryCaptureModalHandle, SecondaryCaptureModalProps>(
  function SecondaryCaptureModal(
    { stats, selectedSeries, onRefreshData, onApiError, onStatus },
    ref,
  ) {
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

  useDialogBackdropFallback(scDialogRef);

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
      onStatus(
        `Created DICOM Secondary Capture (${res.rows}×${res.columns} RGB) in Lance.`,
      );
      await onRefreshData();
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        scDialogRef.current?.close();
        onApiError(err, 'Secondary Capture requires annotate or admin role');
      } else {
        setScError(err instanceof Error ? err.message : 'Secondary Capture export failed');
      }
    } finally {
      setScBusy(false);
    }
  };


    useImperativeHandle(ref, () => ({
      open: openScDialog,
    }));

    return (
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

    );
  },
);
