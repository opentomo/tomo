import { lazy, Suspense } from 'react';
import {
  type EncapsulatedPdfSummary,
  fetchKeyObjectDicomBlob,
  type GspsSummary,
  type KosSummary,
  type RtStructSummary,
  type SeriesSummary,
} from '../api/client';

const LazyWsiViewerPanel = lazy(() =>
  import('./WsiViewerPanel').then((mod) => ({
    default: mod.WsiViewerPanel,
  })),
);

interface NonImagingSeriesViewProps {
  series: SeriesSummary;
  volumetricSibling: SeriesSummary | null;
  pdfBlobUrl: string | null;
  pdfLoadError: string | null;
  onSelectSeries: (series: SeriesSummary) => void;
}

export function NonImagingSeriesView({
  series,
  volumetricSibling,
  pdfBlobUrl,
  pdfLoadError,
  onSelectSeries,
}: NonImagingSeriesViewProps) {
  if (series.modality === 'PR') {
    let parsedPr: GspsSummary | null = null;
    try {
      const rawPr = series.sr_text.split('\n---\n')[0]?.trim();
      if (rawPr?.startsWith('{')) {
        parsedPr = JSON.parse(rawPr) as GspsSummary;
      }
    } catch {
      parsedPr = null;
    }
    return (
      <section className="sr-report-card" aria-label="Presentation State">
        <h2>{parsedPr ? `GSPS: ${parsedPr.label}` : series.series_description}</h2>
        <p>
          <strong>Patient:</strong> {series.patient_name} ({series.patient_id}) ·{' '}
          <strong>Study:</strong> {series.study_description}
        </p>
        {parsedPr ? (
          <pre className="sr-report-pre">
            {[
              `Description: ${parsedPr.description}`,
              `LUT Shape: ${parsedPr.invert ? 'INVERSE' : 'IDENTITY'}`,
              `Rotation: ${parsedPr.rotation_deg}° · Flip Horizontal: ${parsedPr.horizontal_flip ? 'Y' : 'N'}`,
              parsedPr.window_center != null && parsedPr.window_width != null
                ? `Softcopy VOI LUT: L:${parsedPr.window_center} / W:${parsedPr.window_width}`
                : 'Softcopy VOI LUT: Series default',
              parsedPr.text_annotations.length > 0
                ? `Annotations: ${parsedPr.text_annotations.map((a) => a.text).join('; ')}`
                : 'Annotations: None',
            ].join('\n')}
          </pre>
        ) : (
          <pre className="sr-report-pre">{series.sr_text || 'Grayscale Softcopy Presentation State (PR)'}</pre>
        )}
        {volumetricSibling && (
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => onSelectSeries(volumetricSibling)}
          >
            Open Paired {volumetricSibling.modality} Volume ({volumetricSibling.frame_count} slices)
          </button>
        )}
      </section>
    );
  }

  if (series.modality === 'RTSTRUCT') {
    let parsedRt: RtStructSummary | null = null;
    try {
      const rawRt = series.sr_text.split('\n---\n')[0]?.trim();
      if (rawRt?.startsWith('{')) {
        parsedRt = JSON.parse(rawRt) as RtStructSummary;
      }
    } catch {
      parsedRt = null;
    }
    return (
      <section className="sr-report-card" aria-label="RT Structure Set">
        <h2>{parsedRt ? `RTSTRUCT: ${parsedRt.structure_set_label}` : series.series_description}</h2>
        <p>
          <strong>Patient:</strong> {series.patient_name} ({series.patient_id}) ·{' '}
          <strong>Study:</strong> {series.study_description}
        </p>
        {parsedRt ? (
          <ul className="gsps-list">
            {parsedRt.rois.map((roi) => (
              <li key={roi.roi_number} className="gsps-item">
                <div className="gsps-item-head">
                  <span className="rtstruct-roi-label">
                    <span
                      className="rtstruct-roi-swatch"
                      style={{
                        backgroundColor: `rgb(${roi.display_color_rgb[0]}, ${roi.display_color_rgb[1]}, ${roi.display_color_rgb[2]})`,
                      }}
                    />
                    <strong>{roi.roi_name}</strong>
                    <span className="rtstruct-roi-badge">{roi.roi_interpreted_type}</span>
                  </span>
                  <span className="similar-panel-sub">
                    {roi.contour_count} contour(s) · {roi.point_count} pt(s)
                  </span>
                </div>
              </li>
            ))}
          </ul>
        ) : (
          <pre className="sr-report-pre">{series.sr_text || 'DICOM RT Structure Set (RTSTRUCT)'}</pre>
        )}
        {volumetricSibling && (
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => onSelectSeries(volumetricSibling)}
          >
            Open Paired {volumetricSibling.modality} Volume ({volumetricSibling.frame_count} slices)
          </button>
        )}
      </section>
    );
  }

  if (series.modality === 'SM') {
    return (
      <Suspense
        fallback={
          <section className="sr-report-card" aria-label="Loading WSI Viewer">
            <p className="similar-status">Loading whole-slide pathology viewer…</p>
          </section>
        }
      >
        <LazyWsiViewerPanel series={series} />
      </Suspense>
    );
  }

  if (series.modality === 'DOC') {
    let parsedDoc: EncapsulatedPdfSummary | null = null;
    try {
      const rawDoc = series.sr_text.split('\n---\n')[0]?.trim();
      if (rawDoc?.startsWith('{')) {
        parsedDoc = JSON.parse(rawDoc) as EncapsulatedPdfSummary;
      }
    } catch {
      parsedDoc = null;
    }
    const title = parsedDoc?.document_title || series.series_description;
    return (
      <section className="sr-report-card pdf-viewer-card" aria-label="Encapsulated PDF Document">
        <div className="pdf-meta-bar">
          <div>
            <h2>{title}</h2>
            <p className="similar-panel-sub">
              <strong>Patient:</strong> {series.patient_name} ({series.patient_id}) ·{' '}
              <strong>Study:</strong> {series.study_description}
              {parsedDoc ? ` · ${parsedDoc.byte_length.toLocaleString()} bytes` : ''}
            </p>
          </div>
          <div className="toolbar-group">
            {pdfBlobUrl && (
              <a
                className="btn"
                href={pdfBlobUrl}
                download={`${title.replace(/[^a-zA-Z0-9._-]/g, '_')}.pdf`}
              >
                Download PDF
              </a>
            )}
            {volumetricSibling && (
              <button
                type="button"
                className="btn btn-primary"
                onClick={() => onSelectSeries(volumetricSibling)}
              >
                Open Paired {volumetricSibling.modality}
              </button>
            )}
          </div>
        </div>
        {pdfLoadError ? (
          <div role="alert" className="tag-error-msg">
            {pdfLoadError}
          </div>
        ) : pdfBlobUrl ? (
          <iframe
            className="pdf-embed-frame"
            title={title}
            src={pdfBlobUrl}
          />
        ) : (
          <p className="similar-status">Loading PDF document…</p>
        )}
      </section>
    );
  }

  if (series.modality === 'KO') {
    let parsedKos: KosSummary | null = null;
    try {
      const rawKos = series.sr_text.split('\n---\n')[0]?.trim();
      if (rawKos?.startsWith('{')) {
        parsedKos = JSON.parse(rawKos) as KosSummary;
      }
    } catch {
      parsedKos = null;
    }
    return (
      <section className="sr-report-card" aria-label="Key Object Selection">
        <h2>
          {parsedKos
            ? `KOS: ${parsedKos.title.code_value} · ${parsedKos.title.code_meaning}`
            : series.series_description}
        </h2>
        <p>
          <strong>Patient:</strong> {series.patient_name} ({series.patient_id}) ·{' '}
          <strong>Study:</strong> {series.study_description}
        </p>
        {parsedKos ? (
          <>
            <pre className="sr-report-pre">
              {[
                `Title: ${parsedKos.title.code_value} (${parsedKos.title.coding_scheme_designator}) — ${parsedKos.title.code_meaning}`,
                parsedKos.description ? `Description: ${parsedKos.description}` : null,
                parsedKos.retrieve_ae_title
                  ? `Retrieve AE Title: ${parsedKos.retrieve_ae_title}`
                  : null,
                `Referenced Series: ${parsedKos.referenced_series_uids.length}`,
                `Referenced Objects: ${parsedKos.referenced_objects.length}`,
                ...parsedKos.referenced_objects.map(
                  (obj, idx) =>
                    `  [${idx + 1}] Series ${obj.series_instance_uid} / SOP ${obj.sop_instance_uid}${obj.frame_numbers.length > 0 ? ` (frames ${obj.frame_numbers.join(', ')})` : ''}`,
                ),
              ]
                .filter((line): line is string => line !== null)
                .join('\n')}
            </pre>
            <div className="toolbar-group">
              <button
                type="button"
                className="btn"
                onClick={() => {
                  void fetchKeyObjectDicomBlob(
                    parsedKos.study_instance_uid,
                    parsedKos.kos_series_instance_uid,
                    parsedKos.kos_sop_instance_uid,
                  ).then((blob) => {
                    const url = URL.createObjectURL(blob);
                    const a = document.createElement('a');
                    a.href = url;
                    const safeSop = parsedKos.kos_sop_instance_uid.replace(/[^a-zA-Z0-9._-]/g, '_');
                    a.download = `kos-${safeSop}.dcm`;
                    a.click();
                    URL.revokeObjectURL(url);
                  });
                }}
              >
                Download .dcm
              </button>
              {volumetricSibling && (
                <button
                  type="button"
                  className="btn btn-primary"
                  onClick={() => onSelectSeries(volumetricSibling)}
                >
                  Open Paired {volumetricSibling.modality} Volume ({volumetricSibling.frame_count} slices)
                </button>
              )}
            </div>
          </>
        ) : (
          <pre className="sr-report-pre">{series.sr_text || 'DICOM Key Object Selection (KO)'}</pre>
        )}
      </section>
    );
  }

  if (series.modality === 'SR' || series.frame_count === 0) {
    return (
      <section className="sr-report-card" aria-label="Structured Report">
        <h2>{series.series_description}</h2>
        <p>
          <strong>Patient:</strong> {series.patient_name} ({series.patient_id}) ·{' '}
          <strong>Study:</strong> {series.study_description}
        </p>
        <pre className="sr-report-pre">{series.sr_text || 'No structured text content extracted.'}</pre>
        {volumetricSibling && (
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => onSelectSeries(volumetricSibling)}
          >
            Open Paired {volumetricSibling.modality} Volume ({volumetricSibling.frame_count} slices)
          </button>
        )}
      </section>
    );
  }

  return null;
}
