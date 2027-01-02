import { type FormEvent, useState } from 'react';
import {
  createStudyKeyObject,
  fetchKeyObjectDicomBlob,
  type FrameDescriptor,
  KOS_CID7010_TITLES,
  type KosReferencedObject,
  type KosSummary,
  type SeriesSummary,
} from '../../api/client';

interface KeyObjectsDrawerProps {
  series: SeriesSummary;
  activeFrame: FrameDescriptor | null;
  keyObjects: KosSummary[];
  canAnnotate: boolean;
  deidentifyEnabled: boolean;
  onKeyObjectCreated: (kos: KosSummary) => void;
  onJumpToReference: (ref: KosReferencedObject) => void;
  onCatalogUpdated?: () => Promise<void> | void;
  onClose: () => void;
}

export function KeyObjectsDrawer({
  series,
  activeFrame,
  keyObjects,
  canAnnotate,
  deidentifyEnabled,
  onKeyObjectCreated,
  onJumpToReference,
  onCatalogUpdated,
  onClose,
}: KeyObjectsDrawerProps) {
  const [titleCode, setTitleCode] = useState<string>('113000');
  const [description, setDescription] = useState<string>('');
  const [retrieveAeTitle, setRetrieveAeTitle] = useState<string>('');
  const [saving, setSaving] = useState<boolean>(false);
  const [status, setStatus] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const handleDownloadDicom = (kos: KosSummary) => {
    setError(null);
    void fetchKeyObjectDicomBlob(
      kos.study_instance_uid,
      kos.kos_series_instance_uid,
      kos.kos_sop_instance_uid,
    )
      .then((blob) => {
        const url = URL.createObjectURL(blob);
        const a = document.createElement('a');
        a.href = url;
        const safeSop = kos.kos_sop_instance_uid.replace(/[^a-zA-Z0-9._-]/g, '_');
        a.download = `kos-${safeSop}.dcm`;
        a.click();
        URL.revokeObjectURL(url);
      })
      .catch((err) => {
        setError(err instanceof Error ? err.message : 'Failed downloading KOS DICOM');
      });
  };

  const handleCreate = (e: FormEvent) => {
    e.preventDefault();
    if (!activeFrame) return;
    setSaving(true);
    setError(null);
    setStatus(null);
    void createStudyKeyObject(series.study_instance_uid, {
      title_code: titleCode,
      description: description.trim() || undefined,
      retrieve_ae_title: retrieveAeTitle.trim() || undefined,
      references: [
        {
          series_instance_uid: series.series_instance_uid,
          sop_instance_uid: activeFrame.sop_instance_uid,
          sop_class_uid: activeFrame.sop_class_uid || undefined,
          frame_numbers: activeFrame.frame_number >= 1 ? [activeFrame.frame_number] : undefined,
        },
      ],
      deidentify: deidentifyEnabled ? true : undefined,
    })
      .then(async (res) => {
        onKeyObjectCreated(res.summary);
        setDescription('');
        setStatus(`Created KOS "${res.summary.title.code_meaning}".`);
        await onCatalogUpdated?.();
      })
      .catch((err) => {
        setError(err instanceof Error ? err.message : 'Failed creating key object selection');
      })
      .finally(() => {
        setSaving(false);
      });
  };

  return (
    <aside className="similar-panel scroller rtstruct-drawer" aria-label="Key Object Selections">
      <div className="similar-panel-header">
        <h2 className="similar-panel-title">Key Object Selections</h2>
        <button type="button" className="btn" onClick={() => onClose()}>
          Close
        </button>
      </div>
      <p className="similar-panel-sub">
        DICOM PS3.3 KOS (<code>1.2.840.10008.5.1.4.1.1.88.59</code>) TID 2010 / CID 7010 &amp; IHE
        XDS-I.b manifests.
      </p>
      {status && (
        <div role="status" aria-live="polite" className="similar-status">
          {status}
        </div>
      )}
      {error && (
        <div role="alert" className="tag-error-msg">
          {error}
        </div>
      )}
      {keyObjects.length === 0 ? (
        <p className="similar-status">No Key Object Selection documents for this study yet.</p>
      ) : (
        <ul className="gsps-list">
          {keyObjects.map((kos) => (
            <li key={kos.kos_sop_instance_uid} className="gsps-item">
              <div className="gsps-item-head">
                <strong>
                  {kos.title.code_value} · {kos.title.code_meaning}
                </strong>
                <button
                  type="button"
                  className="btn"
                  onClick={() => handleDownloadDicom(kos)}
                >
                  Download .dcm
                </button>
              </div>
              {kos.description && <p className="similar-panel-sub">{kos.description}</p>}
              <div className="similar-panel-sub">
                {kos.referenced_objects.length} ref(s)
                {kos.content_date ? ` · ${kos.content_date}` : ''}
                {kos.retrieve_ae_title ? ` · AE: ${kos.retrieve_ae_title}` : ''}
              </div>
              {kos.referenced_objects.length > 0 && (
                <div className="toolbar-group" style={{ flexWrap: 'wrap', marginTop: '0.35rem' }}>
                  {kos.referenced_objects.map((ref, idx) => (
                    <button
                      key={`${ref.sop_instance_uid}-${idx}`}
                      type="button"
                      className="btn"
                      onClick={() => onJumpToReference(ref)}
                    >
                      Jump{' '}
                      {ref.frame_numbers.length > 0
                        ? `F${ref.frame_numbers.join(',')}`
                        : `#${idx + 1}`}
                    </button>
                  ))}
                </div>
              )}
            </li>
          ))}
        </ul>
      )}
      {canAnnotate && (
        <form className="tag-form" onSubmit={handleCreate}>
          <div className="field-group">
            <label htmlFor="kos-title-select" className="similar-panel-sub">
              CID 7010 Title
            </label>
            <select
              id="kos-title-select"
              className="measurement-input"
              value={titleCode}
              onChange={(e) => setTitleCode(e.target.value)}
            >
              {KOS_CID7010_TITLES.map((t) => (
                <option key={t.code_value} value={t.code_value}>
                  {t.code_value} — {t.code_meaning}
                </option>
              ))}
            </select>
          </div>
          <div className="field-group">
            <label htmlFor="kos-desc-input" className="similar-panel-sub">
              Description (optional)
            </label>
            <input
              id="kos-desc-input"
              type="text"
              className="measurement-input"
              value={description}
              onChange={(e) => setDescription(e.target.value)}
              placeholder="e.g. RUL nodule baseline slice"
            />
          </div>
          <div className="field-group">
            <label htmlFor="kos-ae-input" className="similar-panel-sub">
              Retrieve AE Title (optional XDS-I.b)
            </label>
            <input
              id="kos-ae-input"
              type="text"
              className="measurement-input"
              value={retrieveAeTitle}
              onChange={(e) => setRetrieveAeTitle(e.target.value)}
              placeholder="e.g. TOMO_PACS"
              maxLength={16}
            />
          </div>
          <button
            type="submit"
            className="btn btn-primary"
            disabled={!activeFrame || saving}
          >
            {saving ? 'Saving…' : 'Flag Key Frame'}
          </button>
        </form>
      )}
    </aside>
  );
}
