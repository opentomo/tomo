import type { FormEvent, MutableRefObject } from 'react';

interface CohortTagsDrawerProps {
  localTags: string[];
  availableTags: string[];
  canAnnotate: boolean;
  tagInput: string;
  setTagInput: (v: string) => void;
  tagInputRef: MutableRefObject<HTMLInputElement | null>;
  tagInteracted: boolean;
  setTagInteracted: (v: boolean) => void;
  tagError: string | null;
  setTagError: (v: string | null) => void;
  tagStatus: string | null;
  tagsSaving: boolean;
  isTagCandidateValid: boolean;
  onAddTag: (e: FormEvent<HTMLFormElement>) => Promise<void>;
  onRemoveTag: (tag: string) => Promise<void>;
  onClose: () => void;
}

export function CohortTagsDrawer({
  localTags,
  availableTags,
  canAnnotate,
  tagInput,
  setTagInput,
  tagInputRef,
  tagInteracted,
  setTagInteracted,
  tagError,
  setTagError,
  tagStatus,
  tagsSaving,
  isTagCandidateValid,
  onAddTag,
  onRemoveTag,
  onClose,
}: CohortTagsDrawerProps) {
  return (
          <aside className="similar-panel scroller" aria-label="Cohort Tags">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">Cohort Tags</h2>
              <button
                type="button"
                className="btn"
                onClick={() => onClose()}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              Persistent labels stored on <code>dicom_series.lance</code> for cohort search and CSV/JSON export.
            </p>
            {tagStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {tagStatus}
              </div>
            )}
            {tagError && (
              <div id="cohort-tag-error" role="alert" className="tag-error-msg">
                {tagError}
              </div>
            )}
            {localTags.length === 0 ? (
              <p className="similar-status">No cohort tags assigned to this series yet.</p>
            ) : (
              <ul className="tag-list">
                {localTags.map((tag) => (
                  <li key={tag} className="tag-chip-item">
                    <span className="tag-chip">{tag}</span>
                    <button
                      type="button"
                      className="btn tag-remove-btn"
                      disabled={!canAnnotate || tagsSaving}
                      title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
                      aria-label={`Remove tag ${tag}`}
                      onClick={() => void onRemoveTag(tag)}
                    >
                      Remove
                    </button>
                  </li>
                ))}
              </ul>
            )}
            <form
              className="tag-form"
              method="POST"
              onSubmit={(e) => void onAddTag(e)}
            >
              <div className="field-group">
                <label htmlFor="cohort-tag-input" className="similar-panel-sub">
                  Add cohort tag
                </label>
                <span id="cohort-tag-hint" className="similar-panel-sub">
                  Lowercase letters, numbers, dots, underscores, or hyphens (1-48 chars).
                </span>
                <input
                  ref={tagInputRef}
                  id="cohort-tag-input"
                  name="cohort_tag"
                  type="text"
                  list="workspace-available-tags"
                  className="measurement-input"
                  placeholder="e.g. lung-rads-4b"
                  pattern={String.raw`[a-zA-Z0-9][a-zA-Z0-9._\-]{0,47}`}
                  autoCorrect="off"
                  autoCapitalize="none"
                  spellCheck={false}
                  enterKeyHint="done"
                  aria-invalid={tagInteracted && !isTagCandidateValid ? 'true' : 'false'}
                  aria-describedby={
                    tagInteracted && !isTagCandidateValid && tagError
                      ? 'cohort-tag-hint cohort-tag-error'
                      : 'cohort-tag-hint'
                  }
                  value={tagInput}
                  onBlur={() => {
                    if (tagInput.trim().length > 0) {
                      setTagInteracted(true);
                    }
                  }}
                  onChange={(e) => {
                    setTagInput(e.target.value);
                    if (tagError) setTagError(null);
                  }}
                />
                <datalist id="workspace-available-tags">
                  {availableTags
                    .filter((t) => !localTags.includes(t))
                    .map((t) => (
                      <option key={t} value={t} />
                    ))}
                </datalist>
              </div>
              <button
                type="submit"
                className="btn btn-primary"
                disabled={!canAnnotate || tagsSaving}
                title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
              >
                {tagsSaving ? 'Saving...' : 'Add Tag'}
              </button>
            </form>
          </aside>

  );
}
