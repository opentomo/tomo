import { forwardRef, useImperativeHandle, useRef, useState, type FormEvent } from 'react';
import {
  ApiForbiddenError,
  ApiUnauthorizedError,
  importNiftiSegmentation,
  type SeriesSummary,
  type StudySummary,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface NiftiSegImportModalHandle {
  open: (study: StudySummary, ser: SeriesSummary) => void;
}

interface NiftiSegImportModalProps {
  onRefreshData: () => Promise<void>;
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
}

export const NiftiSegImportModal = forwardRef<NiftiSegImportModalHandle, NiftiSegImportModalProps>(
  function NiftiSegImportModal({ onRefreshData, onApiError, onStatus }, ref) {
  const niftiDialogRef = useRef<HTMLDialogElement | null>(null);
  const niftiFileInputRef = useRef<HTMLInputElement | null>(null);
  const [niftiTarget, setNiftiTarget] = useState<{ study: StudySummary; series: SeriesSummary } | null>(null);
  const [niftiFile, setNiftiFile] = useState<File | null>(null);
  const [niftiDescInput, setNiftiDescInput] = useState('');
  const [niftiLabelsInput, setNiftiLabelsInput] = useState('1:Lesion');
  const [niftiBusy, setNiftiBusy] = useState(false);
  const [niftiError, setNiftiError] = useState<string | null>(null);

  useDialogBackdropFallback(niftiDialogRef);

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
      await onRefreshData();
      onStatus(
        `Imported NIfTI SEG "${res.series_description}" (${res.segments_created} segments, ${res.seg_frames_written} frames).`,
      );
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        niftiDialogRef.current?.close();
        onApiError(err, 'NIfTI SEG import failed');
      } else {
        setNiftiError(err instanceof Error ? err.message : 'NIfTI SEG import failed');
      }
    } finally {
      setNiftiBusy(false);
    }
  };


    useImperativeHandle(ref, () => ({
      open: openNiftiSegDialog,
    }));

    return (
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

    );
  },
);
