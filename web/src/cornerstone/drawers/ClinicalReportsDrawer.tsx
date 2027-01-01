import type { FrameDescriptor, SeriesSummary } from '../../api/client';
import {
  type collectStudySrSummary,
} from '../srReport';

type StudySrSummary = ReturnType<typeof collectStudySrSummary>;

interface ClinicalReportsDrawerProps {
  series: SeriesSummary;
  studySrSummary: StudySrSummary;
  frames: FrameDescriptor[];
  reportCopyStatus: string | null;
  onCopySrReport: (text: string) => Promise<void>;
  onJumpToReportZ: (zMm: number) => void;
  onClose: () => void;
}

export function ClinicalReportsDrawer({
  series,
  studySrSummary,
  frames,
  reportCopyStatus,
  onCopySrReport,
  onJumpToReportZ,
  onClose,
}: ClinicalReportsDrawerProps) {
  return (
          <aside className="similar-panel scroller" aria-label="Clinical Reports">
            <div className="similar-panel-header">
              <h2 className="similar-panel-title">Clinical Reports</h2>
              <button
                type="button"
                className="btn"
                onClick={() => onClose()}
              >
                Close
              </button>
            </div>
            <p className="similar-panel-sub">
              Paired DICOM Structured Reports (`TID 1500` / clinical narrative) alongside {series.modality}.
            </p>
            <p className="sr-summary-badges">
              {studySrSummary.totalFindings} finding{studySrSummary.totalFindings === 1 ? '' : 's'} ·{' '}
              {studySrSummary.totalBadges} quantitative badge
              {studySrSummary.totalBadges === 1 ? '' : 's'}
            </p>
            {reportCopyStatus && (
              <div role="status" aria-live="polite" className="similar-status">
                {reportCopyStatus}
              </div>
            )}
            <div className="similar-list">
              {studySrSummary.reports.map((report) => (
                <section key={report.seriesUid} className="sr-report-block">
                  <div className="similar-hit-top">
                    <span className="similar-hit-label">{report.seriesDescription}</span>
                    <button
                      type="button"
                      className="btn sr-jump-btn"
                      disabled={!report.srText.trim()}
                      onClick={() => void onCopySrReport(report.srText)}
                    >
                      Copy Report
                    </button>
                  </div>
                  {report.entries.length === 0 ? (
                    <p className="similar-status">No structured text content extracted.</p>
                  ) : (
                    <dl className="sr-findings-list">
                      {report.entries.map((entry, idx) => (
                        <div key={`${report.seriesUid}-${idx}`} className="sr-finding-row">
                          <dt>{entry.label}</dt>
                          <dd>
                            {entry.value}
                            {entry.badges.length > 0 && (
                              <div className="sr-badge-row" aria-label="Quantitative measurements">
                                {entry.badges.map((badge) => (
                                  <span key={badge} className="sr-badge">
                                    {badge}
                                  </span>
                                ))}
                              </div>
                            )}
                            {entry.sliceZMm !== null && frames.length > 0 && (
                              <div>
                                <button
                                  type="button"
                                  className="btn sr-jump-btn"
                                  onClick={() => void onJumpToReportZ(entry.sliceZMm!)}
                                >
                                  Jump to z = {entry.sliceZMm.toFixed(1)} mm
                                </button>
                              </div>
                            )}
                          </dd>
                        </div>
                      ))}
                    </dl>
                  )}
                </section>
              ))}
            </div>
          </aside>

  );
}
