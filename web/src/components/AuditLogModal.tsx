import { forwardRef, useImperativeHandle, useMemo, useRef, useState } from 'react';
import {
  ApiUnauthorizedError,
  type AuditTailReport,
  buildAuditLogCsv,
  fetchAuditLog,
} from '../api/client';
import { triggerBlobDownload, useDialogBackdropFallback } from './dialogUtils';

export interface AuditLogModalHandle {
  open: () => Promise<void>;
}

interface AuditLogModalProps {
  onApiError: (err: unknown, fallback: string) => void;
}

export const AuditLogModal = forwardRef<AuditLogModalHandle, AuditLogModalProps>(
  function AuditLogModal({ onApiError }, ref) {
  const auditDialogRef = useRef<HTMLDialogElement | null>(null);
  const [auditReport, setAuditReport] = useState<AuditTailReport | null>(null);
  const [auditLoading, setAuditLoading] = useState(false);
  const [auditError, setAuditError] = useState<string | null>(null);
  const [auditFilterQuery, setAuditFilterQuery] = useState('');
  const [auditFilterOutcome, setAuditFilterOutcome] = useState('ALL');
  const [auditFilterRole, setAuditFilterRole] = useState('ALL');


  useDialogBackdropFallback(auditDialogRef);

  const refreshAuditLog = async () => {
    setAuditLoading(true);
    setAuditError(null);
    try {
      const report = await fetchAuditLog(100);
      setAuditReport(report);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        auditDialogRef.current?.close();
        onApiError(err, 'Audit inspection requires admin authentication');
      } else {
        setAuditError(err instanceof Error ? err.message : 'Failed loading audit log');
      }
    } finally {
      setAuditLoading(false);
    }
  };

  const openAuditDialog = async () => {
    setAuditError(null);
    auditDialogRef.current?.showModal();
    await refreshAuditLog();
  };

  const handleAuditDialogClose = () => {
    const dialog = auditDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const filteredAuditEntries = useMemo(() => {
    const raw = auditReport?.entries ?? [];
    const q = auditFilterQuery.trim().toLowerCase();
    return raw
      .filter((entry) => {
        if (auditFilterOutcome !== 'ALL' && entry.outcome.toLowerCase() !== auditFilterOutcome) {
          return false;
        }
        if (auditFilterRole !== 'ALL' && (entry.actor_role ?? '').toLowerCase() !== auditFilterRole) {
          return false;
        }
        if (!q) return true;
        const haystack = [
          String(entry.seq),
          entry.event,
          entry.outcome,
          entry.actor_role ?? '',
          entry.actor_fingerprint ?? '',
          JSON.stringify(entry.details ?? {}),
        ]
          .join(' ')
          .toLowerCase();
        return haystack.includes(q);
      })
      .slice()
      .reverse();
  }, [auditReport, auditFilterQuery, auditFilterOutcome, auditFilterRole]);

  const handleExportAuditCsv = () => {
    if (filteredAuditEntries.length === 0) return;
    const csv = buildAuditLogCsv(filteredAuditEntries);
    const blob = new Blob([csv], { type: 'text/csv;charset=utf-8' });
    triggerBlobDownload(blob, 'tomo-audit-log.csv');
  };


    useImperativeHandle(
      ref,
      () => ({
        open: openAuditDialog,
      }),
      [],
    );

    return (
      <dialog
        ref={auditDialogRef}
        className="upload-dialog audit-dialog"
        aria-labelledby="audit-dialog-title"
        onClose={handleAuditDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="audit-dialog-title">Security Audit Log</h2>
        {auditError && (
          <div role="alert" className="bulk-tag-error">
            {auditError}
          </div>
        )}
        {auditReport && !auditReport.enabled && (
          <p className="study-meta">
            Durable audit sink is disabled. Set <code>AUDIT_LOG_PATH</code> or{' '}
            <code>--audit-log</code> to persist tamper-evident SHA-256 hash-chained records.
          </p>
        )}
        {auditReport && auditReport.enabled && !auditReport.chain_valid && (
          <div role="alert" className="bulk-tag-error">
            Audit Chain Integrity Error: {auditReport.error || 'Hash verification failed'}
          </div>
        )}
        {auditReport && auditReport.enabled && auditReport.chain_valid && (
          <div className="audit-summary-row">
            <span className="pill">
              SHA-256 Chain Verified ({auditReport.total_entries} entries)
            </span>
            <span className="study-meta">
              Showing {filteredAuditEntries.length} of {auditReport.entries.length} loaded rows
            </span>
          </div>
        )}

        <div className="audit-filters" role="search" aria-label="Filter security audit log">
          <input
            type="search"
            className="text-input"
            aria-label="Filter audit events"
            placeholder="Filter by event, actor, seq, or details..."
            value={auditFilterQuery}
            onChange={(e) => setAuditFilterQuery(e.target.value)}
          />
          <select
            aria-label="Filter audit outcome"
            className="select-input"
            value={auditFilterOutcome}
            onChange={(e) => setAuditFilterOutcome(e.target.value)}
          >
            <option value="ALL">All outcomes</option>
            {Array.from(
              new Set([
                'ok',
                'success',
                'denied',
                'error',
                ...(auditReport?.entries ?? []).map((entry) => entry.outcome.toLowerCase()),
              ]),
            ).map((outcomeVal) => (
              <option key={outcomeVal} value={outcomeVal}>
                {outcomeVal}
              </option>
            ))}
          </select>
          <select
            aria-label="Filter audit role"
            className="select-input"
            value={auditFilterRole}
            onChange={(e) => setAuditFilterRole(e.target.value)}
          >
            <option value="ALL">All roles</option>
            {Array.from(
              new Set([
                'admin',
                'annotate',
                'read',
                'anonymous',
                ...(auditReport?.entries ?? [])
                  .map((entry) => (entry.actor_role ?? '').toLowerCase())
                  .filter(Boolean),
              ]),
            ).map((roleVal) => (
              <option key={roleVal} value={roleVal}>
                {roleVal}
              </option>
            ))}
          </select>
        </div>

        <div
          tabIndex={0}
          role="region"
          aria-labelledby="audit-table-caption"
          className="audit-table-wrap scroller"
        >
          <table className="audit-table">
            <caption id="audit-table-caption" className="audit-table-caption">
              Recent security and lifecycle audit events
            </caption>
            <thead>
              <tr>
                <th scope="col">Seq</th>
                <th scope="col">Time (UTC)</th>
                <th scope="col">Event</th>
                <th scope="col">Outcome</th>
                <th scope="col">Role</th>
                <th scope="col">Actor</th>
                <th scope="col">Details</th>
              </tr>
            </thead>
            <tbody>
              {filteredAuditEntries.map((entry) => (
                <tr key={`${entry.seq}-${entry.entry_hash}`}>
                  <th scope="row">#{entry.seq}</th>
                  <td>{new Date(entry.timestamp_unix_ms).toISOString()}</td>
                  <td>{entry.event}</td>
                  <td>{entry.outcome}</td>
                  <td>{entry.actor_role ?? '-'}</td>
                  <td>{entry.actor_fingerprint ?? '-'}</td>
                  <td className="audit-details-cell">
                    <code>{JSON.stringify(entry.details)}</code>
                  </td>
                </tr>
              ))}
              {filteredAuditEntries.length === 0 && (
                <tr>
                  <td colSpan={7}>
                    {auditLoading
                      ? 'Loading audit log...'
                      : auditReport && auditReport.entries.length > 0
                        ? 'No audit entries match the active filters.'
                        : 'No durable audit entries recorded yet.'}
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>

        <div className="dialog-actions">
          <button
            type="button"
            className="btn"
            disabled={filteredAuditEntries.length === 0}
            onClick={handleExportAuditCsv}
          >
            Export CSV
          </button>
          <button
            type="button"
            className="btn"
            disabled={auditLoading}
            onClick={() => void refreshAuditLog()}
          >
            {auditLoading ? 'Refreshing...' : 'Refresh'}
          </button>
          <button
            type="button"
            className="btn btn-primary"
            autoFocus
            onClick={() => auditDialogRef.current?.close()}
          >
            Close
          </button>
        </div>
      </dialog>

    );
  },
);
