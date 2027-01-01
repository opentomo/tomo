import {
  forwardRef,
  useImperativeHandle,
  useRef,
  useState,
  type FormEvent,
} from 'react';
import {
  ApiUnauthorizedError,
  createWebhookTarget,
  deleteWebhookTarget,
  fetchWebhooks,
  testWebhookTarget,
  type WebhooksListResponse,
} from '../api/client';
import { useDialogBackdropFallback } from './dialogUtils';

export interface WebhooksModalHandle {
  open: () => Promise<void>;
}

interface WebhooksModalProps {
  onApiError: (err: unknown, fallback: string) => void;
  onStatus: (msg: string) => void;
  onStatsRefresh: () => void;
}

export const WebhooksModal = forwardRef<WebhooksModalHandle, WebhooksModalProps>(
  function WebhooksModal({ onApiError, onStatus, onStatsRefresh }, ref) {
  const webhooksDialogRef = useRef<HTMLDialogElement | null>(null);
  const [webhooksData, setWebhooksData] = useState<WebhooksListResponse | null>(null);
  const [webhooksLoading, setWebhooksLoading] = useState(false);
  const [webhooksError, setWebhooksError] = useState<string | null>(null);
  const [webhookUrlInput, setWebhookUrlInput] = useState('');
  const [webhookSecretInput, setWebhookSecretInput] = useState('');
  const [webhookSelectedEvents, setWebhookSelectedEvents] = useState<string[]>([
    'study.ingested',
    'sr.created',
    'study.deleted',
    'series.deleted',
    'retention.completed',
  ]);
  const [webhookBusy, setWebhookBusy] = useState(false);


  useDialogBackdropFallback(webhooksDialogRef);

  const refreshWebhooks = async () => {
    setWebhooksLoading(true);
    setWebhooksError(null);
    try {
      const data = await fetchWebhooks();
      setWebhooksData(data);
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        webhooksDialogRef.current?.close();
        onApiError(err, 'Webhook management requires admin authentication');
      } else {
        setWebhooksError(err instanceof Error ? err.message : 'Failed loading webhooks');
      }
    } finally {
      setWebhooksLoading(false);
    }
  };

  const openWebhooksDialog = async () => {
    setWebhooksError(null);
    webhooksDialogRef.current?.showModal();
    await refreshWebhooks();
  };

  const handleWebhooksDialogClose = () => {
    const dialog = webhooksDialogRef.current;
    if (dialog) {
      dialog.returnValue = '';
    }
  };

  const toggleWebhookEvent = (ev: string) => {
    setWebhookSelectedEvents((prev) =>
      prev.includes(ev) ? prev.filter((item) => item !== ev) : [...prev, ev],
    );
  };

  const handleAddWebhook = async (e: FormEvent) => {
    e.preventDefault();
    setWebhookBusy(true);
    setWebhooksError(null);
    try {
      const created = await createWebhookTarget({
        url: webhookUrlInput.trim(),
        secret: webhookSecretInput.trim() || undefined,
        events: webhookSelectedEvents,
      });
      setWebhookUrlInput('');
      setWebhookSecretInput('');
      onStatus(`Registered webhook ${created.id} (${created.url}).`);
      await refreshWebhooks();
      onStatsRefresh();
    } catch (err) {
      if (err instanceof ApiUnauthorizedError) {
        webhooksDialogRef.current?.close();
        onApiError(err, 'Webhook registration requires admin authentication');
      } else {
        setWebhooksError(err instanceof Error ? err.message : 'Failed registering webhook');
      }
    } finally {
      setWebhookBusy(false);
    }
  };

  const handleTestWebhook = async (id: string) => {
    setWebhookBusy(true);
    setWebhooksError(null);
    try {
      const rec = await testWebhookTarget(id);
      onStatus(
        rec.ok
          ? `Webhook ${id} test succeeded (HTTP ${rec.status_code ?? 200}, ${rec.attempts} attempt(s)).`
          : `Webhook ${id} test failed (${rec.error ?? `HTTP ${rec.status_code ?? 'error'}`}).`,
      );
      await refreshWebhooks();
    } catch (err) {
      setWebhooksError(err instanceof Error ? err.message : 'Failed testing webhook');
    } finally {
      setWebhookBusy(false);
    }
  };

  const handleDeleteWebhook = async (id: string) => {
    setWebhookBusy(true);
    setWebhooksError(null);
    try {
      await deleteWebhookTarget(id);
      onStatus(`Removed webhook ${id}.`);
      await refreshWebhooks();
      onStatsRefresh();
    } catch (err) {
      setWebhooksError(err instanceof Error ? err.message : 'Failed removing webhook');
    } finally {
      setWebhookBusy(false);
    }
  };


    useImperativeHandle(
      ref,
      () => ({
        open: openWebhooksDialog,
      }),
      [],
    );

    return (
      <dialog
        ref={webhooksDialogRef}
        className="upload-dialog audit-dialog webhooks-dialog"
        aria-labelledby="webhooks-dialog-title"
        onClose={handleWebhooksDialogClose}
        {...({ closedby: 'any' } as Record<string, string>)}
      >
        <h2 id="webhooks-dialog-title">Event-Driven AI Pipeline Webhooks</h2>
        <p className="study-meta">
          Register HTTP/HTTPS endpoints to receive signed <code>X-Tomo-Signature-256</code> HMAC-SHA256
          JSON events when studies, SRs, deletions, or retention runs complete.
        </p>

        {webhooksError && (
          <div role="alert" className="bulk-tag-error">
            {webhooksError}
          </div>
        )}

        <form className="webhooks-form" onSubmit={(e) => void handleAddWebhook(e)}>
          <div className="webhooks-input-row">
            <div className="webhooks-field">
              <label htmlFor="webhook-url-input" className="search-label">
                Endpoint URL (http:// or https://)
              </label>
              <input
                id="webhook-url-input"
                type="url"
                className="text-input"
                required
                placeholder="https://ai-worker.example.org/hooks/tomo"
                value={webhookUrlInput}
                onChange={(e) => setWebhookUrlInput(e.target.value)}
              />
            </div>
            <div className="webhooks-field">
              <label htmlFor="webhook-secret-input" className="search-label">
                HMAC-SHA256 Secret (optional)
              </label>
              <input
                id="webhook-secret-input"
                type="password"
                className="text-input"
                autoComplete="off"
                placeholder="Shared signing secret"
                value={webhookSecretInput}
                onChange={(e) => setWebhookSecretInput(e.target.value)}
              />
            </div>
          </div>

          <fieldset className="webhooks-events-fieldset">
            <legend className="search-label">Subscribed Events</legend>
            <div className="webhooks-events-grid">
              {(
                webhooksData?.supported_events ?? [
                  'study.ingested',
                  'study.assembled',
                  'prefetch.completed',
                  'sr.created',
                  'sc.created',
                  'study.deleted',
                  'series.deleted',
                  'retention.completed',
                  'webhook.test',
                ]
              ).map((ev) => (
                <label key={ev} className="webhook-event-chip">
                  <input
                    type="checkbox"
                    checked={webhookSelectedEvents.includes(ev)}
                    onChange={() => toggleWebhookEvent(ev)}
                  />
                  <span>{ev}</span>
                </label>
              ))}
            </div>
          </fieldset>

          <div className="webhooks-form-actions">
            <button
              type="submit"
              className="btn btn-primary"
              disabled={webhookBusy || !webhookUrlInput.trim()}
            >
              {webhookBusy ? 'Saving...' : 'Register Webhook'}
            </button>
          </div>
        </form>

        <div
          tabIndex={0}
          role="region"
          aria-labelledby="webhooks-targets-caption"
          className="audit-table-wrap scroller"
        >
          <table className="audit-table webhooks-targets-table">
            <caption id="webhooks-targets-caption" className="audit-table-caption">
              Registered webhook targets
            </caption>
            <thead>
              <tr>
                <th scope="col">ID</th>
                <th scope="col">URL</th>
                <th scope="col">Signing</th>
                <th scope="col">Events</th>
                <th scope="col">Actions</th>
              </tr>
            </thead>
            <tbody>
              {(webhooksData?.targets ?? []).map((target) => (
                <tr key={target.id}>
                  <th scope="row">{target.id}</th>
                  <td className="audit-details-cell">
                    <code>{target.url}</code>
                  </td>
                  <td>{target.has_secret ? 'HMAC-SHA256' : 'Unsigned'}</td>
                  <td>{target.events.join(', ')}</td>
                  <td>
                    <div className="webhook-row-actions">
                      <button
                        type="button"
                        className="btn"
                        disabled={webhookBusy}
                        onClick={() => void handleTestWebhook(target.id)}
                      >
                        Test
                      </button>
                      <button
                        type="button"
                        className="btn"
                        disabled={webhookBusy}
                        onClick={() => void handleDeleteWebhook(target.id)}
                      >
                        Remove
                      </button>
                    </div>
                  </td>
                </tr>
              ))}
              {(!webhooksData || webhooksData.targets.length === 0) && (
                <tr>
                  <td colSpan={5}>
                    {webhooksLoading
                      ? 'Loading webhook targets...'
                      : 'No webhook endpoints registered.'}
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>

        <div
          tabIndex={0}
          role="region"
          aria-labelledby="webhooks-deliveries-caption"
          className="audit-table-wrap scroller"
        >
          <table className="audit-table webhooks-deliveries-table">
            <caption id="webhooks-deliveries-caption" className="audit-table-caption">
              Recent delivery attempts
            </caption>
            <thead>
              <tr>
                <th scope="col">Delivery</th>
                <th scope="col">Target</th>
                <th scope="col">Event</th>
                <th scope="col">Outcome</th>
                <th scope="col">Attempts</th>
                <th scope="col">Details</th>
              </tr>
            </thead>
            <tbody>
              {(webhooksData?.deliveries ?? []).map((rec) => (
                <tr key={rec.delivery_id}>
                  <th scope="row">{rec.delivery_id}</th>
                  <td>{rec.target_id}</td>
                  <td>{rec.event}</td>
                  <td>{rec.ok ? `OK (${rec.status_code ?? 200})` : `ERR (${rec.status_code ?? 'net'})`}</td>
                  <td>{rec.attempts}</td>
                  <td className="audit-details-cell">
                    {rec.error ?? new Date(rec.timestamp_unix_secs * 1000).toISOString()}
                  </td>
                </tr>
              ))}
              {(!webhooksData || webhooksData.deliveries.length === 0) && (
                <tr>
                  <td colSpan={6}>No webhook deliveries dispatched yet.</td>
                </tr>
              )}
            </tbody>
          </table>
        </div>

        <div className="dialog-actions">
          <button
            type="button"
            className="btn"
            disabled={webhooksLoading}
            onClick={() => void refreshWebhooks()}
          >
            {webhooksLoading ? 'Refreshing...' : 'Refresh'}
          </button>
          <button
            type="button"
            className="btn btn-primary"
            onClick={() => webhooksDialogRef.current?.close()}
          >
            Close
          </button>
        </div>
      </dialog>

    );
  },
);
