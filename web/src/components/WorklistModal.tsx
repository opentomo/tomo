import {
  forwardRef,
  useCallback,
  useImperativeHandle,
  useRef,
  useState,
  type FormEvent,
} from 'react';
import {
  ApiUnauthorizedError,
  cancelWorkitem,
  createWorkitem,
  deleteWorkitem,
  fetchWorkitems,
  type SeriesSummary,
  type StudySummary,
  transitionWorkitemState,
  type UpsPriority,
  type UpsState,
  type UpsWorkitem,
  type WorkitemsListResponse,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface WorklistModalHandle {
  open: () => Promise<void>;
  closeIfOpen: () => void;
}

interface WorklistModalProps {
  studies: StudySummary[];
  selectedSeries: SeriesSummary | null;
  canAnnotate: boolean;
  canAdmin: boolean;
  onOpenStudy: (studyUid: string, seriesUid?: string | null) => boolean;
  onOpenInference: (item: UpsWorkitem) => void;
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
  onStatsRefresh: () => void;
}

export const WorklistModal = forwardRef<WorklistModalHandle, WorklistModalProps>(
  function WorklistModal(
    {
      studies,
      selectedSeries,
      canAnnotate,
      canAdmin,
      onOpenStudy,
      onOpenInference,
      onApiError,
      onStatus,
      onStatsRefresh,
    },
    ref,
  ) {
  const worklistDialogRef = useRef<HTMLDialogElement | null>(null);
  const [worklistData, setWorklistData] = useState<WorkitemsListResponse | null>(null);
  const [worklistFilterState, setWorklistFilterState] = useState<UpsState | 'ALL'>('ALL');
  const [worklistLoading, setWorklistLoading] = useState(false);
  const [worklistBusy, setWorklistBusy] = useState(false);
  const [worklistError, setWorklistError] = useState<string | null>(null);
  const [workitemStepLabel, setWorkitemStepLabel] = useState('Clinical & AI Nodule Review');
  const [workitemLabelInput, setWorkitemLabelInput] = useState('AI_TRIAGE');
  const [workitemPriority, setWorkitemPriority] = useState<UpsPriority>('HIGH');

  useDialogBackdropFallback(worklistDialogRef);

  const refreshWorklist = useCallback(async (nextState: UpsState | 'ALL' = worklistFilterState) => {
    setWorklistLoading(true);
    setWorklistError(null);
    try {
      const data = await fetchWorkitems(nextState);
      setWorklistData(data);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        worklistDialogRef.current?.close();
        onApiError(err, 'Worklist requires authentication');
      } else {
        setWorklistError(err instanceof Error ? err.message : 'Failed loading worklist');
      }
    } finally {
      setWorklistLoading(false);
    }
  }, [onApiError, worklistFilterState]);

  const openWorklistDialog = async () => {
    setWorklistError(null);
    worklistDialogRef.current?.showModal();
    await refreshWorklist(worklistFilterState);
  };

  const handleWorklistDialogClose = () => {
    const dialog = worklistDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const handleCreateWorkitem = async (e: FormEvent) => {
    e.preventDefault();
    const studyUid = selectedSeries?.study_instance_uid ?? studies[0]?.study_instance_uid;
    if (!studyUid) {
      setWorklistError('Select or ingest a study first.');
      return;
    }
    setWorklistBusy(true);
    setWorklistError(null);
    try {
      await createWorkitem({
        study_instance_uid: studyUid,
        series_instance_uid: selectedSeries?.series_instance_uid,
        priority: workitemPriority,
        procedure_step_label: workitemStepLabel.trim() || 'Clinical & AI Review',
        worklist_label: workitemLabelInput.trim() || 'AI_TRIAGE',
        patient_id: selectedSeries?.patient_id,
        patient_name: selectedSeries?.patient_name,
        modality: selectedSeries?.modality,
      });
      await Promise.all([
        refreshWorklist(worklistFilterState),
        Promise.resolve().then(onStatsRefresh),
      ]);
      onStatus('Created UPS-RS worklist item.');
    } catch (err) {
      setWorklistError(err instanceof Error ? err.message : 'Failed creating workitem');
    } finally {
      setWorklistBusy(false);
    }
  };

  const handleWorkitemTransition = async (item: UpsWorkitem, nextState: UpsState) => {
    setWorklistBusy(true);
    setWorklistError(null);
    try {
      await transitionWorkitemState(item.workitem_uid, {
        state: nextState,
        transaction_uid: item.transaction_uid ?? undefined,
        output_summary:
          nextState === 'COMPLETED' ? 'Reviewed in Tomo Workstation' : undefined,
      });
      await Promise.all([
        refreshWorklist(worklistFilterState),
        Promise.resolve().then(onStatsRefresh),
      ]);
    } catch (err) {
      setWorklistError(err instanceof Error ? err.message : 'Workitem transition failed');
    } finally {
      setWorklistBusy(false);
    }
  };

  const handleCancelWorkitem = async (item: UpsWorkitem) => {
    setWorklistBusy(true);
    setWorklistError(null);
    try {
      await cancelWorkitem(item.workitem_uid, 'Canceled in Tomo Workstation');
      await Promise.all([
        refreshWorklist(worklistFilterState),
        Promise.resolve().then(onStatsRefresh),
      ]);
    } catch (err) {
      setWorklistError(err instanceof Error ? err.message : 'Workitem cancel failed');
    } finally {
      setWorklistBusy(false);
    }
  };

  const handleDeleteWorkitem = async (item: UpsWorkitem) => {
    setWorklistBusy(true);
    setWorklistError(null);
    try {
      await deleteWorkitem(item.workitem_uid);
      await Promise.all([
        refreshWorklist(worklistFilterState),
        Promise.resolve().then(onStatsRefresh),
      ]);
    } catch (err) {
      setWorklistError(err instanceof Error ? err.message : 'Workitem delete failed');
    } finally {
      setWorklistBusy(false);
    }
  };

  const handleOpenWorkitemStudy = (item: UpsWorkitem) => {
    const ok = onOpenStudy(item.study_instance_uid, item.series_instance_uid);
    if (ok) {
      worklistDialogRef.current?.close();
    }
  };


    useImperativeHandle(
      ref,
      () => ({
        open: openWorklistDialog,
        closeIfOpen: () => {
          if (worklistDialogRef.current?.open) {
            worklistDialogRef.current.close();
          }
        },
      }),
      [openWorklistDialog],
    );

    return (
      <dialog
        ref={worklistDialogRef}
        className="modal-dialog sql-dialog"
        aria-labelledby="worklist-dialog-title"
        onClose={handleWorklistDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <div className="dialog-form">
          <h2 id="worklist-dialog-title">DICOMweb UPS-RS AI & Clinical Worklist</h2>
          <p className="dialog-help">
            Manage PS3.18 worklist procedures (SCHEDULED → IN PROGRESS → COMPLETED / CANCELED).
            {worklistData?.auto_enqueue
              ? ` Auto-enqueue is active (${worklistData.auto_label}).`
              : ''}
          </p>

          <div className="tag-action-row" role="group" aria-label="Filter worklist by state">
            {(['ALL', 'SCHEDULED', 'IN PROGRESS', 'COMPLETED', 'CANCELED'] as const).map((st) => (
              <button
                key={st}
                type="button"
                className="btn"
                aria-pressed={worklistFilterState === st}
                disabled={worklistLoading}
                onClick={() => {
                  setWorklistFilterState(st);
                  void refreshWorklist(st);
                }}
              >
                {st}
              </button>
            ))}
          </div>

          {canAnnotate && (
            <form className="search-form" onSubmit={(e) => void handleCreateWorkitem(e)}>
              <div className="facet-grid">
                <div className="field-group">
                  <label htmlFor="workitem-step-label">Procedure Step Label</label>
                  <input
                    id="workitem-step-label"
                    type="text"
                    className="text-input"
                    value={workitemStepLabel}
                    onChange={(e) => setWorkitemStepLabel(e.target.value)}
                  />
                </div>
                <div className="field-group">
                  <label htmlFor="workitem-queue-label">Worklist Label</label>
                  <input
                    id="workitem-queue-label"
                    type="text"
                    className="text-input"
                    value={workitemLabelInput}
                    onChange={(e) => setWorkitemLabelInput(e.target.value)}
                  />
                </div>
                <div className="field-group">
                  <label htmlFor="workitem-priority">Priority</label>
                  <select
                    id="workitem-priority"
                    className="text-input"
                    value={workitemPriority}
                    onChange={(e) => setWorkitemPriority(e.target.value as UpsPriority)}
                  >
                    <option value="HIGH">HIGH</option>
                    <option value="MEDIUM">MEDIUM</option>
                    <option value="LOW">LOW</option>
                  </select>
                </div>
              </div>
              <div className="tag-action-row">
                <button
                  type="submit"
                  className="btn btn-primary"
                  disabled={worklistBusy || (!selectedSeries && studies.length === 0)}
                >
                  {worklistBusy ? 'Working...' : 'Enqueue Selected Study'}
                </button>
              </div>
            </form>
          )}

          {worklistError && (
            <div role="alert" className="bulk-tag-error">
              {worklistError}
            </div>
          )}

          <div
            tabIndex={0}
            role="region"
            aria-labelledby="worklist-table-caption"
            className="sql-table-wrap scroller"
          >
            <table className="sql-table">
              <caption id="worklist-table-caption" className="sr-only">
                DICOMweb UPS-RS worklist tasks
              </caption>
              <thead>
                <tr>
                  <th scope="col">Patient / Study</th>
                  <th scope="col">Step &amp; Queue</th>
                  <th scope="col">Priority</th>
                  <th scope="col">State</th>
                  <th scope="col">Actions</th>
                </tr>
              </thead>
              <tbody>
                {worklistLoading ? (
                  <tr>
                    <td colSpan={5} className="sql-empty-cell">
                      Loading worklist...
                    </td>
                  </tr>
                ) : !worklistData || worklistData.workitems.length === 0 ? (
                  <tr>
                    <td colSpan={5} className="sql-empty-cell">
                      No workitems match the active filter.
                    </td>
                  </tr>
                ) : (
                  worklistData.workitems.map((item) => (
                    <tr key={item.workitem_uid}>
                      <th scope="row">
                        {item.patient_name || item.patient_id || item.study_instance_uid} ({item.modality})
                      </th>
                      <td data-col-label="Step">
                        {item.procedure_step_label} [{item.worklist_label}]
                      </td>
                      <td data-col-label="Priority">{item.priority}</td>
                      <td data-col-label="State">{item.state}</td>
                      <td data-col-label="Actions">
                        <div className="tag-action-row">
                          <button
                            type="button"
                            className="btn series-action-btn"
                            onClick={() => handleOpenWorkitemStudy(item)}
                          >
                            Open
                          </button>
                          {canAnnotate && (item.state === 'SCHEDULED' || item.state === 'IN PROGRESS') && (
                            <button
                              type="button"
                              className="btn series-action-btn"
                              disabled={worklistBusy}
                              onClick={() => void onOpenInference(item)}
                            >
                              Run AI
                            </button>
                          )}
                          {canAnnotate && item.state === 'SCHEDULED' && (
                            <button
                              type="button"
                              className="btn series-action-btn"
                              disabled={worklistBusy}
                              onClick={() => void handleWorkitemTransition(item, 'IN PROGRESS')}
                            >
                              Claim
                            </button>
                          )}
                          {canAnnotate && item.state === 'IN PROGRESS' && (
                            <button
                              type="button"
                              className="btn btn-primary series-action-btn"
                              disabled={worklistBusy}
                              onClick={() => void handleWorkitemTransition(item, 'COMPLETED')}
                            >
                              Complete
                            </button>
                          )}
                          {canAnnotate && (item.state === 'SCHEDULED' || item.state === 'IN PROGRESS') && (
                            <button
                              type="button"
                              className="btn series-action-btn"
                              disabled={worklistBusy}
                              onClick={() => void handleCancelWorkitem(item)}
                            >
                              Cancel
                            </button>
                          )}
                          {canAdmin && (
                            <button
                              type="button"
                              className="btn btn-danger-outline series-action-btn"
                              disabled={worklistBusy}
                              onClick={() => void handleDeleteWorkitem(item)}
                            >
                              Delete
                            </button>
                          )}
                        </div>
                      </td>
                    </tr>
                  ))
                )}
              </tbody>
            </table>
          </div>

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => worklistDialogRef.current?.close()}
            >
              Close
            </button>
          </div>
        </div>
      </dialog>

    );
  },
);
