import { forwardRef, useImperativeHandle, useRef, useState, type FormEvent } from 'react';
import { ingestDirectory, type StoreStats, uploadDicomFiles } from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface UploadModalHandle {
  open: () => void;
}

interface UploadModalProps {
  stats: StoreStats | null;
  busy: boolean;
  setBusy: (busy: boolean) => void;
  onRefreshData: () => Promise<void>;
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
}

export const UploadModal = forwardRef<UploadModalHandle, UploadModalProps>(
  function UploadModal({ stats, busy, setBusy, onRefreshData, onApiError, onStatus }, ref) {
  const [dirPath, setDirPath] = useState('');
  const [selectedFiles, setSelectedFiles] = useState<FileList | null>(null);
  const [deidentifyUpload, setDeidentifyUpload] = useState(false);
  const uploadDialogRef = useRef<HTMLDialogElement | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  useDialogBackdropFallback(uploadDialogRef);

  const openUploadDialog = () => {
    const dialog = uploadDialogRef.current;
    if (dialog && !dialog.open) {
      dialog.showModal();
    }
  };

  const handleDialogClose = () => {
    const dialog = uploadDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
    setDeidentifyUpload(false);
  };


  const handleUploadSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    setBusy(true);
    const useDeid = Boolean(stats?.deidentify_enabled) || deidentifyUpload;
    try {
      let report;
      if (selectedFiles && selectedFiles.length > 0) {
        report = await uploadDicomFiles(selectedFiles, useDeid);
      } else if (dirPath.trim() && stats?.allow_directory_ingest !== false) {
        report = await ingestDirectory(dirPath.trim(), useDeid);
      } else {
        onStatus(
          stats?.allow_directory_ingest === false
            ? 'Choose one or more .dcm files (server directory ingest is disabled).'
            : 'Choose one or more .dcm files or enter a local directory path.',
        );
        setBusy(false);
        return;
      }
      if (fileInputRef.current) {
        fileInputRef.current.value = '';
      }
      setSelectedFiles(null);
      setDirPath('');
      setDeidentifyUpload(false);
      uploadDialogRef.current?.close();
      await onRefreshData();
      onStatus(
        `Ingested ${report.series_ingested} series (${report.frames_ingested} frames) into Lance v2.2.`,
      );
    } catch (err) {
      onApiError(err, 'Ingest failed');
    } finally {
      setBusy(false);
    }
  };


    useImperativeHandle(ref, () => ({
      open: openUploadDialog,
    }));

    return (
      <dialog
        ref={uploadDialogRef}
        className="upload-dialog"
        aria-labelledby="upload-dialog-title"
        onClose={handleDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <form className="dialog-form" method="POST" onSubmit={(e) => void handleUploadSubmit(e)}>
          <h2 id="upload-dialog-title">Ingest DICOM Files into Lance v2.2</h2>
          <div className="field-group">
            <label htmlFor="dcm-files">Select Part-10 .dcm files</label>
            <input
              ref={fileInputRef}
              id="dcm-files"
              name="files"
              type="file"
              multiple
              accept=".dcm,.dicom,application/dicom"
              autoFocus
              onChange={(e) => setSelectedFiles(e.target.files)}
            />
          </div>
          {stats?.allow_directory_ingest !== false ? (
            <div className="field-group">
              <label htmlFor="dcm-dir-path">Or scan a local server directory path</label>
              <input
                id="dcm-dir-path"
                name="directory_path"
                type="text"
                className="text-input"
                placeholder="/path/to/dicom/study"
                value={dirPath}
                autoCorrect="off"
                autoCapitalize="none"
                spellCheck={false}
                onChange={(e) => setDirPath(e.target.value)}
              />
            </div>
          ) : (
            <p className="study-meta">
              Server filesystem directory ingest is disabled by server security policy.
            </p>
          )}
          <div className="checkbox-row">
            <input
              id="dcm-deidentify"
              name="deidentify"
              type="checkbox"
              className="deid-checkbox"
              checked={Boolean(stats?.deidentify_enabled) || deidentifyUpload}
              disabled={Boolean(stats?.deidentify_enabled)}
              onChange={(e) => setDeidentifyUpload(e.target.checked)}
            />
            <label htmlFor="dcm-deidentify">
              De-identify PHI (DICOM PS3.15 Basic Profile)
              {stats?.deidentify_enabled ? ' — Enforced by server' : ''}
            </label>
          </div>
          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => uploadDialogRef.current?.close()}
            >
              Cancel
            </button>
            <button type="submit" className="btn btn-primary" disabled={busy}>
              Ingest to Lance
            </button>
          </div>
        </form>
      </dialog>

    );
  },
);
