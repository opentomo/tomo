import { forwardRef, useImperativeHandle, useRef, useState, type FormEvent } from 'react';
import {
  ApiUnauthorizedError,
  searchByImage,
  type SearchMode,
  searchStudies,
  type SeriesSummary,
  type SimilarFrameHit,
  type StudySummary,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface ImageSearchModalHandle {
  open: () => void;
}

interface ImageSearchModalProps {
  studies: StudySummary[];
  searchMode: SearchMode;
  onStudiesLoaded: (studies: StudySummary[]) => void;
  onSelectSeries: (series: SeriesSummary) => void;
  onRequestSliceIndex: (sliceIndex: number) => void;
  onApiError: (err: unknown, fallback: string) => void;
}

export const ImageSearchModal = forwardRef<ImageSearchModalHandle, ImageSearchModalProps>(
  function ImageSearchModal(
    { studies, searchMode, onStudiesLoaded, onSelectSeries, onRequestSliceIndex, onApiError },
    ref,
  ) {
  const imageSearchDialogRef = useRef<HTMLDialogElement | null>(null);
  const visualFileInputRef = useRef<HTMLInputElement | null>(null);
  const [visualFile, setVisualFile] = useState<File | null>(null);
  const [visualTextHint, setVisualTextHint] = useState('');
  const [visualModality, setVisualModality] = useState('ALL');
  const [visualHits, setVisualHits] = useState<SimilarFrameHit[]>([]);
  const [visualBusy, setVisualBusy] = useState(false);
  const [visualStatus, setVisualStatus] = useState('');

  useDialogBackdropFallback(imageSearchDialogRef);

  const openImageSearchDialog = () => {
    const dialog = imageSearchDialogRef.current;
    if (dialog && !dialog.open) {
      dialog.showModal();
    }
  };

  const handleImageSearchDialogClose = () => {
    const dialog = imageSearchDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleVisualSearchSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!visualFile) {
      setVisualStatus('Choose a PNG, JPEG, WebP, or DICOM (.dcm) query image first.');
      visualFileInputRef.current?.focus();
      return;
    }
    setVisualBusy(true);
    setVisualStatus('Embedding query image & scanning Lance vectors...');
    try {
      const resp = await searchByImage(visualFile, {
        textHint: visualTextHint,
        modality: visualModality,
        limit: 8,
      });
      setVisualHits(resp.hits);
      setVisualStatus(
        resp.hits.length === 0
          ? `No matching frames found (${resp.embedder}).`
          : `Found ${resp.hits.length} matching slices (${resp.query.source_kind} ${resp.query.width}x${resp.query.height}, ${resp.embedder}).`,
      );
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        imageSearchDialogRef.current?.close();
        onApiError(err, 'Authentication required');
      } else {
        setVisualStatus(err instanceof Error ? err.message : 'Visual search failed');
      }
    } finally {
      setVisualBusy(false);
    }
  };

  const handleSelectVisualHit = async (hit: SimilarFrameHit) => {
    let foundSeries: SeriesSummary | null = null;
    for (const st of studies) {
      const match = st.series.find((s) => s.series_instance_uid === hit.series_instance_uid);
      if (match) {
        foundSeries = match;
        break;
      }
    }
    if (!foundSeries) {
      try {
        const allStudies = await searchStudies('', 'ALL', searchMode, {});
        onStudiesLoaded(allStudies);
        for (const st of allStudies) {
          const match = st.series.find((s) => s.series_instance_uid === hit.series_instance_uid);
          if (match) {
            foundSeries = match;
            break;
          }
        }
      } catch (err) {
        onApiError(err, 'Failed loading matched series');
        return;
      }
    }
    onRequestSliceIndex(hit.slice_sort_index);
    if (foundSeries) {
      onSelectSeries(foundSeries);
    }
    imageSearchDialogRef.current?.close();
  };


    useImperativeHandle(ref, () => ({
      open: openImageSearchDialog,
    }));

    return (
      <dialog
        ref={imageSearchDialogRef}
        className="upload-dialog visual-search-dialog"
        aria-labelledby="visual-search-dialog-title"
        onClose={handleImageSearchDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <form
          className="dialog-form"
          action="/api/search/by-image"
          method="POST"
          aria-labelledby="visual-search-dialog-title"
          onSubmit={(e) => void handleVisualSearchSubmit(e)}
        >
          <h2 id="visual-search-dialog-title">Visual Search (Image-to-Archive)</h2>
          <div className="field-group">
            <label htmlFor="visual-search-file">
              Query image (PNG, JPEG, WebP, or DICOM .dcm)
            </label>
            <input
              ref={visualFileInputRef}
              id="visual-search-file"
              name="file"
              type="file"
              accept=".dcm,.dicom,application/dicom,image/png,image/jpeg,image/webp"
              autoFocus
              onChange={(e) => setVisualFile(e.target.files?.[0] ?? null)}
            />
          </div>
          <div className="field-group">
            <label htmlFor="visual-search-hint">Clinical text hint (optional)</label>
            <input
              id="visual-search-hint"
              name="text_hint"
              type="text"
              className="text-input"
              placeholder="e.g. spiculated nodule, frontal lesion"
              value={visualTextHint}
              onChange={(e) => setVisualTextHint(e.target.value)}
            />
          </div>
          <div className="field-group">
            <label htmlFor="visual-search-modality">Modality filter</label>
            <select
              id="visual-search-modality"
              name="modality"
              className="text-input"
              value={visualModality}
              onChange={(e) => setVisualModality(e.target.value)}
            >
              <option value="ALL">All modalities</option>
              <option value="CT">CT</option>
              <option value="MR">MR</option>
            </select>
          </div>
          {visualStatus && (
            <div role="status" aria-live="polite" className="status-banner">
              {visualStatus}
            </div>
          )}
          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => imageSearchDialogRef.current?.close()}
            >
              Close
            </button>
            <button type="submit" className="btn btn-primary" disabled={visualBusy}>
              Find Matching Slices
            </button>
          </div>
        </form>
        {visualHits.length > 0 && (
          <ul className="visual-results-list" aria-label="Visual search results">
            {visualHits.map((hit) => (
              <li key={`${hit.series_instance_uid}-${hit.sop_instance_uid}-${hit.frame_number}`}>
                <button
                  type="button"
                  className="visual-hit-btn"
                  onClick={() => void handleSelectVisualHit(hit)}
                >
                  <div className="visual-hit-top">
                    <span className="visual-hit-label">
                      [{hit.modality}] {hit.series_description}
                    </span>
                    <span className="visual-score-badge">
                      {(hit.similarity * 100).toFixed(1)}%
                    </span>
                  </div>
                  <span className="visual-hit-meta">
                    {hit.patient_name || 'Patient'} · Instance #{hit.instance_number} · z=
                    {hit.slice_location.toFixed(1)} mm
                  </span>
                </button>
              </li>
            ))}
          </ul>
        )}
      </dialog>

    );
  },
);
