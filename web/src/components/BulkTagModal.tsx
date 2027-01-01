import { forwardRef, useImperativeHandle, useMemo, useRef, useState, type FormEvent } from 'react';
import {
  ApiUnauthorizedError,
  type BulkTagSeriesTarget,
  bulkUpdateSeriesTags,
  parseTagListInput,
  type StudySummary,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface BulkTagModalHandle {
  open: () => void;
}

interface BulkTagModalProps {
  studies: StudySummary[];
  onRefreshData: () => Promise<void>;
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
}

export const BulkTagModal = forwardRef<BulkTagModalHandle, BulkTagModalProps>(
  function BulkTagModal({ studies, onRefreshData, onApiError, onStatus }, ref) {
  const bulkTagDialogRef = useRef<HTMLDialogElement | null>(null);
  const bulkAddTagsRef = useRef<HTMLInputElement | null>(null);
  const [bulkAddTagsInput, setBulkAddTagsInput] = useState('');
  const [bulkRemoveTagsInput, setBulkRemoveTagsInput] = useState('');
  const [bulkIncludeNonImaging, setBulkIncludeNonImaging] = useState(false);
  const [bulkTagError, setBulkTagError] = useState<string | null>(null);
  const [bulkTagBusy, setBulkTagBusy] = useState(false);

  useDialogBackdropFallback(bulkTagDialogRef);

  const bulkTargetSeries = useMemo<BulkTagSeriesTarget[]>(() => {
    const targets: BulkTagSeriesTarget[] = [];
    for (const st of studies) {
      for (const ser of st.series) {
        if (!bulkIncludeNonImaging && (ser.modality === 'SR' || ser.modality === 'SEG')) {
          continue;
        }
        targets.push({
          study_instance_uid: ser.study_instance_uid,
          series_instance_uid: ser.series_instance_uid,
        });
      }
    }
    return targets;
  }, [studies, bulkIncludeNonImaging]);


  const openBulkTagDialog = () => {
    setBulkAddTagsInput('');
    setBulkRemoveTagsInput('');
    setBulkIncludeNonImaging(false);
    setBulkTagError(null);
    bulkTagDialogRef.current?.showModal();
  };

  const handleBulkTagDialogClose = () => {
    setBulkTagError(null);
    const dialog = bulkTagDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleBulkTagSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (bulkTargetSeries.length === 0) {
      setBulkTagError('No matching series are available to tag.');
      return;
    }

    const addTags = parseTagListInput(bulkAddTagsInput);
    const removeTags = parseTagListInput(bulkRemoveTagsInput);
    if (addTags.length === 0 && removeTags.length === 0) {
      setBulkTagError('Enter at least one tag to add or remove.');
      bulkAddTagsRef.current?.focus();
      return;
    }

    const tagPattern = /^[a-z0-9][a-z0-9._-]{0,47}$/;
    const invalidTag = [...addTags, ...removeTags].find((t) => !tagPattern.test(t));
    if (invalidTag) {
      setBulkTagError(
        `Invalid tag "${invalidTag}": use 1-48 chars matching [a-z0-9][a-z0-9._-].`,
      );
      bulkAddTagsRef.current?.focus();
      return;
    }

    const removeSet = new Set(removeTags);
    const overlap = addTags.find((t) => removeSet.has(t));
    if (overlap) {
      setBulkTagError(`Tag "${overlap}" cannot appear in both add and remove lists.`);
      bulkAddTagsRef.current?.focus();
      return;
    }

    setBulkTagError(null);
    setBulkTagBusy(true);
    try {
      const report = await bulkUpdateSeriesTags({
        series: bulkTargetSeries,
        add_tags: addTags,
        remove_tags: removeTags,
      });
      await onRefreshData();
      bulkTagDialogRef.current?.close();
      onStatus(
        `Bulk tagged ${report.series_updated}/${report.series_matched} series (series v${report.series_version}).`,
      );
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        bulkTagDialogRef.current?.close();
        onApiError(err, 'Bulk tagging requires authentication');
      } else {
        setBulkTagError(err instanceof Error ? err.message : 'Bulk tagging failed');
      }
    } finally {
      setBulkTagBusy(false);
    }
  };


    useImperativeHandle(ref, () => ({
      open: openBulkTagDialog,
    }));

    return (
      <dialog
        ref={bulkTagDialogRef}
        className="upload-dialog"
        aria-labelledby="bulk-tag-dialog-title"
        onClose={handleBulkTagDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="bulk-tag-dialog-title">Bulk Tag Matching Series</h2>
        <p className="study-meta" id="bulk-tag-help">
          Apply cohort tags to {bulkTargetSeries.length} matching{' '}
          {bulkTargetSeries.length === 1 ? 'series' : 'series'} across {studies.length}{' '}
          {studies.length === 1 ? 'study' : 'studies'} in one Lance commit (allowed:{' '}
          <code>[a-z0-9][a-z0-9._-]</code>).
        </p>

        <form
          className="dialog-form"
          action="/api/tags/bulk"
          method="POST"
          noValidate
          onSubmit={(e) => void handleBulkTagSubmit(e)}
        >
          <div className="checkbox-row">
            <input
              id="bulk-include-non-imaging"
              name="include_non_imaging"
              type="checkbox"
              className="deid-checkbox"
              checked={bulkIncludeNonImaging}
              onChange={(e) => setBulkIncludeNonImaging(e.target.checked)}
            />
            <label htmlFor="bulk-include-non-imaging">Include SR / SEG series</label>
          </div>

          <div className="field-group">
            <label htmlFor="bulk-add-tags">Add tags (comma-separated)</label>
            <input
              ref={bulkAddTagsRef}
              id="bulk-add-tags"
              name="add_tags"
              type="text"
              list="available-cohort-tags"
              className="text-input"
              placeholder="e.g. pneumo-cohort, train-v1"
              value={bulkAddTagsInput}
              autoFocus
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
              aria-invalid={bulkTagError ? true : undefined}
              aria-describedby={bulkTagError ? 'bulk-tag-help bulk-tag-error' : 'bulk-tag-help'}
              onChange={(e) => {
                setBulkAddTagsInput(e.target.value);
                if (bulkTagError) setBulkTagError(null);
              }}
            />
          </div>

          <div className="field-group">
            <label htmlFor="bulk-remove-tags">Remove tags (comma-separated)</label>
            <input
              id="bulk-remove-tags"
              name="remove_tags"
              type="text"
              list="available-cohort-tags"
              className="text-input"
              placeholder="e.g. draft"
              value={bulkRemoveTagsInput}
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
              aria-invalid={bulkTagError ? true : undefined}
              aria-describedby={bulkTagError ? 'bulk-tag-help bulk-tag-error' : 'bulk-tag-help'}
              onChange={(e) => {
                setBulkRemoveTagsInput(e.target.value);
                if (bulkTagError) setBulkTagError(null);
              }}
            />
          </div>

          {bulkTagError && (
            <div id="bulk-tag-error" role="alert" className="bulk-tag-error">
              {bulkTagError}
            </div>
          )}

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => bulkTagDialogRef.current?.close()}
            >
              Cancel
            </button>
            <button
              type="submit"
              className="btn btn-primary"
              disabled={bulkTagBusy || bulkTargetSeries.length === 0}
            >
              Apply Bulk Tags
            </button>
          </div>
        </form>
      </dialog>

    );
  },
);
