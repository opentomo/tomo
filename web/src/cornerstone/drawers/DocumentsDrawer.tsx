import {
  type EncapsulatedPdfSummary,
  fetchEncapsulatedPdfBlob,
  type SeriesSummary,
  uploadSeriesEncapsulatedPdf,
} from '../../api/client';

interface DocumentsDrawerProps {
  series: SeriesSummary;
  siblingSeries: SeriesSummary[];
  documents: EncapsulatedPdfSummary[];
  canAnnotate: boolean;
  deidentifyEnabled: boolean;
  pdfTitleInput: string;
  setPdfTitleInput: (v: string) => void;
  pdfUploading: boolean;
  setPdfUploading: (v: boolean) => void;
  pdfUploadStatus: string | null;
  setPdfUploadStatus: (v: string | null) => void;
  pdfUploadError: string | null;
  setPdfUploadError: (v: string | null) => void;
  onSelectSeries: (s: SeriesSummary) => void;
  onDocumentAdded: (doc: EncapsulatedPdfSummary) => void;
  onCatalogUpdated?: () => Promise<void> | void;
  onClose: () => void;
}

export function DocumentsDrawer({
  series,
  siblingSeries,
  documents,
  canAnnotate,
  deidentifyEnabled,
  pdfTitleInput,
  setPdfTitleInput,
  pdfUploading,
  setPdfUploading,
  pdfUploadStatus,
  setPdfUploadStatus,
  pdfUploadError,
  setPdfUploadError,
  onSelectSeries,
  onDocumentAdded,
  onCatalogUpdated,
  onClose,
}: DocumentsDrawerProps) {
  return (
          <aside className="similar-panel scroller rtstruct-drawer" aria-label="Encapsulated PDF Documents">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">Encapsulated PDF Documents</h2>
              <button
                type="button"
                className="btn"
                onClick={() => onClose()}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              DICOM Encapsulated PDF (`1.2.840.10008.5.1.4.1.1.104.1`) documents attached to this study.
            </p>
            {pdfUploadStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {pdfUploadStatus}
              </div>
            )}
            {pdfUploadError && (
              <div role="alert" className="tag-error-msg">
                {pdfUploadError}
              </div>
            )}
            {documents.length === 0 ? (
              <p className="similar-status">No PDF documents attached to this study yet.</p>
            ) : (
              <ul className="gsps-list">
                {documents.map((doc) => {
                  const docSeries = siblingSeries.find(
                    (s) => s.series_instance_uid === doc.series_instance_uid,
                  );
                  return (
                    <li key={doc.sop_instance_uid} className="gsps-item">
                      <div className="gsps-item-head">
                        <strong>{doc.document_title}</strong>
                        <div className="toolbar-group">
                          {docSeries && (
                            <button
                              type="button"
                              className="btn"
                              onClick={() => onSelectSeries(docSeries)}
                            >
                              View
                            </button>
                          )}
                          <button
                            type="button"
                            className="btn"
                            onClick={() => {
                              void fetchEncapsulatedPdfBlob(
                                doc.study_instance_uid,
                                doc.series_instance_uid,
                                doc.sop_instance_uid,
                              ).then((blob) => {
                                const url = URL.createObjectURL(blob);
                                const a = document.createElement('a');
                                a.href = url;
                                a.download = `${doc.document_title.replace(/[^a-zA-Z0-9._-]/g, '_')}.pdf`;
                                a.click();
                                URL.revokeObjectURL(url);
                              });
                            }}
                          >
                            Download
                          </button>
                        </div>
                      </div>
                      <div className="similar-panel-sub">
                        {doc.byte_length.toLocaleString()} bytes
                        {doc.content_date ? ` · ${doc.content_date}` : ''}
                      </div>
                    </li>
                  );
                })}
              </ul>
            )}
            {canAnnotate && (
              <form
                className="tag-form"
                onSubmit={(e) => {
                  e.preventDefault();
                }}
              >
                <div className="field-group">
                  <label htmlFor="pdf-title-input" className="similar-panel-sub">
                    Document Title
                  </label>
                  <input
                    id="pdf-title-input"
                    type="text"
                    className="measurement-input"
                    value={pdfTitleInput}
                    onChange={(e) => setPdfTitleInput(e.target.value)}
                  />
                </div>
                <div className="field-group">
                  <label htmlFor="pdf-file-input" className="similar-panel-sub">
                    Upload PDF
                  </label>
                  <input
                    id="pdf-file-input"
                    type="file"
                    accept="application/pdf,.pdf"
                    disabled={pdfUploading}
                    onChange={(e) => {
                      const file = e.target.files?.[0];
                      if (!file || !series) return;
                      setPdfUploading(true);
                      setPdfUploadError(null);
                      setPdfUploadStatus(null);
                      void uploadSeriesEncapsulatedPdf(
                        series.study_instance_uid,
                        series.series_instance_uid,
                        file,
                        {
                          title: pdfTitleInput.trim() || file.name.replace(/\.pdf$/i, ''),
                          deidentify: deidentifyEnabled ? true : undefined,
                        },
                      )
                        .then(async (res) => {
                          onDocumentAdded(res.summary);
                          setPdfUploadStatus(`Uploaded "${res.summary.document_title}".`);
                          await onCatalogUpdated?.();
                        })
                        .catch((err) => {
                          setPdfUploadError(
                            err instanceof Error ? err.message : 'PDF upload failed',
                          );
                        })
                        .finally(() => {
                          setPdfUploading(false);
                          e.target.value = '';
                        });
                    }}
                  />
                </div>
              </form>
            )}
          </aside>

  );
}
