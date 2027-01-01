import type { FrameDescriptor, SeriesSummary } from '../../api/client';
import type { DicomTagRow } from '../dicomTags';

interface HeaderInspectorDrawerProps {
  series: SeriesSummary;
  activeFrame: FrameDescriptor | undefined;
  sliceIndex: number;
  headerTitleId: string;
  headerFilterId: string;
  headerFilter: string;
  setHeaderFilter: (v: string) => void;
  headerLoading: boolean;
  headerError: string | null;
  headerDoc: Record<string, unknown> | null;
  headerCopyStatus: string | null;
  allHeaderRows: DicomTagRow[];
  filteredHeaderRows: DicomTagRow[];
  onCopyHeaderJson: () => Promise<void>;
  onClose: () => void;
}

export function HeaderInspectorDrawer({
  series,
  activeFrame,
  sliceIndex,
  headerTitleId,
  headerFilterId,
  headerFilter,
  setHeaderFilter,
  headerLoading,
  headerError,
  headerDoc,
  headerCopyStatus,
  allHeaderRows,
  filteredHeaderRows,
  onCopyHeaderJson,
  onClose,
}: HeaderInspectorDrawerProps) {
  return (
          <aside
            className="similar-panel header-inspector-panel scroller"
            aria-label="DICOM Header Tags"
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                e.stopPropagation();
                onClose();
              }
            }}
          >
            <div className="similar-panel-header">
              <h2 id={headerTitleId} className="similar-panel-title">
                DICOM Header
              </h2>
              <div className="header-inspector-actions">
                <button
                  type="button"
                  className="btn"
                  disabled={!headerDoc}
                  onClick={() => void onCopyHeaderJson()}
                >
                  Copy JSON
                </button>
                <button
                  type="button"
                  className="btn"
                  onClick={() => onClose()}
                >
                  Close
                </button>
              </div>
            </div>
            <p className="similar-panel-sub">
              Slice #{activeFrame?.instance_number ?? sliceIndex + 1} · SOP{' '}
              <code>
                {activeFrame
                  ? activeFrame.sop_instance_uid.slice(-16)
                  : 'N/A'}
              </code>
            </p>
            {(() => {
              const specs: Array<{ label: string; value: string }> = [];
              const scanner = [series.manufacturer, series.manufacturer_model_name]
                .map((s) => s?.trim())
                .filter(Boolean)
                .join(' ');
              if (scanner) specs.push({ label: 'Scanner', value: scanner });
              if (series.institution_name?.trim()) {
                specs.push({ label: 'Institution', value: series.institution_name.trim() });
              }
              if (series.station_name?.trim()) {
                specs.push({ label: 'Station', value: series.station_name.trim() });
              }
              if (series.protocol_name?.trim()) {
                specs.push({ label: 'Protocol', value: series.protocol_name.trim() });
              }
              if (series.convolution_kernel?.trim()) {
                specs.push({ label: 'Recon Kernel', value: series.convolution_kernel.trim() });
              }
              if (series.reconstruction_method?.trim()) {
                specs.push({ label: 'Recon Method', value: series.reconstruction_method.trim() });
              }
              if (
                typeof series.slice_thickness_mm === 'number' &&
                Number.isFinite(series.slice_thickness_mm) &&
                series.slice_thickness_mm > 0
              ) {
                specs.push({ label: 'Slice Thickness', value: `${series.slice_thickness_mm} mm` });
              }
              if (
                typeof series.ctdi_vol === 'number' &&
                Number.isFinite(series.ctdi_vol) &&
                series.ctdi_vol > 0
              ) {
                specs.push({ label: 'CTDIvol', value: `${series.ctdi_vol} mGy` });
              }
              if (series.scanner_software_version?.trim()) {
                specs.push({ label: 'Software', value: series.scanner_software_version.trim() });
              }
              if (series.device_serial_number?.trim()) {
                specs.push({ label: 'Serial #', value: series.device_serial_number.trim() });
              }
              if (series.study_time?.trim()) {
                specs.push({ label: 'Study Time', value: series.study_time.trim() });
              }
              if (specs.length === 0) return null;
              return (
                <section className="acq-inspector-section" aria-label="Acquisition Specifications">
                  <h3 className="acq-inspector-title">Acquisition Specifications</h3>
                  <dl className="acq-spec-grid">
                    {specs.map((spec) => (
                      <div key={spec.label} className="acq-spec-item">
                        <dt>{spec.label}</dt>
                        <dd>{spec.value}</dd>
                      </div>
                    ))}
                  </dl>
                </section>
              );
            })()}
            {headerCopyStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {headerCopyStatus}
              </div>
            )}
            <div className="field-group">
              <label htmlFor={headerFilterId} className="similar-panel-sub">
                Filter DICOM tags
              </label>
              <input
                id={headerFilterId}
                type="search"
                className="measurement-input"
                placeholder="Tag, keyword, or value..."
                autoCorrect="off"
                autoCapitalize="none"
                spellCheck={false}
                value={headerFilter}
                onChange={(e) => setHeaderFilter(e.target.value)}
              />
            </div>
            {headerLoading && (
              <p className="similar-panel-sub">Loading PS3.18 instance metadata...</p>
            )}
            {headerError && (
              <div role="alert" className="tag-error-msg">
                {headerError}
              </div>
            )}
            {!headerLoading && !headerError && (
              <>
                <p className="similar-panel-sub">
                  Showing {filteredHeaderRows.length} of {allHeaderRows.length} tags
                </p>
                {filteredHeaderRows.length === 0 ? (
                  <p className="similar-status">No matching DICOM tags found.</p>
                ) : (
                  <div
                    className="header-tag-table-wrap"
                    role="region"
                    aria-labelledby={headerTitleId}
                    tabIndex={0}
                  >
                    <table className="header-tag-table">
                      <thead>
                        <tr>
                          <th scope="col">Tag</th>
                          <th scope="col">VR</th>
                          <th scope="col">Keyword</th>
                          <th scope="col">Value</th>
                        </tr>
                      </thead>
                      <tbody>
                        {filteredHeaderRows.map((row) => (
                          <tr key={row.rawTag}>
                            <th scope="row" className="header-tag-id">
                              {row.tag}
                            </th>
                            <td className="header-tag-vr">{row.vr}</td>
                            <td className="header-tag-kw">{row.keyword}</td>
                            <td className="header-tag-val">{row.value}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
              </>
            )}
          </aside>

  );
}
