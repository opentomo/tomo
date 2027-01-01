import { forwardRef, useImperativeHandle, useMemo, useRef } from 'react';
import { downloadCohortExport, type StudySummary } from '../api/client';
import { computeCohortAnalytics } from '../cornerstone/cohortCharts';
import { triggerBlobDownload, useDialogBackdropFallback } from './dialogUtils';

export interface AnalyticsModalHandle {
  open: () => void;
}

interface AnalyticsModalProps {
  studies: StudySummary[];
  modality: string;
  onSelectModality: (nextModality: string) => void;
  onSelectManufacturer: (manufacturer: string) => void;
  onSelectProtocol: (protocol: string) => void;
}

export const AnalyticsModal = forwardRef<AnalyticsModalHandle, AnalyticsModalProps>(
  function AnalyticsModal(
    { studies, modality, onSelectModality, onSelectManufacturer, onSelectProtocol },
    ref,
  ) {
    const analyticsDialogRef = useRef<HTMLDialogElement | null>(null);
    useDialogBackdropFallback(analyticsDialogRef);

    const cohortAnalytics = useMemo(() => computeCohortAnalytics(studies), [studies]);

    useImperativeHandle(
      ref,
      () => ({
        open: () => {
          const dlg = analyticsDialogRef.current;
          if (dlg) {
            dlg.returnValue = '';
            dlg.showModal();
          }
        },
      }),
      [],
    );

    return (
      <dialog
        ref={analyticsDialogRef}
        className="upload-dialog analytics-dialog"
        aria-labelledby="analytics-dialog-title"
        {...({ closedby: 'any' } as Record<string, string>)}
        onClose={() => {
          if (analyticsDialogRef.current) analyticsDialogRef.current.returnValue = '';
        }}
      >
        <div className="dialog-form">
          <h2 id="analytics-dialog-title">Cohort Lakehouse Analytics</h2>
          <p className="study-meta">
            Interactive distribution summary across loaded Lance studies with one-click modality pivots and columnar exports.
          </p>

          <div className="analytics-kpis" role="region" aria-label="Cohort Totals">
            <div className="analytics-kpi-card">
              <span className="analytics-kpi-label">Studies</span>
              <strong className="analytics-kpi-value">{cohortAnalytics.totalStudies}</strong>
            </div>
            <div className="analytics-kpi-card">
              <span className="analytics-kpi-label">Series</span>
              <strong className="analytics-kpi-value">{cohortAnalytics.totalSeries}</strong>
            </div>
            <div className="analytics-kpi-card">
              <span className="analytics-kpi-label">Frames</span>
              <strong className="analytics-kpi-value">
                {cohortAnalytics.totalFrames.toLocaleString()}
              </strong>
            </div>
            <div className="analytics-kpi-card">
              <span className="analytics-kpi-label">3D Volumes</span>
              <strong className="analytics-kpi-value">{cohortAnalytics.volumetricSeries}</strong>
            </div>
            {cohortAnalytics.sliceThicknessSummary && (
              <div className="analytics-kpi-card">
                <span className="analytics-kpi-label">Median Slice</span>
                <strong className="analytics-kpi-value">
                  {cohortAnalytics.sliceThicknessSummary.median} mm
                </strong>
              </div>
            )}
            {cohortAnalytics.ctdiVolSummary && (
              <div className="analytics-kpi-card">
                <span className="analytics-kpi-label">Median CTDIvol</span>
                <strong className="analytics-kpi-value">
                  {cohortAnalytics.ctdiVolSummary.median} mGy
                </strong>
              </div>
            )}
          </div>

          {cohortAnalytics.modalities.length === 0 ? (
            <p className="study-meta">
              No studies match the current search filters. Seed phantoms or clear filters to inspect cohort distributions.
            </p>
          ) : (
            <>
              <div className="analytics-chart-grid">
                <section className="analytics-chart-card" aria-label="Modality Distribution">
                  <h3>Series by Modality</h3>
                  <svg
                    className="analytics-svg"
                    viewBox={`0 0 360 ${Math.max(48, cohortAnalytics.modalities.length * 30 + 16)}`}
                    role="img"
                    aria-label={`Series by modality: ${cohortAnalytics.modalities
                      .map((m) => `${m.label} ${m.count} series`)
                      .join(', ')}`}
                  >
                    {(() => {
                      const maxCnt = Math.max(1, ...cohortAnalytics.modalities.map((m) => m.count));
                      return cohortAnalytics.modalities.map((bin, idx) => {
                        const y = 8 + idx * 30;
                        const barWidth = Math.max(4, Math.round((bin.count / maxCnt) * 200));
                        return (
                          <g key={bin.label}>
                            <text x={4} y={y + 16} fill="#e2e8f0" fontSize="12" fontWeight="600">
                              {bin.label}
                            </text>
                            <rect
                              x={72}
                              y={y + 4}
                              width={barWidth}
                              height={18}
                              rx={4}
                              fill="#38bdf8"
                            />
                            <text x={282} y={y + 16} fill="#cbd5e1" fontSize="12">
                              {bin.count} ({bin.sharePct}%)
                            </text>
                          </g>
                        );
                      });
                    })()}
                  </svg>
                  <div className="analytics-pivots" role="group" aria-label="Filter by Modality">
                    <button
                      type="button"
                      className="btn"
                      onClick={() => {
                        onSelectModality('ALL');
                        analyticsDialogRef.current?.close();
                      }}
                    >
                      All Modalities
                    </button>
                    {cohortAnalytics.modalities.map((m) => (
                      <button
                        key={m.label}
                        type="button"
                        className="btn"
                        onClick={() => {
                          onSelectModality(m.label);
                          analyticsDialogRef.current?.close();
                        }}
                      >
                        Filter {m.label} ({m.count})
                      </button>
                    ))}
                  </div>
                </section>

                <section className="analytics-chart-card" aria-label="Body Part & Study Year Breakdown">
                  <h3>Top Body Parts</h3>
                  <svg
                    className="analytics-svg"
                    viewBox={`0 0 360 ${Math.max(48, cohortAnalytics.bodyParts.length * 30 + 16)}`}
                    role="img"
                    aria-label={`Series by body part: ${cohortAnalytics.bodyParts
                      .map((b) => `${b.label} ${b.count}`)
                      .join(', ')}`}
                  >
                    {(() => {
                      const maxCnt = Math.max(1, ...cohortAnalytics.bodyParts.map((b) => b.count));
                      return cohortAnalytics.bodyParts.map((bin, idx) => {
                        const y = 8 + idx * 30;
                        const barWidth = Math.max(4, Math.round((bin.count / maxCnt) * 185));
                        return (
                          <g key={bin.label}>
                            <text x={4} y={y + 16} fill="#e2e8f0" fontSize="11">
                              {bin.label.slice(0, 12)}
                            </text>
                            <rect
                              x={105}
                              y={y + 4}
                              width={barWidth}
                              height={18}
                              rx={4}
                              fill="#34d399"
                            />
                            <text x={300} y={y + 16} fill="#cbd5e1" fontSize="12">
                              {bin.count}
                            </text>
                          </g>
                        );
                      });
                    })()}
                  </svg>
                  {cohortAnalytics.years.length > 0 && (
                    <p className="study-meta">
                      Study Years:{' '}
                      {cohortAnalytics.years.map((y) => `${y.label} (${y.count})`).join(' · ')}
                    </p>
                  )}
                </section>
              </div>

              <div tabIndex={0} role="region" aria-labelledby="analytics-table-caption" className="sql-table-wrap scroller">
                <table className="sql-table">
                  <caption id="analytics-table-caption" className="sr-only">
                    Modality breakdown across loaded studies
                  </caption>
                  <thead>
                    <tr>
                      <th scope="col">Modality</th>
                      <th scope="col">Series</th>
                      <th scope="col">Frames</th>
                      <th scope="col">Share</th>
                    </tr>
                  </thead>
                  <tbody>
                    {cohortAnalytics.modalities.map((m) => (
                      <tr key={m.label}>
                        <th scope="row">{m.label}</th>
                        <td>{m.count}</td>
                        <td>{m.frameCount.toLocaleString()}</td>
                        <td>{m.sharePct}%</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>

              {(cohortAnalytics.manufacturers.length > 0 ||
                cohortAnalytics.protocols.length > 0) && (
                <div className="analytics-chart-grid">
                  {cohortAnalytics.manufacturers.length > 0 && (
                    <section
                      className="analytics-chart-card"
                      aria-label="Scanner Manufacturer Distribution"
                    >
                      <h3>Series by Manufacturer</h3>
                      <svg
                        className="analytics-svg"
                        viewBox={`0 0 360 ${Math.max(48, cohortAnalytics.manufacturers.length * 30 + 16)}`}
                        role="img"
                        aria-label={`Series by manufacturer: ${cohortAnalytics.manufacturers
                          .map((m) => `${m.label} ${m.count} series`)
                          .join(', ')}`}
                      >
                        {(() => {
                          const maxCnt = Math.max(
                            1,
                            ...cohortAnalytics.manufacturers.map((m) => m.count),
                          );
                          return cohortAnalytics.manufacturers.map((bin, idx) => {
                            const y = 8 + idx * 30;
                            const barWidth = Math.max(4, Math.round((bin.count / maxCnt) * 145));
                            return (
                              <g key={bin.label}>
                                <text x={4} y={y + 16} fill="#e2e8f0" fontSize="11">
                                  {bin.label.slice(0, 18)}
                                </text>
                                <rect
                                  x={135}
                                  y={y + 4}
                                  width={barWidth}
                                  height={18}
                                  rx={4}
                                  fill="#a78bfa"
                                />
                                <text x={288} y={y + 16} fill="#cbd5e1" fontSize="11">
                                  {bin.count} ({bin.sharePct}%)
                                </text>
                              </g>
                            );
                          });
                        })()}
                      </svg>
                      <div className="analytics-pivots" role="group" aria-label="Filter by Manufacturer">
                        <button
                          type="button"
                          className="btn"
                          onClick={() => {
                            onSelectManufacturer('');
                            analyticsDialogRef.current?.close();
                          }}
                        >
                          All Scanners
                        </button>
                        {cohortAnalytics.manufacturers.map((m) => (
                          <button
                            key={m.label}
                            type="button"
                            className="btn"
                            onClick={() => {
                              onSelectManufacturer(m.label);
                              analyticsDialogRef.current?.close();
                            }}
                          >
                            Filter {m.label} ({m.count})
                          </button>
                        ))}
                      </div>
                    </section>
                  )}

                  {cohortAnalytics.protocols.length > 0 && (
                    <section
                      className="analytics-chart-card"
                      aria-label="Protocol and Kernel Breakdown"
                    >
                      <h3>Top Protocols &amp; Kernels</h3>
                      <svg
                        className="analytics-svg"
                        viewBox={`0 0 360 ${Math.max(48, cohortAnalytics.protocols.length * 30 + 16)}`}
                        role="img"
                        aria-label={`Series by protocol: ${cohortAnalytics.protocols
                          .map((p) => `${p.label} ${p.count}`)
                          .join(', ')}`}
                      >
                        {(() => {
                          const maxCnt = Math.max(
                            1,
                            ...cohortAnalytics.protocols.map((p) => p.count),
                          );
                          return cohortAnalytics.protocols.map((bin, idx) => {
                            const y = 8 + idx * 30;
                            const barWidth = Math.max(4, Math.round((bin.count / maxCnt) * 145));
                            return (
                              <g key={bin.label}>
                                <text x={4} y={y + 16} fill="#e2e8f0" fontSize="11">
                                  {bin.label.slice(0, 18)}
                                </text>
                                <rect
                                  x={145}
                                  y={y + 4}
                                  width={barWidth}
                                  height={18}
                                  rx={4}
                                  fill="#fbbf24"
                                />
                                <text x={298} y={y + 16} fill="#cbd5e1" fontSize="11">
                                  {bin.count}
                                </text>
                              </g>
                            );
                          });
                        })()}
                      </svg>
                      <div className="analytics-pivots" role="group" aria-label="Filter by Protocol">
                        {cohortAnalytics.protocols.map((p) => (
                          <button
                            key={p.label}
                            type="button"
                            className="btn"
                            onClick={() => {
                              onSelectProtocol(p.label);
                              analyticsDialogRef.current?.close();
                            }}
                          >
                            Filter {p.label} ({p.count})
                          </button>
                        ))}
                      </div>
                      {(cohortAnalytics.kernels.length > 0 ||
                        cohortAnalytics.institutions.length > 0) && (
                        <p className="study-meta">
                          {cohortAnalytics.kernels.length > 0 && (
                            <>
                              Kernels:{' '}
                              {cohortAnalytics.kernels
                                .map((k) => `${k.label} (${k.count})`)
                                .join(' · ')}
                            </>
                          )}
                          {cohortAnalytics.kernels.length > 0 &&
                            cohortAnalytics.institutions.length > 0 &&
                            ' | '}
                          {cohortAnalytics.institutions.length > 0 && (
                            <>
                              Institutions:{' '}
                              {cohortAnalytics.institutions
                                .map((i) => `${i.label} (${i.count})`)
                                .join(' · ')}
                            </>
                          )}
                        </p>
                      )}
                    </section>
                  )}
                </div>
              )}

              {cohortAnalytics.acquisitionRows.length > 0 && (
                <div
                  tabIndex={0}
                  role="region"
                  aria-labelledby="analytics-acq-table-caption"
                  className="sql-table-wrap responsive-table-wrap scroller"
                >
                  <table className="sql-table responsive-acq-table">
                    <caption id="analytics-acq-table-caption">
                      Acquisition Parameters by Scanner &amp; Protocol
                    </caption>
                    <thead>
                      <tr>
                        <th scope="col">Manufacturer</th>
                        <th scope="col">Protocol</th>
                        <th scope="col">Kernel</th>
                        <th scope="col">Series</th>
                        <th scope="col">Slice (mm)</th>
                        <th scope="col">CTDIvol (mGy)</th>
                      </tr>
                    </thead>
                    <tbody>
                      {cohortAnalytics.acquisitionRows.map((row) => (
                        <tr key={row.key}>
                          <th scope="row">{row.manufacturer}</th>
                          <td>{row.protocol}</td>
                          <td>{row.kernel}</td>
                          <td>{row.seriesCount}</td>
                          <td>{row.medianSliceMm !== null ? row.medianSliceMm : '—'}</td>
                          <td>{row.medianCtdiVol !== null ? row.medianCtdiVol : '—'}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </>
          )}

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => {
                void downloadCohortExport({
                  scope: 'series',
                  format: 'arrow',
                  modality,
                }).then((dl) => triggerBlobDownload(dl.blob, dl.filename));
              }}
            >
              Export Arrow IPC (.arrow)
            </button>
            <button
              type="button"
              className="btn"
              onClick={() => {
                void downloadCohortExport({
                  scope: 'series',
                  format: 'parquet',
                  modality,
                }).then((dl) => triggerBlobDownload(dl.blob, dl.filename));
              }}
            >
              Export Parquet (.parquet)
            </button>
            <button
              type="button"
              className="btn btn-primary"
              onClick={() => analyticsDialogRef.current?.close()}
            >
              Close
            </button>
          </div>
        </div>
      </dialog>

    );
  },
);
