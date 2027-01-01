import { forwardRef, useImperativeHandle, useRef, useState, type FormEvent } from 'react';
import {
  ApiForbiddenError,
  ApiUnauthorizedError,
  fetchInferenceModels,
  type InferenceModelDescriptor,
  type InferenceRunResponse,
  runSeriesInference,
  type SeriesSummary,
  type StudySummary,
  type UpsWorkitem,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface InferenceModalHandle {
  open: (workitem?: UpsWorkitem) => Promise<void>;
}

interface InferenceModalProps {
  studies: StudySummary[];
  selectedSeries: SeriesSummary | null;
  onSelectSeries: (series: SeriesSummary) => void;
  onBeforeOpenFromWorklist: () => void;
  onRefreshData: () => Promise<void>;
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
}

export const InferenceModal = forwardRef<InferenceModalHandle, InferenceModalProps>(
  function InferenceModal(
    {
      studies,
      selectedSeries,
      onSelectSeries,
      onBeforeOpenFromWorklist,
      onRefreshData,
      onApiError,
      onStatus,
    },
    ref,
  ) {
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

  useDialogBackdropFallback(inferenceDialogRef);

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
        onSelectSeries(targetSeries);
      }
      setInferenceWorkitemUid(workitem.workitem_uid);
      onBeforeOpenFromWorklist();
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
      onStatus(res.summary_text);
      await onRefreshData();
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        inferenceDialogRef.current?.close();
        onApiError(err, 'AI inference requires annotate or admin role');
      } else {
        setInferenceError(err instanceof Error ? err.message : 'AI inference execution failed');
      }
    } finally {
      setInferenceBusy(false);
    }
  };


    useImperativeHandle(ref, () => ({
      open: openInferenceDialog,
    }));

    return (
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

    );
  },
);
