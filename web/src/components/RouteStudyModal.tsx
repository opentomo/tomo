import { forwardRef, useImperativeHandle, useRef, useState, type FormEvent } from 'react';
import {
  ApiUnauthorizedError,
  routeStudyToPacs,
  type StoreStats,
  type StudySummary,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface RouteStudyModalHandle {
  open: (study: StudySummary) => void;
}

interface RouteStudyModalProps {
  stats: StoreStats | null;
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
}

export const RouteStudyModal = forwardRef<RouteStudyModalHandle, RouteStudyModalProps>(
  function RouteStudyModal({ stats, onApiError, onStatus }, ref) {
  const routeDialogRef = useRef<HTMLDialogElement | null>(null);
  const [routeStudy, setRouteStudy] = useState<StudySummary | null>(null);
  const [routeDestAe, setRouteDestAe] = useState('');
  const [routeSeriesUid, setRouteSeriesUid] = useState('');
  const [routeBusy, setRouteBusy] = useState(false);
  const [routeError, setRouteError] = useState<string | null>(null);

  useDialogBackdropFallback(routeDialogRef);

  const openRouteDialog = (study: StudySummary) => {
    const destinations = stats?.dimse_move_destinations ?? [];
    setRouteStudy(study);
    setRouteDestAe((prev) => (destinations.includes(prev) ? prev : destinations[0] ?? ''));
    setRouteSeriesUid('');
    setRouteError(null);
    routeDialogRef.current?.showModal();
  };

  const handleRouteDialogClose = () => {
    const dialog = routeDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };


  const handleRouteSubmit = async (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    if (!routeStudy || !routeDestAe) return;
    setRouteBusy(true);
    setRouteError(null);
    try {
      const report = await routeStudyToPacs(routeStudy.study_instance_uid, {
        destination_ae: routeDestAe,
        ...(routeSeriesUid ? { series_uid: routeSeriesUid } : {}),
      });
      routeDialogRef.current?.close();
      onStatus(
        `Routed ${report.instances_sent}/${report.instances_total} instances to ${report.destination_ae} (${report.status}).`,
      );
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        routeDialogRef.current?.close();
        onApiError(err, 'PACS routing requires authentication');
      } else {
        setRouteError(err instanceof Error ? err.message : 'Study routing failed');
      }
    } finally {
      setRouteBusy(false);
    }
  };


    useImperativeHandle(ref, () => ({
      open: openRouteDialog,
    }));

    return (
      <dialog
        ref={routeDialogRef}
        className="upload-dialog"
        aria-labelledby="route-dialog-title"
        onClose={handleRouteDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="route-dialog-title">Send Study to PACS</h2>
        <p className="study-meta" id="route-dialog-help">
          Forward reconstructed DICOM Part-10 instances via DIMSE C-STORE for{' '}
          <strong>{routeStudy?.patient_name ?? 'selected study'}</strong>
          {routeStudy?.study_description ? ` (${routeStudy.study_description})` : ''}.
        </p>

        <form className="dialog-form" onSubmit={(e) => void handleRouteSubmit(e)}>
          <div className="field-group">
            <label htmlFor="route-dest-ae">Destination AE Title</label>
            <select
              id="route-dest-ae"
              name="destination_ae"
              className="text-input"
              value={routeDestAe}
              autoFocus
              onChange={(e) => setRouteDestAe(e.target.value)}
            >
              {(stats?.dimse_move_destinations ?? []).map((ae) => (
                <option key={ae} value={ae}>
                  {ae}
                </option>
              ))}
            </select>
          </div>

          <div className="field-group">
            <label htmlFor="route-series-scope">Series Scope</label>
            <select
              id="route-series-scope"
              name="series_uid"
              className="text-input"
              value={routeSeriesUid}
              onChange={(e) => setRouteSeriesUid(e.target.value)}
            >
              <option value="">Entire study ({routeStudy?.series.length ?? 0} series)</option>
              {(routeStudy?.series ?? []).map((ser) => (
                <option key={ser.series_instance_uid} value={ser.series_instance_uid}>
                  [{ser.modality}] {ser.series_description} ({ser.frame_count} frames)
                </option>
              ))}
            </select>
          </div>

          {routeError && (
            <div id="route-error" role="alert" className="bulk-tag-error">
              {routeError}
            </div>
          )}

          <div className="dialog-actions">
            <button
              type="button"
              className="btn"
              onClick={() => routeDialogRef.current?.close()}
            >
              Cancel
            </button>
            <button
              type="submit"
              className="btn btn-primary"
              disabled={routeBusy || !routeDestAe}
            >
              {routeBusy ? 'Sending...' : 'Send via C-STORE'}
            </button>
          </div>
        </form>
      </dialog>

    );
  },
);
