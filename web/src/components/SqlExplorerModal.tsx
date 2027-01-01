import {
  forwardRef,
  useCallback,
  useImperativeHandle,
  useRef,
  useState,
} from 'react';
import {
  ApiForbiddenError,
  ApiUnauthorizedError,
  deleteSavedSqlQuery,
  fetchSavedSqlQueries,
  runLakehouseSql,
  type SavedSqlQuery,
  saveSqlQuery,
  type SqlQueryResponse,
} from '../api/client';
import {
  buildSqlCsvContent,
  formatSqlCellValue,
  SQL_LAKEHOUSE_PRESETS,
} from '../api/sqlPresets';
import { triggerBlobDownload, useDialogBackdropFallback } from './dialogUtils';

export interface SqlExplorerModalHandle {
  open: () => void;
  toggle: () => void;
}

interface SqlExplorerModalProps {
  canAnnotate: boolean;
  canAdmin: boolean;
  onApiError: (err: unknown, fallback: string) => void;
}

export const SqlExplorerModal = forwardRef<SqlExplorerModalHandle, SqlExplorerModalProps>(
  function SqlExplorerModal({ canAnnotate, canAdmin, onApiError }, ref) {
  const sqlDialogRef = useRef<HTMLDialogElement | null>(null);
  const [sqlText, setSqlText] = useState(SQL_LAKEHOUSE_PRESETS[0].sql);
  const [sqlMaxRows, setSqlMaxRows] = useState('500');
  const [sqlBusy, setSqlBusy] = useState(false);
  const [sqlError, setSqlError] = useState<string | null>(null);
  const [sqlResult, setSqlResult] = useState<SqlQueryResponse | null>(null);
  const [savedSqlQueries, setSavedSqlQueries] = useState<SavedSqlQuery[]>([]);
  const [savedSqlName, setSavedSqlName] = useState('');
  const [savedSqlBusy, setSavedSqlBusy] = useState(false);
  const [savedSqlNotice, setSavedSqlNotice] = useState<string | null>(null);

  useDialogBackdropFallback(sqlDialogRef);

  const executeSqlQuery = useCallback(async (querySql: string, maxRowsRaw: string) => {
    setSqlBusy(true);
    setSqlError(null);
    try {
      const parsedMax = Number.parseInt(maxRowsRaw, 10);
      const maxRows = Number.isFinite(parsedMax) && parsedMax >= 1 ? parsedMax : 500;
      const res = await runLakehouseSql({ sql: querySql, max_rows: maxRows });
      setSqlResult(res);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        onApiError(err, 'SQL query denied');
      }
      setSqlError(err instanceof Error ? err.message : 'SQL query failed');
    } finally {
      setSqlBusy(false);
    }
  }, [onApiError]);

  const refreshSavedSqlQueries = useCallback(async () => {
    try {
      const list = await fetchSavedSqlQueries();
      setSavedSqlQueries(list);
    } catch {
      // ignore on read failure
    }
  }, []);

  const openSqlDialog = useCallback(() => {
    setSqlError(null);
    setSavedSqlNotice(null);
    sqlDialogRef.current?.showModal();
    void refreshSavedSqlQueries();
  }, [refreshSavedSqlQueries]);

  const handleSaveCurrentSql = async () => {
    const cleanName = savedSqlName.trim();
    if (!cleanName || !sqlText.trim() || savedSqlBusy) {
      setSqlError('Enter a name and non-empty SQL query before saving.');
      return;
    }
    setSavedSqlBusy(true);
    setSqlError(null);
    setSavedSqlNotice(null);
    try {
      const created = await saveSqlQuery({
        name: cleanName,
        sql: sqlText.trim(),
      });
      setSavedSqlQueries((prev) => [created, ...prev.filter((q) => q.id !== created.id)]);
      setSavedSqlName('');
      setSavedSqlNotice(`Saved "${created.name}" to server storage.`);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        onApiError(err, 'Save SQL query denied');
      }
      setSqlError(err instanceof Error ? err.message : 'Failed to save SQL query');
    } finally {
      setSavedSqlBusy(false);
    }
  };

  const handleDeleteSavedSql = async (id: string, name: string) => {
    if (savedSqlBusy) return;
    setSavedSqlBusy(true);
    setSqlError(null);
    setSavedSqlNotice(null);
    try {
      await deleteSavedSqlQuery(id);
      setSavedSqlQueries((prev) => prev.filter((q) => q.id !== id));
      setSavedSqlNotice(`Deleted "${name}".`);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError || err instanceof ApiForbiddenError) {
        onApiError(err, 'Delete saved SQL denied');
      }
      setSqlError(err instanceof Error ? err.message : 'Failed to delete saved SQL query');
    } finally {
      setSavedSqlBusy(false);
    }
  };


    useImperativeHandle(
      ref,
      () => ({
        open: openSqlDialog,
        toggle: () => {
          const dialog = sqlDialogRef.current;
          if (!dialog || dialog.open) return;
          openSqlDialog();
        },
      }),
      [openSqlDialog],
    );

    return (
      <dialog
        ref={sqlDialogRef}
        className="upload-dialog sql-dialog"
        aria-labelledby="sql-dialog-title"
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <form
          className="dialog-form"
          onSubmit={(e) => {
            e.preventDefault();
            void executeSqlQuery(sqlText, sqlMaxRows);
          }}
        >
          <h2 id="sql-dialog-title">Lakehouse SQL Explorer</h2>
          <p className="study-meta">
            Read-only Apache DataFusion SQL across <code>dicom_series</code> and{' '}
            <code>dicom_frames</code> (zero <code>pixel_frame_blob</code> reads unless projected).
          </p>

          <div className="sql-presets-row" role="group" aria-label="SQL query presets">
            {SQL_LAKEHOUSE_PRESETS.map((preset) => (
              <button
                key={preset.id}
                type="button"
                className="btn sql-preset-btn"
                title={preset.description}
                onClick={() => {
                  setSqlText(preset.sql);
                  setSqlError(null);
                }}
              >
                {preset.label}
              </button>
            ))}
          </div>

          <div className="field-group">
            <label htmlFor="sql-query-input">SQL Statement (Ctrl/Cmd + Enter to run)</label>
            <textarea
              id="sql-query-input"
              className="text-input sql-textarea"
              rows={5}
              spellCheck={false}
              value={sqlText}
              onChange={(e) => setSqlText(e.target.value)}
              onKeyDown={(e) => {
                if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
                  e.preventDefault();
                  void executeSqlQuery(sqlText, sqlMaxRows);
                }
              }}
            />
          </div>

          <div className="sql-controls-row">
            <div className="sql-limit-group">
              <label htmlFor="sql-max-rows-select">Max rows</label>
              <select
                id="sql-max-rows-select"
                className="text-input sql-max-rows-select"
                value={sqlMaxRows}
                onChange={(e) => setSqlMaxRows(e.target.value)}
              >
                <option value="100">100</option>
                <option value="500">500</option>
                <option value="1000">1000</option>
              </select>
            </div>
            <div className="sql-action-buttons">
              <button
                type="submit"
                className="btn btn-primary"
                disabled={sqlBusy || !sqlText.trim()}
              >
                {sqlBusy ? 'Running...' : 'Run Query'}
              </button>
              <button
                type="button"
                className="btn"
                disabled={!sqlResult || sqlResult.columns.length === 0}
                onClick={() => {
                  if (!sqlResult) return;
                  const csv = buildSqlCsvContent(sqlResult.columns, sqlResult.rows);
                  triggerBlobDownload(
                    new Blob([csv], { type: 'text/csv;charset=utf-8' }),
                    'tomo-sql-result.csv',
                  );
                }}
              >
                Download CSV
              </button>
              <button
                type="button"
                className="btn"
                disabled={!sqlResult}
                onClick={() => {
                  if (!sqlResult) return;
                  triggerBlobDownload(
                    new Blob([JSON.stringify(sqlResult, null, 2)], {
                      type: 'application/json;charset=utf-8',
                    }),
                    'tomo-sql-result.json',
                  );
                }}
              >
                Download JSON
              </button>
            </div>
          </div>

          <div className="saved-sql-save-row">
            <label htmlFor="saved-sql-name">Save Query Name</label>
            <input
              id="saved-sql-name"
              type="text"
              maxLength={80}
              className="text-input"
              placeholder="e.g. CT Thoracic Cohort"
              value={savedSqlName}
              onChange={(e) => setSavedSqlName(e.target.value)}
            />
            <button
              type="button"
              className="btn"
              disabled={!canAnnotate || savedSqlBusy || !sqlText.trim()}
              title={!canAnnotate ? 'Requires annotate or admin role' : undefined}
              onClick={() => void handleSaveCurrentSql()}
            >
              {savedSqlBusy ? 'Saving...' : 'Save Query'}
            </button>
          </div>

          {savedSqlNotice && (
            <div role="status" aria-live="polite" className="study-meta">
              {savedSqlNotice}
            </div>
          )}

          {savedSqlQueries.length > 0 && (
            <section className="saved-sql-section" aria-label="Saved SQL Queries">
              <h3 className="saved-sql-heading">Saved Server Queries</h3>
              <ul className="saved-sql-list">
                {savedSqlQueries.map((sq) => (
                  <li key={sq.id} className="saved-sql-item">
                    <div className="saved-sql-item-meta">
                      <strong>{sq.name}</strong>
                      <code className="saved-sql-code">{sq.sql}</code>
                    </div>
                    <div className="saved-sql-item-actions">
                      <button
                        type="button"
                        className="btn"
                        onClick={() => {
                          setSqlText(sq.sql);
                          setSqlError(null);
                        }}
                      >
                        Load
                      </button>
                      {canAdmin && (
                        <button
                          type="button"
                          className="btn"
                          disabled={savedSqlBusy}
                          onClick={() => void handleDeleteSavedSql(sq.id, sq.name)}
                        >
                          Delete
                        </button>
                      )}
                    </div>
                  </li>
                ))}
              </ul>
            </section>
          )}

          {sqlError && (
            <div role="alert" className="bulk-tag-error">
              {sqlError}
            </div>
          )}

          {sqlResult && (
            <>
              <div className="audit-summary-row" aria-live="polite">
                <span className="pill">
                  {sqlResult.row_count} {sqlResult.row_count === 1 ? 'row' : 'rows'} in{' '}
                  {sqlResult.elapsed_ms} ms
                  {sqlResult.truncated ? ' (truncated)' : ''}
                </span>
              </div>

              <div
                tabIndex={0}
                role="region"
                aria-labelledby="sql-results-caption"
                className="sql-table-wrap scroller"
              >
                <table className="sql-table">
                  <caption id="sql-results-caption" className="sr-only">
                    Lakehouse DataFusion SQL query results
                  </caption>
                  <thead>
                    <tr>
                      {sqlResult.columns.map((col) => (
                        <th key={col.name} scope="col" title={col.data_type}>
                          {col.name}
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {sqlResult.rows.length === 0 ? (
                      <tr>
                        <td
                          colSpan={Math.max(1, sqlResult.columns.length)}
                          className="sql-empty-cell"
                        >
                          Query returned 0 rows.
                        </td>
                      </tr>
                    ) : (
                      sqlResult.rows.map((row, rowIdx) => (
                        <tr key={`sql-row-${rowIdx}`}>
                          {row.map((cell, colIdx) => {
                            const colName = sqlResult.columns[colIdx]?.name ?? `col_${colIdx}`;
                            const formatted = formatSqlCellValue(cell);
                            if (colIdx === 0) {
                              return (
                                <th key={`sql-cell-${rowIdx}-${colIdx}`} scope="row">
                                  {formatted}
                                </th>
                              );
                            }
                            return (
                              <td
                                key={`sql-cell-${rowIdx}-${colIdx}`}
                                data-col-label={colName}
                              >
                                {formatted}
                              </td>
                            );
                          })}
                        </tr>
                      ))
                    )}
                  </tbody>
                </table>
              </div>
            </>
          )}

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => sqlDialogRef.current?.close()}
            >
              Close
            </button>
          </div>
        </form>
      </dialog>

    );
  },
);
